//! Bounded path search (plan/codekb.md Phase 7 "Query model").
//!
//! [`find_paths`] enumerates up to [`PathQuery::max_paths`] simple paths (no
//! repeated node within one path) of at most [`PathQuery::max_depth`] edges
//! from [`PathQuery::from`] to [`PathQuery::to`], using an iterative,
//! explicit-stack depth-first search -- no native recursion, so search depth
//! is bounded only by heap memory, not by stack size. Bidirectional
//! meet-in-the-middle search is a performance optimization for later
//! (plan/codekb.md Phase 15 orders optimization after correctness); this is
//! the plain bounded DFS with correct semantics that a bidirectional search
//! must still reproduce exactly.
//!
//! [`reachable_within`] answers the simpler "what's within N hops" question
//! (in both call directions) that bounded caller/callee-neighborhood queries
//! need, via ordinary BFS -- no path enumeration, no cycle bookkeeping beyond
//! the visited set BFS already requires.

use std::collections::{BTreeSet, HashSet};
use std::time::Instant;

use codekb_schema::{BuildContextId, CandidateCompleteness, EdgeModality};

use crate::edge::{CallEdge, EdgeFilters, EmptyCandidateSite, UnresolvedSite};
use crate::graph::CallGraph;

/// A bounded path-search request (plan/codekb.md Phase 7 "Query model"),
/// mirroring the plan's `PathQuery` at the norm-id level: symbol selection
/// (turning a name or stable key into a node id) is the query layer's job,
/// not this crate's.
#[derive(Debug, Clone)]
pub struct PathQuery {
    /// Start node (norm id).
    pub from: u32,
    /// Target node (norm id).
    pub to: u32,
    /// Build contexts an edge must belong to; `None` means all build
    /// contexts are permitted.
    pub build_contexts: Option<BTreeSet<BuildContextId>>,
    /// Whether `May` (candidate-set) edges are permitted at all. `false`
    /// restricts the search to `Must` (exact) edges only.
    pub include_candidates: bool,
    /// Minimum [`CandidateCompleteness`] a `May` edge's candidate set must
    /// meet (see [`crate::CandidateCompletenessExt`] for the ranking).
    /// Ignored for `Must` edges, which always pass regardless of this
    /// field. `None` means no completeness floor is enforced.
    pub require_candidate_completeness: Option<CandidateCompleteness>,
    /// Maximum number of edges on any returned path.
    pub max_depth: u32,
    /// Maximum number of paths to return.
    pub max_paths: usize,
    /// Wall-clock deadline; the search stops (marking the result
    /// `truncated`) once `Instant::now() >= deadline`. A deadline already in
    /// the past yields an immediate, empty, `truncated: true` result.
    pub deadline: Option<Instant>,
}

impl PathQuery {
    fn filters(&self) -> EdgeFilters {
        EdgeFilters {
            build_contexts: self.build_contexts.clone(),
            include_candidates: self.include_candidates,
            require_candidate_completeness: self.require_candidate_completeness,
        }
    }
}

/// One path found by [`find_paths`]: the edges from
/// [`PathQuery::from`] to [`PathQuery::to`], in traversal order, and the
/// fold of their modalities (docs/semantic-model.md section 3.4: a path is
/// `Must` only when every edge on it is `Must`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Path {
    /// Edges from `from` to `to`, in order.
    pub edges: Vec<CallEdge>,
    /// [`EdgeModality::combine`] folded over every edge's modality.
    pub modality: EdgeModality,
}

/// The result of [`find_paths`] (plan/codekb.md Phase 7 "Path response").
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PathResult {
    /// Paths found, in discovery order (deterministic for a given graph and
    /// query).
    pub paths: Vec<Path>,
    /// Unresolved call sites on every node the search visited -- both nodes
    /// on a found path and dead ends -- deduplicated by call site and
    /// sorted by call site for determinism (docs/semantic-model.md section
    /// 5.6).
    pub unresolved_frontier: Vec<UnresolvedSite>,
    /// Empty candidate-set call sites on every node the search visited,
    /// collected and deduplicated the same way as `unresolved_frontier`
    /// (docs/semantic-model.md section 3.1). Never merged into
    /// `unresolved_frontier`: an empty candidate set is not a resolution
    /// failure.
    pub empty_candidate_frontier: Vec<EmptyCandidateSite>,
    /// `true` if any bound (`max_depth`, `max_paths`, or `deadline`) cut the
    /// search short. The simplest honest rule: `truncated` is set the
    /// moment any bound is actually hit, even if every path that bound
    /// would have cut off does not exist -- this trades a small amount of
    /// false-positive truncation for never silently under-reporting.
    pub truncated: bool,
}

/// One stack frame of the iterative DFS in [`find_paths`]: the (filtered,
/// sorted) outgoing edges of `node` still to be tried, and how many have
/// been tried so far.
struct Frame {
    edges: Vec<CallEdge>,
    next: usize,
}

/// Enumerates up to [`PathQuery::max_paths`] simple paths of at most
/// [`PathQuery::max_depth`] edges from `query.from` to `query.to` in `graph`,
/// respecting `query`'s build-context, candidate, and completeness filters.
///
/// See the module docs for the search strategy. Never panics: an expired or
/// already-past `deadline` yields an immediate `truncated: true` empty
/// result rather than doing any traversal.
#[must_use]
pub fn find_paths(graph: &CallGraph, query: &PathQuery) -> PathResult {
    if deadline_passed(query.deadline) {
        return PathResult {
            paths: Vec::new(),
            unresolved_frontier: Vec::new(),
            empty_candidate_frontier: Vec::new(),
            truncated: true,
        };
    }

    let filters = query.filters();
    let max_depth = depth_cap(query.max_depth);

    let mut stack: Vec<Frame> = vec![Frame {
        edges: sorted_filtered_edges(graph, query.from, &filters),
        next: 0,
    }];
    let mut path_edges: Vec<CallEdge> = Vec::new();
    let mut on_path: HashSet<u32> = HashSet::from([query.from]);
    let mut visited: HashSet<u32> = HashSet::from([query.from]);
    let mut paths: Vec<Path> = Vec::new();
    let mut truncated = false;
    let mut expansions: u64 = 0;

    'search: while let Some(frame) = stack.last_mut() {
        if paths.len() >= query.max_paths {
            truncated = true;
            break;
        }
        if is_check_point(expansions) && deadline_passed(query.deadline) {
            truncated = true;
            break;
        }

        let Some(edge) = frame.edges.get(frame.next).copied() else {
            // This node's edges are exhausted: backtrack. The bottom frame
            // (for `query.from`) has no corresponding `path_edges` entry, so
            // `pop()` there is a no-op; every other frame was pushed
            // immediately after its edge was appended to `path_edges`.
            stack.pop();
            if let Some(returning_edge) = path_edges.pop() {
                on_path.remove(&returning_edge.target);
            }
            continue;
        };
        frame.next = frame.next.saturating_add(1);
        expansions = expansions.saturating_add(1);

        if path_edges.len() >= max_depth {
            // One more edge would exceed the depth cap: prune, regardless
            // of whether it targets `query.to` or an intermediate node.
            truncated = true;
            continue;
        }

        if edge.target == query.to {
            path_edges.push(edge);
            visited.insert(edge.target);
            let modality = path_edges
                .iter()
                .fold(EdgeModality::Must, |acc, e| acc.combine(e.modality));
            paths.push(Path {
                edges: path_edges.clone(),
                modality,
            });
            path_edges.pop();
            if paths.len() >= query.max_paths {
                truncated = true;
                break 'search;
            }
            continue;
        }

        if on_path.contains(&edge.target) {
            // Simple-path constraint: never revisit a node already on this
            // path (this is what keeps a cycle from producing infinitely
            // many paths).
            continue;
        }

        path_edges.push(edge);
        visited.insert(edge.target);
        on_path.insert(edge.target);
        stack.push(Frame {
            edges: sorted_filtered_edges(graph, edge.target, &filters),
            next: 0,
        });
    }

    let mut frontier: Vec<UnresolvedSite> = visited
        .iter()
        .flat_map(|&node| graph.unresolved_at(node).iter().cloned())
        .collect();
    frontier.sort_by_key(|site| site.call_site);
    frontier.dedup_by_key(|site| site.call_site);

    let mut empty_candidate_frontier: Vec<EmptyCandidateSite> = visited
        .iter()
        .flat_map(|&node| graph.empty_candidates_at(node).iter().copied())
        .collect();
    empty_candidate_frontier.sort_by_key(|site| site.call_site);
    empty_candidate_frontier.dedup_by_key(|site| site.call_site);

    PathResult {
        paths,
        unresolved_frontier: frontier,
        empty_candidate_frontier,
        truncated,
    }
}

/// Direction of [`bfs_reachable`]'s traversal.
enum Direction {
    Forward,
    Reverse,
}

/// Computes the set of norm ids reachable from `from` within `max_depth`
/// hops, considering call edges in **both** directions (forward call edges
/// and reverse/caller edges) and subject to `filters` -- the building block
/// bounded "callers of X within N hops" / "callees of X within N hops"
/// queries partition by direction afterward with [`crate::callers_of`] /
/// [`crate::callees_of`] on the discovered nodes. `from` itself is never
/// included, even if a cycle leads back to it.
#[must_use]
pub fn reachable_within(
    graph: &CallGraph,
    from: u32,
    max_depth: u32,
    filters: &EdgeFilters,
) -> HashSet<u32> {
    let mut result = bfs_reachable(graph, from, max_depth, filters, &Direction::Forward);
    result.extend(bfs_reachable(
        graph,
        from,
        max_depth,
        filters,
        &Direction::Reverse,
    ));
    result
}

/// Plain BFS from `from` up to `max_depth` hops in one direction, returning
/// every node reached (excluding `from`).
fn bfs_reachable(
    graph: &CallGraph,
    from: u32,
    max_depth: u32,
    filters: &EdgeFilters,
    direction: &Direction,
) -> HashSet<u32> {
    let max_depth = depth_cap(max_depth);
    let mut result: HashSet<u32> = HashSet::new();
    let mut seen: HashSet<u32> = HashSet::from([from]);
    let mut frontier: Vec<u32> = vec![from];
    let mut depth = 0usize;

    while depth < max_depth && !frontier.is_empty() {
        let mut next_frontier = Vec::new();
        for &node in &frontier {
            let edges = match direction {
                Direction::Forward => graph.outgoing(node),
                Direction::Reverse => graph.incoming(node),
            };
            for edge in edges.iter().filter(|edge| filters.permits(edge)) {
                let neighbor = match direction {
                    Direction::Forward => edge.target,
                    Direction::Reverse => edge.caller,
                };
                if seen.insert(neighbor) {
                    result.insert(neighbor);
                    next_frontier.push(neighbor);
                }
            }
        }
        frontier = next_frontier;
        depth = depth.saturating_add(1);
    }

    result
}

/// Widens `max_depth` to `usize`, saturating rather than failing.
///
/// `u32` always fits `usize` on every platform this crate actually targets
/// (32- and 64-bit); the saturating fallback only matters on a hypothetical
/// narrower target and, even there, simply means "effectively unbounded
/// depth" instead of a spurious failure.
fn depth_cap(max_depth: u32) -> usize {
    usize::try_from(max_depth).unwrap_or(usize::MAX)
}

/// Returns `true` once every `interval` expansions, so [`find_paths`] checks
/// the wall-clock deadline periodically rather than on every single edge
/// expansion.
fn is_check_point(expansions: u64) -> bool {
    const DEADLINE_CHECK_INTERVAL: u64 = 256;
    expansions
        .checked_rem(DEADLINE_CHECK_INTERVAL)
        .is_some_and(|r| r == 0)
}

fn deadline_passed(deadline: Option<Instant>) -> bool {
    deadline.is_some_and(|deadline| Instant::now() >= deadline)
}

/// Outgoing edges of `node` that pass `filters`, sorted by `(target,
/// call_site)` for deterministic traversal order.
fn sorted_filtered_edges(graph: &CallGraph, node: u32, filters: &EdgeFilters) -> Vec<CallEdge> {
    let mut edges: Vec<CallEdge> = graph
        .outgoing(node)
        .iter()
        .filter(|edge| filters.permits(edge))
        .copied()
        .collect();
    edges.sort_by_key(|edge| (edge.target, edge.call_site));
    edges
}
