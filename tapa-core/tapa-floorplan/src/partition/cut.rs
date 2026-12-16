//! Guillotine cuts over a partition iteration's candidate regions.
//!
//! Cuts are formed over the regions used by the *current* partition iteration,
//! rather than always over atomic slots. That distinction lets the same
//! placement ILP be reused for the row-level and column-level passes of
//! multilevel placement.

use crate::device::model::{Boundary, Coor, Device};
use crate::graph::FloorGraph;

/// A clean bipartition of the current candidate regions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cut {
    /// Cut label, e.g. `y=0` (row boundary) or `x=1` (column boundary).
    pub name: String,
    /// Regions on the down/left side.
    pub lhs: Vec<Coor>,
    /// Regions on the up/right side.
    pub rhs: Vec<Coor>,
    /// Allowed crossing width: the sum of the per-cell-pair
    /// effective border capacities along the shared border.
    pub capacity: u64,
}

/// Enumerate every straight guillotine cut that does not split any region.
///
/// Sum the router's facing slot-pair capacities across a cut. Both cells
/// must lie in the supplied regions, so partially aligned borders contribute
/// only their shared interval. A shell-only slot can hold neither a route end
/// nor a pipeline register. Its borders contribute no capacity even when
/// unconstrained. Any other unconstrained pair makes the cut nonbinding.
#[must_use]
pub fn find_cuts_for_regions(device: &Device, regions: &[Coor]) -> Vec<Cut> {
    find_cuts(&device.boundaries(), regions)
}

/// Every routed channel crossing a cut must fit in full on at least one
/// of its borders. Even if every channel were available to every border,
/// the load there could not exceed the largest subset sum that fits.
/// Splitting the control groups into their constituent signals here is a
/// relaxation. Routing still moves Launch and Reset together.
pub(super) fn placement_boundaries(device: &Device, graph: &FloorGraph) -> Vec<Boundary> {
    let mut borders = device.boundaries();
    let widths = graph
        .streams()
        .iter()
        .map(|s| s.width)
        .chain(graph.axi_nets().iter().map(|n| n.width))
        .chain(graph.control_nets().iter().map(|n| n.width));
    let total: u64 = widths.clone().map(u64::from).sum();
    // This optional tightening uses 16-bit counts. Larger borders keep
    // their original budgets. A smaller border cannot fit 65,536 channels.
    let index = |cap: u64| {
        u16::try_from(cap)
            .ok()
            .filter(|_| cap < total)
            .map(usize::from)
    };
    let Some(limit) = borders.iter().filter_map(|b| index(b.capacity?)).max() else {
        return borders;
    };
    let possible = reachable_loads(limit, widths);
    for cap in borders.iter_mut().filter_map(|b| b.capacity.as_mut()) {
        if let Some(mut load) = index(*cap) {
            while !possible(load) {
                load -= 1;
            }
            *cap = load as u64;
        }
    }
    borders
}

fn reachable_loads(limit: usize, widths: impl Iterator<Item = u32>) -> impl Fn(usize) -> bool {
    let mut counts = vec![0_u16; limit + 1];
    for width in widths {
        if let Some(count) = counts.get_mut(width as usize) {
            *count = count.saturating_add(1);
        }
    }
    // Bit n means some subset carries n wires. Initially only zero fits.
    let mut loads = vec![0_u64; limit / 64 + 1];
    loads[0] = 1;
    for (width, mut count) in counts.into_iter().enumerate() {
        // For n identical channels, take or leave ceil(n/2) as a unit.
        // With 0..=floor(n/2) remaining this still covers every count.
        while count != 0 {
            let step = width * usize::from(count.div_ceil(2));
            count /= 2;
            // loads |= loads << step, high words first to avoid reuse.
            let (skip, shift) = (step / 64, step % 64);
            for i in (skip..loads.len()).rev() {
                let from = i - skip;
                loads[i] |= loads[from] << shift;
                if shift != 0 && from != 0 {
                    loads[i] |= loads[from - 1] >> (64 - shift);
                }
            }
        }
    }
    move |load| loads[load / 64] & (1 << (load % 64)) != 0
}

pub(super) fn find_cuts(borders: &[Boundary], regions: &[Coor]) -> Vec<Cut> {
    let contains = |side: &[Coor], (x, y)| {
        let cell = Coor::slot(x, y);
        side.iter().any(|region| cell.is_inside(region))
    };
    let mut cuts = Vec::new();
    let mut along = |axis: char, span: fn(&Coor) -> (u32, u32)| {
        let end = regions.iter().map(|r| span(r).1).max().unwrap_or(0);
        for line in 0..end {
            let (lhs, rhs): (Vec<_>, Vec<_>) =
                regions.iter().copied().partition(|r| span(r).1 <= line);
            if rhs.iter().any(|r| span(r).0 <= line) {
                continue;
            }
            let capacity = borders
                .iter()
                .filter(|b| b.has_fabric && contains(&lhs, b.a) && contains(&rhs, b.b))
                .try_fold(0_u64, |sum, b| sum.checked_add(b.capacity?));
            if let Some(capacity) = capacity {
                cuts.push(Cut {
                    name: format!("{axis}={line}"),
                    lhs,
                    rhs,
                    capacity,
                });
            }
        }
    };
    along('y', |r| (r.dl_y, r.ur_y));
    along('x', |r| (r.dl_x, r.ur_x));
    cuts
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::model::{test_grid, usable_wire_capacity, WIRE_CAPACITY_INF};
    use crate::device::select::select_device;
    use tapa_ir::Area;

    fn find_all_slot_cuts(device: &Device) -> Vec<Cut> {
        let regions: Vec<Coor> = device
            .slots
            .iter()
            .map(crate::device::model::Slot::coor)
            .collect();
        find_cuts_for_regions(device, &regions)
    }

    /// One pair of facing north/south declarations per column.
    fn row_border(pairs: &[(u64, u64)]) -> Device {
        let mut device = test_grid("toy", 2, u32::try_from(pairs.len()).unwrap());
        device.part_num = "toy".into();
        for slot in &mut device.slots {
            let (north, south) = pairs[slot.x as usize];
            slot.area.lut = 1;
            slot.centroid_x = i64::from(slot.x);
            slot.centroid_y = i64::from(slot.y);
            slot.wire_cap.north = if slot.y == 0 { north } else { 0 };
            slot.wire_cap.south = if slot.y == 1 { south } else { 0 };
        }
        device
    }

    #[test]
    fn u280_has_two_row_cuts_and_one_column_cut() {
        let device = select_device("u280").expect("u280");
        let cuts = find_all_slot_cuts(&device);
        let names: Vec<&str> = cuts.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["y=0", "y=1", "x=0"], "u280 grid is 2x3");

        let row = cuts.iter().find(|c| c.name == "y=0").unwrap();
        assert_eq!(row.capacity, 11758);
        assert_eq!(row.lhs.len(), 2, "row 0");
        assert_eq!(row.rhs.len(), 4, "rows 1 and 2");

        let row = cuts.iter().find(|c| c.name == "y=1").unwrap();
        assert_eq!(row.capacity, 13141);

        let col = cuts.iter().find(|c| c.name == "x=0").unwrap();
        assert_eq!(col.capacity, 84672);
        assert_eq!(col.lhs.len(), 3, "column 0");
        assert_eq!(col.rhs.len(), 3, "column 1");
    }

    #[test]
    fn row_level_regions_have_only_horizontal_cuts() {
        let device = select_device("u280").expect("u280");
        let rows = vec![
            Coor::span(0, 0, 1, 0),
            Coor::span(0, 1, 1, 1),
            Coor::span(0, 2, 1, 2),
        ];
        let cuts = find_cuts_for_regions(&device, &rows);
        assert_eq!(
            cuts.iter().map(|cut| cut.name.as_str()).collect::<Vec<_>>(),
            ["y=0", "y=1"]
        );
        assert_eq!(cuts[0].capacity, 11758);
        assert_eq!(cuts[1].capacity, 13141);
    }

    #[test]
    fn region_border_uses_the_per_cell_pair_minimum() {
        // Each physical cell-pair boundary is governed by the *smaller* of its
        // two facing declarations: min(100, 1) + min(1, 100), derated. Summing
        // each region's full side first (min(101, 101) = 101) would credit
        // capacity that neither boundary can support — routing models the
        // same per-pair minimum.
        let device = row_border(&[(100, 1), (1, 100)]);
        let rows = [Coor::span(0, 0, 1, 0), Coor::span(0, 1, 1, 1)];
        let cuts = find_cuts_for_regions(&device, &rows);
        assert_eq!(cuts[0].capacity, 2, "round(1 * 0.7) + round(1 * 0.7)");
    }

    #[test]
    fn partially_aligned_borders_count_only_the_shared_interval() {
        let device = row_border(&[(10, 10); 3]);
        // The narrow region below shares only x=1 with the wide region above;
        // its other two slots border vertical cuts, not this pair.
        let narrow = Coor::span(1, 0, 1, 0);
        let wide = Coor::span(0, 1, 2, 1);
        assert_eq!(
            find_cuts_for_regions(&device, &[narrow, wide])[0].capacity,
            7,
            "only the aligned slot pair contributes: round(10 * 0.7)",
        );
    }

    #[test]
    fn one_unconstrained_cell_pair_drops_the_whole_cut() {
        let device = row_border(&[(10, 10), (WIRE_CAPACITY_INF, WIRE_CAPACITY_INF)]);
        let rows = [Coor::span(0, 0, 1, 0), Coor::span(0, 1, 1, 1)];
        assert!(
            find_cuts_for_regions(&device, &rows).is_empty(),
            "column 1 is unconstrained, so the row boundary cannot bind",
        );
    }

    #[test]
    fn bounded_pairs_keep_the_cut_even_when_their_sum_is_huge() {
        let device = row_border(&[(60_000_000, 60_000_000); 2]);
        let rows = [Coor::span(0, 0, 1, 0), Coor::span(0, 1, 1, 1)];
        let cuts = find_cuts_for_regions(&device, &rows);
        assert_eq!(
            cuts.len(),
            1,
            "every cell pair is bounded, so the cut binds"
        );
        assert_eq!(
            cuts[0].capacity,
            2 * usable_wire_capacity(60_000_000),
            "the sum of the two per-pair budgets: 2 * round(60M * 0.7)",
        );
    }

    #[test]
    fn u250_drops_the_uncapped_column_cut() {
        let device = select_device("u250").expect("u250");
        let names: Vec<String> = find_all_slot_cuts(&device)
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert_eq!(names, ["y=0", "y=1", "y=2"]);
    }

    /// U250's `X1Y1` is all shell. Its SLR borders lead nowhere a route may
    /// go, so the row cuts beside it hold only column 0's budget, while the
    /// y=2 cut keeps both columns.
    #[test]
    fn u250_row_cuts_skip_the_shell_slot_borders() {
        let device = select_device("u250").expect("u250");
        assert_eq!(device.slot(1, 1).expect("X1Y1").area, Area::default());
        let one_column = usable_wire_capacity(11_520);
        let capacities: Vec<(String, u64)> = find_all_slot_cuts(&device)
            .into_iter()
            .map(|cut| (cut.name, cut.capacity))
            .collect();
        assert_eq!(
            capacities,
            [
                ("y=0".to_string(), one_column),
                ("y=1".to_string(), one_column),
                ("y=2".to_string(), 2 * one_column),
            ]
        );
    }

    #[test]
    fn vck190_has_no_binding_cuts() {
        let device = select_device("vck190").expect("vck190");
        assert!(find_all_slot_cuts(&device).is_empty());
    }
}
