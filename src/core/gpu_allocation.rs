use super::job::GpuIds;
use serde::{Deserialize, Serialize};
use strum::{Display, EnumString};

/// GPU assignment strategy when selecting from currently available GPU indices.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, EnumString, Display,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case", ascii_case_insensitive)]
pub enum GpuAllocationStrategy {
    /// Prefer close multi-GPU groups, breaking ties by index.
    #[default]
    Topology,
    /// Keep deterministic ordering (lowest indices first).
    Sequential,
    /// Randomize assignment order to spread allocations across devices.
    Random,
}

/// Weakest first. Minimize the number of links at each level in turn, so
/// several fast pairs cannot hide a slow cross-socket path in a larger group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GpuLink {
    Unknown,
    System,
    Node,
    HostBridge,
    MultipleSwitches,
    SingleSwitch,
    Internal,
    NvLink,
}

type Cost = [usize; GpuLink::NvLink as usize + 1];

/// Symmetric topology stored once per pair, indexed by physical NVML index.
/// Row j holds links to GPUs 0..j. Never saved with the queue.
#[derive(Default)]
pub(crate) struct GpuTopology(Vec<Vec<GpuLink>>);

impl GpuTopology {
    pub(crate) fn discover(count: usize, mut query: impl FnMut(usize, usize) -> GpuLink) -> Self {
        let links: Vec<Vec<_>> = (0..count)
            .map(|j| (0..j).map(|i| query(i, j)).collect())
            .collect();
        // Uniform fabrics (including all-unknown) need no combination search.
        let mut pairs = links.iter().flatten();
        if pairs
            .next()
            .is_none_or(|first| pairs.all(|link| link == first))
        {
            Self::default()
        } else {
            Self(links)
        }
    }

    /// Candidates have already passed all admission checks and are sorted.
    pub(crate) fn select(&self, candidates: &[u32], count: usize) -> GpuIds {
        debug_assert!(count <= candidates.len());
        if count < 2
            || candidates.len() == count
            || candidates.iter().any(|&i| i as usize >= self.0.len())
        {
            return GpuIds::from_slice(&candidates[..count]);
        }

        // At most C(16,8) = 12,870 groups. On larger hosts start from the
        // best pair, then minimize the added cost of each subsequent GPU.
        let exact = if candidates.len() <= 16 { count } else { 2 };
        let mut best = GpuIds::new();
        let mut cost = [usize::MAX; GpuLink::NvLink as usize + 1];
        self.search(
            candidates,
            exact,
            &mut GpuIds::new(),
            Cost::default(),
            &mut best,
            &mut cost,
        );
        while best.len() < count {
            let next = candidates
                .iter()
                .copied()
                .filter(|gpu| !best.contains(gpu))
                .min_by_key(|&gpu| self.extend_cost(Cost::default(), &best, gpu))
                .expect("enough eligible GPUs");
            best.push(next);
        }
        best.sort_unstable();
        best
    }

    fn extend_cost(&self, mut cost: Cost, group: &[u32], gpu: u32) -> Cost {
        for &other in group {
            let link = self.0[gpu.max(other) as usize][gpu.min(other) as usize];
            cost[link as usize] += 1;
        }
        cost
    }

    fn search(
        &self,
        candidates: &[u32],
        remaining: usize,
        group: &mut GpuIds,
        cost: Cost,
        best: &mut GpuIds,
        best_cost: &mut Cost,
    ) {
        for i in 0..=candidates.len() - remaining {
            let gpu = candidates[i];
            let next = self.extend_cost(cost, group, gpu);
            // Costs can only increase. Ascending traversal wins ties.
            if next >= *best_cost {
                continue;
            }
            group.push(gpu);
            if remaining == 1 {
                *best_cost = next;
                best.clone_from(group);
            } else {
                self.search(
                    &candidates[i + 1..],
                    remaining - 1,
                    group,
                    next,
                    best,
                    best_cost,
                );
            }
            group.pop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use GpuLink::*;

    #[test]
    fn topology_uses_the_whole_group_and_queries_each_pair_once() {
        let mut queries = 0;
        let topology = GpuTopology::discover(8, |i, j| {
            queries += 1;
            match (i, j) {
                (0, 1) => NvLink,
                (2 | 4 | 6, 4 | 6 | 7) => SingleSwitch,
                _ => System,
            }
        });
        let all = [0, 1, 2, 3, 4, 5, 6, 7];
        assert_eq!(&topology.select(&all, 2)[..], &[0, 1]);
        // Starting from the best pair would force cross-socket traffic.
        assert_eq!(&topology.select(&all, 4)[..], &[2, 4, 6, 7]);
        assert_eq!(&topology.select(&[1, 2, 3, 6, 7], 2)[..], &[2, 6]);
        assert_eq!(queries, 28);
    }

    #[test]
    fn topology_prefers_fewer_slow_links_then_lower_indices() {
        let topology = GpuTopology::discover(5, |i, j| match (i, j) {
            (0, 1) | (2, 3) | (2, 4) => HostBridge,
            _ => Node,
        });
        assert_eq!(&topology.select(&[0, 1, 2, 3, 4], 3)[..], &[2, 3, 4]);
        assert_eq!(&topology.select(&[0, 1, 2, 3, 4], 2)[..], &[0, 1]);
    }

    #[test]
    fn topology_missing_data_never_blocks_an_allocation() {
        let candidates = [1, 3, 5];
        let partial = GpuTopology::discover(6, |i, j| match (i, j) {
            (3, 5) => Node,
            _ => Unknown,
        });
        assert_eq!(&partial.select(&candidates, 2)[..], &[3, 5]);
        assert_eq!(&partial.select(&candidates, 1)[..], &[1]);
        assert!(partial.select(&candidates, 0).is_empty());
        assert_eq!(&partial.select(&candidates, 3)[..], &candidates);
        let missing = GpuTopology::discover(6, |_, _| Unknown);
        assert_eq!(&missing.select(&candidates, 2)[..], &[1, 3]);
    }

    #[test]
    fn topology_large_hosts_grow_a_local_group_from_the_best_pair() {
        let topology = GpuTopology::discover(32, |i, j| match (i, j) {
            (30, 31) => NvLink,
            (16.., _) => MultipleSwitches,
            _ => System,
        });
        let all: Vec<_> = (0..32).collect();
        assert_eq!(&topology.select(&all, 16)[..], &all[16..]);
    }
}
