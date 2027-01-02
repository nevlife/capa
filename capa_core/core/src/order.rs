//! Puts the jobs of one cpu in the order of their deadlines by `SCHED_FIFO` priorities, with few changes:
//! the kernel puts a thread whose priority drops first among its new equals, and one whose priority
//! rises last.

const OWN: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Job {
    pub slot: usize,
    pub priority: i32,
    pub deadline: i64,
    pub seq: u64,
}

fn own(waiting: i32, rank: usize) -> i32 {
    waiting - 1 - i32::try_from(rank.min(OWN)).unwrap_or(0)
}

/// Calls `set(slot, priority)` for the jobs that must change and returns the priority the caller then
/// gives itself. It is at `waiting` on the jobs' only cpu, so none of them runs in between. Without
/// `trusted` their priorities may not be what they say, and all are set.
pub fn start<E>(
    others: &mut [Job],
    (deadline, seq): (i64, u64),
    waiting: i32,
    trusted: bool,
    mut set: impl FnMut(usize, i32) -> Result<(), E>,
) -> Result<i32, E> {
    others.sort_unstable_by_key(|j| (j.deadline, j.seq));
    let at = others.partition_point(|j| (j.deadline, j.seq) < (deadline, seq));
    if !trusted {
        for j in others.iter_mut() {
            set(j.slot, waiting)?;
            j.priority = waiting;
        }
    }
    let target = |i: usize, now: i32| {
        let rank = if i < at { i } else { i + 1 };
        if rank < OWN {
            own(waiting, rank)
        } else if at >= OWN && i >= at {
            waiting - 6
        } else if at >= OWN {
            waiting - 5
        } else {
            // Already among the last: its place there stands.
            now.min(waiting - 5)
        }
    };
    for (i, j) in others.iter().enumerate() {
        let to = target(i, j.priority);
        if to > j.priority {
            set(j.slot, to)?;
        }
    }
    for (i, j) in others.iter().enumerate().rev() {
        let to = target(i, j.priority);
        if to < j.priority {
            set(j.slot, to)?;
        }
    }
    Ok(if at < OWN {
        own(waiting, at)
    } else {
        waiting - 6
    })
}

/// Moves jobs up after an end: a shared priority loses the order when one sleeps and wakes.
pub fn end<E>(
    jobs: &mut [Job],
    waiting: i32,
    trusted: bool,
    mut set: impl FnMut(usize, i32) -> Result<(), E>,
) -> Result<(), E> {
    jobs.sort_unstable_by_key(|j| (j.deadline, j.seq));
    if !trusted {
        for j in jobs.iter() {
            set(j.slot, waiting)?;
        }
        for (rank, j) in jobs.iter().enumerate().rev() {
            set(j.slot, own(waiting, rank))?;
        }
        return Ok(());
    }
    if !jobs
        .windows(2)
        .take(OWN)
        .any(|w| w[0].priority == w[1].priority)
    {
        return Ok(());
    }
    for (to, j) in (waiting - 4..waiting).rev().zip(jobs) {
        if to > j.priority {
            set(j.slot, to)?;
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::{BTreeMap, VecDeque};

    const WAITING: i32 = 20;

    #[derive(Default)]
    pub(crate) struct Cpu {
        lists: BTreeMap<i32, VecDeque<usize>>,
        pub(crate) at: BTreeMap<usize, i32>,
        calls: usize,
    }

    impl Cpu {
        pub(crate) fn set(&mut self, slot: usize, to: i32) {
            self.calls += 1;
            let from = self.at.insert(slot, to).unwrap_or(0);
            if from == to {
                return;
            }
            if let Some(l) = self.lists.get_mut(&from) {
                l.retain(|&s| s != slot);
            }
            let l = self.lists.entry(to).or_default();
            if to < from {
                l.push_front(slot);
            } else {
                l.push_back(slot);
            }
        }
        fn remove(&mut self, slot: usize) {
            self.at.remove(&slot);
            self.lists
                .values_mut()
                .for_each(|l| l.retain(|&s| s != slot));
        }
        pub(crate) fn order(&self) -> Vec<usize> {
            self.lists.values().rev().flatten().copied().collect()
        }
    }

    struct Rng(u64);
    impl Rng {
        fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n
        }
    }

    /// Includes starters killed among their changes, the last of them not written down.
    #[test]
    fn the_cpu_always_runs_the_earliest_deadline() {
        for seed in 1..=400 {
            let mut rng = Rng(seed * 0x9E37_79B9);
            let (mut cpu, mut jobs) = (Cpu::default(), Vec::<Job>::new());
            let mut trusted = true;
            for seq in 0..300u64 {
                let busy = jobs.len();
                let what = rng.below(10);
                if busy == 20 || (busy > 0 && what < 4) {
                    let k = usize::try_from(rng.below(busy as u64)).unwrap();
                    let gone = jobs.swap_remove(k).slot;
                    cpu.set(gone, WAITING);
                    let mut known: BTreeMap<usize, i32> = BTreeMap::new();
                    let all = end(&mut jobs, WAITING, trusted, |s, to| {
                        cpu.set(s, to);
                        known.insert(s, to);
                        Ok::<(), ()>(())
                    });
                    assert_eq!(all, Ok(()));
                    for j in &mut jobs {
                        j.priority = known.get(&j.slot).copied().unwrap_or(j.priority);
                    }
                    trusted = true;
                    cpu.remove(gone);
                } else {
                    let again = busy > 0 && what == 4;
                    let mut me = if again {
                        let k = usize::try_from(rng.below(busy as u64)).unwrap();
                        jobs.swap_remove(k)
                    } else {
                        let slot = (0..=jobs.len())
                            .find(|s| jobs.iter().all(|j| j.slot != *s))
                            .unwrap();
                        Job {
                            slot,
                            priority: WAITING,
                            deadline: 0,
                            seq,
                        }
                    };
                    cpu.set(me.slot, WAITING);
                    me.deadline = i64::try_from(rng.below(40)).unwrap();
                    let killed_after = (what == 9).then(|| rng.below(6));
                    let (mut changes, before) = (0, cpu.calls);
                    let mut known: BTreeMap<usize, i32> =
                        jobs.iter().map(|j| (j.slot, j.priority)).collect();
                    let own = start(
                        &mut jobs,
                        (me.deadline, me.seq),
                        WAITING,
                        trusted,
                        |s, to| {
                            if killed_after == Some(changes) {
                                cpu.set(s, to);
                                return Err(());
                            }
                            changes += 1;
                            cpu.set(s, to);
                            known.insert(s, to);
                            Ok(())
                        },
                    );
                    for j in &mut jobs {
                        j.priority = known[&j.slot];
                    }
                    assert!(!trusted || cpu.calls - before <= busy, "each changes once");
                    if let Ok(p) = own {
                        cpu.set(me.slot, p);
                        me.priority = p;
                        jobs.push(me);
                        trusted = true;
                    } else {
                        cpu.remove(me.slot);
                        trusted = false;
                        continue;
                    }
                }
                let mut want = jobs.clone();
                want.sort_by_key(|j| (j.deadline, j.seq));
                let want: Vec<usize> = want.iter().map(|j| j.slot).collect();
                if trusted {
                    assert_eq!(cpu.order(), want, "seed {seed} step {seq}");
                    for (i, a) in want.iter().enumerate().take(OWN) {
                        let shares = |b: &usize| cpu.at[a] == cpu.at[b];
                        assert!(!want[i + 1..].iter().any(shares), "seed {seed} step {seq}");
                    }
                }
                assert!(cpu.at.values().all(|p| (WAITING - 6..=WAITING).contains(p)));
            }
        }
    }

    #[test]
    fn a_job_alone_runs_one_below_the_waiting_threads() {
        let none = |_, _| Err::<(), _>("no other job to set");
        assert_eq!(start(&mut [], (5, 0), WAITING, true, none), Ok(WAITING - 1));
    }
}
