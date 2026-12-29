//! Assign AI Engine kernels to compute tiles before the ADF graph is built.
//!
//! ADF still allocates the banks, DMA channels and interface ports and routes
//! the graph. Only the kernels receive absolute location constraints.

use std::cmp::Reverse;

use tapa_ir::aie::package::AieTile;
use tapa_ir::{AieError, AiePartition, AiePortKind, AieStreamKind};

// VC1902 (VCK190 and VCK5000). ADF numbers compute rows from zero above
// the interface row. One TAPA kernel uses one core (runtime ratio 0.9).
const COLUMNS: u32 = 50;
const ROWS: u32 = 8;

// One mask per column with exactly one bit per compute row.
type FreeTiles = [u8; COLUMNS as usize];
const _: () = assert!(
    ROWS == u8::BITS,
    "the free mask must cover exactly one column"
);

fn available(free: &FreeTiles, AieTile { column, row }: AieTile) -> bool {
    column < COLUMNS && row < ROWS && free[column as usize] & (1 << row) != 0
}

// Column-major order breaks ties between symmetric tiles.
fn tiles(free: &FreeTiles) -> impl Iterator<Item = AieTile> + '_ {
    (0..COLUMNS)
        .zip(free.iter().copied())
        .flat_map(|(column, mut rows)| {
            std::iter::from_fn(move || {
                let row = rows.trailing_zeros();
                rows &= rows.checked_sub(1)?; // clear the lowest set bit or stop at zero
                Some(AieTile { column, row })
            })
        })
}

#[derive(Clone, Default)]
struct Kernel {
    // Each stream contributes once at each end. Two frame ports can
    // share a ping-pong buffer when their kernels are neighbours.
    peers: Vec<(usize, bool)>,
    external: usize,
}

fn connectivity(partition: &AiePartition) -> Result<Vec<Kernel>, AieError> {
    let mut kernels = vec![Kernel::default(); partition.kernels.len()];
    let endpoints =
        partition.stream_bindings::<(_, usize)>(|(ends, frames), owner, port, stream| {
            port.bind_endpoint(owner, ends);
            if matches!(port, AiePortKind::Streams { frame: Some(_), .. }) {
                *frames += 1;
            }
            if !matches!(stream.kind, AieStreamKind::Net { .. }) {
                kernels[owner].external += 1;
            }
        })?;
    for ((src, dst), frames) in endpoints {
        if let (Some(a), Some(b)) = (src, dst) {
            if a != b {
                kernels[a].peers.push((b, frames == 2));
                kernels[b].peers.push((a, frames == 2));
            }
        }
    }
    Ok(kernels)
}

fn distance(a: AieTile, b: AieTile) -> u32 {
    a.column.abs_diff(b.column) + a.row.abs_diff(b.row)
}

fn neighbours(AieTile { column, row }: AieTile) -> impl Iterator<Item = AieTile> {
    [(1, 0), (-1, 0), (0, 1), (0, -1)]
        .into_iter()
        .filter_map(move |(x, y)| {
            Some(AieTile {
                column: column.checked_add_signed(x)?,
                row: row.checked_add_signed(y)?,
            })
        })
}

/// Minimize separated frame connections first, then total routing distance.
/// Look one kernel ahead on a frame path. In particular, when placing three
/// corners of a four-kernel cycle, leave a common neighbour for the fourth.
fn cost(
    node: &Kernel,
    tile: AieTile,
    kernels: &[Kernel],
    locations: &[Option<AieTile>],
    free: &FreeTiles,
) -> (usize, usize, usize) {
    let mut blocked = 0;
    let mut separated = 0;
    let mut hops = node.external * tile.row as usize;
    for &(peer, frame) in &node.peers {
        if let Some(other) = locations[peer] {
            let d = distance(tile, other);
            separated += usize::from(frame && d > 1);
            hops += d as usize;
        } else if frame {
            let fits = neighbours(tile).any(|next| {
                available(free, next)
                    && kernels[peer].peers.iter().all(|&(i, shared)| {
                        !shared || locations[i].is_none_or(|loc| distance(loc, next) == 1)
                    })
            });
            blocked += usize::from(!fits);
        }
    }
    (separated, blocked, hops)
}

// Growing from the busiest kernels near the centre works for irregular
// graphs. A replicated array often follows task order along either axis.
#[derive(Clone, Copy)]
enum Order {
    Centre,
    Rows,
    Columns,
}

fn grow(
    kernels: &[Kernel],
    mut free: FreeTiles,
    mut locations: Vec<Option<AieTile>>,
    order: Order,
) -> ((usize, usize), Vec<Option<AieTile>>) {
    let mut score = (0, 0);
    while let Some((i, node)) = kernels
        .iter()
        .enumerate()
        .filter(|(i, _)| locations[*i].is_none())
        .max_by_key(|(i, node)| {
            let placed = node
                .peers
                .iter()
                .filter(|(j, _)| locations[*j].is_some())
                .count();
            let priority = match order {
                Order::Centre => (node.external, node.peers.len()),
                Order::Rows | Order::Columns => (0, 0),
            };
            (placed, priority, Reverse(*i))
        })
    {
        let (tile, (separated, _, hops)) = tiles(&free)
            .map(|tile| (tile, cost(node, tile, kernels, &locations, &free)))
            .min_by_key(|&(tile, (cuts, blocked, hops))| {
                let tie = match order {
                    Order::Centre => (tile.column.abs_diff(COLUMNS / 2), tile.row),
                    Order::Rows => (tile.row, tile.column),
                    Order::Columns => (tile.column, tile.row),
                };
                (cuts + blocked, hops, tie)
            })
            .expect("one free tile per remaining kernel");
        // Each edge contributes once, when its second end is placed.
        // Pin-to-pin distances are identical across layouts.
        score.0 += separated;
        score.1 += hops;
        free[tile.column as usize] &= !(1 << tile.row);
        locations[i] = Some(tile);
    }
    (score, locations)
}

/// Place one kernel per tile, honouring every explicit pin.
///
/// Compare the completed layouts by the number of separated frame pairs,
/// then routing distance. Stable iteration order makes ties reproducible.
/// A dangling stream reference fails before any location is changed.
pub fn place(partition: &mut AiePartition, part: &str) -> Result<(), AieError> {
    if !part
        .split('-')
        .next()
        .is_some_and(|p| p.eq_ignore_ascii_case("xcvc1902"))
    {
        return Err(AieError(format!(
            "automatic AI Engine placement requires a VC1902 array, got `{part}`"
        )));
    }
    let mut free = [u8::MAX; COLUMNS as usize];
    let n = partition.kernels.len();
    let capacity = (COLUMNS * ROWS) as usize;
    if n > capacity {
        return Err(AieError(format!(
            "{n} AI Engine kernels need more than the {capacity} tiles of `{part}`"
        )));
    }
    let mut locations = Vec::with_capacity(n);
    for kernel in &partition.kernels {
        if let Some(tile) = kernel.location {
            if !available(&free, tile) {
                return Err(AieError(format!(
                    "AI Engine kernel `{}` is pinned to unavailable tile ({}, {}) \
                     on the {COLUMNS} by {ROWS} array of `{part}`",
                    kernel.name, tile.column, tile.row
                )));
            }
            free[tile.column as usize] &= !(1 << tile.row);
        }
        locations.push(kernel.location);
    }
    let kernels = connectivity(partition)?;
    let (_, locations) = [Order::Centre, Order::Rows, Order::Columns]
        .into_iter()
        .map(|order| grow(&kernels, free, locations.clone(), order))
        .min_by_key(|(score, _)| *score)
        .expect("three growth orders");
    for (kernel, location) in partition.kernels.iter_mut().zip(locations) {
        kernel.location = location;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use tapa_ir::{AieKernel, AieKernelPort, AieStream};

    fn frames(n: usize, edges: &[(usize, usize)]) -> AiePartition {
        let mut kernels: Vec<_> = (0..n)
            .map(|i| AieKernel {
                name: format!("Stage_{i}"),
                task: "Stage".into(),
                call: "Stage".into(),
                ports: Vec::new(),
                location: None,
                stack_bytes: None,
                ordered: true,
            })
            .collect();
        let mut streams = Vec::new();
        for (i, &(src, dst)) in edges.iter().enumerate() {
            streams.push(AieStream {
                name: format!("s{i}"),
                fifo: format!("s{i}"),
                words: 4,
                frame: Some(16),
                kind: AieStreamKind::Net { depth_words: 64 },
                ring: None,
            });
            for (k, input) in [(src, false), (dst, true)] {
                kernels[k].ports.push(AieKernelPort {
                    name: format!("p{i}"),
                    kind: AiePortKind::Streams {
                        input,
                        channels: tapa_ir::aie::AieChannels::Single {
                            stream: i,
                            count: None,
                        },
                        words: 4,
                        frame: Some(16),
                    },
                });
            }
        }
        AiePartition {
            kernels,
            streams,
            pl_less: true,
            run_forever: false,
        }
    }

    #[test]
    fn dangling_frame_rejects_placement_before_assigning_tiles() {
        let mut graph = frames(2, &[(0, 1)]);
        graph.streams.clear();
        let err = place(&mut graph, "xcvc1902").expect_err("missing frame stream");
        assert_eq!(
            err.0,
            "AI Engine kernel `Stage_0` refers to unknown stream 0"
        );
        assert!(graph.kernels.iter().all(|kernel| kernel.location.is_none()));
    }

    // A rectangle longer than the array height must be oriented along
    // the columns, regardless of which loop the user unrolled first.
    #[test]
    fn replicated_grid_keeps_all_frame_neighbours() {
        for (rows, cols) in [(4, 12), (12, 4)] {
            let mut edges = Vec::new();
            for i in 0..rows * cols {
                if i % cols + 1 < cols {
                    edges.push((i, i + 1));
                }
                if i + cols < rows * cols {
                    edges.push((i, i + cols));
                }
            }
            let mut graph = frames(rows * cols, &edges);
            place(&mut graph, "xcvc1902-vsva2197-2MP-e-S").expect("VCK190");
            let tile = |i: usize| graph.kernels[i].location.expect("placed");
            for (a, b) in edges {
                assert_eq!(distance(tile(a), tile(b)), 1, "{rows}x{cols}: {a} to {b}");
            }
        }
    }

    /// Four frame channels in a cycle can all be shared. A greedy walk
    /// along a row would strand the last stage far from the first.
    #[test]
    fn frame_cycle_closes_around_a_pinned_stage() {
        let mut graph = frames(4, &[(0, 1), (1, 2), (2, 3), (3, 0)]);
        let pin = AieTile { column: 10, row: 3 };
        graph.kernels[2].location = Some(pin);
        let mut again = graph.clone();
        place(&mut graph, "xcvc1902-vsva2197-2MP-e-S").expect("VCK190");
        place(&mut again, "xcvc1902-vsvd1760-2MP-e-S").expect("VCK5000");
        assert_eq!(graph, again, "only the array matters");
        let tiles: Vec<_> = graph
            .kernels
            .iter()
            .map(|k| k.location.expect("placed"))
            .collect();
        assert_eq!(tiles.iter().collect::<BTreeSet<_>>().len(), 4);
        assert_eq!(tiles[2], pin);
        for i in 0..4 {
            assert_eq!(distance(tiles[i], tiles[(i + 1) % 4]), 1, "{tiles:?}");
        }
    }
}
