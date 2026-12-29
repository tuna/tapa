//! Deterministic utilization-cap exploration around the exact-cap planner.

use serde::Serialize;
use std::fmt;
use tapa_ir::{FloorplanResult, WorkState};

use crate::device::model::{Coor, Device};
use crate::pipeline::plan::PipelineError;
use crate::plan::prepare_plan;
use crate::route::ilp::RouteError;
use crate::solver::CbcSolver;
use crate::ExactInt;
use crate::{ExactDseResourceCaps, PartitionStrategy, PlanError, PlanInputs, PlanOptions};

// Sweep steps and both margins stay on the same fixed-point grid.
const CAP_SCALE: u32 = 1_000_000_000;
const BLOCK_MARGIN: u32 = CAP_SCALE / 10;
const ADAPTIVE_MARGIN: u32 = CAP_SCALE / 100;

/// Bounds and spacing for a utilization-cap sweep.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DseOptions {
    /// Lowest cap that may be attempted.
    pub min: f64,
    /// First and highest cap to attempt.
    pub max: f64,
    /// Nominal decrease between attempts.
    pub step: f64,
}

impl Default for DseOptions {
    fn default() -> Self {
        Self {
            min: 0.55,
            max: 0.9,
            step: 0.03,
        }
    }
}

impl DseOptions {
    /// Validate the sweep range before launching a solver.
    pub fn validate(&self) -> Result<(), DseError> {
        ValidatedOptions::try_from(*self).map(|_| ())
    }
}

/// Ordinary planning may relax one starting cap. Exact DSE holds the
/// planner to a pair of resource limits.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(into = "CapReport")]
pub enum CandidateCaps {
    Relaxing(f64),
    Exact(ExactDseResourceCaps),
}

#[derive(Serialize)]
struct CapReport {
    requested_utilization_cap: f64,
    effective_block_utilization_cap: Option<f64>,
    multilevel_block_margin_applied: bool,
    utilization_cap_policy: &'static str,
}

impl From<CandidateCaps> for CapReport {
    fn from(caps: CandidateCaps) -> Self {
        let (logic, block, margin, policy) = match caps {
            CandidateCaps::Relaxing(logic) => (logic, None, false, "relaxing"),
            CandidateCaps::Exact(caps) => (
                caps.logic_utilization_cap,
                Some(caps.effective_block_utilization_cap),
                caps.multilevel_block_margin_applied,
                "exact",
            ),
        };
        Self {
            requested_utilization_cap: logic,
            effective_block_utilization_cap: block,
            multilevel_block_margin_applied: margin,
            utilization_cap_policy: policy,
        }
    }
}

impl fmt::Display for CandidateCaps {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        let caps = CapReport::from(*self);
        let precision = out.precision().unwrap_or(3);
        let logic = caps.requested_utilization_cap;
        let policy = caps.utilization_cap_policy;
        write!(out, "{policy} logic cap {logic:.precision$}")?;
        if let Some(block) = caps.effective_block_utilization_cap {
            write!(out, ", effective block cap {block:.precision$}")?;
        }
        if caps.multilevel_block_margin_applied {
            out.write_str(", multilevel block margin applied")?;
        }
        Ok(())
    }
}

/// One plan ready for isolated RTL generation and implementation.
#[derive(Debug, Clone, PartialEq)]
pub struct PlannedCandidate {
    /// Zero-based position in the requested sweep.
    pub index: usize,
    pub caps: CandidateCaps,
    pub realized_max_utilization: f64,
    pub floorplan: FloorplanResult,
}

/// A candidate rejected before implementation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RejectedCandidate {
    /// Zero-based position in the requested sweep.
    pub index: usize,
    pub caps: ExactDseResourceCaps,
}

/// A rejected cap stays in sweep order. A fatal planning error instead
/// aborts the whole request with [`DseError`].
pub type DseCandidate = Result<PlannedCandidate, RejectedCandidate>;

/// Why design-space exploration could not complete its sweep.
#[derive(Debug, thiserror::Error)]
pub enum DseError {
    /// Ordinary planning failed under the retry policy.
    #[error(transparent)]
    Relaxing(#[from] PlanError),
    /// The requested range cannot form a meaningful utilization sweep.
    #[error("invalid DSE options: {0}")]
    InvalidOptions(String),
    /// An exact-cap planning attempt failed without rejecting the candidate.
    #[error(
        "planning DSE candidate at logic utilization cap {logic_utilization_cap} failed: {source}"
    )]
    Plan {
        /// Swept exact logic cap passed to the failed planner invocation.
        logic_utilization_cap: f64,
        /// Underlying planning failure.
        #[source]
        source: PlanError,
    },
    /// A successful planner result could not be measured against its device.
    #[error("invalid floorplan result: {0}")]
    InvalidFloorplan(String),
}

/// Plan one implementation at the ordinary retry limits, or explore
/// exact utilization caps from `max` toward `min` when given a sweep.
///
/// Rejected attempts remain in the returned sequence. Proven placement
/// infeasibility terminates the descending sweep, while post-placement routing
/// and pipeline-capacity rejections continue because a tighter cap may change
/// the placement. Solver timeouts, missing incumbents, malformed results, and
/// other planning errors abort the sweep. Keep each feasible result. A tighter
/// cap can move pipeline registers while keeping every task in place.
///
/// The stream width resolver is shared across the sweep. Pass `&|_| None`
/// to use each stream's declared payload width and `EoT`.
pub fn implementation_candidates(
    state: &WorkState,
    plan_options: &PlanOptions,
    inputs: &PlanInputs,
    options: Option<DseOptions>,
    width: &crate::StreamDataWidth<'_>,
) -> Result<Vec<DseCandidate>, DseError> {
    let Some(options) = options else {
        let plan = prepare_plan(state, *plan_options, inputs, width)?;
        let floorplan = plan.relaxing()?;
        return Ok(vec![Ok(PlannedCandidate {
            index: 0,
            caps: CandidateCaps::Relaxing(plan_options.usage_limit),
            realized_max_utilization: maximum_realized_utilization(&floorplan, plan.device)?,
            floorplan,
        })]);
    };
    let options = ValidatedOptions::try_from(options)?;
    let initial = PlanOptions {
        usage_limit: cap_value(options.max),
        ..*plan_options
    };
    let plan = prepare_plan(state, initial, inputs, width).map_err(|source| DseError::Plan {
        logic_utilization_cap: initial.usage_limit,
        source,
    })?;
    let solver = CbcSolver::new();
    sweep_with(options, plan.device, plan.strategy(), |caps| {
        plan.exact(caps, &solver)
    })
}

#[derive(Debug, Clone, Copy)]
struct ValidatedOptions {
    min: u32,
    max: u32,
    step: u32,
}

impl TryFrom<DseOptions> for ValidatedOptions {
    type Error = DseError;

    fn try_from(options: DseOptions) -> Result<Self, Self::Error> {
        for (name, value) in [
            ("minimum", options.min),
            ("maximum", options.max),
            ("step", options.step),
        ] {
            if !PlanOptions::valid_usage_limit(value) {
                return Err(DseError::InvalidOptions(format!(
                    "{name} must be finite and in the range (0, 1], got {value}"
                )));
            }
        }
        if options.min > options.max {
            return Err(DseError::InvalidOptions(format!(
                "the minimum utilization cap {} exceeds the maximum {}",
                options.min, options.max
            )));
        }

        Ok(Self {
            min: cap_units("minimum", options.min)?,
            max: cap_units("maximum", options.max)?,
            step: cap_units("step", options.step)?,
        })
    }
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "validated fractions are rounded onto the bounded fixed-point cap grid"
)]
fn cap_units(name: &str, value: f64) -> Result<u32, DseError> {
    let units = (value * f64::from(CAP_SCALE)).round() as u32;
    if units == 0 {
        return Err(DseError::InvalidOptions(format!(
            "{name} is below the supported utilization resolution of {}",
            1.0 / f64::from(CAP_SCALE)
        )));
    }
    Ok(units)
}

fn cap_value(units: u32) -> f64 {
    f64::from(units) / f64::from(CAP_SCALE)
}

fn sweep_with(
    options: ValidatedOptions,
    device: &Device,
    strategy: PartitionStrategy,
    mut attempt: impl FnMut(ExactDseResourceCaps) -> Result<FloorplanResult, PlanError>,
) -> Result<Vec<DseCandidate>, DseError> {
    let block_margin = (strategy == PartitionStrategy::MultiLevel).then_some(BLOCK_MARGIN);
    let mut cap = options.max;
    // A validated range includes at least the initial attempt.
    let mut candidates = Vec::with_capacity(1);
    while cap >= options.min {
        let caps = ExactDseResourceCaps::new(
            cap_value(cap),
            block_margin.map(|margin| cap_value((cap + margin).min(CAP_SCALE))),
        );
        let mut next = cap.saturating_sub(options.step);
        let index = candidates.len();
        let rejected = RejectedCandidate { index, caps };
        match attempt(caps) {
            Ok(floorplan) => {
                // The next cap is strictly below this plan's binding usage,
                // so another feasible solution must change placement or routing.
                let (max_utilization, binding) =
                    realized_utilization(&floorplan, device, block_margin.unwrap_or(0))?;
                next = next.min(binding.saturating_sub(ADAPTIVE_MARGIN));
                candidates.push(Ok(PlannedCandidate {
                    index,
                    caps: CandidateCaps::Exact(caps),
                    realized_max_utilization: max_utilization,
                    floorplan,
                }));
            }
            // A tighter cap cannot repair an infeasible placement, but
            // another placement may route or account for pipelines differently.
            Err(PlanError::Ilp(error)) if error.rejects_placement() => {
                candidates.push(Err(rejected));
                break;
            }
            Err(PlanError::Pipeline(
                PipelineError::Route(RouteError::Infeasible(_))
                | PipelineError::RealizedCapacity { .. },
            )) => candidates.push(Err(rejected)),
            Err(source) => {
                return Err(DseError::Plan {
                    logic_utilization_cap: caps.logic_utilization_cap,
                    source,
                });
            }
        }
        cap = next;
    }
    Ok(candidates)
}

/// Return the largest realized resource fraction over every slot and resource.
///
/// `device` must be the model named by `floorplan.device`.
///
/// # Errors
///
/// Returns [`DseError::InvalidFloorplan`] on a mismatched device, a missing
/// slot, or resource usage above device capacity.
pub fn maximum_realized_utilization(
    floorplan: &FloorplanResult,
    device: &Device,
) -> Result<f64, DseError> {
    realized_utilization(floorplan, device, 0).map(|(maximum, _)| maximum)
}

// Report the largest fraction and compute the binding logic cap directly
// on the sweep grid. Rounding a reported ratio back to units can skip a cap.
fn realized_utilization(
    floorplan: &FloorplanResult,
    device: &Device,
    block_margin: u32,
) -> Result<(f64, u32), DseError> {
    if floorplan.device != device.key {
        return Err(DseError::InvalidFloorplan(format!(
            "floorplan device `{}` does not match utilization device `{}`",
            floorplan.device, device.key
        )));
    }
    let mut maximum = 0.0_f64;
    let mut binding = 0;
    for (&(x, y), usage) in &floorplan.slot_usage {
        let region = Coor::slot(x, y);
        let slot = device.slot(x, y).ok_or_else(|| {
            DseError::InvalidFloorplan(format!(
                "usage key `{region}` is outside device `{}`",
                device.key
            ))
        })?;
        for resource in device.placement_resources() {
            let used = resource.amount(usage);
            if used == 0 {
                continue;
            }
            // Distinct u64 counts may round to the same reported ratio.
            let available = resource.amount(&slot.area);
            if used > available {
                return Err(DseError::InvalidFloorplan(format!(
                    "{region} uses {used} {}, exceeding its capacity of {available}",
                    resource.name()
                )));
            }
            maximum = maximum.max(used.as_f64() / available.as_f64());
            let units = u128::from(used) * u128::from(CAP_SCALE) / u128::from(available);
            let units = u32::try_from(units).expect("usage is at most CAP_SCALE");
            let margin = if resource.is_logic() { 0 } else { block_margin };
            binding = binding.max(units.saturating_sub(margin));
        }
    }
    Ok((maximum, binding))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::device::select_device;
    use crate::partition::ilp::IlpError;
    use crate::solver::LpStatus;
    use tapa_ir::Area;

    fn options(min: f64, max: f64, step: f64) -> ValidatedOptions {
        ValidatedOptions::try_from(DseOptions { min, max, step }).expect("valid options")
    }

    #[test]
    fn options_reject_invalid_bounds_and_unrepresentable_steps() {
        let defaults = DseOptions::default();
        for min in [0.0, -0.1, 1.01, f64::NAN, f64::INFINITY] {
            assert!(matches!(
                DseOptions { min, ..defaults }.validate(),
                Err(DseError::InvalidOptions(_))
            ));
        }
        for options in [
            DseOptions {
                min: 0.8,
                max: 0.7,
                ..defaults
            },
            DseOptions {
                step: 1e-10,
                ..defaults
            },
        ] {
            assert!(matches!(
                options.validate(),
                Err(DseError::InvalidOptions(_))
            ));
        }
    }

    // Scale the fixture so each LUT and DSP represents one percent. Exercise
    // the same utilization and candidate accounting as a real solver result.
    fn sweep(
        options: ValidatedOptions,
        strategy: PartitionStrategy,
        mut attempt: impl FnMut(f64) -> Result<FloorplanResult, PlanError>,
    ) -> Result<Vec<DseCandidate>, DseError> {
        let mut device = select_device("u280", None).unwrap().clone();
        for slot in &mut device.slots {
            slot.area.lut = 100;
            slot.area.dsp = 100;
        }
        sweep_with(options, &device, strategy, |caps| {
            attempt(caps.logic_utilization_cap)
        })
    }

    fn placement(x: u32, lut: u64, dsp: u64) -> FloorplanResult {
        FloorplanResult {
            device: "u280".to_string(),
            grid: (2, 3),
            regions: BTreeMap::from([("task".to_string(), Coor::slot(x, 0))]),
            routes: Vec::new(),
            slot_usage: BTreeMap::from([(
                (x, 0),
                Area {
                    lut,
                    dsp,
                    ..Area::default()
                },
            )]),
        }
    }

    #[test]
    fn realized_utilization_uses_the_most_constrained_resource() {
        let mut floorplan = placement(0, 110_400, 0);
        floorplan.slot_usage.get_mut(&(0, 0)).unwrap().ff = 110_400;
        let device = select_device(&floorplan.device, None).unwrap();
        let realized = maximum_realized_utilization(&floorplan, device).unwrap();
        assert!((realized - 0.5).abs() < f64::EPSILON);
    }

    fn route_rejection() -> PlanError {
        PlanError::Pipeline(PipelineError::Route(RouteError::Infeasible(String::new())))
    }

    #[test]
    fn candidate_metadata_distinguishes_logic_and_block_caps() {
        let candidates = sweep(
            options(0.85, 0.9, 0.05),
            PartitionStrategy::MultiLevel,
            |cap| {
                if cap > 0.85 {
                    Ok(placement(0, 86, 75))
                } else {
                    Err(route_rejection())
                }
            },
        )
        .unwrap();
        let [Ok(planned), Err(rejected)] = &candidates[..] else {
            panic!("expected a feasible candidate followed by a rejection");
        };
        assert_eq!((planned.index, rejected.index), (0, 1));
        assert_eq!(
            planned.realized_max_utilization.to_bits(),
            0.86_f64.to_bits()
        );
        assert_eq!(
            planned.caps,
            CandidateCaps::Exact(ExactDseResourceCaps {
                logic_utilization_cap: 0.9,
                effective_block_utilization_cap: 1.0,
                multilevel_block_margin_applied: true,
            })
        );
        assert_eq!(
            rejected.caps,
            ExactDseResourceCaps {
                logic_utilization_cap: 0.85,
                effective_block_utilization_cap: 0.95,
                multilevel_block_margin_applied: true,
            }
        );

        let caps_at = |cap, strategy| {
            let range = options(cap, cap, 0.05);
            let candidates = sweep(range, strategy, |_| Err(route_rejection())).expect("sweep");
            candidates[0].as_ref().unwrap_err().caps
        };
        let flat_caps = caps_at(0.9, PartitionStrategy::Flat);
        assert_eq!(
            flat_caps.effective_block_utilization_cap.to_bits(),
            0.9_f64.to_bits(),
            "flat candidates must use one cap for every resource",
        );
        assert!(!flat_caps.multilevel_block_margin_applied);

        let quantized_caps = caps_at(0.57, PartitionStrategy::MultiLevel);
        assert_eq!(
            quantized_caps.effective_block_utilization_cap.to_bits(),
            0.67_f64.to_bits(),
            "the block margin must remain on the fixed-point DSE cap grid",
        );
    }

    #[test]
    fn sweep_is_descending_without_accumulated_float_drift() {
        let mut called = Vec::new();
        let candidates = sweep(options(0.6, 0.9, 0.1), PartitionStrategy::Flat, |cap| {
            called.push(cap);
            Err(route_rejection())
        })
        .expect("sweep");
        assert_eq!(called, vec![0.9, 0.8, 0.7, 0.6]);
        assert_eq!(
            candidates
                .iter()
                .map(|candidate| candidate.as_ref().unwrap_err().caps.logic_utilization_cap)
                .collect::<Vec<_>>(),
            called
        );
    }

    #[test]
    fn realized_utilization_skips_loose_caps_only_when_useful() {
        for (step, used, expected) in [(0.05, 72, &[0.9, 0.71][..]), (0.10, 89, &[0.9, 0.8, 0.7])] {
            let mut called = Vec::new();
            sweep(options(0.7, 0.9, step), PartitionStrategy::Flat, |cap| {
                called.push(cap);
                if called.len() == 1 {
                    Ok(placement(0, used, 0))
                } else {
                    Err(route_rejection())
                }
            })
            .unwrap();
            assert_eq!(called, expected);
        }
    }

    #[test]
    fn tighter_cap_can_reroute_the_same_placement() {
        use crate::device::model::test_grid;
        use crate::graph::fixtures::{logic_area, stream_graph};
        use crate::plan::PreparedPlan;

        // Pin the endpoints two rows apart. The 88 Body registers fit
        // in the middle slot at 90%. At 85% the same FIFO must go around it.
        let mut device = test_grid("detour", 3, 2);
        for slot in &mut device.slots {
            slot.area = logic_area(10_000, 10_000);
            if (slot.x, slot.y) == (0, 1) {
                slot.area.ff = 100;
            }
        }
        let mut graph = stream_graph([("q".into(), 85)], 2, Area::default(), Area::default());
        let endpoints = device.slots.iter_mut().filter(|s| s.x == 0 && s.y != 1);
        for (vertex, slot) in graph.vertices.iter_mut().zip(endpoints) {
            vertex.required_tag = Some(vertex.name.clone());
            slot.tags.insert(vertex.name.clone(), None);
        }
        let opts = PlanOptions {
            partition_strategy: PartitionStrategy::Flat,
            scheme: tapa_ir::PipelineScheme::Single,
            ..PlanOptions::default()
        };
        let plan = PreparedPlan::new(&device, graph, opts);
        let solver = CbcSolver::new();
        let candidates = sweep_with(options(0.85, 0.9, 0.05), &device, plan.strategy(), |caps| {
            plan.exact(caps, &solver)
        })
        .unwrap();
        assert!(matches!(&candidates[..], [
            Ok(PlannedCandidate { floorplan: a, .. }),
            Ok(PlannedCandidate { floorplan: b, .. }),
        ] if a.regions == b.regions && a.routes != b.routes));
    }

    #[test]
    fn multilevel_block_usage_adapts_in_the_logic_cap_domain() {
        // The 89% block load binds at 79% logic only for multilevel
        // placement. Both sweeps then take one further percentage point.
        for (strategy, step, next) in [
            (PartitionStrategy::MultiLevel, 0.05, 0.78),
            (PartitionStrategy::Flat, 0.01, 0.88),
        ] {
            let mut called = Vec::new();
            let candidates = sweep(options(0.55, 0.9, step), strategy, |cap| {
                called.push(cap);
                Ok(if called.len() == 1 {
                    placement(0, 40, 89)
                } else {
                    placement(1, 55, 0)
                })
            })
            .expect("sweep");
            assert_eq!(called, vec![0.9, next], "{strategy:?}");
            assert_eq!(candidates.len(), 2);
        }
    }

    #[test]
    fn retryable_rejections_are_recorded_and_callback_errors_abort() {
        let mut call = 0;
        let result = sweep(options(0.6, 0.8, 0.1), PartitionStrategy::Flat, |_| {
            call += 1;
            if call == 3 {
                return Err(PlanError::Ilp(IlpError::NoIncumbent(LpStatus::NotSolved)));
            }
            Err(route_rejection())
        });
        assert!(matches!(
            result,
            Err(DseError::Plan {
                logic_utilization_cap: 0.6,
                source: PlanError::Ilp(IlpError::NoIncumbent(LpStatus::NotSolved)),
            })
        ));
        assert_eq!(call, 3);
    }

    #[test]
    fn terminal_rejection_stops_after_recording_the_proof() {
        let mut call = 0;
        let candidates = sweep(options(0.5, 0.8, 0.1), PartitionStrategy::Flat, |_| {
            call += 1;
            Err(PlanError::Ilp(IlpError::NoCandidates {
                vertex: "task".to_string(),
            }))
        })
        .expect("sweep");
        assert_eq!(call, 1);
        assert!(matches!(&candidates[..], [Err(_)]));
    }

    #[test]
    fn rejection_classification_distinguishes_monotone_placement_failures() {
        let reject_once = |failure| {
            let mut first = Some(failure);
            sweep(options(0.6, 0.7, 0.1), PartitionStrategy::Flat, |_| {
                first.take().map_or_else(|| Ok(placement(0, 55, 0)), Err)
            })
        };
        for failure in [
            IlpError::Infeasible {
                limit: 0.7,
                demand: "the design needs 1 LUT against 0 available at that limit".to_string(),
            },
            IlpError::NoCandidates {
                vertex: "task".to_string(),
            },
        ] {
            let candidates = reject_once(PlanError::Ilp(failure)).expect("placement rejection");
            assert!(matches!(&candidates[..], [Err(_)]));
        }
        for failure in [
            route_rejection(),
            PlanError::Pipeline(PipelineError::RealizedCapacity {
                region: "slot".to_string(),
                resource: "LUT",
                used: 11,
                limit: 10,
            }),
        ] {
            let candidates = reject_once(failure).expect("pipeline rejection");
            assert!(matches!(&candidates[..], [Err(_), Ok(_)]));
        }
        for failure in [
            PlanError::Ilp(IlpError::NoIncumbent(LpStatus::NotSolved)),
            PlanError::Pipeline(PipelineError::Route(RouteError::NoIncumbent(
                LpStatus::NotSolved,
            ))),
        ] {
            let expected = failure.to_string();
            assert!(matches!(reject_once(failure),
                Err(DseError::Plan { logic_utilization_cap: 0.7, source })
                    if source.to_string() == expected
            ));
        }
    }

    #[test]
    fn realized_utilization_uses_every_slot_and_resource() {
        let mut device = select_device("u280", None).expect("u280").clone();
        let slot = &device.slots[0];
        let key = (slot.x, slot.y);
        let mut floorplan = FloorplanResult {
            device: device.key.clone(),
            grid: (device.cols, device.rows),
            regions: BTreeMap::new(),
            routes: Vec::new(),
            slot_usage: BTreeMap::from([(
                key,
                Area {
                    lut: slot.area.lut * 41 / 80,
                    ff: slot.area.ff / 4,
                    bram_18k: 0,
                    dsp: slot.area.dsp * 3 / 5,
                    uram: 0,
                },
            )]),
        };

        // The DSPs peak at 60%. With the block margin, 41/80 of the
        // LUTs binds instead. In floating point 0.5125 * CAP_SCALE
        // rounds just below 512,500,000.
        let (maximum, binding) =
            realized_utilization(&floorplan, &device, BLOCK_MARGIN).expect("valid usage");
        assert_eq!(maximum.to_bits(), 0.6_f64.to_bits());
        assert_eq!(binding, 512_500_000);
        assert_eq!(
            maximum_realized_utilization(&floorplan, &device)
                .expect("valid usage")
                .to_bits(),
            maximum.to_bits(),
        );

        let wrong_device = select_device("u250", None).expect("u250");
        maximum_realized_utilization(&floorplan, wrong_device)
            .expect_err("mismatched device must fail");

        // The two largest counts round to the same f64.
        for capacity in [0, u64::MAX - 1] {
            device.slots[0].area.lut = capacity;
            floorplan.slot_usage.get_mut(&key).expect("placed slot").lut = capacity + 1;
            assert!(matches!(maximum_realized_utilization(&floorplan, &device),
                Err(DseError::InvalidFloorplan(reason)) if reason.contains("LUT")));
        }
    }
}
