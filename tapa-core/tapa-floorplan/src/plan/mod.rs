//! Plan orchestration: prepare the device/graph inputs, drive the placement
//! solver with the retry/exact-cap policy, and finish with routing,
//! pipelining, and slot-usage realization.

pub mod options;

pub mod fingerprint;

pub use options::{PlanOptions, PlanOptionsError};

use std::path::Path;
use std::time::Duration;

use tapa_ir::transforms::{flatten_with_origins, FlatProjection};
use tapa_ir::{FloorplanResult, WorkState};

use crate::device::model::Device;
use crate::device::select::select_device;
use crate::error::{PlanError, RenderXdcError};
use crate::graph::{ControlInterface, FloorGraph, MemoryInterface};
use crate::partition::ilp::{
    floorplan_with_exact_resource_caps, floorplan_with_strategy, resolve_strategy, MAX_USAGE_LIMIT,
};
use crate::partition::PartitionStrategy;
use crate::pipeline::plan::route_assignment;
use crate::solver::{CbcSolver, SolveOpts, Solver};
use crate::xdc;

pub const EXACT_DSE_CAP_SCALE: u32 = 1_000_000_000;
pub const MULTILEVEL_BLOCK_RESOURCE_MARGIN_UNITS: u32 = EXACT_DSE_CAP_SCALE / 10;

/// Effective resource limits for one exact DSE candidate.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ExactDseResourceCaps {
    pub logic_utilization_cap: f64,
    pub effective_block_utilization_cap: f64,
    pub multilevel_block_margin_applied: bool,
}

impl ExactDseResourceCaps {
    fn uniform(cap: f64) -> Self {
        Self {
            logic_utilization_cap: cap,
            effective_block_utilization_cap: cap,
            multilevel_block_margin_applied: false,
        }
    }

    pub(crate) fn for_strategy(cap: f64, strategy: PartitionStrategy) -> Self {
        if strategy != PartitionStrategy::MultiLevel {
            return Self::uniform(cap);
        }
        let scale = f64::from(EXACT_DSE_CAP_SCALE);
        let margin = f64::from(MULTILEVEL_BLOCK_RESOURCE_MARGIN_UNITS) / scale;
        Self {
            logic_utilization_cap: cap,
            effective_block_utilization_cap: ((cap + margin).min(1.0) * scale).round() / scale,
            multilevel_block_margin_applied: true,
        }
    }
}

/// Transient inputs derived from generated RTL and link configuration.
///
/// They affect the ordinary placement/routing graph for this solve but are not
/// persisted as another design graph.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlanInputs<'a> {
    pub memory: Vec<MemoryInterface>,
    /// Enable the transient distributed-control topology for this solve.
    pub control: Option<ControlInterface>,
    /// Shared flat datapath and original occurrence references, when the
    /// caller already derived them from the work state's authoritative graph.
    pub projection: Option<&'a FlatProjection>,
}

/// Plan with transient RTL/connectivity-derived external-interface inputs.
pub fn plan_with_inputs(
    state: &WorkState,
    options: &PlanOptions,
    inputs: &PlanInputs,
) -> Result<FloorplanResult, PlanError> {
    let solver = CbcSolver::new();
    PreparedPlan::new(state, *options, inputs)?.solve(&solver, &solver)
}

/// A pass-through [`Solver`](Solver) that counts invocations, so
/// a plan can report how many times it paid `max_seconds`.
struct CountingSolver<'a> {
    inner: &'a dyn Solver,
    calls: std::cell::Cell<usize>,
}

impl<'a> CountingSolver<'a> {
    fn new(inner: &'a dyn Solver) -> Self {
        Self {
            inner,
            calls: std::cell::Cell::new(0),
        }
    }

    fn count(&self) -> usize {
        self.calls.get()
    }
}

impl Solver for CountingSolver<'_> {
    fn solve(
        &self,
        model: &crate::solver::LpModel,
        opts: &SolveOpts,
    ) -> Result<crate::solver::LpSolution, crate::solver::SolverError> {
        self.calls.set(self.calls.get() + 1);
        self.inner.solve(model, opts)
    }
}

/// Immutable inputs shared by placement and routing across all caps.
pub struct PreparedPlan {
    pub device: Device,
    graph: FloorGraph,
    options: PlanOptions,
    solve_opts: SolveOpts,
}

impl PreparedPlan {
    pub fn new(
        state: &WorkState,
        mut options: PlanOptions,
        inputs: &PlanInputs,
    ) -> Result<Self, PlanError> {
        options.validate()?;
        let (device, graph) = prepare_plan(state, inputs)?;
        options.partition_strategy = resolve_strategy(&graph, &device, options.partition_strategy);
        let solve_opts = SolveOpts {
            time_limit: Some(Duration::from_secs(options.max_seconds)),
            threads: Some(options.threads),
            mip_gap_abs: None,
        };
        Ok(Self {
            device,
            graph,
            options,
            solve_opts,
        })
    }

    pub fn strategy(&self) -> PartitionStrategy {
        self.options.partition_strategy
    }

    // Fingerprint instrumentation records the two phases separately.
    fn solve(
        &self,
        placement: &dyn Solver,
        routing: &dyn Solver,
    ) -> Result<FloorplanResult, PlanError> {
        let base = self.options.usage_limit;
        let ceiling = self
            .device
            .usage_ceiling
            .unwrap_or_else(|| base.max(MAX_USAGE_LIMIT));
        log::info!(
            "floorplanning {} vertices on {} with usage limit {base:.2} (ceiling {ceiling:.2}), strategy {:?}",
            self.graph.vertices().len(), self.device.key, self.strategy(),
        );
        // The time limit applies to each invocation, including retries.
        let placement = CountingSolver::new(placement);
        let routing = CountingSolver::new(routing);
        let result = floorplan_with_strategy(
            &self.graph,
            &self.device,
            base,
            ceiling,
            self.strategy(),
            &placement,
            &self.solve_opts,
        )
        .map_err(PlanError::from)
        .and_then(|assignment| {
            // A relaxed placement can absorb pipeline resources up to the
            // retry ceiling, including when its first cap was feasible.
            self.finish(&routing, assignment, ExactDseResourceCaps::uniform(ceiling))
        });
        log::info!(
            "floorplan issued {} placement and {} routing solves, each capped at {}s",
            placement.count(),
            routing.count(),
            self.options.max_seconds,
        );
        result
    }

    pub fn exact(
        &self,
        caps: ExactDseResourceCaps,
        solver: &dyn Solver,
    ) -> Result<FloorplanResult, PlanError> {
        log::info!(
            "floorplanning {} vertices on {} at exact usage limit {:.2} (block cap {:.2}), strategy {:?}",
            self.graph.vertices().len(), self.device.key, caps.logic_utilization_cap,
            caps.effective_block_utilization_cap, self.strategy(),
        );
        let assignment = floorplan_with_exact_resource_caps(
            &self.graph,
            &self.device,
            caps.logic_utilization_cap,
            caps.effective_block_utilization_cap,
            self.strategy(),
            solver,
            &self.solve_opts,
        )?;
        self.finish(solver, assignment, caps)
    }

    fn finish(
        &self,
        solver: &dyn Solver,
        mut assignment: crate::partition::Assignment,
        realized_caps: ExactDseResourceCaps,
    ) -> Result<FloorplanResult, PlanError> {
        let graph = &self.graph;
        let device = &self.device;
        let routes = route_assignment(
            graph,
            &mut assignment,
            device,
            self.options.scheme,
            realized_caps,
            solver,
            &self.solve_opts,
        )?;
        let regions = graph.materialize_regions(&assignment.regions)?;

        Ok(FloorplanResult {
            device: device.key.clone(),
            grid: (device.cols, device.rows),
            regions,
            routes,
            slot_usage: assignment.slot_usage,
        })
    }
}

/// The table for the synthesized part, refined to a SLASH shell when the
/// platform names one (`slash_v80_service` → `service`). Other platforms
/// leave the part-only default: the service shell on V80.
fn device_for_state(state: &WorkState) -> Result<Device, PlanError> {
    let part = state.flow.part_num.as_deref().ok_or(PlanError::NoPartNum)?;
    let shell = state
        .flow
        .platform
        .as_deref()
        .filter(|platform| platform.starts_with("slash_"))
        .map(|platform| platform.strip_prefix("slash_v80_").unwrap_or(platform));
    Ok(crate::device::select_device_with_shell(part, shell)?)
}

fn prepare_plan(state: &WorkState, inputs: &PlanInputs) -> Result<(Device, FloorGraph), PlanError> {
    let device = device_for_state(state)?;
    validate_platform(state, &device, !inputs.memory.is_empty())?;
    // A bank the platform reaches through the NoC from every slot anchors
    // nothing; any other bank anchors to the one slot that carries it.
    let mut noc_banks = std::collections::BTreeSet::new();
    let mut validated_banks = std::collections::BTreeSet::new();
    for bank in inputs.memory.iter().map(|interface| interface.bank) {
        if !validated_banks.insert(bank) {
            continue;
        }
        if device.reaches_through_noc(bank) {
            noc_banks.insert(bank);
            continue;
        }
        let matches = device.slots_with_tag(&bank.to_string()).count();
        if matches != 1 {
            return Err(PlanError::BankTag { bank, matches });
        }
    }
    let derived_projection;
    let projection = if let Some(projection) = inputs.projection {
        projection
    } else {
        derived_projection = flatten_with_origins(&state.graph)?;
        &derived_projection
    };
    // Only a top with children needs distributed control. Even calls to
    // empty upper tasks need controllers, although they have no flat leaves.
    let active_control = inputs.control.filter(|_| projection.occurrences.len() > 1);
    let control_anchor = active_control
        .map(|control| select_control_anchor(&device, control))
        .transpose()?
        .flatten();
    let graph = FloorGraph::build_with_projection(
        projection,
        &inputs.memory,
        &noc_banks,
        active_control,
        control_anchor,
    )?;
    Ok((device, graph))
}

fn select_control_anchor(
    device: &Device,
    control: ControlInterface,
) -> Result<Option<&'static str>, PlanError> {
    let tag = if control.has_s_axi_control {
        "S_AXI_CONTROL"
    } else {
        "CLK_RST"
    };
    let matches = device.slots_with_tag(tag).count();
    match matches {
        0 => Ok(None),
        1 => Ok(Some(tag)),
        _ => Err(PlanError::ControlTag { tag, matches }),
    }
}

/// Check the recorded platform against the shell the device table was built
/// from. Another shell is rejected whatever the design binds, since the
/// table's slots and pblocks describe its own shell only. Without a recorded
/// platform the plan stays part-only, unless the design binds memory, whose
/// bank locations belong to the table's shell.
fn validate_platform(
    state: &WorkState,
    device: &Device,
    has_memory: bool,
) -> Result<(), PlanError> {
    let Some(expected) = device.platform_name.as_deref() else {
        return Ok(());
    };
    let Some(platform) = state.flow.platform.as_deref() else {
        if has_memory {
            return Err(PlanError::PlatformRequired {
                expected: expected.to_string(),
            });
        }
        return Ok(());
    };
    let basename = Path::new(platform)
        .file_name()
        .map_or(platform, |name| name.to_str().unwrap_or(platform));
    let normalized = basename.replace([':', '.'], "_");
    if normalized != expected {
        return Err(PlanError::PlatformMismatch {
            platform: platform.to_string(),
            expected: expected.to_string(),
        });
    }
    Ok(())
}

/// Render a persisted floorplan, selecting the device from the result.
/// For a task and a local FIFO that share a sanitized RTL name, use
/// [`render_xdc_with_top`] to identify the owner of the FIFO hierarchy.
pub fn render_xdc(result: &FloorplanResult) -> Result<String, RenderXdcError> {
    let device = select_device(&result.device)?;
    Ok(xdc::emit_xdc(result, &device)?)
}

/// Render XDC using the flattened top task from the same physical design.
/// Its FIFO declarations resolve names that a result alone cannot distinguish.
pub fn render_xdc_with_top(
    result: &FloorplanResult,
    flat_top: &tapa_ir::Task,
) -> Result<String, RenderXdcError> {
    let device = select_device(&result.device)?;
    Ok(xdc::emit_xdc_with_top(result, &device, Some(flat_top))?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::fixtures;
    use crate::partition::ilp::IlpError;
    use crate::pipeline::plan::PipelineError;
    use crate::solver::SolverError;
    use tapa_ir::{Area, MemoryBank, Target, TaskGraph};

    fn state_for(mut graph: TaskGraph, target: Target) -> WorkState {
        graph.target = target;
        graph.validate().expect("valid plan input");
        WorkState::new(graph)
    }

    fn solve(state: &WorkState, inputs: &PlanInputs) -> FloorplanResult {
        match plan_with_inputs(state, &PlanOptions::default(), inputs) {
            Ok(result) => result,
            Err(
                PlanError::Ilp(IlpError::Solver(SolverError::Spawn { .. }))
                | PlanError::Pipeline(PipelineError::Route(crate::route::ilp::RouteError::Solver(
                    SolverError::Spawn { .. },
                ))),
            ) => crate::solver::missing_cbc(),
            Err(error) => panic!("plan failed: {error}"),
        }
    }

    fn vadd_plan(target: Target, area: Option<Area>) -> FloorplanResult {
        let mut graph = fixtures::vadd_graph();
        for name in ["A", "B"] {
            let task = graph.tasks.get_mut(name).unwrap();
            task.ports[0].ctype = "float".into();
            task.self_area = area.or(task.self_area);
        }
        let mut state = state_for(graph, target);
        state.flow.part_num = Some("xcu280-fsvh2892-2L-e".into());
        solve(&state, &PlanInputs::default())
    }

    #[test]
    fn plan_end_to_end_on_vadd() {
        let result = vadd_plan(Target::XilinxHls, None);
        assert_eq!(result.device, "u280");
        assert_eq!(result.grid, (2, 3));
        assert!(result.routes.is_empty(), "the tiny design co-locates");
        assert_eq!(result.regions.len(), 3, "A_0, B_0, and the FIFO");
        assert_eq!(
            result.regions["fifo_VecAdd"], result.regions["B_0"],
            "the physical FIFO is co-located with its consumer Tail"
        );
        // The rendered XDC references the assigned pblock.
        let xdc = render_xdc(&result).expect("render xdc");
        assert!(xdc.contains("create_pblock SLOT_X"));
    }

    #[test]
    fn plan_pipelines_a_forced_crossing() {
        use tapa_ir::RoutedChannel;
        // Two tasks whose LUTs together exceed one u280 slot's derated
        // capacity (2 * 120000 > 220800 * 0.7) must split into adjacent slots,
        // so their connecting stream crosses one boundary.
        let result = vadd_plan(
            Target::XilinxVitis,
            Some(Area {
                lut: 120_000,
                ..Area::default()
            }),
        );
        assert!(
            result
                .regions
                .values()
                .collect::<std::collections::BTreeSet<_>>()
                .len()
                >= 2,
            "the two large tasks cannot share a slot",
        );
        assert_eq!(result.routes.len(), 1, "the one stream crosses");
        let route = &result.routes[0];
        assert_eq!(
            route.channel,
            RoutedChannel::Stream {
                fifo: "fifo_VecAdd".to_string()
            }
        );
        assert_eq!(
            result.regions["fifo_VecAdd"], result.regions["B_0"],
            "the routed stream must end at the FIFO's physical region"
        );
        assert_ne!(
            result.regions["fifo_VecAdd"], result.regions["A_0"],
            "the forced split keeps the destination-side FIFO off the producer"
        );
        assert_eq!(route.route.len(), 2, "adjacent slots, one hop");
        assert_eq!(
            route.reg_regions.len(),
            2,
            "double scheme, one hop -> 2 stages"
        );
    }

    fn nested_control_graph() -> tapa_ir::TaskGraph {
        let json = r#"{
            "schema_version": 4,
            "cflags": [], "top": "Top", "target": "xilinx-vitis",
            "tasks": {
                "Top": {
                    "readable_name":"Top","srcs": ["Top.cpp"], "include_dirs": [], "defines": [],"level":"upper","synth":"hls",
                    "ports":[],"tasks":{
                        "Group":[{"name":"background","args":{},"step":-1}],
                        "Ticker":[{"name":"ticker[1]","args":{},"step":-1}]
                    },"fifos":{}
                },
                "Group": {"readable_name":"Group","srcs": ["Group.cpp"], "include_dirs": [], "defines": [],"level":"upper","synth":"hls",
                    "ports":[],"tasks":{"Normal":[{"name":"normal#0","args":{},"step":0}]},"fifos":{}},
                "Normal": {"readable_name":"Normal","srcs": ["Normal.cpp"], "include_dirs": [], "defines": [],"level":"lower","synth":"hls",
                    "ports":[],"self_area":{"lut":120000}},
                "Ticker": {"readable_name":"Ticker","srcs": ["Ticker.cpp"], "include_dirs": [], "defines": [],"level":"lower","synth":"hls",
                    "ports":[],"self_area":{"lut":120000}}
            }
        }"#;
        tapa_ir::TaskGraph::from_json(json).expect("parse")
    }

    #[test]
    fn distributed_control_plan_materializes_and_routes_exact_inventory() {
        let graph = nested_control_graph();
        let mut state = WorkState::new(graph);
        state.flow.part_num = Some("xcu280-fsvh2892-2L-e".to_string());

        let result = solve(
            &state,
            &PlanInputs {
                control: Some(ControlInterface {
                    has_s_axi_control: true,
                }),
                ..PlanInputs::default()
            },
        );
        let global = tapa_ir::global_controller_instance_name();
        assert_eq!(
            result.regions[global],
            crate::device::model::Coor::slot(1, 1),
            "the exact S-AXI controller tag anchors the global controller"
        );
        assert_eq!(result.regions["control_s_axi_U"], result.regions[global]);
        for controller in [
            tapa_ir::scope_controller_instance_name("background_Top"),
            tapa_ir::local_controller_instance_name("background_Top"),
        ] {
            assert_eq!(
                result.regions[&controller], result.regions[global],
                "upper scope controllers share the global controller placement"
            );
        }
        for instance in ["normal#0_background_Top", "ticker[1]"] {
            assert_eq!(
                result.regions[&tapa_ir::local_controller_instance_name(instance)],
                result.regions[instance]
            );
            let crossing = result.regions[instance] != result.regions[global];
            let routes = result
                .routes
                .iter()
                .filter(|route| {
                    matches!(
                        &route.channel,
                        tapa_ir::RoutedChannel::Control {
                            instance: routed_instance,
                            ..
                        } if routed_instance == instance
                    )
                })
                .collect::<Vec<_>>();
            let expected = if !crossing {
                0
            } else if instance == "ticker[1]" {
                2
            } else {
                3
            };
            assert_eq!(routes.len(), expected, "route inventory for {instance}");
            if crossing {
                let launch = routes
                    .iter()
                    .find(|route| {
                        matches!(
                            route.channel,
                            tapa_ir::RoutedChannel::Control {
                                channel: tapa_ir::ControlChannel::Launch,
                                ..
                            }
                        )
                    })
                    .expect("launch route");
                let reset = routes
                    .iter()
                    .find(|route| {
                        matches!(
                            route.channel,
                            tapa_ir::RoutedChannel::Control {
                                channel: tapa_ir::ControlChannel::Reset,
                                ..
                            }
                        )
                    })
                    .expect("reset route");
                assert_eq!(launch.route, reset.route);
                assert_eq!(launch.reg_regions, reset.reg_regions);
            }
        }
        let xdc = render_xdc(&result).expect("render control XDC");
        assert!(xdc.contains(global));
        assert!(xdc.contains(&tapa_ir::local_controller_instance_name(
            "normal#0_background_Top"
        )));
        assert!(xdc.contains(&tapa_ir::local_controller_instance_name("ticker[1]")));
    }

    #[test]
    fn scoped_control_preserves_empty_upper_occurrences() {
        let mut source = nested_control_graph();
        let mut empty = source.tasks[&source.top].clone();
        empty.tasks.clear();
        empty.fifos.clear();
        empty.ports.clear();
        source.tasks.insert("Empty".into(), empty);
        let top = source.tasks.get_mut(&source.top).expect("top");
        top.fifos.clear();
        top.tasks = std::collections::BTreeMap::from([(
            "Empty".into(),
            [-1, 0]
                .map(|step| tapa_ir::TaskInstance {
                    name: None,
                    args: std::collections::BTreeMap::new(),
                    step,
                    position: 0,
                })
                .to_vec(),
        )]);
        let mut state = WorkState::new(source);
        state.flow.part_num = Some("xcu280-fsvh2892-2L-e".into());
        let (_, graph) = prepare_plan(
            &state,
            &PlanInputs {
                control: Some(ControlInterface::default()),
                projection: Some(&flatten_with_origins(&state.graph).expect("shared projection")),
                ..PlanInputs::default()
            },
        )
        .expect("empty scoped control graph");
        assert_eq!(
            graph.vertices().len(),
            1,
            "scope controllers add no placement vertices"
        );
        assert!(graph.control_nets().is_empty(), "there are no leaf routes");
        let global = tapa_ir::global_controller_instance_name();
        let region = tapa_ir::Coor::slot(0, 0);
        let regions = graph
            .materialize_regions(&[(0, 0)])
            .expect("scope placements");
        assert_eq!(regions[global], region);
        for index in 0..2 {
            let scope = format!("Empty_{index}_Top");
            assert_eq!(
                regions[&tapa_ir::scope_controller_instance_name(&scope)],
                region
            );
            assert_eq!(
                regions[&tapa_ir::local_controller_instance_name(&scope)],
                region
            );
        }
    }

    #[test]
    fn control_anchor_prefers_exact_shell_location_and_rejects_ambiguity() {
        let device = select_device("u280").expect("u280");
        assert_eq!(
            select_control_anchor(
                &device,
                ControlInterface {
                    has_s_axi_control: true,
                }
            )
            .expect("S-AXI anchor"),
            Some("S_AXI_CONTROL")
        );
        assert_eq!(
            select_control_anchor(&device, ControlInterface::default()).expect("clock anchor"),
            Some("CLK_RST")
        );

        let mut absent = device.clone();
        for slot in &mut absent.slots {
            slot.tags.retain(|tag| tag != "CLK_RST");
        }
        assert_eq!(
            select_control_anchor(&absent, ControlInterface::default()).expect("optional anchor"),
            None
        );

        let mut ambiguous = device;
        ambiguous.slots[0].tags.push("S_AXI_CONTROL".to_string());
        let error = select_control_anchor(
            &ambiguous,
            ControlInterface {
                has_s_axi_control: true,
            },
        )
        .expect_err("ambiguous anchor must fail");
        assert!(matches!(
            error,
            PlanError::ControlTag {
                tag: "S_AXI_CONTROL",
                matches: 2
            }
        ));
    }

    #[test]
    fn plan_without_part_number_errors() {
        let state = state_for(fixtures::design("T", &[]), Target::XilinxHls);
        assert!(matches!(
            plan_with_inputs(&state, &PlanOptions::default(), &PlanInputs::default()),
            Err(PlanError::NoPartNum)
        ));
    }

    #[test]
    fn a_plan_requires_the_table_platform_it_records() {
        let mut state = state_for(fixtures::design("T", &[]), Target::XilinxVitis);
        let device = select_device("u280").expect("u280");

        assert!(matches!(
            validate_platform(&state, &device, true),
            Err(PlanError::PlatformRequired { .. })
        ));
        validate_platform(&state, &device, false).expect("without a platform, part-only");

        // The table's slots belong to its shell, so another shell is
        // rejected even for a design that binds no memory.
        state.flow.platform = Some("/opt/xilinx/platforms/xilinx_u280_xdma_201920_3".to_string());
        for has_memory in [true, false] {
            assert!(matches!(
                validate_platform(&state, &device, has_memory),
                Err(PlanError::PlatformMismatch { .. })
            ));
        }

        state.flow.platform = device
            .platform_name
            .as_ref()
            .map(|name| format!("/opt/xilinx/platforms/{name}"));
        validate_platform(&state, &device, true).expect("matching platform");
        validate_platform(&state, &device, false).expect("matching platform");
    }

    #[test]
    fn devices_without_exact_bank_tags_reject_memory_inputs_before_solving() {
        let state = state_for(fixtures::design("T", &[]), Target::XilinxVitis);
        let mut interface = fixtures::mmap_interface();
        interface.endpoint.port = "mem".into();
        interface.bank = MemoryBank::Ddr { index: Some(0) };

        for (part, modeled) in [
            ("xcu250-figd2104-2L-e", "DDR[0]"),
            ("xcu280-fsvh2892-2L-e", "DDR[0]"),
            ("xcvc1902-vsva2197-2MP-e-S", "DDR"),
        ] {
            let mut state = state.clone();
            state.flow.part_num = Some(part.to_string());
            // Exact bank locations are only valid for the platform the table
            // was measured on, so the platform check runs first.
            state.flow.platform = crate::device::select_device(part)
                .expect("known part")
                .platform_name
                .clone();
            // An index no device models — a typo in the connectivity file —
            // must be caught before CBC is handed an unsolvable problem.
            let mut unmodeled = interface.clone();
            unmodeled.bank = MemoryBank::Ddr { index: Some(99) };
            let error = plan_with_inputs(
                &state,
                &PlanOptions::default(),
                &PlanInputs {
                    memory: vec![unmodeled],
                    control: None,
                    projection: None,
                },
            )
            .expect_err("an unmodeled bank must fail before CBC");
            assert!(
                matches!(error, PlanError::BankTag { matches: 0, .. }),
                "{part}: expected a bank-tag error, got {error:?}"
            );

            // A bank the table models must get past the bank check (the call
            // still fails later on this stub graph).
            let mut modeled_interface = interface.clone();
            modeled_interface.bank = modeled.parse().expect("memory tag");
            let error = plan_with_inputs(
                &state,
                &PlanOptions::default(),
                &PlanInputs {
                    memory: vec![modeled_interface],
                    control: None,
                    projection: None,
                },
            )
            .expect_err("the stub graph cannot be planned");
            assert!(
                !matches!(error, PlanError::BankTag { .. }),
                "{part}: {modeled} must resolve, got {error:?}"
            );
        }
    }

    fn noc_plan<const N: usize>(
        size: u64,
        calls: impl IntoIterator<Item = fixtures::ReaderCall<N>>,
    ) -> FloorplanResult {
        let area = Area {
            lut: size,
            ff: size,
            ..Area::default()
        };
        let (graph, memory) = fixtures::readers(area, calls);
        let mut state = state_for(graph, Target::XilinxVitis);
        state.flow.part_num = Some("xcvc1902-vsva2197-2MP-e-S".into());
        state.flow.platform = Some("xilinx_vck190_base_202410_1".into());
        solve(
            &state,
            &PlanInputs {
                memory,
                ..PlanInputs::default()
            },
        )
    }

    /// VCK190's `DDR` and `LPDDR` enter the NoC beside each task, so a plan
    /// gives their ports no terminal and no fabric route: the readers place
    /// for their own area alone, and nothing is pipelined.
    #[test]
    fn vck190_noc_memory_needs_no_terminal_or_route() {
        let result = noc_plan(
            150_000,
            [
                ("A", [("data", "a".into(), "DDR")]),
                ("B", [("data", "b".into(), "LPDDR")]),
            ],
        );
        assert!(result.routes.is_empty(), "{:?}", result.routes);
        assert_eq!(
            result.regions.keys().collect::<Vec<_>>(),
            ["A_0", "B_0"],
            "no memory terminal is published"
        );
        assert_ne!(
            result.regions["A_0"], result.regions["B_0"],
            "the readers do not fit one slot"
        );
    }

    /// Every VCK190 port bound to `DDR` or `LPDDR` takes one NMU of its
    /// task's slot, from one pool for both memories. Five small readers with
    /// two such ports each fit slot (0,0)'s fabric, which the stable ranking
    /// prefers, but not its eight NMUs: without the cap all ten ports land
    /// there and the NoC compiler takes two NMUs from another slot.
    #[test]
    fn vck190_places_no_more_noc_ports_in_a_slot_than_it_has_nmus() {
        let result = noc_plan(
            1_000,
            (0..5).map(|i| {
                (
                    "Reader",
                    [
                        ("a", format!("p{}", 2 * i), "DDR"),
                        ("b", format!("p{}", 2 * i + 1), "LPDDR"),
                    ],
                )
            }),
        );
        let device = select_device("vck190").expect("vck190");
        for slot in &device.slots {
            let name = tapa_ir::Coor::slot(slot.x, slot.y);
            let ports = 2 * result
                .regions
                .values()
                .filter(|region| **region == name)
                .count();
            assert!(
                ports <= usize::try_from(slot.nmus).expect("fits"),
                "{name} hosts {ports} NoC ports but has {} NMUs: {:?}",
                slot.nmus,
                result.regions,
            );
        }
    }

    #[test]
    fn plan_options_fail_before_solver_or_device_lookup() {
        let state = state_for(fixtures::design("T", &[]), Target::XilinxHls);

        for options in [
            PlanOptions {
                usage_limit: 0.0,
                ..PlanOptions::default()
            },
            PlanOptions {
                usage_limit: 1.01,
                ..PlanOptions::default()
            },
            PlanOptions {
                usage_limit: f64::NAN,
                ..PlanOptions::default()
            },
            PlanOptions {
                max_seconds: 0,
                ..PlanOptions::default()
            },
            PlanOptions {
                threads: 0,
                ..PlanOptions::default()
            },
        ] {
            assert!(matches!(
                plan_with_inputs(&state, &options, &PlanInputs::default()),
                Err(PlanError::Options(_))
            ));
        }
    }
}
