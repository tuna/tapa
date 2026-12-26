//! The post-placement routing MILP: choose one path per cross-slot net without
//! exceeding any boundary's usable wire capacity.
//!
//! Each net selects exactly one candidate path. Every bounded boundary
//! contributes a *hard* `sum(width * selected_path) <= capacity` row, using
//! the same per-boundary wire budget the placement
//! cuts model, so a time-limited incumbent is always a physically legal
//! route. The objective minimizes the worst normalized utilization over the
//! positive-capacity boundaries; on a device with no bounded boundary at all
//! it minimizes total hop count instead. There is deliberately no bend-count
//! objective. A lexicographic second solve then pins the achieved objective
//! and minimizes the sum of candidate-path indices to break ties.

use std::collections::BTreeMap;

use crate::device::model::Device;
use crate::route::paths::{enumerate_paths, Cell};
use crate::solver::assign::{ChoiceRow, OneOfKError};
use crate::solver::{
    Comparison, LinExpr, LpModel, LpSolution, LpStatus, LpVar, SolveOpts, Solver, SolverError,
};
use crate::ExactInt;

/// Maximum extra slot visits in a generated candidate path.
const MAX_DETOUR: usize = 2;
/// Absolute MIP gap requested when the objective is worst-boundary
/// utilization: a tenth of a percent of a boundary's budget is not worth more
/// search. The second solve prefers lower-ranked candidates.
///
/// It is deliberately not applied to the hop-count fallback objective, whose
/// units are whole hops — there the same number would be an expensive way of
/// asking for the exact optimum.
const UTILIZATION_MIP_GAP_ABS: f64 = 0.001;

/// A net to route: a width-weighted connection between two slots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteNet {
    /// Source slot.
    pub src: Cell,
    /// Destination slot.
    pub dst: Cell,
    /// Bundled wire width.
    pub width: u32,
}

/// Why routing failed to produce paths.
#[derive(Debug, thiserror::Error)]
pub enum RouteError {
    /// The solver failed to run or parse.
    #[error(transparent)]
    Solver(#[from] SolverError),
    /// The solver proved that the routing MILP is infeasible.
    #[error("routing is infeasible: {0}")]
    Infeasible(String),
    /// The solver neither proved infeasibility nor returned a usable
    /// incumbent.
    #[error("routing solver returned no usable incumbent ({0:?})")]
    NoIncumbent(LpStatus),
    /// A net endpoint is not a slot in the selected device.
    #[error("net {net_index} has invalid {endpoint} slot ({cell_x}, {cell_y})")]
    InvalidEndpoint {
        /// Net position in the input slice.
        net_index: usize,
        /// `source` or `destination`.
        endpoint: &'static str,
        /// Invalid x coordinate.
        cell_x: u32,
        /// Invalid y coordinate.
        cell_y: u32,
    },
    /// A generated route is structurally invalid.
    #[error("invalid candidate path for net {net_index}: {reason}")]
    InvalidPath {
        /// Net position in the input slice.
        net_index: usize,
        /// Failed invariant.
        reason: String,
    },
    /// The solver claimed success but did not return an integral, complete,
    /// capacity-respecting selected-path assignment.
    #[error("invalid routing solution: {0}")]
    InvalidSolution(String),
}

/// Validate net endpoints before candidate generation.
fn validate_nets(nets: &[RouteNet], device: &Device) -> Result<(), RouteError> {
    for (net_index, net) in nets.iter().enumerate() {
        for (endpoint, cell) in [("source", net.src), ("destination", net.dst)] {
            if device.slot(cell.0, cell.1).is_none() {
                return Err(RouteError::InvalidEndpoint {
                    net_index,
                    endpoint,
                    cell_x: cell.0,
                    cell_y: cell.1,
                });
            }
        }
    }
    Ok(())
}

/// A hard routing constraint. Only positive wire budgets participate in
/// balancing, while both kinds constrain the chosen paths.
#[derive(Debug, Clone, Copy)]
enum Limit {
    Registers(Cell),
    Wires(usize, Cell, Cell),
}

#[derive(Debug, PartialEq, Eq)]
struct Candidate {
    cells: Vec<Cell>,
    /// Units of each limited resource per bit, in constraint order. Computed
    /// once per path and shared by all nets with the same endpoints.
    loads: Vec<u64>,
}

/// Thousands of nets can share a handful of directed slot pairs.
/// Enumerate the detours only once per pair, regardless of wire width.
struct Candidates {
    paths: Vec<Vec<Candidate>>,
    /// Path set and width in input order. Equal entries are interchangeable.
    nets: Vec<(usize, u32)>,
    limits: Vec<(Limit, u64)>,
}

impl Candidates {
    fn new(
        nets: &[RouteNet],
        device: &Device,
        budget: Option<&RegisterBudget<'_>>,
    ) -> Result<Self, RouteError> {
        validate_nets(nets, device)?;
        let mut limits = Vec::new();
        if let Some(budget) = budget {
            limits.extend(
                budget
                    .available
                    .iter()
                    .map(|(&slot, &cap)| (Limit::Registers(slot), cap)),
            );
        }
        for (index, b) in device.boundaries().into_iter().enumerate() {
            if let Some(capacity) = b.capacity {
                limits.push((Limit::Wires(index, b.a, b.b), capacity));
            }
        }
        let mut by_pair = BTreeMap::new();
        let mut paths = Vec::new();
        let mut classes = Vec::with_capacity(nets.len());
        for (net_index, net) in nets.iter().enumerate() {
            // New pairs take the next free index. Repeats only add a net.
            let pair = *by_pair.entry((net.src, net.dst)).or_insert(paths.len());
            classes.push((pair, net.width));
            if pair < paths.len() {
                continue;
            }
            let routes = enumerate_paths(net.src, net.dst, device.cols, device.rows, MAX_DETOUR);
            if routes.is_empty() {
                return Err(RouteError::Infeasible(format!(
                    "net {net_index} has no path from {:?} to {:?} within {MAX_DETOUR} extra hops",
                    net.src, net.dst,
                )));
            }
            let mut set = Vec::with_capacity(routes.len());
            for cells in routes {
                // enumerate_paths guarantees the endpoints, adjacency and no
                // revisits. A caller can pass an unvalidated device with holes.
                if let Some(&cell) = cells.iter().find(|&&(x, y)| device.slot(x, y).is_none()) {
                    return Err(RouteError::InvalidPath {
                        net_index,
                        reason: format!("slot {cell:?} is outside the device"),
                    });
                }
                let bodies = budget.map_or_else(Vec::new, |b| (b.bodies)(&cells));
                let loads = limits
                    .iter()
                    .map(|&(limit, _)| match limit {
                        Limit::Registers(cell) => {
                            u64::try_from(bodies.iter().filter(|&&c| c == cell).count())
                                .expect("register count fits u64")
                        }
                        Limit::Wires(_, a, b) => {
                            u64::from(cells.windows(2).any(|hop| hop == [a, b] || hop == [b, a]))
                        }
                    })
                    .collect();
                set.push(Candidate { cells, loads });
            }
            paths.push(set);
        }
        Ok(Self {
            nets: classes,
            paths,
            limits,
        })
    }

    /// Give each net one binary choice per path and charge it to each
    /// limited resource. Rows receive terms in net order.
    fn add_paths(&self, lp: &mut LpModel, balance: Option<LpVar>) -> Vec<ChoiceRow> {
        let mut rows = vec![LinExpr::new(); self.limits.len()];
        let mut objective = LinExpr::new();
        let mut vars = Vec::with_capacity(self.nets.len());
        for (i, &(pair, width)) in self.nets.iter().enumerate() {
            let paths = &self.paths[pair];
            let choices = add_path_row(lp, i, paths.len());
            for (path, var) in paths.iter().zip(choices.vars()) {
                for (expr, &load) in rows.iter_mut().zip(&path.loads) {
                    expr.push(load.as_f64() * f64::from(width), var);
                }
                if balance.is_none() {
                    let hops = u32::try_from(path.cells.len() - 1).expect("hop count fits u32");
                    objective.push(f64::from(hops), var);
                }
            }
            vars.push(choices);
        }
        self.add_symmetry_rows(lp, &vars);
        // Registers in slot order, then wires in physical boundary order.
        for (mut expr, &(limit, capacity)) in rows.into_iter().zip(&self.limits) {
            let name = match limit {
                Limit::Registers((x, y)) => format!("slot_{x}_{y}_registers"),
                Limit::Wires(i, ..) => format!("bound_{i}_capacity"),
            };
            let cap = capacity.as_f64();
            match (limit, balance) {
                (Limit::Wires(i, ..), Some(max)) if capacity > 0 => {
                    lp.add_constraint(name, expr.clone(), Comparison::Le, cap);
                    expr.push(-cap, max);
                    lp.add_constraint(format!("bound_{i}"), expr, Comparison::Le, 0.0);
                }
                _ => lp.add_constraint(name, expr, Comparison::Le, cap),
            }
        }
        if let Some(max) = balance {
            objective.push(1.0, max);
        }
        lp.set_objective(objective);
        vars
    }

    /// Order interchangeable nets by path index. Permutations have the
    /// same objective and resource loads, so only one order needs a solve.
    fn add_symmetry_rows(&self, lp: &mut LpModel, path_vars: &[ChoiceRow]) {
        let mut previous = vec![BTreeMap::new(); self.paths.len()];
        for (net_index, &(pair, width)) in self.nets.iter().enumerate() {
            let Some(earlier) = previous[pair].insert(width, net_index) else {
                continue;
            };
            let first = path_vars[earlier].rank_terms();
            let second = path_vars[net_index]
                .rank_terms()
                .map(|(rank, var)| (-rank, var));
            lp.add_constraint(
                format!("symmetry_{earlier}_{net_index}"),
                LinExpr::sum(first.chain(second)),
                Comparison::Le,
                0.0,
            );
        }
    }

    /// Read exactly one integral path choice for each net. Every path variable
    /// must be present; there is no implicit-zero or path-zero fallback.
    fn selected_routes(
        &self,
        path_vars: &[ChoiceRow],
        solution: &LpSolution,
    ) -> Result<Vec<Vec<Cell>>, RouteError> {
        let mut routes = Vec::with_capacity(path_vars.len());
        for (net_index, (&(pair, _), row)) in self.nets.iter().zip(path_vars).enumerate() {
            let path_index = row.read(solution).map_err(|error| {
                RouteError::InvalidSolution(match error {
                    OneOfKError::MissingVariable { position } => format!(
                        "solver omitted path variable for net {net_index}, candidate {position}"
                    ),
                    OneOfKError::NonBinary { position, value } => format!(
                        "path variable for net {net_index}, candidate {position} \
                         is not binary: {value}"
                    ),
                    OneOfKError::SelectionCount { selected: 0 } => {
                        format!("no path selected for net {net_index}")
                    }
                    OneOfKError::SelectionCount { .. } => {
                        format!("more than one path selected for net {net_index}")
                    }
                })
            })?;
            routes.push(&self.paths[pair][path_index]);
        }
        if let Some((limit, demand, capacity)) = self.overloads(routes.iter().copied()).next() {
            let what = match limit {
                Limit::Registers(cell) => {
                    format!("slot {cell:?} holds {demand} pipeline registers")
                }
                Limit::Wires(_, a, b) => format!("boundary {a:?}->{b:?} carries {demand} wires"),
            };
            return Err(RouteError::InvalidSolution(format!(
                "{what}, exceeding its capacity {capacity}"
            )));
        }
        Ok(routes.into_iter().map(|p| p.cells.clone()).collect())
    }

    /// Integer accounting is independent of solver tolerances. Use the same
    /// recount on shortest paths to explain an infeasible solve.
    fn overloads<'a>(
        &'a self,
        routes: impl Iterator<Item = &'a Candidate>,
    ) -> impl Iterator<Item = (Limit, u128, u128)> + 'a {
        let mut loads = vec![0u128; self.limits.len()];
        for (&(_, width), path) in self.nets.iter().zip(routes) {
            for (demand, &units) in loads.iter_mut().zip(&path.loads) {
                *demand += u128::from(units) * u128::from(width);
            }
        }
        loads
            .into_iter()
            .zip(&self.limits)
            .filter_map(|(demand, &(limit, cap))| {
                (demand > u128::from(cap)).then_some((limit, demand, u128::from(cap)))
            })
    }

    fn describe_congestion(&self) -> String {
        let shortest = self.nets.iter().map(|&(pair, _)| &self.paths[pair][0]);
        // Path zero is a shortest path. A single bottleneck on these paths
        // explains the pressure without claiming it persists on all detours.
        // Prefer an overloaded wire boundary to register pressure.
        let severity = |&(limit, demand, cap): &(Limit, u128, u128)| {
            (matches!(limit, Limit::Wires(..)), demand - cap, demand)
        };
        match self.overloads(shortest).max_by_key(severity) {
            Some((Limit::Wires(_, a, b), demand, capacity)) => format!(
                "with every net on a shortest path the {a:?}-{b:?} boundary carries {demand} wires \
                 against a budget of {capacity}; place the endpoints closer together, or widen the \
                 boundary's declared wire capacity",
            ),
            Some((Limit::Registers(cell), demand, available)) => format!(
                "no boundary is over-subscribed, but on shortest paths slot {cell:?} would hold \
                 {demand} pipeline registers with only {available} flip-flops left; place the \
                 endpoints closer together, lower --usage-limit, or choose a lighter --pp-scheme"
            ),
            None => "no single boundary or slot is over-subscribed on shortest paths, so the nets \
                     cannot be spread across the available detours"
                .to_string(),
        }
    }
}

/// What each slot can still spend on the Body registers a route leaves there.
///
/// Placement reserves a crossing's Head registers, but its Bodies land in slots
/// only the route picks — so this is where they are budgeted. Without it the
/// router is free to detour a wide bundle through a slot that has no room, and
/// the overflow surfaces afterwards as a hard accounting failure.
pub struct RegisterBudget<'a> {
    /// The Body-register slots a candidate path would occupy, with repeats.
    /// Supplied by the caller, which owns the pipeline scheme.
    pub bodies: &'a dyn Fn(&[Cell]) -> Vec<Cell>,
    /// Flip-flops each slot may spend on those registers.
    pub available: BTreeMap<Cell, u64>,
}

fn add_path_row(lp: &mut LpModel, net: usize, count: usize) -> ChoiceRow {
    let labels = (0..count).map(|path| std::fmt::from_fn(move |f| write!(f, "p_{net}_{path}")));
    ChoiceRow::add(lp, format!("net_{net}"), labels)
}

/// Route every net, returning a chosen slot path (`src` first, `dst` last) per
/// net in input order.
pub fn route_nets(
    nets: &[RouteNet],
    device: &Device,
    budget: Option<&RegisterBudget<'_>>,
    solver: &dyn Solver,
    opts: &SolveOpts,
) -> Result<Vec<Vec<Cell>>, RouteError> {
    if nets.is_empty() {
        return Ok(Vec::new());
    }
    let candidates = Candidates::new(nets, device, budget)?;

    let mut lp = LpModel::new();
    // Created first so it stays `x0` whenever the balancing objective applies.
    let max_crossings = candidates
        .limits
        .iter()
        .any(|&(limit, capacity)| matches!(limit, Limit::Wires(..)) && capacity > 0)
        .then(|| lp.add_continuous("max_crossings", 0.0, f64::INFINITY));

    let path_vars = candidates.add_paths(&mut lp, max_crossings);

    let mut route_opts = opts.clone();
    route_opts.mip_gap_abs = max_crossings.map(|_| UTILIZATION_MIP_GAP_ABS);
    let solution = solver.solve(&lp, &route_opts)?;
    match solution.status {
        LpStatus::Infeasible => {
            return Err(RouteError::Infeasible(candidates.describe_congestion()))
        }
        LpStatus::NotSolved | LpStatus::Unbounded => {
            return Err(RouteError::NoIncumbent(solution.status))
        }
        LpStatus::Optimal | LpStatus::Feasible => {}
    }

    let solution =
        crate::solver::lexicographic::refine(&mut lp, solver, &route_opts, solution, &path_vars)?;
    candidates.selected_routes(&path_vars, &solution)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::model::{test_grid, DirCaps};
    use crate::device::select::select_device;
    use crate::solver::fixtures::Answer;
    use crate::solver::CbcSolver;

    fn net(src: Cell, dst: Cell, width: u32) -> RouteNet {
        RouteNet { src, dst, width }
    }

    fn across(width: u32) -> RouteNet {
        net((0, 0), (1, 0), width)
    }

    fn toy_device(direct_capacity: u64) -> Device {
        let mut device = toy_unbounded_device();
        for slot in &mut device.slots {
            let horizontal = if slot.y == 0 { direct_capacity } else { 100 };
            if slot.x == 0 {
                slot.wire_cap.east = horizontal;
            } else {
                slot.wire_cap.west = horizontal;
            }
            if slot.y == 0 {
                slot.wire_cap.north = 100;
            } else {
                slot.wire_cap.south = 100;
            }
        }
        device
    }

    /// A 2x2 device whose boundaries are all unconstrained.
    fn toy_unbounded_device() -> Device {
        test_grid("toy", 2, 2)
    }

    fn route_with_cbc(nets: &[RouteNet], device: &Device) -> Result<Vec<Vec<Cell>>, RouteError> {
        let opts = SolveOpts {
            threads: Some(1),
            ..SolveOpts::default()
        };
        match route_nets(nets, device, None, &CbcSolver::new(), &opts) {
            Err(RouteError::Solver(SolverError::Spawn { .. })) => crate::solver::missing_cbc(),
            result => result,
        }
    }

    #[test]
    fn single_path_net_routes_straight() {
        let device = select_device("u280").expect("u280");
        let nets = [net((0, 0), (0, 2), 33)];
        let routes = route_with_cbc(&nets, &device).expect("routing failed");
        assert_eq!(
            routes[0],
            vec![(0, 0), (0, 1), (0, 2)],
            "the only non-detouring path is optimal",
        );
    }

    #[test]
    fn minimax_router_uses_a_detour_around_a_narrow_boundary() {
        let device = toy_device(5);
        let nets = [across(10)];
        let routes = route_with_cbc(&nets, &device).expect("routing failed");
        assert_eq!(
            routes[0],
            vec![(0, 0), (0, 1), (1, 1), (1, 0)],
            "the direct edge is 200% utilized while the detour is 10%",
        );
    }

    #[test]
    fn unconstrained_routing_prefers_the_shortest_path() {
        let device = toy_unbounded_device();
        let nets = [net((0, 0), (1, 1), 1)];
        let routes = route_with_cbc(&nets, &device).expect("routing failed");
        assert_eq!(
            routes[0].len(),
            3,
            "diagonal nets take a two-hop path when utilization does not bind",
        );
    }

    /// A 3x3 device where every direct, one-bend, H-V-H, and V-H-V path from
    /// (0,0) to (2,2) crosses a zero-capacity boundary; only the staircase
    /// R-U-R-U remains.
    fn staircase_only_device() -> Device {
        let mut device = test_grid("staircase", 3, 3);
        for slot in &mut device.slots {
            slot.centroid_y = i64::from(slot.y) * 100;
            slot.wire_cap = DirCaps {
                north: 100,
                south: 100,
                east: 100,
                west: 100,
            };
            // Block h(1,0)-(2,0), v(0,0)-(0,1), and v(1,1)-(1,2).
            match (slot.x, slot.y) {
                (1, 0) => slot.wire_cap.east = 0,
                (2, 0) => slot.wire_cap.west = 0,
                (0, 0) | (1, 1) => slot.wire_cap.north = 0,
                (0, 1) | (1, 2) => slot.wire_cap.south = 0,
                _ => {}
            }
        }
        device
    }

    #[test]
    fn staircase_route_is_found_when_shaped_paths_are_blocked() {
        let device = staircase_only_device();
        let nets = [net((0, 0), (2, 2), 1)];
        let routes = route_with_cbc(&nets, &device).expect("routing failed");
        assert_eq!(
            routes[0],
            vec![(0, 0), (1, 0), (1, 1), (2, 1), (2, 2)],
            "the only capacity-feasible path is the staircase",
        );
    }

    #[test]
    fn equal_utilization_routes_pick_the_first_candidate() {
        // Direct and detour crossings both top out at 10/70 utilization, so
        // the primary objective ties; the refinement must pick the first
        // (direct) candidate deterministically.
        let device = toy_device(100);
        let nets = [across(10)];
        let routes = route_with_cbc(&nets, &device).expect("routing failed");
        assert_eq!(
            routes[0],
            vec![(0, 0), (1, 0)],
            "the lexicographic refinement breaks utilization ties",
        );
    }

    #[test]
    fn bounded_capacity_is_a_hard_constraint_for_cbc() {
        // Width 10 against a derated capacity of 7 on the only direct hop;
        // the two-hop detour crosses capacity-70 boundaries instead.
        let device = toy_device(10);
        let nets = [across(10)];
        let routes = route_with_cbc(&nets, &device).expect("routing failed");
        assert_eq!(
            routes[0],
            vec![(0, 0), (0, 1), (1, 1), (1, 0)],
            "the direct hop is forbidden by its hard capacity row",
        );
    }

    fn scripted(
        net: RouteNet,
        device: &Device,
        answer: &Answer,
    ) -> Result<Vec<Vec<Cell>>, RouteError> {
        route_nets(&[net], device, None, answer, &SolveOpts::default())
    }

    fn invalid_solution(capacity: u64, width: u32, answer: &Answer, expected: &str) {
        let err = scripted(across(width), &toy_device(capacity), answer).expect_err(expected);
        assert!(matches!(err, RouteError::InvalidSolution(_)), "got {err}");
        assert!(err.to_string().contains(expected), "got {err}");
    }

    #[test]
    fn missing_path_selection_is_not_defaulted_to_path_zero() {
        invalid_solution(100, 1, &Answer::Uniform(0.0), "no path selected");
    }

    #[test]
    fn omitted_path_variable_is_rejected() {
        invalid_solution(100, 1, &Answer::Empty(LpStatus::Optimal), "omitted");
    }

    #[test]
    fn fractional_path_selection_is_rejected() {
        invalid_solution(100, 1, &Answer::Uniform(0.5), "not binary");
    }

    #[test]
    fn over_capacity_solution_is_rejected() {
        // x0 is utilization and x1 the shortest path. The direct
        // boundary's derated capacity is round(10 * 0.7) = 7.
        invalid_solution(
            10,
            11,
            &Answer::Select(LpVar(1), 1.1),
            "exceeding its capacity 7",
        );
    }

    #[test]
    fn a_selected_route_must_fit_repeated_body_registers_in_a_slot() {
        // The direct path fits the wire budget, but two banks of 8 registers
        // at its source exceed the 15 flip-flops left after placement.
        let budget = RegisterBudget {
            bodies: &|path| vec![path[0], path[0]],
            available: BTreeMap::from([((0, 0), 15)]),
        };
        let err = route_nets(
            &[across(8)],
            &toy_device(100),
            Some(&budget),
            &Answer::Select(LpVar(1), 0.0),
            &SolveOpts::default(),
        )
        .expect_err("solver must not overcommit a slot");
        assert!(err.to_string().contains("16 pipeline registers"), "{err}");
    }

    #[test]
    fn zero_capacity_forbids_any_crossing() {
        let device = toy_device(0);
        // x0 is max_crossings; x1 is the direct path's variable.
        let solver = Answer::Select(LpVar(1), 0.0);

        // A positive-width net may not cross: a zero-capacity boundary carries
        // no wires, derated or not.
        let err =
            scripted(across(1), &device, &solver).expect_err("wire over a zero-capacity boundary");
        assert!(matches!(err, RouteError::InvalidSolution(_)), "got {err}");

        // A zero-width net crosses nothing and is legal.
        assert_eq!(
            scripted(across(0), &device, &solver).expect("zero-width net crosses nothing"),
            vec![vec![(0, 0), (1, 0)]],
        );
    }

    #[test]
    fn unconstrained_device_has_no_capacity_limit() {
        // Every boundary defaults to the unconstrained sentinel, so no
        // max_crossings variable exists: x0 is the direct path's variable.
        let device = toy_unbounded_device();
        let solver = Answer::Select(LpVar(0), 1.0);
        assert_eq!(
            scripted(across(1_000_000), &device, &solver)
                .expect("an unconstrained device imposes no wire budget"),
            vec![vec![(0, 0), (1, 0)]],
        );
    }

    /// An infeasible route has to name the wall it hit. The router's own
    /// answer is "no", so the message reconstructs the shortest-path demand and
    /// reports the boundary that cannot carry it.
    #[test]
    fn infeasible_routing_names_the_congested_boundary() {
        let device = toy_device(0);
        let nets = [across(40), net((0, 1), (1, 1), 40)];
        let error =
            route_with_cbc(&nets, &device).expect_err("a zero-capacity crossing must not route");
        let message = error.to_string();
        assert!(matches!(error, RouteError::Infeasible(_)), "got {message}");
        assert!(
            message.contains("(0, 0)-(1, 0)") && message.contains("carries 40 wires"),
            "got {message}",
        );
        assert!(message.contains("budget of 0"), "got {message}");
    }

    #[test]
    fn infeasible_routing_status_is_propagated() {
        let device = toy_device(100);
        let err = scripted(across(1), &device, &Answer::Empty(LpStatus::Infeasible))
            .expect_err("an over-congested design proves infeasible");
        assert!(matches!(err, RouteError::Infeasible(_)), "got {err}");
    }

    #[test]
    fn invalid_endpoint_is_rejected_before_solving() {
        let device = toy_device(100);
        let err = scripted(net((0, 0), (2, 0), 1), &device, &Answer::Never)
            .expect_err("outside endpoint");
        assert!(
            matches!(err, RouteError::InvalidEndpoint { .. }),
            "got {err}"
        );
    }

    #[test]
    fn routing_preserves_non_infeasible_solver_statuses() {
        let device = toy_device(100);
        for status in [LpStatus::NotSolved, LpStatus::Unbounded] {
            let err = scripted(across(1), &device, &Answer::Empty(status))
                .expect_err("non-incumbent status");
            assert!(
                matches!(err, RouteError::NoIncumbent(actual) if actual == status),
                "got {err}"
            );
        }
    }

    #[test]
    fn nets_between_the_same_slots_share_one_enumeration() {
        let device = toy_device(100);
        let nets = [
            net((0, 0), (1, 1), 8),
            net((0, 0), (1, 1), 9),
            net((1, 1), (0, 0), 8),
        ];
        let candidates = Candidates::new(&nets, &device, None).expect("candidates");

        assert_eq!(candidates.paths.len(), 2);
        assert_eq!(candidates.nets, [(0, 8), (0, 9), (1, 8)]);
    }

    #[test]
    fn identical_nets_are_ordered_to_break_their_permutation_symmetry() {
        let nets = [across(8), across(8), across(9), across(8)];
        let mut lp = LpModel::new();
        let path_vars: Vec<_> = (0..nets.len())
            .map(|net| add_path_row(&mut lp, net, 3))
            .collect();

        let candidates = Candidates::new(&nets, &toy_device(100), None).expect("candidates");
        candidates.add_symmetry_rows(&mut lp, &path_vars);

        let ordered: Vec<&str> = lp
            .constraints
            .iter()
            .map(|row| row.name.as_str())
            .filter(|name| name.starts_with("symmetry_"))
            .collect();
        assert_eq!(
            ordered,
            ["symmetry_0_1", "symmetry_1_3"],
            "consecutive members of each identical group are ordered; the \
             odd width is its own group",
        );

        let row = lp
            .constraints
            .iter()
            .find(|row| row.name == "symmetry_0_1")
            .expect("symmetry row");
        assert_eq!(row.op, Comparison::Le);
        assert_eq!(row.rhs.to_bits(), 0.0_f64.to_bits());
        assert_eq!(
            row.expr.terms,
            vec![
                (1.0, path_vars[0].var(1)),
                (2.0, path_vars[0].var(2)),
                (-1.0, path_vars[1].var(1)),
                (-2.0, path_vars[1].var(2)),
            ],
            "rank zero is free on both sides, so the row orders the choices",
        );
    }

    /// Ordering identical nets removes permutations, not solutions: the router
    /// still spreads them however it likes, but always reports the one member
    /// ordering out of the `k!` that are otherwise indistinguishable.
    #[test]
    fn symmetry_ordering_canonicalizes_identical_nets_without_losing_answers() {
        let device = toy_device(100);
        let net = across(10);
        let nets = [net, net, net];
        let routes = route_with_cbc(&nets, &device).expect("routing failed");
        assert_eq!(routes.len(), 3);

        let candidates = Candidates::new(&nets, &device, None).expect("candidates");
        let chosen: Vec<usize> = routes
            .iter()
            .zip(&candidates.nets)
            .map(|(route, &(pair, _))| {
                candidates.paths[pair]
                    .iter()
                    .position(|path| &path.cells == route)
                    .expect("a routed path is one of the net's candidates")
            })
            .collect();
        assert!(
            chosen.windows(2).all(|pair| pair[0] <= pair[1]),
            "identical nets must report non-decreasing candidate indices: {chosen:?}",
        );
        assert!(
            chosen.iter().any(|index| *index > 0),
            "balancing still spreads them across boundaries: {routes:?}",
        );
    }
}
