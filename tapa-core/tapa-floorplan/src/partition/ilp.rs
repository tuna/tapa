//! Edge-based placement ILP and partition schedule.
//!
//! Each partition iteration uses the same formulation:
//!
//! * sparse `x[v][s]` binaries for a vertex's legal candidate regions;
//! * sparse `y[e][a][b]` binaries for the Cartesian product of the source and
//!   destination candidate regions;
//! * endpoint-coupling, resource, and guillotine-cut constraints; and
//! * width-weighted, vertically penalized centroid distance as the sole
//!   variable objective cost, refined by physical coordinates for tagged
//!   terminals when the device table provides them.
//!
//! Among placements at the achieved cost, prefer lower candidate indices.
//!
//! Multilevel placement merely changes the candidate regions: the first pass
//! assigns vertices to full-width rows, and the second jointly refines every
//! row into atomic column slots while retaining parent containment. If that
//! aggregate row assignment cannot be decomposed, the atomic iteration is
//! retried without the provisional parent restriction.

use std::collections::BTreeMap;

use tapa_ir::Area;

use crate::device::model::{Coor, Device, Resource, Slot, VERTICAL_DIST_PENALTY};
use crate::graph::{FloorGraph, PlacementEdge, Vertex};
use crate::partition::cut::{find_cuts_for_regions, Cut};
use crate::route::paths::Cell;
use crate::solver::assign::{ChoiceRow, OneOfKError};
use crate::solver::{
    Comparison, LinExpr, LpModel, LpSolution, LpStatus, LpVar, SolveOpts, Solver, SolverError,
};
use crate::{ExactDseResourceCaps, ExactInt};

/// The retry envelope for partitioning.
const USAGE_LIMIT_STEP: f64 = 0.02;
pub(crate) const MAX_USAGE_LIMIT: f64 = 0.95;
/// Below this unique placement-edge count the automatic schedule keeps one
/// flat ILP.
const FLAT_SCHEDULE_MAX_EDGE_COUNT: usize = 300;
/// Above this unique placement-edge count the automatic schedule always
/// refines multilevel.
const MULTILEVEL_SCHEDULE_EDGE_COUNT: usize = 800;
/// Between the edge-count thresholds the automatic schedule refines
/// multilevel once the device has at least this many rows.
const MULTILEVEL_SCHEDULE_MIN_ROWS: u32 = 3;

/// How the device is subdivided into placement iterations.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PartitionStrategy {
    /// Apply the built-in edge-count/device-size selection heuristic.
    #[default]
    Auto,
    /// Assign directly to all atomic slots in one ILP.
    Flat,
    /// First assign to full-width rows, then refine all rows jointly by column.
    MultiLevel,
}

/// Capacities shared by candidate selection, LP rows and diagnostics. Only
/// the fabric resources are derated. NMUs are discrete NoC sites.
#[derive(Clone, Copy)]
struct RegionBudget {
    area: Area,
    nmus: u64,
    has_fabric: bool,
    centroid: (i64, i64),
}

impl RegionBudget {
    fn fits(&self, device: &Device, vertex: &Vertex) -> bool {
        // Even a weightless vertex needs actual fabric. A usable region
        // derated to zero can still host it.
        self.has_fabric
            && u64::from(vertex.nmus) <= self.nmus
            && device
                .placement_resources()
                .all(|resource| resource.amount(&vertex.area) <= resource.amount(&self.area))
    }
}

type RegionBudgets = BTreeMap<Coor, RegionBudget>;

/// A completed atomic placement and the resources used in occupied slots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assignment {
    /// Atomic slot for each vertex, in graph vertex order.
    pub regions: Vec<Cell>,
    /// Atomic slot → summed resource use.
    pub slot_usage: BTreeMap<Cell, Area>,
}

/// Why the floorplan ILP produced no placement.
#[derive(Debug, thiserror::Error)]
pub enum IlpError {
    /// The solver failed to run, parse, or validate its output.
    #[error(transparent)]
    Solver(#[from] SolverError),
    /// No feasible placement was found within the utilization retry envelope.
    #[error("floorplan is infeasible up to usage limit {limit}: {demand}")]
    Infeasible {
        /// The highest derating that was attempted.
        limit: f64,
        /// What the design asks of the device at that derating.
        demand: String,
    },
    /// The solver neither proved infeasibility nor returned a usable
    /// incumbent. Increasing utilization would hide this failure.
    #[error("floorplan solver returned no usable incumbent ({0:?})")]
    NoIncumbent(LpStatus),
    /// A utilization fraction was not finite or outside `(0, 1]`.
    #[error("invalid {kind} utilization limit {value} for {region}: expected {range}")]
    InvalidLimit {
        kind: &'static str,
        region: String,
        value: f64,
        range: &'static str,
    },
    /// Candidate filtering left a vertex with nowhere legal to go.
    #[error("vertex `{vertex}` has no feasible candidate region")]
    NoCandidates { vertex: String },
    /// No candidate region satisfies a fixed terminal's device tag.
    #[error("{0}")]
    AnchorUnplaceable(String),
    /// A task's NoC-bound memory ports need more NMUs than any slot holds.
    /// No utilization limit changes that, so no rung is solved.
    #[error(
        "`{vertex}` has {ports} memory ports entering the NoC, each through its own NoC \
         master unit, but no slot has more than {most}; move some of them to another task"
    )]
    TaskExceedsSlotNmus {
        vertex: String,
        ports: u32,
        most: u32,
    },
    /// The design's NoC-bound memory ports need more NMUs than the device
    /// holds. No utilization limit changes that, so no rung is solved.
    #[error(
        "the design has {ports} memory ports entering the NoC, each through its own NoC \
         master unit, against {supply} on the device"
    )]
    DesignExceedsDeviceNmus { ports: u64, supply: u64 },
    /// A partition region refers to cells absent from the device model.
    #[error("partition region `{0}` is outside the device model")]
    InvalidRegion(String),
    /// Solver values did not encode exactly one integral assignment.
    #[error("invalid floorplan solver assignment: {0}")]
    InvalidSolution(String),
}

/// Ordinary placement can raise a uniform limit. An exact DSE candidate
/// has one logic limit and, on a multilevel solve, a separate block limit.
#[derive(Clone, Copy)]
pub(crate) enum Utilization {
    Retry { base: f64, ceiling: f64 },
    Exact(ExactDseResourceCaps),
}

/// The final pipeline may use the full retry ceiling even if placement
/// succeeded earlier. An exact candidate retains its requested caps.
pub(crate) fn floorplan(
    graph: &FloorGraph,
    device: &Device,
    strategy: PartitionStrategy,
    usage: Utilization,
    solver: &dyn Solver,
    opts: &SolveOpts,
) -> Result<(Assignment, ExactDseResourceCaps), IlpError> {
    let strategy = resolve_strategy(graph, device, strategy);
    let (base, caps, block_limit) = match usage {
        Utilization::Retry { base, ceiling } => {
            (base, ExactDseResourceCaps::uniform(ceiling), None)
        }
        Utilization::Exact(caps) => {
            // A multilevel solve retains its margin on a flat fallback.
            let block = (strategy == PartitionStrategy::MultiLevel)
                .then_some(caps.effective_block_utilization_cap);
            (caps.logic_utilization_cap, caps, block)
        }
    };
    let assignment = Placer {
        graph,
        device,
        retry_ceiling: caps.logic_utilization_cap,
        block_limit,
        solver,
        opts,
    }
    .solve(base, strategy)?;
    Ok((assignment, caps))
}

struct Placer<'a> {
    graph: &'a FloorGraph,
    device: &'a Device,
    retry_ceiling: f64,
    block_limit: Option<f64>,
    solver: &'a dyn Solver,
    opts: &'a SolveOpts,
}

/// Reject NoC-bound memory ports no placement can give NMUs: a task with
/// more than any slot holds, or more in all than the device holds. Only slots
/// with fabric count, since no task lands anywhere else.
fn check_nmu_supply(graph: &FloorGraph, device: &Device) -> Result<(), IlpError> {
    let slots = || device.slots.iter().filter(|slot| slot.has_fabric());
    let most = slots().map(|slot| slot.nmus).max().unwrap_or(0);
    if let Some(vertex) = graph.vertices().iter().find(|vertex| vertex.nmus > most) {
        return Err(IlpError::TaskExceedsSlotNmus {
            vertex: vertex.name.clone(),
            ports: vertex.nmus,
            most,
        });
    }
    let ports: u64 = graph
        .vertices()
        .iter()
        .map(|vertex| u64::from(vertex.nmus))
        .sum();
    let supply: u64 = slots().map(|slot| u64::from(slot.nmus)).sum();
    if ports > supply {
        return Err(IlpError::DesignExceedsDeviceNmus { ports, supply });
    }
    Ok(())
}

pub(crate) fn resolve_strategy(
    graph: &FloorGraph,
    device: &Device,
    requested: PartitionStrategy,
) -> PartitionStrategy {
    match requested {
        PartitionStrategy::Auto => select_strategy(device, graph.placement_edges().len()),
        explicit @ (PartitionStrategy::Flat | PartitionStrategy::MultiLevel) => explicit,
    }
}

/// Automatic schedule heuristic, including its row-count test for medium-sized
/// designs.
#[must_use]
pub(crate) fn select_strategy(device: &Device, edge_count: usize) -> PartitionStrategy {
    if device.cols == 1 || edge_count < FLAT_SCHEDULE_MAX_EDGE_COUNT {
        return PartitionStrategy::Flat;
    }
    if edge_count > MULTILEVEL_SCHEDULE_EDGE_COUNT {
        return PartitionStrategy::MultiLevel;
    }
    if device.rows >= MULTILEVEL_SCHEDULE_MIN_ROWS {
        PartitionStrategy::MultiLevel
    } else {
        PartitionStrategy::Flat
    }
}

fn validate_limits(base: f64, ceiling: f64, block: Option<f64>) -> Result<(), IlpError> {
    validate_limit("base", base, false)?;
    validate_limit("retry ceiling", ceiling, false)?;
    if ceiling < base {
        return Err(IlpError::InvalidLimit {
            kind: "retry ceiling",
            region: "all regions".to_string(),
            value: ceiling,
            range: "base limit <= ceiling <= 1",
        });
    }
    if let Some(limit) = block {
        validate_limit("maximum", limit, true)?;
    }
    Ok(())
}

fn validate_limit(kind: &'static str, value: f64, allow_zero: bool) -> Result<(), IlpError> {
    if crate::PlanOptions::valid_usage_limit(value) || (allow_zero && value == 0.0) {
        Ok(())
    } else {
        Err(IlpError::InvalidLimit {
            kind,
            region: "all regions".to_string(),
            value,
            range: if allow_zero {
                "0 <= limit <= 1"
            } else {
                "0 < limit <= 1"
            },
        })
    }
}

/// Resolve every region's capacity once, failing on a region the device model
/// does not cover.
fn region_capacities(device: &Device, regions: &[Coor]) -> Result<RegionBudgets, IlpError> {
    regions
        .iter()
        .map(|region| {
            let area = device
                .island_area(region)
                .ok_or_else(|| IlpError::InvalidRegion(region.region_name()))?;
            Ok((
                *region,
                RegionBudget {
                    area,
                    nmus: device.region_nmus(region),
                    has_fabric: device.region_has_fabric(region),
                    centroid: centroid_quarters(device, region)?,
                },
            ))
        })
        .collect()
}

fn atomic_regions(device: &Device) -> Vec<Coor> {
    // The validated table covers the grid exactly. RegionBudgets supplies
    // the x-major candidate order independent of table row order.
    device.slots.iter().map(Slot::coor).collect()
}

fn row_regions(device: &Device) -> Vec<Coor> {
    // `Device::validate` rejects a zero-width grid before a device reaches the
    // planner, so `cols - 1` is the rightmost column, never an underflow.
    (0..device.rows)
        .map(|y| Coor::span(0, y, device.cols - 1, y))
        .collect()
}

/// A completed partition iteration and the rung of the utilization ladder it
/// was found on.
struct SolvedIteration {
    placements: Vec<Coor>,
    /// The utilization limit this placement was found at. Every lower rung was
    /// proven infeasible for this iteration.
    usage_limit: f64,
}

impl IlpError {
    /// Raising the limit can repair an empty domain or an infeasible LP.
    /// Never hide a solver failure behind a utilization retry.
    fn retryable(&self) -> bool {
        matches!(
            self,
            Self::Infeasible { .. } | Self::NoCandidates { .. } | Self::AnchorUnplaceable(_)
        )
    }
}

/// The utilization ladder from `base` up to `ceiling` inclusive, in steps of
/// [`USAGE_LIMIT_STEP`] with the ceiling always the last rung.
fn usage_ladder(base: f64, ceiling: f64) -> Vec<f64> {
    // Repeated addition preserves each rung's exact floating-point value.
    std::iter::successors(Some(base), |&limit| {
        (limit < ceiling).then(|| (limit + USAGE_LIMIT_STEP).min(ceiling))
    })
    .collect()
}

impl Placer<'_> {
    fn solve(&self, mut base: f64, strategy: PartitionStrategy) -> Result<Assignment, IlpError> {
        validate_limits(base, self.retry_ceiling, self.block_limit)?;
        check_nmu_supply(self.graph, self.device)?;
        let slots = atomic_regions(self.device);
        if strategy == PartitionStrategy::MultiLevel {
            // Every atomic assignment induces a row assignment. The rows
            // therefore prove every lower utilization rung infeasible.
            let rows = self.iteration(&row_regions(self.device), None, base)?;
            base = rows.usage_limit;
            match self.iteration(&slots, Some(&rows.placements), base) {
                Ok(refined) => return complete_assignment(self.graph, &refined.placements),
                // A row assignment need not decompose. Retry globally.
                Err(IlpError::Infeasible { .. } | IlpError::NoCandidates { .. }) => {}
                Err(error) => return Err(error),
            }
        }
        let assignment = self.iteration(&slots, None, base)?;
        complete_assignment(self.graph, &assignment.placements)
    }

    /// Find the lowest feasible utilization, then refine just its incumbent.
    fn iteration(
        &self,
        regions: &[Coor],
        parents: Option<&[Coor]>,
        base: f64,
    ) -> Result<SolvedIteration, IlpError> {
        let cuts = find_cuts_for_regions(self.device, regions);
        let capacities = region_capacities(self.device, regions)?;
        let ladder = usage_ladder(base, self.retry_ceiling);
        let probe = |index: usize| self.place(&capacities, parents, &cuts, ladder[index]);

        // Increasing utilization can only widen domains and relax capacity
        // rows. Probe 0, 1, 3, 7, ... through the ceiling, then bisect the
        // bracket. A design fitting the base rung needs just one probe.
        let last = ladder.len() - 1;
        let (mut low, mut high) = (0, 0);
        let mut incumbent = loop {
            match probe(high) {
                Ok(found) => break found,
                Err(error) if high < last && error.retryable() => {
                    low = high;
                    high = (2 * high + 1).min(last);
                }
                Err(error) => return Err(error),
            }
        };
        while high > low + 1 {
            let mid = low + (high - low) / 2;
            match probe(mid) {
                Ok(found) => {
                    high = mid;
                    incumbent = found;
                }
                Err(error) if error.retryable() => low = mid,
                Err(error) => return Err(error),
            }
        }

        let usage_limit = ladder[high];
        log::info!("placement succeeded at usage limit {usage_limit:.2}");
        let (mut model, primary) = incumbent;
        let solution = crate::solver::lexicographic::refine(
            &mut model.lp,
            self.solver,
            self.opts,
            primary,
            &model.x,
        )?;
        Ok(SolvedIteration {
            placements: model.read_back(self.graph, &solution)?,
            usage_limit,
        })
    }

    fn place(
        &self,
        capacities: &RegionBudgets,
        parents: Option<&[Coor]>,
        cuts: &[Cut],
        usage_limit: f64,
    ) -> Result<(FloorplanModel, LpSolution), IlpError> {
        let block = self.block_limit.unwrap_or(usage_limit);
        let budgets = derate(capacities, |_, resource| {
            resource_limit(self.device, resource, usage_limit, block)
        });
        let domains = candidate_domains(self.graph, self.device, &budgets, parents)?;
        let model = FloorplanModel::build(self.graph, self.device, &budgets, domains, cuts)?;
        let solution = self.solver.solve(&model.lp, self.opts)?;
        match solution.status {
            LpStatus::Optimal | LpStatus::Feasible => Ok((model, solution)),
            LpStatus::Infeasible => {
                log::info!("placement infeasible at usage limit {usage_limit:.2}");
                Err(IlpError::Infeasible {
                    limit: usage_limit,
                    demand: describe_demand(self.device, self.graph, &budgets),
                })
            }
            LpStatus::NotSolved | LpStatus::Unbounded => {
                Err(IlpError::NoIncumbent(solution.status))
            }
        }
    }
}

/// Name the resource the design asks most of, so an infeasible placement says
/// which wall it hit rather than only that it hit one.
///
/// The iteration's regions tile the device, so summing their derated areas is
/// the whole budget at `usage_limit`. A resource over budget is a definitive
/// explanation; if none is, the binding constraint is the wire-capacity cuts or
/// per-slot packing, and the message says so instead of inventing a cause.
fn describe_demand(device: &Device, graph: &FloorGraph, budgets: &RegionBudgets) -> String {
    let mut worst: Option<(Resource, u64, u64)> = None;
    for resource in device.placement_resources() {
        let demand: u64 = graph
            .vertices()
            .iter()
            .map(|vertex| resource.amount(&vertex.area))
            .sum();
        let supply: u64 = budgets
            .values()
            .map(|budget| resource.amount(&budget.area))
            .sum();
        if demand > supply
            && worst.is_none_or(|(_, worst_demand, worst_supply)| {
                // Compare `demand / supply` without dividing by a zero supply.
                demand.saturating_mul(worst_supply) > worst_demand.saturating_mul(supply)
            })
        {
            worst = Some((resource, demand, supply));
        }
    }

    match worst {
        Some((resource, demand, supply)) => format!(
            "the design needs {demand} {} against {supply} available at that limit",
            resource.name(),
        ),
        None => "every resource fits, so the binding constraint is inter-slot wire capacity or \
                 per-slot packing rather than the utilization limit"
            .to_string(),
    }
}

/// Legal region lists for every vertex.  All placement restrictions are
/// represented here, before variables are allocated.
fn candidate_domains(
    graph: &FloorGraph,
    device: &Device,
    budgets: &RegionBudgets,
    parents: Option<&[Coor]>,
) -> Result<Vec<Vec<Coor>>, IlpError> {
    let mut domains = Vec::with_capacity(graph.vertices().len());
    for (index, vertex) in graph.vertices().iter().enumerate() {
        let parent = parents.map(|assignments| &assignments[index]);
        let tag = vertex.required_tag.as_deref();
        // The budget map is already unique and in x-major candidate order.
        let candidates: Vec<_> = budgets
            .iter()
            .filter(|(region, budget)| {
                parent.is_none_or(|parent| region.is_inside(parent))
                    && tag.is_none_or(|tag| region_has_tag(device, region, tag))
                    && budget.fits(device, vertex)
            })
            .map(|(&region, _)| region)
            .collect();
        if candidates.is_empty() {
            let Some(tag) = tag else {
                return Err(IlpError::NoCandidates {
                    vertex: vertex.name.clone(),
                });
            };
            // Only bank terminals and the global controller carry tags.
            // Both are weightless, and plan preparation requires each tag
            // to identify one fabric slot in both the row and atomic pass.
            let reason = if budgets
                .keys()
                .any(|region| region_has_tag(device, region, tag))
            {
                "but no tagged region satisfies the placement and resource constraints"
            } else {
                "which no region carries; the device table must declare that tag, or tag \
                 the slot that borders the interface instead"
            };
            return Err(IlpError::AnchorUnplaceable(format!(
                "`{}` is anchored to `{tag}`, {reason}",
                vertex.name
            )));
        }
        domains.push(candidates);
    }

    Ok(domains)
}

fn region_has_tag(device: &Device, region: &Coor, required: &str) -> bool {
    device
        .slots_with_tag(required)
        .any(|slot| slot.coor().is_inside(region))
}

/// Placement and post-routing checks use the same split and rounding.
pub(crate) fn resource_limit(device: &Device, resource: Resource, logic: f64, block: f64) -> f64 {
    if resource.is_logic() || !device.plans_resource(resource) {
        logic
    } else {
        block
    }
}

/// Scale total capacity once per rung, before filtering domains or
/// building the LP. Each override is relative to the unscaled region.
fn derate(capacities: &RegionBudgets, limit: impl Fn(Coor, Resource) -> f64) -> RegionBudgets {
    capacities
        .iter()
        .map(|(&region, &budget)| {
            let area = Area::from_amounts(|resource| {
                scaled_amount(resource.amount(&budget.area), limit(region, resource))
            });
            (region, RegionBudget { area, ..budget })
        })
        .collect()
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "the formulation converts the positive scaled resource amount with int(), i.e. floor"
)]
pub(crate) fn scaled_amount(amount: u64, limit: f64) -> u64 {
    (amount as f64 * limit) as u64
}

fn complete_assignment(graph: &FloorGraph, placements: &[Coor]) -> Result<Assignment, IlpError> {
    debug_assert_eq!(
        graph.vertices().len(),
        placements.len(),
        "readback assigns every graph vertex"
    );
    let mut regions = Vec::with_capacity(placements.len());
    let mut slot_usage: BTreeMap<Cell, Area> = BTreeMap::new();
    for (vertex, slot) in graph.vertices().iter().zip(placements) {
        let Some(cell) = slot.atomic_slot() else {
            return Err(IlpError::InvalidSolution(format!(
                "vertex `{}` remained in non-atomic region `{slot}`",
                vertex.name
            )));
        };
        regions.push(cell);
        if vertex.materialize {
            let entry = slot_usage.entry(cell).or_default();
            *entry = entry.checked_add(vertex.area).ok_or_else(|| {
                IlpError::InvalidSolution(format!("resource accounting overflows in `{slot}`"))
            })?;
        }
    }
    Ok(Assignment {
        regions,
        slot_usage,
    })
}

/// A built iteration's LP plus sparse assignment-variable handles.
struct FloorplanModel {
    lp: LpModel,
    /// Variable `i` of `x[v]` selects `domains[v][i]` at this utilization.
    x: Vec<ChoiceRow>,
    domains: Vec<Vec<Coor>>,
}

impl FloorplanModel {
    fn build(
        graph: &FloorGraph,
        device: &Device,
        budgets: &RegionBudgets,
        domains: Vec<Vec<Coor>>,
        cuts: &[Cut],
    ) -> Result<Self, IlpError> {
        debug_assert_eq!(
            graph.vertices().len(),
            domains.len(),
            "every graph vertex needs one sparse candidate row"
        );
        let mut lp = LpModel::new();
        let mut x = Vec::with_capacity(domains.len());
        let mut anchors = Vec::with_capacity(domains.len());
        let resources: Vec<_> = device.placement_resources().collect();
        let mut loads = CapacityRows {
            ff_row: resources.iter().position(|&r| r == Resource::Ff),
            resources,
            fabric: BTreeMap::new(),
            nmus: BTreeMap::new(),
            cuts: cuts.iter().map(|cut| (cut, LinExpr::new())).collect(),
        };

        // Each vertex chooses one region from its domain.
        for (vertex, regions) in graph.vertices().iter().zip(&domains) {
            let labels = regions
                .iter()
                .map(|region| format!("x_{}_{region}", vertex.name));
            let choices = ChoiceRow::add(&mut lp, format!("vertex_{}", vertex.name), labels);
            for (&region, var) in regions.iter().zip(choices.vars()) {
                loads.place(vertex, region, var);
            }
            x.push(choices);
            anchors.push(
                vertex
                    .required_tag
                    .as_deref()
                    .and_then(|tag| device.anchor_position_quarters(tag)),
            );
        }
        if let Some(region) = loads.fabric.keys().find(|r| !budgets.contains_key(*r)) {
            return Err(IlpError::InvalidRegion(region.region_name()));
        }

        // Tagged terminals retain their physical anchors even on local edges.
        let location = |index: usize, region: &Coor| {
            anchors[index].unwrap_or_else(|| budgets[region].centroid)
        };
        // Each source-major y[e][i][j] contributes to the objective and,
        // for a crossing, to the Head registers and cut loads.
        let mut objective = LinExpr::new().plus_constant(1.0);
        let edges = graph.placement_edges();
        let mut y = Vec::with_capacity(edges.len());
        for (ei, edge) in edges.iter().enumerate() {
            let src = &domains[edge.src];
            let dst = &domains[edge.dst];
            let labels = (0..src.len() * dst.len())
                .map(|k| format!("y_{ei}_{}_{}", k / dst.len(), k % dst.len()));
            let choices = ChoiceRow::add(&mut lp, format!("route_{ei}"), labels);
            let mut vars = choices.vars();
            for a in src {
                let from = location(edge.src, a);
                for (b, var) in dst.iter().zip(&mut vars) {
                    if a != b {
                        loads.crossing(edge, a, b, var);
                    }
                    let to = location(edge.dst, b);
                    let quarters =
                        (from.0 - to.0).abs() + VERTICAL_DIST_PENALTY * (from.1 - to.1).abs();
                    if quarters != 0 {
                        objective.push(f64::from(edge.width) * quarters.as_f64() / 4.0, var);
                    }
                }
            }
            y.push(choices);
        }
        lp.set_objective(objective);
        // All route choices precede the endpoint coupling and capacity rows.
        for (ei, (edge, choices)) in edges.iter().zip(y).enumerate() {
            couple(&mut lp, ei, choices, x[edge.src], x[edge.dst]);
        }
        loads.emit(&mut lp, budgets);
        Ok(Self { lp, x, domains })
    }

    fn read_back(&self, graph: &FloorGraph, solution: &LpSolution) -> Result<Vec<Coor>, IlpError> {
        let mut assignments = Vec::with_capacity(graph.vertices().len());

        for (vi, vertex) in graph.vertices().iter().enumerate() {
            let row = self.x[vi];
            let selected = row.read(solution).map_err(|error| {
                // Print only the prefix checked before the failure.
                let values = |count| {
                    row.vars()
                        .take(count)
                        .map(|v| solution.value(v))
                        .collect::<Vec<_>>()
                };
                let name = &vertex.name;
                IlpError::InvalidSolution(match error {
                    OneOfKError::MissingVariable { position } => format!(
                        "solver result omitted assignment variable x{} for vertex `{name}`",
                        row.var(position).0
                    ),
                    OneOfKError::NonBinary { position, .. } => format!(
                        "vertex `{name}` has non-binary values {:?}",
                        values(position + 1)
                    ),
                    OneOfKError::SelectionCount { .. } => format!(
                        "vertex `{name}` must select exactly one candidate, got {:?}",
                        values(row.vars().len())
                    ),
                })
            })?;
            assignments.push(self.domains[vi][selected]);
        }

        Ok(assignments)
    }
}

/// Row and column sums must match the endpoint assignments.
fn couple(lp: &mut LpModel, ei: usize, choices: ChoiceRow, src: ChoiceRow, dst: ChoiceRow) {
    fn coupled(choices: impl Iterator<Item = LpVar>, assignment: LpVar) -> LinExpr {
        LinExpr::sum(choices.map(|var| (1.0, var)).chain([(-1.0, assignment)]))
    }
    let mut bind = |name: String, terms| lp.add_constraint(name, terms, Comparison::Eq, 0.0);
    let columns = dst.vars().len();
    let mut rows = choices.vars();
    for (i, assignment) in src.vars().enumerate() {
        let row = rows.by_ref().take(columns);
        bind(format!("edge_{ei}_src_{i}"), coupled(row, assignment));
    }
    for (j, assignment) in dst.vars().enumerate() {
        let column = choices.vars().skip(j).step_by(columns);
        bind(format!("edge_{ei}_dst_{j}"), coupled(column, assignment));
    }
}

/// Sparse capacity rows shared by the vertex and edge choices. Append all
/// tasks first, then the Head registers and wires of crossing edges.
struct CapacityRows<'a> {
    resources: Vec<Resource>,
    ff_row: Option<usize>,
    fabric: BTreeMap<Coor, Vec<LinExpr>>,
    nmus: BTreeMap<Coor, LinExpr>,
    cuts: Vec<(&'a Cut, LinExpr)>,
}

impl CapacityRows<'_> {
    fn place(&mut self, vertex: &Vertex, region: Coor, var: LpVar) {
        // Keep a row for every active region and planned resource, including
        // resources with no demand. Only NoC rows omit unused regions.
        let rows = self
            .fabric
            .entry(region)
            .or_insert_with(|| vec![LinExpr::new(); self.resources.len()]);
        for (resource, row) in self.resources.iter().zip(rows) {
            let amount = resource.amount(&vertex.area);
            if amount != 0 {
                row.push(amount.as_f64(), var);
            }
        }
        if vertex.nmus != 0 {
            self.nmus
                .entry(region)
                .or_default()
                .push(f64::from(vertex.nmus), var);
        }
    }

    fn crossing(&mut self, edge: &PlacementEdge, src: &Coor, dst: &Coor, var: LpVar) {
        // Each direction needs one Head FF per wire at its source.
        // The aggregate width excludes individual gates' LUTs. Routing
        // determines where the Body registers go.
        if let Some(ff) = self.ff_row {
            for (region, width) in [(src, edge.forward_width), (dst, edge.reverse_width)] {
                if width != 0 {
                    let rows = self
                        .fabric
                        .get_mut(region)
                        .expect("edge endpoint is a candidate");
                    rows[ff].push(f64::from(width), var);
                }
            }
        }
        // An edge crosses a cut exactly when one end lies on the left.
        for (cut, row) in &mut self.cuts {
            if cut.lhs.contains(src) != cut.lhs.contains(dst) {
                row.push(f64::from(edge.width), var);
            }
        }
    }

    fn emit(self, lp: &mut LpModel, budgets: &RegionBudgets) {
        let mut limit = |name, expr, amount: u64| {
            lp.add_constraint(name, expr, Comparison::Le, amount.as_f64());
        };
        for (region, rows) in self.fabric {
            let area = &budgets[&region].area;
            for (resource, expr) in self.resources.iter().zip(rows) {
                limit(
                    format!("node_{region}_{}_usage", resource.name()),
                    expr,
                    resource.amount(area),
                );
            }
        }
        for (region, expr) in self.nmus {
            limit(
                format!("node_{region}_nmu_usage"),
                expr,
                budgets[&region].nmus,
            );
        }
        for (cut, expr) in self.cuts {
            limit(format!("cut_{}_capacity", cut.name), expr, cut.capacity);
        }
    }
}

/// Four times the exact midpoint, preserving quarter-unit physical anchor
/// offsets until the final LP coefficient conversion.
fn centroid_quarters(device: &Device, region: &Coor) -> Result<(i64, i64), IlpError> {
    let dl = device
        .slot(region.dl_x, region.dl_y)
        .ok_or_else(|| IlpError::InvalidRegion(region.region_name()))?;
    let ur = device
        .slot(region.ur_x, region.ur_y)
        .ok_or_else(|| IlpError::InvalidRegion(region.region_name()))?;
    Ok((
        2 * (dl.centroid_x + ur.centroid_x),
        2 * (dl.centroid_y + ur.centroid_y),
    ))
}

#[cfg(test)]
mod tests;
