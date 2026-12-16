//! Deterministic utilization-cap exploration around the exact-cap planner.

use tapa_ir::{FloorplanResult, WorkState};

use crate::device::model::{Coor, Device};
use crate::partition::ilp::IlpError;
use crate::pipeline::plan::PipelineError;
use crate::plan::{PreparedPlan, EXACT_DSE_CAP_SCALE, MULTILEVEL_BLOCK_RESOURCE_MARGIN_UNITS};
use crate::route::ilp::RouteError;
use crate::solver::CbcSolver;
use crate::ExactInt;
use crate::{ExactDseResourceCaps, PartitionStrategy, PlanError, PlanInputs, PlanOptions};

const ADAPTIVE_MARGIN: u32 = EXACT_DSE_CAP_SCALE / 100;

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

/// One attempted utilization cap, in descending attempt order.
#[derive(Debug, Clone, PartialEq)]
pub enum DseCandidate {
    /// A unique placement was found at this exact cap.
    Feasible {
        /// The exact per-resource limits this attempt was held to.
        caps: ExactDseResourceCaps,
        /// Largest realized resource fraction over every slot and resource.
        max_utilization: f64,
        /// Complete placement, routing, and pipeline plan.
        floorplan: FloorplanResult,
    },
    /// The exact-cap problem was proven infeasible or exceeded its resource cap.
    Infeasible {
        /// The exact per-resource limits this attempt was held to.
        caps: ExactDseResourceCaps,
    },
}

impl DseCandidate {
    /// The exact limits this attempt was planned under.
    #[must_use]
    pub fn caps(&self) -> ExactDseResourceCaps {
        match self {
            Self::Feasible { caps, .. } | Self::Infeasible { caps } => *caps,
        }
    }
}

/// Why design-space exploration could not complete its sweep.
#[derive(Debug, thiserror::Error)]
pub enum DseError {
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

/// Explore exact utilization caps from `options.max` toward `options.min`.
///
/// Rejected attempts remain in the returned sequence. Proven placement
/// infeasibility terminates the descending sweep, while post-placement routing
/// and pipeline-capacity rejections continue because a tighter cap may change
/// the placement. Solver timeouts, missing incumbents, malformed results, and
/// other planning errors abort the sweep. Repeated region assignments are
/// omitted while exploration continues toward a cap that may force a new
/// placement.
pub fn explore(
    state: &WorkState,
    plan_options: &PlanOptions,
    inputs: &PlanInputs,
    options: &DseOptions,
) -> Result<Vec<DseCandidate>, DseError> {
    explore_with_stream_widths(state, plan_options, inputs, options, &|_| None)
}

/// Like [`explore`] with physical stream widths shared across the sweep.
pub fn explore_with_stream_widths(
    state: &WorkState,
    plan_options: &PlanOptions,
    inputs: &PlanInputs,
    options: &DseOptions,
    width: &crate::StreamDataWidth<'_>,
) -> Result<Vec<DseCandidate>, DseError> {
    let options = ValidatedOptions::try_from(*options)?;
    let initial = PlanOptions {
        usage_limit: cap_value(options.max),
        ..*plan_options
    };
    let plan =
        PreparedPlan::new(state, initial, inputs, width).map_err(|source| DseError::Plan {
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
    let units = (value * f64::from(EXACT_DSE_CAP_SCALE)).round() as u32;
    if units == 0 {
        return Err(DseError::InvalidOptions(format!(
            "{name} is below the supported utilization resolution of {}",
            1.0 / f64::from(EXACT_DSE_CAP_SCALE)
        )));
    }
    Ok(units)
}

fn cap_value(units: u32) -> f64 {
    f64::from(units) / f64::from(EXACT_DSE_CAP_SCALE)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RejectionKind {
    /// Placement itself is infeasible, so every tighter cap is redundant.
    Terminal,
    /// A tighter placement may route or account for pipelines differently.
    Retryable,
}

fn sweep_with(
    options: ValidatedOptions,
    device: &Device,
    strategy: PartitionStrategy,
    mut attempt: impl FnMut(ExactDseResourceCaps) -> Result<FloorplanResult, PlanError>,
) -> Result<Vec<DseCandidate>, DseError> {
    let mut cap = options.max;
    let mut candidates = Vec::new();
    while cap >= options.min {
        let caps = ExactDseResourceCaps::for_strategy(cap_value(cap), strategy);
        let mut next = cap.saturating_sub(options.step);
        match attempt(caps) {
            Ok(floorplan) => {
                let usage = realized_utilization(&floorplan, device)?;
                // Even a repeated placement may route differently and must
                // contribute its realized usage to the next cap.
                next = next.min(
                    usage
                        .binding_logic_cap_units(caps)
                        .saturating_sub(ADAPTIVE_MARGIN),
                );
                if !candidates.iter().any(|candidate| {
                    matches!(
                        candidate, DseCandidate::Feasible { floorplan: prior, .. }
                            if prior.regions == floorplan.regions
                    )
                }) {
                    candidates.push(DseCandidate::Feasible {
                        caps,
                        max_utilization: usage.maximum(),
                        floorplan,
                    });
                }
            }
            Err(source) => {
                let Some(kind) = rejection_kind(&source) else {
                    return Err(DseError::Plan {
                        logic_utilization_cap: caps.logic_utilization_cap,
                        source,
                    });
                };
                candidates.push(DseCandidate::Infeasible { caps });
                if kind == RejectionKind::Terminal {
                    break;
                }
            }
        }
        cap = next;
    }
    Ok(candidates)
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "realized utilization is bounded and conservatively floored onto the cap grid"
)]
fn utilization_units(utilization: f64) -> u32 {
    debug_assert!(
        utilization.is_finite() && (0.0..=1.0).contains(&utilization),
        "realized utilization must be a finite fraction"
    );
    (utilization.clamp(0.0, 1.0) * f64::from(EXACT_DSE_CAP_SCALE)).floor() as u32
}

fn rejection_kind(error: &PlanError) -> Option<RejectionKind> {
    match error {
        PlanError::Ilp(IlpError::Infeasible { .. } | IlpError::NoCandidates { .. }) => {
            Some(RejectionKind::Terminal)
        }
        PlanError::Pipeline(
            PipelineError::Route(RouteError::Infeasible(_))
            | PipelineError::RealizedCapacity { .. },
        ) => Some(RejectionKind::Retryable),
        PlanError::Options(_)
        | PlanError::NoPartNum
        | PlanError::Device(_)
        | PlanError::Transform(_)
        | PlanError::Graph(_)
        | PlanError::Ilp(_)
        | PlanError::Pipeline(_)
        | PlanError::BankTag { .. }
        | PlanError::PlatformRequired { .. }
        | PlanError::PlatformMismatch { .. }
        | PlanError::ControlTag { .. } => None,
    }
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
    realized_utilization(floorplan, device).map(RealizedUtilization::maximum)
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct RealizedUtilization {
    logic: f64,
    block: f64,
}

impl RealizedUtilization {
    fn maximum(self) -> f64 {
        self.logic.max(self.block)
    }

    fn binding_logic_cap_units(self, caps: ExactDseResourceCaps) -> u32 {
        let block_margin = if caps.multilevel_block_margin_applied {
            MULTILEVEL_BLOCK_RESOURCE_MARGIN_UNITS
        } else {
            0
        };
        utilization_units(self.logic)
            .max(utilization_units(self.block).saturating_sub(block_margin))
    }
}

fn realized_utilization(
    floorplan: &FloorplanResult,
    device: &Device,
) -> Result<RealizedUtilization, DseError> {
    if floorplan.device != device.key {
        return Err(DseError::InvalidFloorplan(format!(
            "floorplan device `{}` does not match utilization device `{}`",
            floorplan.device, device.key
        )));
    }
    let mut utilization = RealizedUtilization::default();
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
            let ratio = resource_ratio(used, available);
            let group = if resource.is_logic() {
                &mut utilization.logic
            } else {
                &mut utilization.block
            };
            *group = group.max(ratio);
        }
    }
    Ok(utilization)
}

fn resource_ratio(used: u64, available: u64) -> f64 {
    used.as_f64() / available.as_f64()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::device::select::select_device;
    use crate::solver::LpStatus;
    use tapa_ir::Area;

    fn options(min: f64, max: f64, step: f64) -> ValidatedOptions {
        ValidatedOptions::try_from(DseOptions { min, max, step }).expect("valid options")
    }

    #[test]
    fn options_reject_invalid_bounds_and_unrepresentable_steps() {
        for value in [0.0, -0.1, 1.01, f64::NAN, f64::INFINITY] {
            assert!(matches!(
                DseOptions {
                    min: value,
                    ..DseOptions::default()
                }
                .validate(),
                Err(DseError::InvalidOptions(_))
            ));
        }
        assert!(matches!(
            DseOptions {
                min: 0.8,
                max: 0.7,
                step: 0.1,
            }
            .validate(),
            Err(DseError::InvalidOptions(_))
        ));
        assert!(matches!(
            DseOptions {
                step: 0.000_000_000_1,
                ..DseOptions::default()
            }
            .validate(),
            Err(DseError::InvalidOptions(_))
        ));
    }

    // Scale the fixture so each LUT and DSP represents one percent. Exercise
    // the same utilization and candidate accounting as a real solver result.
    fn sweep(
        options: ValidatedOptions,
        strategy: PartitionStrategy,
        mut attempt: impl FnMut(f64) -> Result<FloorplanResult, PlanError>,
    ) -> Result<Vec<DseCandidate>, DseError> {
        let mut device = select_device("u280").unwrap();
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
        assert!(matches!(
            candidates[0],
            DseCandidate::Feasible {
                caps: ExactDseResourceCaps {
                    logic_utilization_cap: 0.9,
                    effective_block_utilization_cap: 1.0,
                    multilevel_block_margin_applied: true,
                },
                max_utilization: 0.86,
                ..
            }
        ));
        assert!(matches!(
            candidates[1],
            DseCandidate::Infeasible {
                caps: ExactDseResourceCaps {
                    logic_utilization_cap: 0.85,
                    effective_block_utilization_cap: 0.95,
                    multilevel_block_margin_applied: true,
                },
            }
        ));

        let flat_caps = ExactDseResourceCaps::for_strategy(0.9, PartitionStrategy::Flat);
        assert_eq!(
            flat_caps.effective_block_utilization_cap.to_bits(),
            0.9_f64.to_bits(),
            "flat candidates must use one cap for every resource",
        );
        assert!(!flat_caps.multilevel_block_margin_applied);

        let quantized_caps =
            ExactDseResourceCaps::for_strategy(0.57, PartitionStrategy::MultiLevel);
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
                .map(|candidate| candidate.caps().logic_utilization_cap)
                .collect::<Vec<_>>(),
            called
        );
        assert!(candidates
            .iter()
            .all(|c| matches!(c, DseCandidate::Infeasible { .. })));
    }

    #[test]
    fn realized_utilization_skips_loose_caps_only_when_useful() {
        let mut called = Vec::new();
        let candidates = sweep(options(0.71, 0.9, 0.05), PartitionStrategy::Flat, |cap| {
            called.push(cap);
            Ok(placement(0, 72, 0))
        })
        .expect("sweep");
        assert_eq!(called, vec![0.9, 0.71]);
        assert_eq!(candidates.len(), 1, "the duplicate is not returned");

        let mut called = Vec::new();
        sweep(options(0.7, 0.9, 0.1), PartitionStrategy::Flat, |cap| {
            called.push(cap);
            Ok(placement(0, 89, 0))
        })
        .expect("sweep");
        assert_eq!(called, vec![0.9, 0.8, 0.7]);
    }

    #[test]
    fn duplicate_placement_is_omitted_without_ending_the_sweep() {
        let mut called = Vec::new();
        let candidates = sweep(options(0.75, 0.9, 0.05), PartitionStrategy::Flat, |cap| {
            called.push(cap);
            Ok(match called.len() {
                1 => placement(0, 86, 0),
                2 => placement(0, 81, 0),
                _ => placement(1, 75, 0),
            })
        })
        .expect("sweep");
        assert_eq!(called, vec![0.9, 0.85, 0.8]);
        assert!(matches!(&candidates[..], [
            DseCandidate::Feasible { max_utilization: 0.86, floorplan: first, .. },
            DseCandidate::Feasible { max_utilization: 0.75, floorplan: third, .. },
        ] if *first == placement(0,86,0) && *third == placement(1,75,0)));
    }

    #[test]
    fn multilevel_block_usage_adapts_in_the_logic_cap_domain() {
        let caps = ExactDseResourceCaps::for_strategy(0.9, PartitionStrategy::MultiLevel);
        let block_bound = RealizedUtilization {
            logic: 0.4,
            block: 0.89,
        };
        assert_eq!(
            block_bound.binding_logic_cap_units(caps),
            utilization_units(0.79),
        );

        let flat_caps = ExactDseResourceCaps::for_strategy(0.9, PartitionStrategy::Flat);
        assert_eq!(
            block_bound.binding_logic_cap_units(flat_caps),
            utilization_units(0.89),
        );

        let mut called = Vec::new();
        let candidates = sweep(
            options(0.55, 0.9, 0.05),
            PartitionStrategy::MultiLevel,
            |cap| {
                called.push(cap);
                Ok(if called.len() == 1 {
                    placement(0, 40, 89)
                } else {
                    placement(1, 55, 0)
                })
            },
        )
        .expect("sweep");
        assert_eq!(called, vec![0.9, 0.78]);
        assert_eq!(candidates.len(), 2);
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
        assert!(matches!(&candidates[..], [DseCandidate::Infeasible { .. }]));
    }

    #[test]
    fn rejection_classification_distinguishes_monotone_placement_failures() {
        assert_eq!(
            rejection_kind(&PlanError::Ilp(IlpError::Infeasible {
                limit: 0.7,
                demand: "the design needs 1 LUT against 0 available at that limit".to_string(),
            })),
            Some(RejectionKind::Terminal)
        );
        assert_eq!(
            rejection_kind(&PlanError::Ilp(IlpError::NoCandidates {
                vertex: "task".to_string()
            })),
            Some(RejectionKind::Terminal)
        );
        assert_eq!(
            rejection_kind(&PlanError::Pipeline(PipelineError::Route(
                RouteError::Infeasible(String::new())
            ))),
            Some(RejectionKind::Retryable)
        );
        assert_eq!(
            rejection_kind(&PlanError::Pipeline(PipelineError::RealizedCapacity {
                region: "slot".to_string(),
                resource: "LUT",
                used: 11,
                limit: 10,
            })),
            Some(RejectionKind::Retryable)
        );
        assert_eq!(
            rejection_kind(&PlanError::Ilp(IlpError::NoIncumbent(LpStatus::NotSolved))),
            None
        );
        assert_eq!(
            rejection_kind(&PlanError::Pipeline(PipelineError::Route(
                RouteError::NoIncumbent(LpStatus::NotSolved)
            ))),
            None
        );
    }

    #[test]
    fn realized_utilization_uses_every_slot_and_resource() {
        let mut device = select_device("u280").expect("u280");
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
                    lut: slot.area.lut / 2,
                    ff: slot.area.ff / 4,
                    bram_18k: 0,
                    dsp: slot.area.dsp * 89 / 100,
                    uram: 0,
                },
            )]),
        };

        let utilization = realized_utilization(&floorplan, &device).expect("valid usage");
        assert!((utilization.logic - 0.5).abs() < f64::EPSILON);
        assert_eq!(
            utilization.block.to_bits(),
            resource_ratio(slot.area.dsp * 89 / 100, slot.area.dsp).to_bits(),
        );
        assert_eq!(
            maximum_realized_utilization(&floorplan, &device)
                .expect("valid usage")
                .to_bits(),
            utilization.maximum().to_bits(),
        );

        let wrong_device = select_device("u250").expect("u250");
        maximum_realized_utilization(&floorplan, &wrong_device)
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
