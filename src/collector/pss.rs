//! Process-tree memory (PSS and RSS) with a budgeted `smaps_rollup` reader.
//!
//! Reading `/proc/<pid>/smaps_rollup` makes the kernel walk every resident page
//! table entry of the process, which takes 0.1-0.5 s for a process with a large
//! mapping and stalls the tracked workload (see issue #40).  RSS from
//! `/proc/<pid>/statm` is O(1), so it is read for every pid on every sample.
//! PSS is walked only when it is likely to have changed, within a CPU budget,
//! and estimated from the last walk in between.

use procfs::process::Process;
use std::collections::HashMap;
use std::time::{Duration, Instant};

const BYTES_PER_MIB: u64 = 1024 * 1024;

/// Average CPU time the `smaps_rollup` walks may use, as a fraction of one core.
const WALK_BUDGET: f64 = 0.005;

/// Walk time (seconds) that can be saved up and spent at once: the initial
/// credit, so new processes are walked immediately, and the cap on the credit.
const BURST_SECS: f64 = 3.0;

/// A pid is walked again when its RSS moved more than this percentage since its
/// last walk (and more than [`RSS_CHANGE_FLOOR_BYTES`]).
const RSS_CHANGE_PERCENT: u64 = 2;

/// Smallest RSS change that triggers a walk, so tiny processes are not re-walked
/// for every few pages.
const RSS_CHANGE_FLOOR_BYTES: u64 = BYTES_PER_MIB;

/// A pid is walked again at most this often because of RSS changes.  Without it
/// a growing process (e.g. loading a model) would be walked on every sample,
/// and each walk is stale as soon as it ends; the estimate tracks private growth.
const MIN_WALK_INTERVAL: Duration = Duration::from_secs(10);

/// A pid is walked again when its last walk is older than this, to pick up
/// sharing changes that do not move its own RSS.
const MAX_WALK_AGE: Duration = Duration::from_secs(60);

/// The result of the last `smaps_rollup` walk of one pid.
struct CachedWalk {
    pss_bytes: u64,
    /// RSS (from `statm`) of the same sample, the baseline for RSS changes.
    rss_bytes: u64,
    at: Instant,
}

impl CachedWalk {
    /// Last PSS plus the RSS change since the walk (pages gained or lost are
    /// assumed private), kept within `[0, rss_now]`.
    fn estimate(&self, rss_now: u64) -> u64 {
        self.pss_bytes
            .saturating_add(rss_now)
            .saturating_sub(self.rss_bytes)
            .min(rss_now)
    }

    fn is_due(&self, rss_now: u64, now: Instant) -> bool {
        let age = now.duration_since(self.at);
        let moved = rss_now.abs_diff(self.rss_bytes);
        let limit = self.rss_bytes / 100 * RSS_CHANGE_PERCENT;
        (moved > limit.max(RSS_CHANGE_FLOOR_BYTES) && age >= MIN_WALK_INTERVAL)
            || age > MAX_WALK_AGE
    }
}

/// Token bucket of CPU seconds that `smaps_rollup` walks may consume.
struct WalkBudget {
    credit_secs: f64,
    last_refill: Instant,
}

impl WalkBudget {
    fn new(now: Instant) -> Self {
        Self {
            credit_secs: BURST_SECS,
            last_refill: now,
        }
    }

    fn refill(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.last_refill);
        self.last_refill = now;
        self.credit_secs = (self.credit_secs + elapsed.as_secs_f64() * WALK_BUDGET).min(BURST_SECS);
    }

    /// A walk may start while there is credit left; its cost may overdraw it.
    fn can_walk(&self) -> bool {
        self.credit_secs > 0.0
    }

    fn spend(&mut self, cost: Duration) {
        self.credit_secs -= cost.as_secs_f64();
    }
}

/// Stateful reader of the memory of a process tree.
pub struct ProcessMemory {
    cache: HashMap<i32, CachedWalk>,
    budget: WalkBudget,
}

impl ProcessMemory {
    pub fn new() -> Self {
        Self {
            cache: HashMap::new(),
            budget: WalkBudget::new(Instant::now()),
        }
    }

    /// Sum of (PSS, RSS) in MiB over `pids`.  Pids that cannot be read (exited)
    /// are skipped.
    pub fn read_mib(&mut self, pids: &[i32]) -> (u64, u64) {
        let rss_by_pid: Vec<(i32, u64)> = pids
            .iter()
            .filter_map(|&pid| Some((pid, read_rss_bytes(pid)?)))
            .collect();
        let (pss, rss) = self.update(Instant::now(), &rss_by_pid, walk_pss);
        (pss / BYTES_PER_MIB, rss / BYTES_PER_MIB)
    }

    /// One sample: walk the pids that are due while the budget lasts and return
    /// the summed (PSS, RSS) in bytes.  `walk` returns a pid's PSS in bytes and
    /// the CPU time the walk took, or `None` if the pid cannot be read.
    fn update(
        &mut self,
        now: Instant,
        rss_by_pid: &[(i32, u64)],
        mut walk: impl FnMut(i32) -> Option<(u64, Duration)>,
    ) -> (u64, u64) {
        self.budget.refill(now);
        self.cache
            .retain(|pid, _| rss_by_pid.iter().any(|(p, _)| p == pid));

        // New pids count as changed by their whole RSS; biggest change first.
        let mut due: Vec<(i32, u64, u64)> = rss_by_pid
            .iter()
            .filter_map(|&(pid, rss)| match self.cache.get(&pid) {
                None => Some((pid, rss, rss)),
                Some(c) => c
                    .is_due(rss, now)
                    .then_some((pid, rss, rss.abs_diff(c.rss_bytes))),
            })
            .collect();
        due.sort_by_key(|&(_, _, moved)| std::cmp::Reverse(moved));

        for (pid, rss, _) in due {
            if !self.budget.can_walk() {
                break;
            }
            if let Some((pss_bytes, cost)) = walk(pid) {
                self.budget.spend(cost);
                self.cache.insert(
                    pid,
                    CachedWalk {
                        pss_bytes,
                        rss_bytes: rss,
                        at: now,
                    },
                );
            }
        }

        rss_by_pid
            .iter()
            .fold((0, 0), |(pss_sum, rss_sum), &(pid, rss)| {
                // Not walked yet (over budget): the best upper bound is RSS.
                let pss = self.cache.get(&pid).map_or(rss, |c| c.estimate(rss));
                (pss_sum + pss, rss_sum + rss)
            })
    }
}

/// RSS in bytes from `/proc/<pid>/statm`, which does not walk the page tables.
fn read_rss_bytes(pid: i32) -> Option<u64> {
    let statm = Process::new(pid).ok()?.statm().ok()?;
    Some(statm.resident * procfs::page_size())
}

/// PSS in bytes from `/proc/<pid>/smaps_rollup` (the expensive page walk) and
/// the time the walk took.
fn walk_pss(pid: i32) -> Option<(u64, Duration)> {
    let started = Instant::now();
    let rollup = Process::new(pid).ok()?.smaps_rollup().ok()?;
    let pss = *rollup
        .memory_map_rollup
        .0
        .first()?
        .extension
        .map
        .get("Pss")?;
    Some((pss, started.elapsed()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = BYTES_PER_MIB;

    fn cached(pss_mib: u64, rss_mib: u64, at: Instant) -> CachedWalk {
        CachedWalk {
            pss_bytes: pss_mib * MIB,
            rss_bytes: rss_mib * MIB,
            at,
        }
    }

    /// A walk that returns `pss_mib` MiB, costs `cost_ms` and counts its calls.
    fn fake_walk(
        pss_mib: u64,
        cost_ms: u64,
        calls: &mut Vec<i32>,
    ) -> impl FnMut(i32) -> Option<(u64, Duration)> + '_ {
        move |pid| {
            calls.push(pid);
            Some((pss_mib * MIB, Duration::from_millis(cost_ms)))
        }
    }

    #[test]
    fn estimate_follows_rss_change_since_walk() {
        let c = cached(80, 100, Instant::now());
        assert_eq!(c.estimate(100 * MIB), 80 * MIB);
        assert_eq!(c.estimate(130 * MIB), 110 * MIB);
        assert_eq!(c.estimate(90 * MIB), 70 * MIB);
    }

    #[test]
    fn estimate_is_clamped_to_zero_and_rss() {
        let c = cached(80, 100, Instant::now());
        assert_eq!(c.estimate(10 * MIB), 0);
        let shared = cached(100, 100, Instant::now());
        assert_eq!(shared.estimate(100 * MIB), 100 * MIB);
        // PSS larger than RSS (e.g. statm drift) never exceeds the current RSS.
        let odd = cached(120, 100, Instant::now());
        assert_eq!(odd.estimate(100 * MIB), 100 * MIB);
    }

    #[test]
    fn walk_triggers_on_rss_change_and_age() {
        let t0 = Instant::now();
        let c = cached(1000, 1000, t0);
        let later = t0 + MIN_WALK_INTERVAL;
        assert!(!c.is_due(1000 * MIB, later));
        assert!(!c.is_due(1019 * MIB, later), "below 2%");
        assert!(c.is_due(1021 * MIB, later), "above 2%");
        assert!(c.is_due(979 * MIB, later), "shrinking counts too");
        assert!(!c.is_due(1000 * MIB, t0 + MAX_WALK_AGE));
        assert!(c.is_due(1000 * MIB, t0 + MAX_WALK_AGE + Duration::from_secs(1)));
    }

    #[test]
    fn rss_change_does_not_rewalk_within_min_interval() {
        let t0 = Instant::now();
        let c = cached(1000, 1000, t0);
        assert!(!c.is_due(2000 * MIB, t0));
        assert!(!c.is_due(2000 * MIB, t0 + Duration::from_secs(9)));
        assert!(c.is_due(2000 * MIB, t0 + MIN_WALK_INTERVAL));
    }

    #[test]
    fn walk_trigger_has_an_absolute_floor() {
        let t0 = Instant::now();
        let c = cached(10, 10, t0);
        let later = t0 + MIN_WALK_INTERVAL;
        // 2% of 10 MiB is 0.2 MiB, but a change of 1 MiB or less is ignored.
        assert!(!c.is_due(11 * MIB, later));
        assert!(c.is_due(11 * MIB + 1, later));
    }

    #[test]
    fn new_pid_is_walked_once_and_then_estimated() {
        let t0 = Instant::now();
        let mut mem = ProcessMemory::new();
        let mut calls = Vec::new();
        let sample = [(1, 100 * MIB)];

        let first = mem.update(t0, &sample, fake_walk(60, 1, &mut calls));
        assert_eq!(first, (60 * MIB, 100 * MIB));
        let second = mem.update(
            t0 + Duration::from_secs(1),
            &[(1, 101 * MIB)],
            fake_walk(0, 1, &mut calls),
        );
        assert_eq!(second, (61 * MIB, 101 * MIB));
        assert_eq!(calls, [1], "second sample must not walk");
    }

    #[test]
    fn biggest_change_is_walked_first_when_budget_is_short() {
        let t0 = Instant::now();
        let mut mem = ProcessMemory::new();
        mem.cache.insert(1, cached(100, 100, t0));
        mem.cache.insert(2, cached(100, 100, t0));
        let later = t0 + MIN_WALK_INTERVAL;
        // Only one walk fits: it costs the whole burst credit.
        let mut calls = Vec::new();
        let sample = [(1, 110 * MIB), (2, 150 * MIB)];
        mem.update(later, &sample, fake_walk(100, 3000, &mut calls));
        assert_eq!(calls, [2]);
    }

    #[test]
    fn budget_is_spent_by_walks_and_refilled_over_time() {
        let t0 = Instant::now();
        let mut budget = WalkBudget::new(t0);
        assert!(budget.can_walk());
        budget.spend(Duration::from_secs(4));
        assert!(!budget.can_walk(), "overdrawn after a long walk");
        // 0.5% of a core: 200 s of wall time buy one second of walking.
        budget.refill(t0 + Duration::from_secs(200));
        assert!(!budget.can_walk(), "credit is back to zero, not above it");
        budget.refill(t0 + Duration::from_secs(300));
        assert!(budget.can_walk());
    }

    #[test]
    fn budget_credit_is_capped_at_burst() {
        let t0 = Instant::now();
        let mut budget = WalkBudget::new(t0);
        budget.refill(t0 + Duration::from_secs(100_000));
        assert!((budget.credit_secs - BURST_SECS).abs() < 1e-9);
    }

    #[test]
    fn over_budget_pid_keeps_estimate_and_unwalked_pid_reports_rss() {
        let t0 = Instant::now();
        let mut mem = ProcessMemory::new();
        mem.budget.spend(Duration::from_secs(10));
        mem.cache.insert(1, cached(50, 100, t0));
        let mut calls = Vec::new();
        let sample = [(1, 200 * MIB), (2, 40 * MIB)];
        let (pss, rss) = mem.update(t0, &sample, fake_walk(0, 1, &mut calls));
        assert!(calls.is_empty());
        assert_eq!(pss, 150 * MIB + 40 * MIB);
        assert_eq!(rss, 240 * MIB);
    }

    #[test]
    fn failed_walk_costs_nothing_and_is_retried() {
        let t0 = Instant::now();
        let mut mem = ProcessMemory::new();
        let (pss, _) = mem.update(t0, &[(1, 10 * MIB)], |_| None);
        assert_eq!(pss, 10 * MIB);
        assert!(mem.cache.is_empty());
        assert!((mem.budget.credit_secs - BURST_SECS).abs() < 1e-9);
    }

    #[test]
    fn cache_drops_pids_that_disappear() {
        let t0 = Instant::now();
        let mut mem = ProcessMemory::new();
        let mut calls = Vec::new();
        mem.update(
            t0,
            &[(1, 10 * MIB), (2, 10 * MIB)],
            fake_walk(5, 1, &mut calls),
        );
        assert_eq!(mem.cache.len(), 2);
        mem.update(t0, &[(2, 10 * MIB)], fake_walk(5, 1, &mut calls));
        assert_eq!(mem.cache.keys().copied().collect::<Vec<_>>(), [2]);
    }
}
