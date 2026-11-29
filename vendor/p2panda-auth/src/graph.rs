// SPDX-License-Identifier: MIT OR Apache-2.0

//! Graph functions for identifying related sets of concurrent operations.

use std::collections::{HashMap, HashSet, VecDeque};

use p2panda_core::traits::OperationId;
use petgraph::algo::has_path_connecting;
use petgraph::graphmap::DiGraphMap;
use petgraph::visit::{Dfs, Reversed};

/// Recursively identify all operations concurrent with the given target operation.
#[cfg(test)]
fn concurrent_bubble<OP>(
    graph: &DiGraphMap<OP, ()>,
    target: OP,
    processed: &mut HashSet<OP>,
) -> HashSet<OP>
where
    OP: OperationId + Ord,
{
    let mut bubble = HashSet::new();
    bubble.insert(target);

    concurrent_operations(graph, target)
        .into_iter()
        .for_each(|op| {
            if processed.insert(op) {
                bubble.extend(concurrent_bubble(graph, op, processed).iter())
            }
        });

    bubble
}

/// Walk the graph and identify all sets of concurrent operations.
pub fn concurrent_bubbles<OP>(graph: &DiGraphMap<OP, ()>) -> Vec<HashSet<OP>>
where
    OP: OperationId + Ord,
{
    // Incomparability components are ordered relative to one another. A cut
    // separates components exactly when every processed tip precedes every
    // unprocessed root. Such pairs must be direct edges: a tip has no later
    // processed vertex, and a root has no earlier unprocessed vertex.
    // Maintain that boundary during a topological walk instead of searching
    // every vertex's full predecessor/successor sets.
    let mut incoming: HashMap<_, _> = graph
        .nodes()
        .map(|id| {
            (
                id,
                graph
                    .neighbors_directed(id, petgraph::Direction::Incoming)
                    .count(),
            )
        })
        .collect();
    let mut pending: VecDeque<_> = graph.nodes().filter(|id| incoming[id] == 0).collect();
    let mut roots: HashSet<_> = pending.iter().copied().collect();
    let mut tips = HashSet::new();
    let mut boundary_edges = 0;
    let mut component = HashSet::new();
    let mut bubbles = Vec::new();

    while let Some(id) = pending.pop_front() {
        roots.remove(&id);
        for predecessor in graph.neighbors_directed(id, petgraph::Direction::Incoming) {
            if tips.contains(&predecessor) {
                boundary_edges -= 1;
            }
        }
        for predecessor in graph.neighbors_directed(id, petgraph::Direction::Incoming) {
            if tips.remove(&predecessor) {
                boundary_edges -= graph
                    .neighbors(predecessor)
                    .filter(|next| roots.contains(next))
                    .count();
            }
        }
        tips.insert(id);
        for next in graph.neighbors(id) {
            let remaining = incoming.get_mut(&next).expect("graph vertex exists");
            *remaining -= 1;
            if *remaining == 0 {
                roots.insert(next);
                pending.push_back(next);
                boundary_edges += graph
                    .neighbors_directed(next, petgraph::Direction::Incoming)
                    .filter(|previous| tips.contains(previous))
                    .count();
            }
        }
        component.insert(id);
        if boundary_edges == tips.len() * roots.len() {
            if component.len() > 1 {
                bubbles.push(std::mem::take(&mut component));
            } else {
                component.clear();
            }
        }
    }
    bubbles
}

/// The pinned upstream algorithm, retained only as a regression oracle.
#[cfg(test)]
pub(crate) fn original_concurrent_bubbles<OP>(graph: &DiGraphMap<OP, ()>) -> Vec<HashSet<OP>>
where
    OP: OperationId + Ord,
{
    let mut processed = HashSet::new();
    let mut bubbles = Vec::new();
    for id in graph.nodes() {
        if processed.insert(id) {
            let bubble = concurrent_bubble(graph, id, &mut processed);
            if bubble.len() > 1 {
                bubbles.push(bubble);
            }
        }
    }
    bubbles
}

/// Return any operations concurrent with the given target operation.
///
/// Operations are considered concurrent if they are neither predecessors nor successors of the
/// target operation.
#[cfg(test)]
fn concurrent_operations<OP>(graph: &DiGraphMap<OP, ()>, target: OP) -> HashSet<OP>
where
    OP: OperationId + Ord,
{
    // Get all successors.
    let mut successors = HashSet::new();
    let mut dfs = Dfs::new(&graph, target);
    while let Some(nx) = dfs.next(&graph) {
        successors.insert(nx);
    }

    // Get all predecessors.
    let mut predecessors = HashSet::new();
    let reversed = Reversed(graph);
    let mut dfs_rev = Dfs::new(&reversed, target);
    while let Some(nx) = dfs_rev.next(&reversed) {
        predecessors.insert(nx);
    }

    let relatives: HashSet<_> = successors.union(&predecessors).cloned().collect();

    // Collect all operations which are not successors or predecessors.
    graph.nodes().filter(|n| !relatives.contains(n)).collect()
}

/// Split a set of operations into concurrent, predecessors and successors.
pub fn split_bubble<OP>(
    graph: &DiGraphMap<OP, ()>,
    bubble: &HashSet<OP>,
    target: OP,
) -> (HashSet<OP>, HashSet<OP>, Vec<OP>)
where
    OP: OperationId + Ord,
{
    // Get all successors.
    let mut concurrent = bubble.clone();
    let mut successors = Vec::new();
    let mut dfs = Dfs::new(&graph, target);
    while let Some(id) = dfs.next(&graph) {
        concurrent.remove(&id);
        successors.push(id);
    }

    // Get all predecessors.
    let mut predecessors = HashSet::new();
    let reversed = Reversed(graph);
    let mut dfs_rev = Dfs::new(&reversed, target);
    while let Some(id) = dfs_rev.next(&reversed) {
        concurrent.remove(&id);
        predecessors.insert(id);
    }

    (concurrent, predecessors, successors)
}

/// Return `true` if a linear path exists in the graph between `from` and `to`.
///
/// This indicates whether `to` is a successor of `from`.
pub fn has_path<OP>(graph: &DiGraphMap<OP, ()>, from: OP, to: OP) -> bool
where
    OP: OperationId + Ord,
{
    from != to && has_path_connecting(graph, from, to, None)
}

/// Return `true` if no linear path exists between `a` and `b` in either direction.
///
/// This indicates whether or not the given operations occurred concurrently.
pub fn is_concurrent<OP>(graph: &DiGraphMap<OP, ()>, a: OP, b: OP) -> bool
where
    OP: OperationId + Ord,
{
    a != b && !has_path(graph, a, b) && !has_path(graph, b, a)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use petgraph::{graph::DiGraph, prelude::DiGraphMap};

    use crate::graph::concurrent_bubbles;

    #[test]
    fn test_linear_chain_no_concurrency() {
        let mut graph = DiGraphMap::new();
        graph.add_edge(1, 2, ());
        graph.add_edge(2, 3, ());
        graph.add_edge(3, 4, ());

        let bubbles = concurrent_bubbles(&graph);
        assert!(bubbles.is_empty());
    }

    #[test]
    fn concurrency_cuts_match_full_reachability_for_small_dags() {
        // Compare every five-vertex DAG against the original full-graph
        // definition, including disconnected roots and consecutive bubbles.
        let edges: Vec<_> = (0..5)
            .flat_map(|a| (a + 1..5).map(move |b| (a, b)))
            .collect();
        for mask in 0..1usize << edges.len() {
            let mut graph = DiGraphMap::new();
            for id in 0..5 {
                graph.add_node(id);
            }
            for (index, (from, to)) in edges.iter().enumerate() {
                if mask & (1 << index) != 0 {
                    graph.add_edge(*from, *to, ());
                }
            }
            let expected = super::original_concurrent_bubbles(&graph);
            let actual = concurrent_bubbles(&graph);
            assert_eq!(actual.len(), expected.len(), "edges={mask}");
            assert!(
                expected.iter().all(|bubble| actual.contains(bubble)),
                "edges={mask}"
            );
        }
    }

    #[test]
    fn test_bubble() {
        let mut graph = DiGraphMap::new();
        graph.add_edge(1, 2, ());
        graph.add_edge(1, 3, ());
        graph.add_edge(2, 4, ());
        graph.add_edge(3, 4, ());

        let bubbles = concurrent_bubbles(&graph);

        // 2 and 3 are concurrent.
        assert_eq!(bubbles.len(), 1);
        let expected: HashSet<_> = [2, 3].into_iter().collect();
        assert_eq!(bubbles[0], expected);
    }

    #[test]
    fn test_two_bubbles() {
        let mut graph = DiGraphMap::new();
        // Bubble 1: 1 → 2, 1 → 3, 2 → 4, 3 → 4
        graph.add_edge(1, 2, ());
        graph.add_edge(1, 3, ());
        graph.add_edge(2, 4, ());
        graph.add_edge(3, 4, ());
        // Bubble 2: 4 → 5, 4 → 6, 5 → 7, 6 → 7
        graph.add_edge(4, 5, ());
        graph.add_edge(4, 6, ());
        graph.add_edge(5, 7, ());
        graph.add_edge(6, 7, ());

        let bubbles = concurrent_bubbles(&graph);
        assert_eq!(bubbles.len(), 2);

        let b1: HashSet<_> = [2, 3].into_iter().collect();
        let b2: HashSet<_> = [5, 6].into_iter().collect();

        assert!(bubbles.contains(&b1));
        assert!(bubbles.contains(&b2));
    }

    #[test]
    fn complex_bubble() {
        //       A
        //     /   \
        //    B     C
        //   / \     \
        //  D   E     F
        //   \ /     /
        //    G     H
        //     \   /
        //       I
        //       |
        //       J

        let mut graph = DiGraph::new();

        // Add nodes A–M.
        let a = graph.add_node("A"); // 0
        let b = graph.add_node("B"); // 1
        let c = graph.add_node("C"); // 2
        let d = graph.add_node("D"); // 3
        let e = graph.add_node("E"); // 4
        let f = graph.add_node("F"); // 5
        let g = graph.add_node("G"); // 6
        let h = graph.add_node("H"); // 7
        let i = graph.add_node("I"); // 8
        let j = graph.add_node("J"); // 9

        // Add edges.
        graph.extend_with_edges([
            (a, b),
            (a, c),
            (b, d),
            (b, e),
            (d, g),
            (e, g),
            (c, f),
            (f, h),
            (h, i),
            (g, i),
            (i, j),
        ]);

        let graph_map = DiGraphMap::from_graph(graph);
        let concurrent_bubbles = concurrent_bubbles(&graph_map);

        assert_eq!(concurrent_bubbles.len(), 1);
        let bubble = concurrent_bubbles.first().unwrap();
        for id in &["B", "C", "D", "E", "F", "G", "H"] {
            assert!(bubble.contains(id));
        }
    }
}
