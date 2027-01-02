use super::job::{scheduling::PlacementBasis, GpuIds};
use serde::{Deserialize, Serialize};
use strum::{Display, EnumString};

/// GPU assignment strategy when selecting from currently available GPU indices.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Default,
    Serialize,
    Deserialize,
    schemars::JsonSchema,
    EnumString,
    Display,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case", ascii_case_insensitive)]
pub enum GpuAllocationStrategy {
    /// Prefer close GPU groups, preserving idle groups when placements tie.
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

const LEVELS: usize = GpuLink::NvLink as usize + 1;
type LinkCounts = [usize; LEVELS];

/// Field order is the scheduling policy. Minimize weak paths within the job
/// first, then the number of whole GPUs consumed, then strong links lost
/// among idle GPUs. Ascending traversal breaks any remaining ties by index.
#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
struct Cost {
    within: LinkCounts,
    idle_taken: usize,
    lost: LinkCounts,
}

/// Symmetric topology stored once per pair, indexed by physical NVML index.
/// Row j holds links to GPUs 0..j. Never saved with the queue.
#[derive(Default)]
pub(crate) struct GpuTopology(Vec<Vec<GpuLink>>);

/// Per-allocation view of the cached topology. Only eligible, completely
/// idle cards can form a group for a subsequent exclusive job.
struct Placement<'a> {
    topology: &'a GpuTopology,
    idle_links: Vec<Option<LinkCounts>>,
}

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

    fn link(&self, a: u32, b: u32) -> GpuLink {
        self.0[a.max(b) as usize][a.min(b) as usize]
    }

    /// Candidates have already passed all admission checks and are sorted.
    pub(crate) fn select(
        &self,
        candidates: &[u32],
        count: usize,
        is_idle: impl Fn(u32) -> bool,
    ) -> (GpuIds, PlacementBasis) {
        debug_assert!(count <= candidates.len());
        if count == 0 || candidates.len() == count {
            return (
                GpuIds::from_slice(&candidates[..count]),
                PlacementBasis::OnlyChoice,
            );
        }
        if candidates.iter().any(|&i| i as usize >= self.0.len()) {
            // Uniform or unavailable topology. Pack compatible shared jobs
            // first and preserve index order within each class.
            let mut selected: GpuIds = candidates
                .iter()
                .copied()
                .filter(|&gpu| !is_idle(gpu))
                .chain(candidates.iter().copied().filter(|&gpu| is_idle(gpu)))
                .take(count)
                .collect();
            selected.sort_unstable();
            let basis = if selected.iter().any(|&gpu| !is_idle(gpu)) {
                PlacementBasis::PackShared
            } else {
                PlacementBasis::UniformOrUnknown
            };
            return (selected, basis);
        }

        // Count each idle pair once. This avoids rescoring the entire
        // complement of every group visited in the combination search.
        let mut idle_links = vec![None::<LinkCounts>; self.0.len()];
        for (i, &gpu) in candidates.iter().enumerate() {
            if !is_idle(gpu) {
                continue;
            }
            let mut links = LinkCounts::default();
            for &other in &candidates[..i] {
                if let Some(peer) = &mut idle_links[other as usize] {
                    let level = LEVELS - 1 - self.link(gpu, other) as usize;
                    links[level] += 1;
                    peer[level] += 1;
                }
            }
            idle_links[gpu as usize] = Some(links);
        }
        let placement = Placement {
            topology: self,
            idle_links,
        };

        // At most C(16,8) = 12,870 groups. On larger hosts start from the
        // best pair, then minimize the added cost of each subsequent GPU.
        let exact = if candidates.len() <= 16 {
            count
        } else {
            count.min(2)
        };
        let mut best = GpuIds::new();
        let mut cost = Cost {
            within: [usize::MAX; LEVELS],
            ..Cost::default()
        };
        placement.search(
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
                .min_by_key(|&gpu| placement.extend_cost(Cost::default(), &best, gpu))
                .expect("enough eligible GPUs");
            best.push(next);
        }
        best.sort_unstable();
        // Compare the winning cost to the index-order baseline, never run
        // another search. The greedy extension has no full-group score.
        let basis = if exact < count {
            PlacementBasis::Topology
        } else if count >= 2 && cost.within[GpuLink::NvLink as usize] == count * (count - 1) / 2 {
            PlacementBasis::Nvlink
        } else {
            let baseline = candidates[..count]
                .iter()
                .enumerate()
                .fold(Cost::default(), |score, (i, gpu)| {
                    placement.extend_cost(score, &candidates[..i], *gpu)
                });
            if cost.within < baseline.within {
                PlacementBasis::Connectivity
            } else if cost.idle_taken < baseline.idle_taken {
                PlacementBasis::PackShared
            } else if cost.lost[0] < baseline.lost[0] {
                PlacementBasis::PreserveNvlink
            } else if cost.lost < baseline.lost {
                PlacementBasis::PreserveLinks
            } else {
                PlacementBasis::Topology
            }
        };
        (best, basis)
    }
}

impl Placement<'_> {
    fn extend_cost(&self, mut cost: Cost, group: &[u32], gpu: u32) -> Cost {
        let idle = &self.idle_links[gpu as usize];
        if let Some(links) = idle {
            cost.idle_taken += 1;
            for (lost, incident) in cost.lost.iter_mut().zip(links) {
                *lost += incident;
            }
        }
        for &other in group {
            let link = self.topology.link(gpu, other) as usize;
            cost.within[link] += 1;
            // The first endpoint already removed this link from the pool.
            if idle.is_some() && self.idle_links[other as usize].is_some() {
                cost.lost[LEVELS - 1 - link] -= 1;
            }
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
        assert_eq!(&topology.select(&all, 2, |_| true).0[..], &[0, 1]);
        // Starting from the best pair would force cross-socket traffic.
        assert_eq!(&topology.select(&all, 4, |_| true).0[..], &[2, 4, 6, 7]);
        assert_eq!(
            &topology.select(&[1, 2, 3, 6, 7], 2, |_| true).0[..],
            &[2, 6]
        );
        assert_eq!(queries, 28);
    }

    #[test]
    fn topology_prefers_fewer_slow_links_then_lower_indices() {
        let topology = GpuTopology::discover(5, |i, j| match (i, j) {
            (0, 1) | (2, 3) | (2, 4) => HostBridge,
            _ => Node,
        });
        assert_eq!(
            &topology.select(&[0, 1, 2, 3, 4], 3, |_| true).0[..],
            &[2, 3, 4]
        );
        assert_eq!(
            &topology.select(&[0, 1, 2, 3, 4], 2, |_| true).0[..],
            &[0, 1]
        );
    }

    #[test]
    fn topology_preserves_the_larger_switch_group_when_pairs_tie() {
        let topology = GpuTopology::discover(6, |i, j| {
            if j < 4 || i >= 4 {
                SingleSwitch
            } else {
                System
            }
        });
        // Taking any two cards on the first switch would fragment its quartet.
        let all = [0, 1, 2, 3, 4, 5];
        assert_eq!(&topology.select(&all, 2, |_| true).0[..], &[4, 5]);
        // With GPU 5 unavailable the first job still gets a local pair.
        assert_eq!(&topology.select(&all[..5], 2, |_| true).0[..], &[0, 1]);
    }

    #[test]
    fn topology_preserves_nvlink_after_optimizing_the_current_job() {
        let topology = GpuTopology::discover(5, |i, j| match (i, j) {
            (0, 1) => NvLink,
            (2.., _) => SingleSwitch,
            _ => System,
        });
        let all = [0, 1, 2, 3, 4];
        // Even two local PCIe links cost less to lose than one NVLink.
        assert_eq!(&topology.select(&all, 1, |_| true).0[..], &[2]);
        // A two-GPU job gets NVLink even if it could reuse shared cards.
        assert_eq!(&topology.select(&all, 2, |gpu| gpu < 2).0[..], &[0, 1]);
        // Only eligible peers count. GPU 0 is now the unpaired card.
        assert_eq!(&topology.select(&[0, 2, 3], 1, |_| true).0[..], &[0]);
    }

    #[test]
    fn topology_missing_data_never_blocks_an_allocation() {
        let candidates = [1, 3, 5];
        let partial = GpuTopology::discover(6, |i, j| match (i, j) {
            (3, 5) => Node,
            _ => Unknown,
        });
        assert_eq!(&partial.select(&candidates, 2, |_| true).0[..], &[3, 5]);
        assert_eq!(&partial.select(&candidates, 1, |_| true).0[..], &[1]);
        assert!(partial.select(&candidates, 0, |_| true).0.is_empty());
        assert_eq!(&partial.select(&candidates, 3, |_| true).0[..], &candidates);
        let missing = GpuTopology::discover(6, |_, _| Unknown);
        assert_eq!(&missing.select(&candidates, 2, |_| true).0[..], &[1, 3]);
        assert_eq!(
            &missing.select(&candidates, 2, |gpu| gpu != 5).0[..],
            &[1, 5]
        );
        assert_eq!(&partial.select(&[1, 3, 5, 9], 2, |_| true).0[..], &[1, 3]);
    }

    #[test]
    fn topology_large_hosts_grow_a_local_group_from_the_best_pair() {
        let topology = GpuTopology::discover(32, |i, j| match (i, j) {
            (30, 31) => NvLink,
            (16.., _) => MultipleSwitches,
            _ => System,
        });
        let all: Vec<_> = (0..32).collect();
        assert_eq!(&topology.select(&all, 16, |_| true).0[..], &all[16..]);
        assert_eq!(&topology.select(&all, 1, |_| true).0[..], &[0]);
        assert_eq!(&topology.select(&all, 1, |gpu| gpu != 29).0[..], &[29]);
    }
}
