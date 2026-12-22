use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet, VecDeque};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProcessSnapshotEntry {
    pub pid: u32,
    pub ppid: u32,
}

pub(crate) fn collect_descendants_with_times<F>(
    roots: &mut HashMap<u32, u64>,
    entries: &[ProcessSnapshotEntry],
    self_pid: u32,
    mut query_live_creation_time: F,
) -> Vec<(u32, u64)>
where
    F: FnMut(u32) -> Option<u64>,
{
    let mut children_by_ppid: HashMap<u32, Vec<u32>> = HashMap::new();
    for entry in entries {
        if entry.pid == 0
            || entry.pid == 4
            || entry.pid == self_pid
            || entry.pid == entry.ppid
        {
            continue;
        }
        children_by_ppid
            .entry(entry.ppid)
            .or_default()
            .push(entry.pid);
    }
    for children in children_by_ppid.values_mut() {
        children.sort_unstable();
        children.dedup();
    }

    let mut initial: Vec<(u32, u64)> = roots.iter().map(|(&pid, &ct)| (pid, ct)).collect();
    initial.sort_unstable_by_key(|&(pid, _)| pid);

    let mut queue: VecDeque<(u32, u64)> = initial.into_iter().collect();
    let mut visited: HashSet<u32> = HashSet::new();
    let mut queried: HashMap<u32, Option<u64>> = HashMap::new();
    let mut live: Vec<(u32, u64)> = Vec::new();

    let mut lookup = |pid: u32| -> Option<u64> {
        *queried
            .entry(pid)
            .or_insert_with(|| query_live_creation_time(pid))
    };

    while let Some((pid, recorded_ct)) = queue.pop_front() {
        if pid == 0 || pid == 4 || pid == self_pid || !visited.insert(pid) {
            continue;
        }

        let recycled_at = match lookup(pid) {
            Some(live_ct) if live_ct == recorded_ct => {
                live.push((pid, recorded_ct));
                None
            }
            Some(live_ct) => Some(live_ct),
            None => None,
        };

        let Some(children) = children_by_ppid.get(&pid) else {
            continue;
        };

        for &child_pid in children {
            if visited.contains(&child_pid) {
                continue;
            }
            let Some(child_ct) = lookup(child_pid) else {
                continue;
            };
            if child_ct < recorded_ct {
                continue;
            }
            if let Some(reuse_ct) = recycled_at {
                if reuse_ct <= recorded_ct || child_ct >= reuse_ct {
                    continue;
                }
            }
            if let Entry::Vacant(slot) = roots.entry(child_pid) {
                slot.insert(child_ct);
                queue.push_back((child_pid, child_ct));
            }
        }
    }

    live
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(pid: u32, ppid: u32) -> ProcessSnapshotEntry {
        ProcessSnapshotEntry { pid, ppid }
    }

    #[test]
    fn collects_multihop_chain_in_top_down_order_and_anchors_descendants() {
        let mut roots = HashMap::from([(100, 1000)]);
        let entries = vec![
            entry(100, 1),
            entry(200, 100),
            entry(300, 200),
            entry(400, 300),
            entry(999, 1),
        ];
        let times = HashMap::from([(100, 1000), (200, 1050), (300, 1100), (400, 1150), (999, 900)]);

        let live = collect_descendants_with_times(&mut roots, &entries, 1, |pid| {
            times.get(&pid).copied()
        });

        assert_eq!(live, vec![(100, 1000), (200, 1050), (300, 1100), (400, 1150)]);
        assert_eq!(roots.get(&200), Some(&1050));
        assert_eq!(roots.get(&300), Some(&1100));
        assert_eq!(roots.get(&400), Some(&1150));
        assert!(!roots.contains_key(&999));
    }

    #[test]
    fn catches_escaped_children_after_root_exits() {
        let mut roots = HashMap::from([(100, 1000)]);
        let entries = vec![entry(200, 100), entry(300, 200)];
        let times = HashMap::from([(200, 1050), (300, 1080)]);

        let live = collect_descendants_with_times(&mut roots, &entries, 1, |pid| {
            times.get(&pid).copied()
        });

        assert_eq!(live, vec![(200, 1050), (300, 1080)]);
    }

    #[test]
    fn catches_grandchildren_after_previously_tracked_shim_exits() {
        let mut roots = HashMap::from([(100, 1000)]);
        let snap1 = vec![entry(100, 1), entry(200, 100)];
        let times1 = HashMap::from([(100, 1000), (200, 1050)]);
        let first = collect_descendants_with_times(&mut roots, &snap1, 1, |pid| {
            times1.get(&pid).copied()
        });
        assert_eq!(first, vec![(100, 1000), (200, 1050)]);

        let snap2 = vec![entry(300, 200)];
        let times2 = HashMap::from([(300, 1090)]);
        let second = collect_descendants_with_times(&mut roots, &snap2, 1, |pid| {
            times2.get(&pid).copied()
        });
        assert_eq!(second, vec![(300, 1090)]);
        assert_eq!(roots.get(&300), Some(&1090));
    }

    #[test]
    fn rejects_older_unrelated_children_and_recycled_root_pid() {
        let mut roots = HashMap::from([(100, 1000)]);
        let entries = vec![
            entry(100, 1),
            entry(200, 100),
            entry(201, 100),
            entry(202, 100),
        ];
        let times = HashMap::from([
            (100, 2000),
            (200, 900),
            (201, 1200),
            (202, 2050),
        ]);

        let live = collect_descendants_with_times(&mut roots, &entries, 1, |pid| {
            times.get(&pid).copied()
        });

        assert_eq!(live, vec![(201, 1200)]);
        assert_eq!(roots.get(&100), Some(&1000));
        assert!(!roots.contains_key(&200));
        assert!(roots.contains_key(&201));
        assert!(!roots.contains_key(&202));
    }

    #[test]
    fn skips_system_pids_self_pid_and_cycles() {
        let mut roots = HashMap::from([(0, 1), (4, 1), (50, 1000), (100, 1000)]);
        let entries = vec![
            entry(0, 0),
            entry(4, 0),
            entry(50, 100),
            entry(100, 200),
            entry(200, 100),
        ];
        let times = HashMap::from([(0, 1), (4, 1), (50, 1050), (100, 1000), (200, 1020)]);

        let live = collect_descendants_with_times(&mut roots, &entries, 50, |pid| {
            times.get(&pid).copied()
        });

        assert_eq!(live, vec![(100, 1000), (200, 1020)]);
    }

    #[test]
    fn returns_live_roots_even_when_snapshot_is_empty() {
        let mut roots = HashMap::from([(100, 1000), (200, 1050)]);
        let times = HashMap::from([(200, 1050)]);

        let live = collect_descendants_with_times(&mut roots, &[], 1, |pid| {
            times.get(&pid).copied()
        });

        assert_eq!(live, vec![(200, 1050)]);
    }
}
