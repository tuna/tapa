//! Candidate path enumeration for the post-placement routing MILP.
//!
//! Every *simple* path between the endpoints within `Manhattan + max_detour`
//! hops is enumerated. Candidate grids are small (a few SLR rows by a few
//! columns), so every simple path is enumerated; restricting shapes only
//! ever caused false infeasibility on congested mid-routes, at no
//! meaningful solver saving. Paths are returned shortest-first with a
//! lexicographic tie-break, which the routing refinement's stable rank
//! objective relies on.

pub use tapa_ir::floorplan::Slot as Cell;

/// `Single` uses each intermediate slot, `Double` both ends of every hop.
/// `SingleHDoubleV` adds only vertical hop ends to `Single`.
pub(crate) fn body_count(path: &[Cell], i: usize, scheme: tapa_ir::PipelineScheme) -> u8 {
    use tapa_ir::PipelineScheme::{Double, Single, SingleHDoubleV};
    let before = path.get(i.wrapping_sub(1));
    let after = path.get(i + 1);
    let middle = u8::from(before.is_some() && after.is_some());
    match scheme {
        Single => middle,
        Double => u8::from(before.is_some()) + u8::from(after.is_some()),
        SingleHDoubleV => {
            let vertical = |cell: &Cell| cell.1 != path[i].1;
            middle + u8::from(before.is_some_and(vertical)) + u8::from(after.is_some_and(vertical))
        }
    }
}

/// Enumerate every simple grid path from `src` to `dst`.
///
/// `grid_cols` and `grid_rows` are the grid dimensions, and `max_detour` is
/// the maximum number of additional *hops* beyond a Manhattan path. Paths
/// list every visited slot, including `src` and `dst`, are returned
/// shortest-first with a lexicographic tie-break, and contain no repeated
/// slots. Invalid endpoints yield no candidates; a same-slot request yields
/// the singleton path.
#[must_use]
pub fn enumerate_paths(
    src: Cell,
    dst: Cell,
    grid_cols: u32,
    grid_rows: u32,
    max_detour: usize,
) -> Vec<Vec<Cell>> {
    let in_bounds = |&(x, y): &Cell| x < grid_cols && y < grid_rows;
    if !in_bounds(&src) || !in_bounds(&dst) {
        return Vec::new();
    }

    // A step away from the destination adds exactly two hops: that step
    // and one to undo it. Count these steps directly so even an unlimited
    // detour allowance cannot overflow when added to the shortest path.
    let mut pending = vec![(src, 0, 0)];
    let mut paths = Vec::new();
    let mut path = Vec::new();
    while let Some((cell, depth, detours)) = pending.pop() {
        // Depth-first order keeps the pending cell's ancestors on the path.
        path.truncate(depth);
        path.push(cell);
        if cell == dst {
            paths.push(path.clone());
            continue;
        }
        let (x, y) = cell;
        for (next, moves_away) in [
            ((x + 1, y), x >= dst.0),
            ((x, y + 1), y >= dst.1),
            ((x.wrapping_sub(1), y), x <= dst.0),
            ((x, y.wrapping_sub(1)), y <= dst.1),
        ] {
            let away = detours + usize::from(moves_away);
            if away > max_detour / 2 || !in_bounds(&next) {
                continue;
            }
            // A visit to next needs at least its Manhattan distance from src.
            // At most max_detour cells remain to check in this suffix.
            let first = src.0.abs_diff(next.0) as usize + src.1.abs_diff(next.1) as usize;
            if !path[first..].contains(&next) {
                pending.push((next, path.len(), away));
            }
        }
    }
    // Shortest first; the lexicographic cell order breaks length ties, so the
    // candidate index the routing refinement minimizes is fully stable.
    paths.sort_unstable_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
    paths
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn straight_path_is_unique_without_detours() {
        assert_eq!(
            enumerate_paths((0, 0), (0, 2), 4, 4, 0),
            vec![vec![(0, 0), (0, 1), (0, 2)]],
            "an aligned run has one candidate when detours are disabled",
        );
    }

    #[test]
    fn same_slot_is_a_singleton() {
        assert_eq!(enumerate_paths((1, 1), (1, 1), 4, 4, 2), vec![vec![(1, 1)]],);
    }

    #[test]
    fn diagonal_has_two_one_bend_paths_without_detours() {
        assert_eq!(
            enumerate_paths((0, 0), (1, 1), 4, 4, 0),
            vec![vec![(0, 0), (0, 1), (1, 1)], vec![(0, 0), (1, 0), (1, 1)],],
            "candidate order is deterministic",
        );
    }

    #[test]
    fn one_by_two_enumerates_every_manhattan_path_shortest_first() {
        assert_eq!(
            enumerate_paths((0, 0), (1, 2), 10, 10, 0),
            vec![
                vec![(0, 0), (0, 1), (0, 2), (1, 2)],
                vec![(0, 0), (0, 1), (1, 1), (1, 2)],
                vec![(0, 0), (1, 0), (1, 1), (1, 2)],
            ],
            "all three Manhattan paths, length ties broken lexicographically",
        );
    }

    #[test]
    fn adjacent_detours_are_grid_bounded() {
        assert_eq!(
            enumerate_paths((1, 0), (1, 1), 3, 4, 2),
            vec![
                vec![(1, 0), (1, 1)],
                vec![(1, 0), (0, 0), (0, 1), (1, 1)],
                vec![(1, 0), (2, 0), (2, 1), (1, 1)],
            ],
        );
        assert_eq!(
            enumerate_paths((0, 1), (0, 0), 10, 10, 2),
            vec![vec![(0, 1), (0, 0)], vec![(0, 1), (1, 1), (1, 0), (0, 0)],],
        );
    }

    #[test]
    fn reference_candidate_counts_match() {
        // Without detours: every Manhattan (monotone) path, C(dx+dy, dx).
        assert_eq!(enumerate_paths((1, 1), (3, 3), 10, 10, 0).len(), 6);
        assert_eq!(enumerate_paths((3, 0), (0, 5), 10, 10, 0).len(), 56);
        // A two-hop budget adds every single out-and-back detour that keeps
        // the path simple and in bounds.
        assert_eq!(enumerate_paths((1, 1), (3, 3), 4, 4, 2).len(), 20);
        assert_eq!(enumerate_paths((1, 1), (3, 3), 4, 5, 2).len(), 25);
        assert_eq!(enumerate_paths((1, 1), (3, 3), 5, 5, 2).len(), 30);
        // A simple path on nine cells can use at most eight hops.
        let all = enumerate_paths((0, 0), (2, 2), 3, 3, usize::MAX);
        assert_eq!(all.len(), 12);
        assert_eq!(all, enumerate_paths((0, 0), (2, 2), 3, 3, 4));
    }

    #[test]
    fn all_candidates_are_simple_adjacent_paths_within_budget() {
        let budget = 5 + 2 + 1; // Manhattan hops + detour + starting cell
        for path in enumerate_paths((1, 3), (3, 0), 5, 5, 2) {
            assert_eq!(path.first(), Some(&(1, 3)), "source is preserved");
            assert_eq!(path.last(), Some(&(3, 0)), "destination is preserved");
            assert!(path.len() <= budget, "within the detour budget: {path:?}");
            assert_eq!(
                path.iter().copied().collect::<BTreeSet<_>>().len(),
                path.len(),
                "candidate may not revisit a slot: {path:?}",
            );
            assert!(
                path.windows(2)
                    .all(|hop| hop[0].0.abs_diff(hop[1].0) + hop[0].1.abs_diff(hop[1].1) == 1),
                "every hop must cross one adjacent boundary: {path:?}",
            );
        }
    }

    #[test]
    fn invalid_endpoints_have_no_candidates() {
        assert!(
            enumerate_paths((0, 0), (4, 0), 4, 4, 2).is_empty(),
            "destination is outside the grid",
        );
        assert!(
            enumerate_paths((0, 4), (0, 0), 4, 4, 2).is_empty(),
            "source is outside the grid",
        );
    }
}
