use std::cell::RefCell;
use std::collections::HashMap;

use super::*;
use crate::device::model::{test_grid, DeviceAnchor, DEFAULT_USAGE_LIMIT};
use crate::device::select::select_device;
use crate::graph::fixtures::{design, stream_graph, vadd_graph};
use crate::partition::cut::find_cuts_for_regions;
use crate::solver::fixtures::{solution, uniform};
use crate::solver::model::ConstraintDef;
use crate::solver::{LpSolution, SolveOpts, VarKind};
use crate::ExactInt;
use Comparison::{Eq, Le};
use PartitionStrategy::{Auto, Flat, MultiLevel};
use Utilization::{Exact, Retry};

const ORDINARY: Utilization = Retry {
    base: DEFAULT_USAGE_LIMIT,
    ceiling: MAX_USAGE_LIMIT,
};
const WITH_MARGIN: Utilization = Exact(ExactDseResourceCaps {
    logic_utilization_cap: 0.7,
    effective_block_utilization_cap: 0.8,
    multilevel_block_margin_applied: true,
});

// A uniform cap is the one-rung case of the ordinary retry policy.
fn fixed(limit: f64) -> Utilization {
    Retry {
        base: limit,
        ceiling: limit,
    }
}

fn place(
    graph: &FloorGraph,
    device: &Device,
    strategy: PartitionStrategy,
    usage: Utilization,
    solver: &dyn Solver,
) -> Result<Assignment, IlpError> {
    PreparedPlan::new(
        device,
        graph.clone(),
        crate::PlanOptions {
            partition_strategy: strategy,
            ..crate::PlanOptions::default()
        },
    )
    .place(usage, solver)
    .map(|(assignment, _)| assignment)
}

fn labels(model: &LpModel) -> Vec<&str> {
    model.vars.iter().map(|var| var.label.as_str()).collect()
}

fn count_vars(model: &LpModel, prefix: &str) -> usize {
    model
        .vars
        .iter()
        .filter(|var| var.label.starts_with(prefix))
        .count()
}

fn row<'a>(model: &'a LpModel, name: &str) -> &'a ConstraintDef {
    model
        .constraints
        .iter()
        .find(|row| row.name == name)
        .unwrap_or_else(|| panic!("missing model row `{name}`"))
}

// Check terms in solver order. Aggregating by label could hide a repeated
// variable, a label collision or a change in candidate order.
fn named_terms<'a>(model: &'a LpModel, expr: &LinExpr) -> Vec<(f64, &'a str)> {
    expr.terms
        .iter()
        .map(|&(coefficient, var)| (coefficient, model.vars[var.0 as usize].label.as_str()))
        .collect()
}

fn assert_row(model: &LpModel, name: &str, op: Comparison, rhs: f64, terms: &[(f64, &str)]) {
    let row = row(model, name);
    assert_eq!(row.op, op, "{name}");
    assert_eq!(row.rhs.to_bits(), rhs.to_bits(), "{name}");
    assert_eq!(named_terms(model, &row.expr), terms, "{name}");
}

/// Record each placement model and choose a status from its index and rows.
/// Optimal answers must still satisfy every constraint and the objective.
struct PlacementSolver<F> {
    status: F,
    preferred: Vec<String>,
    models: RefCell<Vec<LpModel>>,
}

fn respond<F: Fn(usize, &LpModel) -> LpStatus>(status: F) -> PlacementSolver<F> {
    PlacementSolver {
        status,
        preferred: Vec::new(),
        models: RefCell::default(),
    }
}

fn first() -> PlacementSolver<impl Fn(usize, &LpModel) -> LpStatus> {
    respond(|_, _| LpStatus::Optimal)
}

impl<F: Fn(usize, &LpModel) -> LpStatus> Solver for PlacementSolver<F> {
    fn solve(&self, model: &LpModel, _: &SolveOpts) -> Result<LpSolution, SolverError> {
        let mut models = self.models.borrow_mut();
        let status = (self.status)(models.len(), model);
        models.push(model.clone());
        if status != LpStatus::Optimal {
            return Ok(solution(status, 0.0, []));
        }
        let mut solution = uniform(model, 0.0);
        let values = &mut solution.values;

        let rows = |prefix: &'static str| {
            model
                .constraints
                .iter()
                .filter(move |row| row.name.starts_with(prefix))
        };
        // Choose one candidate per vertex directly from its one-hot row.
        for row in rows("vertex_") {
            let candidates = &row.expr.terms;
            let &(_, chosen) = candidates
                .iter()
                .find(|(_, x)| {
                    let name = &model.vars[x.0 as usize].label;
                    self.preferred.iter().any(|suffix| name.ends_with(suffix))
                })
                .unwrap_or(&candidates[0]);
            values.insert(chosen, 1.0);
        }

        // An edge variable belongs to one source row and one destination
        // row. Their intersection selects the only consistent y variable.
        let mut endpoints = HashMap::<LpVar, u8>::new();
        for row in rows("edge_") {
            let (&(coefficient, x), plane) = row.expr.terms.split_last().expect("coupling row");
            assert!(coefficient < 0.0);
            if values[&x] > 0.0 {
                for &(_, y) in plane {
                    *endpoints.entry(y).or_default() += 1;
                }
            }
        }
        for (y, selected) in endpoints {
            if selected == 2 {
                values.insert(y, 1.0);
            }
        }
        solution.objective = solution
            .checked_objective(model)
            .expect("feasible test incumbent");
        Ok(solution)
    }
}

fn vadd_floor_graph() -> FloorGraph {
    let flat = tapa_ir::flatten(&vadd_graph()).expect("flatten");
    FloorGraph::build(&flat).expect("floor graph")
}

fn parallel_floor_graph(stream_count: usize) -> FloorGraph {
    stream_graph(
        (0..stream_count).map(|i| (format!("q{i}"), 32)),
        2,
        Area::default(),
        Area::default(),
    )
}

fn single_task_floor_graph(lut: u64) -> FloorGraph {
    single_task_floor_graph_with_area(Area {
        lut,
        ..Area::default()
    })
}

fn single_task_floor_graph_with_area(area: Area) -> FloorGraph {
    let graph = design("Top", &[("A", area)]);
    graph.validate().expect("single task graph");
    let flat = tapa_ir::flatten(&graph).expect("flatten");
    FloorGraph::build(&flat).expect("floor graph")
}

fn one_slot_device(lut: u64) -> Device {
    one_slot_device_with_area(Area {
        lut,
        ..Area::default()
    })
}

fn one_slot_device_with_area(area: Area) -> Device {
    let mut device = test_grid("one-slot", 1, 1);
    device.part_num = "xcone".into();
    device.slots[0].area = area;
    device
}

fn two_slot_golden_device() -> Device {
    let mut device = test_grid("two-slot-golden", 2, 1);
    for slot in &mut device.slots {
        slot.area = Area {
            lut: 1_000,
            ff: 1_000,
            bram_18k: 100,
            dsp: 100,
            uram: 100,
        };
    }
    device
}

/// Budget the candidate regions at the ordinary utilization limit.
fn model_for_domains(
    graph: &FloorGraph,
    device: &Device,
    domains: Vec<Vec<Coor>>,
    cuts: &[Cut],
) -> FloorplanModel {
    let regions: Vec<_> = domains.iter().flatten().copied().collect();
    let capacities = region_capacities(device, &regions).expect("capacities");
    let budgets = derate(&capacities, |_, _| DEFAULT_USAGE_LIMIT);
    FloorplanModel::build(graph, device, &budgets, domains, cuts).expect("placement model")
}

/// One source-major 2×2 route plane. Only the off-diagonal terms
/// cross the cut or pay the vertically penalized 150-unit distance.
const EDGE_CHOICES: [&str; 4] = ["y_0_0_0", "y_0_0_1", "y_0_1_0", "y_0_1_1"];
const VADD_CHOICES: [&str; 4] = [
    "x_A_0_SLOT_X0Y0_TO_SLOT_X0Y0",
    "x_A_0_SLOT_X0Y1_TO_SLOT_X0Y1",
    "x_B_0_SLOT_X0Y0_TO_SLOT_X0Y0",
    "x_B_0_SLOT_X0Y1_TO_SLOT_X0Y1",
];

fn two_slot_model(graph: &FloorGraph, width: f64, cost: f64) -> LpModel {
    let bottom = Coor::slot(0, 0);
    let top = Coor::slot(0, 1);
    let domains = vec![vec![bottom, top]; graph.vertices().len()];
    let cut = Cut {
        name: "y=0".to_string(),
        lhs: vec![bottom],
        rhs: vec![top],
        capacity: 34,
    };
    let lp = model_for_domains(graph, &two_slot_golden_device(), domains, &[cut]).lp;
    let crossing = |amount| [(amount, EDGE_CHOICES[1]), (amount, EDGE_CHOICES[2])];
    assert_row(&lp, "cut_y=0_capacity", Le, 34.0, &crossing(width));
    assert_eq!(lp.objective.constant.to_bits(), 1.0_f64.to_bits());
    assert_eq!(named_terms(&lp, &lp.objective), crossing(cost));
    assert_eq!(
        lp.constraints
            .iter()
            .filter(|row| row.name.starts_with("node_"))
            .count(),
        10,
        "five resource rows per active slot"
    );
    lp
}

fn mmap_floor_graph() -> FloorGraph {
    let json = r#"{
        "schema_version": 4,
        "cflags": [], "top": "Top", "target": "xilinx-hls",
        "tasks": {
            "Top": {"readable_name": "Top", "srcs": ["Top.cpp"], "include_dirs": [], "defines": [], "level": "upper", "synth": "hls",
                "ports": [{"cat": "mmap", "name": "mem", "type": "ap_uint<512>*", "width": 512}], "tasks": {
                    "R": [{"args": {"m": {"arg": "mem", "cat": "mmap"}}, "step": 0}],
                    "C": [{"args": {}, "step": 0}]}, "fifos": {}},
            "R": {"readable_name": "R", "srcs": ["R.cpp"], "include_dirs": [], "defines": [], "level": "lower", "synth": "hls",
                "ports": [{"cat": "mmap", "name": "m", "type": "ap_uint<512>*", "width": 512}],
                "self_area": {"lut": 400}},
            "C": {"readable_name": "C", "srcs": ["C.cpp"], "include_dirs": [], "defines": [], "level": "lower", "synth": "hls",
                "ports": [], "self_area": {"lut": 400}}
        }
    }"#;
    let graph = tapa_ir::TaskGraph::from_json(json).expect("parse");
    let flat = tapa_ir::flatten(&graph).expect("flatten");
    FloorGraph::build_with_memory(
        &flat,
        &[crate::graph::MemoryInterface {
            endpoint: tapa_ir::AxiEndpoint {
                instance: "R_0".to_string(),
                port: "m".to_string(),
                top_port: "mem".to_string(),
            },
            bank: tapa_ir::MemoryBank::Hbm { index: 7 },
            channel_widths: tapa_ir::AxiChannelWidths {
                read_address: 80,
                read_data: 518,
                write_address: 80,
                write_data: 579,
                write_response: 5,
            },
            bridge_instance: None,
        }],
    )
    .expect("floor graph")
}

#[test]
fn canonical_placement_model_matches_expected_formulation() {
    let lp = &two_slot_model(&vadd_floor_graph(), 35.0, 10_500.0);
    let [a0, a1, b0, b1] = VADD_CHOICES;
    let [y00, y01, y10, y11] = EDGE_CHOICES;
    assert_eq!(lp.num_vars(), 8, "four sparse x plus four sparse y");
    assert!(lp.vars.iter().all(|var| var.kind == VarKind::Binary
        && var.lower.to_bits() == 0.0_f64.to_bits()
        && var.upper.to_bits() == 1.0_f64.to_bits()));
    assert_eq!(labels(lp), [a0, a1, b0, b1, y00, y01, y10, y11]);

    assert_eq!(lp.num_constraints(), 18);
    assert_row(lp, "vertex_A_0", Eq, 1.0, &[(1.0, a0), (1.0, a1)]);
    assert_row(lp, "vertex_B_0", Eq, 1.0, &[(1.0, b0), (1.0, b1)]);
    assert_row(
        lp,
        "route_0",
        Eq,
        1.0,
        &EDGE_CHOICES.map(|pair| (1.0, pair)),
    );
    for (name, first, second, assignment) in [
        ("edge_0_src_0", y00, y01, a0),
        ("edge_0_src_1", y10, y11, a1),
        ("edge_0_dst_0", y00, y10, b0),
        ("edge_0_dst_1", y01, y11, b1),
    ] {
        assert_row(
            lp,
            name,
            Eq,
            0.0,
            &[(1.0, first), (1.0, second), (-1.0, assignment)],
        );
    }
}

/// A tagged terminal's physical anchor moves its objective endpoint off the
/// slot-centroid grid: the terminal is priced at the tagged slot's centroid
/// plus the measured quarter-unit site offsets, and the coefficient is
/// `width × distance_quarters / 4` of the `(100, 150)` unit metric.
///
/// The mmap edge sums to 1262 bits and the `HBM[7]` anchor sits at (100, 550)
/// quarter units — 100 east and 50 south of the top slot's centroid (0, 600).
/// Against the reader at the bottom centroid that is `100 + 2·550 = 1200`
/// quarter units (`1262 · 300 = 378600`), and against the reader co-placed in
/// the top slot `100 + 2·50 = 200` (`1262 · 50 = 63100`). Without the anchor
/// the co-placed candidate would cost nothing, so the second term exists only
/// because the measured site pulls the terminal inside its own slot.
#[test]
fn anchor_objective_prices_quarter_unit_site_offsets() {
    let graph = mmap_floor_graph();
    let bottom = Coor::slot(0, 0);
    let top = Coor::slot(0, 1);
    let mut device = two_slot_golden_device();
    device.slots[1].tags.push("HBM[7]".to_string());
    device.anchors.push(DeviceAnchor {
        tag: "HBM[7]".to_string(),
        site: "NOC_NMU512_X2Y13".to_string(),
        x_offset_quarters: 100,
        y_offset_quarters: -50,
    });

    // The bank tag pins the terminal to the top slot; every other vertex
    // keeps both slots as candidates.
    let terminal = graph.index_of("__tapa_bank_hbm_7").expect("bank terminal");
    let mut domains = vec![vec![bottom, top]; graph.vertices().len()];
    domains[terminal] = vec![top];

    let model = model_for_domains(&graph, &device, domains, &[]);

    assert_eq!(model.lp.objective.constant.to_bits(), 1.0_f64.to_bits());
    assert_eq!(
        named_terms(&model.lp, &model.lp.objective),
        [(378_600.0, "y_0_0_0"), (63_100.0, "y_0_1_0")],
        "1262-bit width times the anchored quarter-unit distances to the \
         bottom and top reader candidates"
    );
}

/// Each active region gets one capacity row per resource. The logic rows are
/// where a crossing's generated Head registers are reserved, so that cost is
/// visible to placement rather than discovered after routing.
#[test]
fn resource_rows_reserve_task_area_and_crossing_head_registers() {
    let lp = &two_slot_model(&vadd_floor_graph(), 35.0, 10_500.0);
    let [a0, a1, b0, b1] = VADD_CHOICES;
    for (region, producer, consumer, crossing) in [
        (Coor::slot(0, 0), a0, b0, EDGE_CHOICES[1]),
        (Coor::slot(0, 1), a1, b1, EDGE_CHOICES[2]),
    ] {
        assert_row(
            lp,
            &format!("node_{region}_LUT_usage"),
            Le,
            700.0,
            &[(100.0, producer), (116.0, consumer)],
        );
        // A -> B has 35 wires and its Head lands wherever A does.
        assert_row(
            lp,
            &format!("node_{region}_FF_usage"),
            Le,
            700.0,
            &[(200.0, producer), (73.0, consumer), (35.0, crossing)],
        );
    }
}

#[test]
fn parallel_streams_share_one_placement_edge_plane() {
    let graph = parallel_floor_graph(2);
    let lp = two_slot_model(&graph, 70.0, 21_000.0);

    assert_eq!(graph.streams().len(), 2);
    assert_eq!(graph.placement_edges().len(), 1);
    assert_eq!(graph.placement_edges()[0].width, 70);
    assert_eq!(
        count_vars(&lp, "y_"),
        4,
        "one endpoint pair allocates one sparse y plane"
    );
}

#[test]
fn placement_budgets_whole_channels_across_parallel_borders() {
    let device = select_device("u280").unwrap();
    let graph = stream_graph(
        (0..25).map(|i| (format!("q{i}"), if i < 19 { 544 } else { 208 })),
        2,
        Area::default(),
        Area::default(),
    );
    let solver = first();
    place(&graph, &device, Flat, ORDINARY, &solver).unwrap();
    let lp = &solver.models.borrow()[0];
    // 19 × 547 + 6 × 211 fits the aggregate 11,758-wire cut. But its
    // 8,064 and 3,694 borders can carry at most 7,955 and 3,579 wires.
    let demand = 11_659.0;
    assert!(row(lp, "cut_y=0_capacity").rhs < demand);
    // One row up, (13, 4) and (6, 2) are a legal split.
    assert!(row(lp, "cut_y=1_capacity").rhs >= demand);
}

#[test]
fn sparse_domains_encode_exact_terminals() {
    let graph = mmap_floor_graph();
    let device = select_device("u280").expect("u280");
    let regions = atomic_regions(&device);
    let budgets = derate(
        &region_capacities(&device, &regions).expect("capacities"),
        |_, _| DEFAULT_USAGE_LIMIT,
    );
    let domains = candidate_domains(&graph, &device, &budgets, None).expect("domains");

    let reader = graph.index_of("R_0").expect("reader");
    assert_eq!(
        domains[reader], regions,
        "the compute task remains movable; its bank is an ordinary weighted endpoint"
    );
    let terminal = graph.index_of("__tapa_bank_hbm_7").expect("bank terminal");
    assert_eq!(
        domains[terminal],
        [Coor::slot(0, 0)],
        "the exact HBM bank terminal is fixed by its device tag"
    );
    let compute = graph.index_of("C_0").expect("compute");
    assert_eq!(domains[compute], regions);

    let model = FloorplanModel::build(
        &graph,
        &device,
        &budgets,
        domains,
        &find_cuts_for_regions(&device, &regions),
    )
    .expect("model");
    assert_eq!(
        count_vars(&model.lp, "x_"),
        13,
        "six candidates per movable task and one exact bank terminal"
    );

    let stream_graph = vadd_floor_graph();
    let a = stream_graph.index_of("A_0").expect("A");
    let b = stream_graph.index_of("B_0").expect("B");
    let mut sparse_domains = vec![Vec::new(); stream_graph.vertices().len()];
    sparse_domains[a] = vec![Coor::slot(0, 0), Coor::slot(1, 0)];
    sparse_domains[b] = vec![Coor::slot(0, 0), Coor::slot(1, 0)];
    let sparse_model = model_for_domains(&stream_graph, &device, sparse_domains, &[]);
    assert_eq!(
        count_vars(&sparse_model.lp, "y_"),
        4,
        "each edge allocates only src-domain × dst-domain route variables"
    );
}

#[test]
fn multilevel_refinement_preserves_the_selected_parent_row() {
    let graph = vadd_floor_graph();
    let device = select_device("u280").expect("u280");
    let mut solver = first();
    solver.preferred = vec![
        Coor::span(0, 2, 1, 2).region_name(),
        Coor::slot(1, 2).region_name(),
    ];
    let result =
        place(&graph, &device, MultiLevel, ORDINARY, &solver).expect("multilevel floorplan");
    assert!(
        result.regions.iter().all(|region| region == &(1, 2)),
        "second-pass candidates must remain within the first-pass row"
    );
}

#[test]
fn multilevel_recovers_when_an_aggregate_parent_has_no_feasible_child() {
    let graph = single_task_floor_graph_with_area(Area {
        bram_18k: 75,
        ..Area::default()
    });
    let mut device = test_grid("non-decomposable-row", 2, 2);
    for (slot, bram) in device.slots.iter_mut().zip([50, 50, 100, 0]) {
        slot.area.bram_18k = bram;
        slot.centroid_y = i64::from(slot.y) * 100;
    }
    let solver = first();

    let result = place(&graph, &device, MultiLevel, fixed(1.0), &solver)
        .expect("the globally feasible atomic placement must survive a bad provisional row");

    assert_eq!(result.regions.first(), Some(&(0, 1)));
    assert_eq!(
        solver.models.borrow().len(),
        4,
        "the parent-filtered refinement has no domain; the row pass and the atomic fallback each take a primary solve and its refinement"
    );
}

#[test]
fn multilevel_infeasible_refinement_reuses_the_flat_atomic_formulation() {
    let graph = vadd_floor_graph();
    let device = select_device("u280").expect("u280");
    let logic_limit = 0.7;
    let block_limit = 0.8;
    // Reject the parent-filtered atomic primary after the two row solves.
    let solver = respond(|call, _| {
        if call == 2 {
            LpStatus::Infeasible
        } else {
            LpStatus::Optimal
        }
    });

    place(&graph, &device, MultiLevel, WITH_MARGIN, &solver)
        .expect("a proven parent-refinement failure must retry atomic placement globally");

    let models = solver.models.borrow();
    assert_eq!(
        models.len(),
        5,
        "row primary and refinement, rejected parent-atomic primary, atomic-fallback primary and refinement"
    );
    let regions = atomic_regions(&device);
    let budgets = derate(
        &region_capacities(&device, &regions).expect("capacities"),
        |_, resource| resource_limit(&device, resource, logic_limit, block_limit),
    );
    let domains = candidate_domains(&graph, &device, &budgets, None).expect("flat domains");
    let expected = FloorplanModel::build(
        &graph,
        &device,
        &budgets,
        domains,
        &find_cuts_for_regions(&device, &regions),
    )
    .expect("flat model");
    assert_eq!(
        crate::solver::write_cplex_lp(&models[3]).expect("render fallback model"),
        crate::solver::write_cplex_lp(&expected.lp).expect("render expected model"),
        "fallback must use the existing atomic variables, rows, and objective unchanged"
    );
}

#[test]
fn readback_rejects_missing_and_fractional_assignments() {
    let graph = vadd_floor_graph();
    let device = select_device("u280").expect("u280");
    let regions = [Coor::slot(0, 0), Coor::slot(1, 0)];
    let domains = vec![regions.to_vec(); graph.vertices().len()];
    let model = model_for_domains(&graph, &device, domains, &[]);

    let fractional = model.x.iter().flat_map(|row| row.vars().map(|x| (x, 0.5)));
    for invalid in [
        solution(LpStatus::Optimal, 0.0, []),
        solution(LpStatus::Optimal, 0.0, fractional),
    ] {
        assert!(
            matches!(
                model.read_back(&graph, &invalid),
                Err(IlpError::InvalidSolution(_))
            ),
            "accepted {invalid:?}"
        );
    }
}

#[test]
fn resource_overrides_use_total_region_capacity() {
    let graph = vadd_floor_graph();
    let device = select_device("u280").expect("u280");
    let region = Coor::slot(0, 0);
    let domains = vec![vec![region]; graph.vertices().len()];
    let capacities = region_capacities(&device, &[region]).expect("capacities");
    let budgets = derate(&capacities, |slot, resource| {
        if slot == region && resource == Resource::Lut {
            0.5
        } else {
            DEFAULT_USAGE_LIMIT
        }
    });
    let model = FloorplanModel::build(&graph, &device, &budgets, domains, &[]).expect("model");
    let total_lut = device.island_area(&region).expect("area").lut.as_f64();
    let max = row(&model.lp, &format!("node_{region}_LUT_usage"));
    assert!(
        total_lut.mul_add(-0.5, max.rhs).abs() < f64::EPSILON,
        "slot-specific maximum is based on total, not globally derated, capacity"
    );
}

fn assert_caps(model: &LpModel, device: &Device, region: Coor, logic: f64, block: f64) {
    let area = device.island_area(&region).expect("region area");
    for resource in Resource::ALL {
        let name = format!("node_{region}_{}_usage", resource.name());
        let limit = match resource {
            Resource::Ff | Resource::Lut => logic,
            Resource::Bram18k | Resource::Dsp | Resource::Uram => block,
        };
        let expected = scaled_amount(resource.amount(&area), limit).as_f64();
        assert_eq!(
            row(model, &name).rhs.to_bits(),
            expected.to_bits(),
            "{name}"
        );
    }
}

#[test]
fn exact_multilevel_caps_apply_to_row_and_atomic_resource_rows() {
    let graph = vadd_floor_graph();
    let device = select_device("u280").expect("u280");
    let solve = |usage| {
        let solver = first();
        place(&graph, &device, MultiLevel, usage, &solver).expect("multilevel floorplan");
        solver.models.into_inner()
    };
    let models = solve(WITH_MARGIN);
    let baseline = solve(fixed(0.7));
    assert_eq!(
        models.len(),
        4,
        "row and atomic iterations, each a primary solve and its refinement"
    );
    assert_eq!(baseline.len(), models.len());
    for (primary, region) in [
        (0, Coor::span(0, 0, device.cols - 1, 0)),
        (2, Coor::slot(0, 0)),
    ] {
        let model = &models[primary];
        let uniform = &baseline[primary];
        // The cap policy may only change the right-hand sides.
        assert_eq!(labels(model), labels(uniform));
        assert_eq!(model.objective, uniform.objective);
        assert_eq!(model.num_constraints(), uniform.num_constraints());
        for (row, original) in model.constraints.iter().zip(&uniform.constraints) {
            assert_eq!(row.name, original.name);
            assert_eq!(row.op, original.op);
            assert_eq!(row.expr, original.expr);
        }
        assert_caps(model, &device, region, 0.7, 0.8);
    }
}

#[test]
fn exact_flat_candidates_keep_one_resource_cap() {
    let graph = vadd_floor_graph();
    let device = select_device("u280").expect("u280");
    let solver = first();
    place(&graph, &device, Flat, WITH_MARGIN, &solver).expect("exact flat floorplan");

    let models = solver.models.borrow();
    assert_eq!(
        models.len(),
        2,
        "primary solve plus lexicographic refinement"
    );
    assert_caps(&models[0], &device, Coor::slot(0, 0), 0.7, 0.7);
}

#[test]
fn exact_multilevel_candidate_filter_honors_block_overrides() {
    let graph = single_task_floor_graph_with_area(Area {
        bram_18k: 75,
        ..Area::default()
    });
    let mut device = one_slot_device(1_000);
    device.slots[0].area.bram_18k = 100;

    place(&graph, &device, MultiLevel, WITH_MARGIN, &first())
        .expect("the block margin must keep the task in the candidate domain");

    assert!(matches!(
        place(&graph, &device, Flat, WITH_MARGIN, &first()),
        Err(IlpError::NoCandidates { .. })
    ));
}

#[test]
fn rectangular_centroid_coefficients_preserve_half_units() {
    let mut device = test_grid("odd", 1, 3);
    device.part_num = "odd".into();
    for (slot, centroid) in device.slots.iter_mut().zip([0, 1, 4]) {
        slot.area.lut = 1000;
        slot.centroid_x = centroid;
    }
    let graph = vadd_floor_graph();
    let domains = vec![vec![Coor::span(0, 0, 1, 0)], vec![Coor::slot(2, 0)]];
    let model = model_for_domains(&graph, &device, domains, &[]);
    assert!(
        model
            .lp
            .objective
            .terms
            .iter()
            .any(|(coefficient, _)| (*coefficient - 122.5).abs() < 1e-9),
        "35-bit physical stream times the exact 3.5-unit centroid distance"
    );
}

#[test]
fn strategy_matches_expected_thresholds() {
    let u280 = select_device("u280").expect("u280");
    assert_eq!(select_strategy(&u280, 299), Flat);
    assert_eq!(select_strategy(&u280, 300), MultiLevel);
    assert_eq!(select_strategy(&u280, 801), MultiLevel);

    let vck = select_device("vck190").expect("vck190");
    assert_eq!(select_strategy(&vck, 300), Flat);
}

#[test]
fn auto_strategy_counts_unique_endpoint_pairs() {
    let graph = parallel_floor_graph(300);
    let device = select_device("u280").expect("u280");

    assert_eq!(graph.streams().len(), 300);
    assert_eq!(graph.placement_edges().len(), 1);
    assert_eq!(
        resolve_strategy(&graph, &device, Auto),
        Flat,
        "parallel FIFOs form one placement edge for schedule selection"
    );
}

#[test]
fn flat_floorplan_assigns_every_vertex_without_cbc() {
    let graph = vadd_floor_graph();
    let device = select_device("u280").expect("u280");
    let result = place(&graph, &device, Flat, ORDINARY, &first()).expect("placement");
    assert_eq!(result.regions.len(), graph.vertices().len());
}

/// The first LUT row reveals which utilization limit is being tried.
fn lut_budget(model: &LpModel) -> (Coor, f64) {
    let row = model
        .constraints
        .iter()
        .find(|row| row.name.ends_with("_LUT_usage"))
        .expect("placement LUT capacity");
    let region = row
        .name
        .strip_prefix("node_")
        .and_then(|name| name.strip_suffix("_LUT_usage"))
        .and_then(Coor::from_region_name)
        .expect("resource rows name their region");
    (region, row.rhs)
}

fn require_usage(
    device: &Device,
    limit: f64,
) -> PlacementSolver<impl Fn(usize, &LpModel) -> LpStatus + '_> {
    respond(move |_, model| {
        let (region, budget) = lut_budget(model);
        let capacity = device.island_area(&region).expect("region area").lut;
        if budget < scaled_amount(capacity, limit).as_f64() {
            LpStatus::Infeasible
        } else {
            LpStatus::Optimal
        }
    })
}

/// The ladder search must land on the same rung a linear walk would — the
/// lowest that places — while probing logarithmically many rungs in the tail
/// and refining only the rung it settles on.
#[test]
fn the_usage_ladder_finds_its_lowest_feasible_rung_without_walking() {
    let device = one_slot_device(1000);
    let ladder = usage_ladder(DEFAULT_USAGE_LIMIT, MAX_USAGE_LIMIT);
    assert_eq!(ladder.len(), 14, "0.70 to 0.95 in 0.02 steps, ceiling last");
    assert_eq!(ladder[0].to_bits(), DEFAULT_USAGE_LIMIT.to_bits());
    assert_eq!(ladder[13].to_bits(), MAX_USAGE_LIMIT.to_bits());

    for rung in [0, 1, 10, 13] {
        let solver = require_usage(&device, ladder[rung]);
        let result = place(
            &single_task_floor_graph(1),
            &device,
            Flat,
            ORDINARY,
            &solver,
        )
        .expect("some rung of the ladder places");
        assert_eq!(result.regions.first(), Some(&(0, 0)),);

        // A linear walk proves every lower rung infeasible, then solves and
        // refines the one that places.
        let walked = rung + 2;
        let calls = solver.models.borrow().len();
        assert!(
            calls <= walked,
            "rung {rung} took {calls} solves; a linear walk takes {walked}",
        );
        // The refinement is the last solve, and it runs on the rung the search
        // settled on — which must be the lowest one that places.
        let settled = lut_budget(solver.models.borrow().last().expect("at least one probe")).1;
        assert_eq!(
            settled.to_bits(),
            scaled_amount(1000, ladder[rung]).as_f64().to_bits(),
            "the search settled on a rung other than the lowest feasible one",
        );
    }
}

/// The multilevel row pass is a relaxation of the atomic pass at the same
/// limit, so once the rows have proven a rung infeasible the atomic pass must
/// start above it rather than re-proving every rung below.
#[test]
fn multilevel_atomic_placement_starts_where_the_row_pass_landed() {
    let graph = vadd_floor_graph();
    let device = select_device("u280").expect("u280");
    let required_limit = 0.9;
    let solver = require_usage(&device, required_limit);

    place(&graph, &device, MultiLevel, ORDINARY, &solver).expect("multilevel placement");

    let atomic: Vec<f64> = solver
        .models
        .borrow()
        .iter()
        .map(lut_budget)
        .filter(|(region, _)| region.width() == 1 && region.height() == 1)
        .map(|(region, budget)| {
            budget
                / device
                    .island_area(&region)
                    .expect("region area")
                    .lut
                    .as_f64()
        })
        .collect();
    assert!(!atomic.is_empty(), "the atomic pass must have run");
    assert!(
        atomic.iter().all(|limit| *limit >= required_limit - 0.001),
        "the rows already proved every rung below {required_limit} infeasible, so the atomic \
         pass must not probe one: {atomic:?}",
    );
}

#[test]
fn invalid_usage_limit_is_rejected_before_model_building() {
    let graph = vadd_floor_graph();
    let device = select_device("u280").expect("u280");
    assert!(matches!(
        place(
            &graph,
            &device,
            Flat,
            Retry {
                base: 0.0,
                ceiling: MAX_USAGE_LIMIT
            },
            &first()
        ),
        Err(IlpError::InvalidLimit { .. })
    ));

    validate_limits(DEFAULT_USAGE_LIMIT, MAX_USAGE_LIMIT, Some(0.0))
        .expect("a zero override can exclude block resources");
}

#[test]
fn area_limited_empty_domain_retries_through_the_usage_ceiling() {
    // The first case becomes legal on the regular 0.72 step. The second
    // remains illegal at 0.94 and verifies that the exact 0.95 ceiling is
    // attempted instead of being skipped by a 0.02 increment.
    for lut in [719, 949] {
        let graph = single_task_floor_graph(lut);
        let result = place(&graph, &one_slot_device(1000), Flat, ORDINARY, &first())
            .expect("area-only domain failure should retry");
        assert_eq!(result.regions.first(), Some(&(0, 0)));
    }
}

#[test]
fn exact_usage_limit_disables_infeasibility_retries() {
    let graph = vadd_floor_graph();
    let device = select_device("u280").expect("u280");

    let ordinary_solver = respond(|_, _| LpStatus::Infeasible);
    assert!(matches!(
        place(&graph, &device, Flat, ORDINARY, &ordinary_solver),
        Err(IlpError::Infeasible { limit, .. }) if limit == MAX_USAGE_LIMIT
    ));
    assert!(
        ordinary_solver.models.borrow().len() > 1,
        "ordinary floorplanning must retain utilization retries",
    );

    for (usage, expected) in [
        (fixed(DEFAULT_USAGE_LIMIT), DEFAULT_USAGE_LIMIT),
        (WITH_MARGIN, 0.7),
    ] {
        let exact_solver = respond(|_, _| LpStatus::Infeasible);
        assert!(matches!(
            place(&graph, &device, Flat, usage, &exact_solver),
            Err(IlpError::Infeasible { limit, .. }) if limit.to_bits() == expected.to_bits()
        ));
        assert_eq!(
            exact_solver.models.borrow().len(),
            1,
            "a single cap must perform only its requested solve",
        );
    }
}

/// An infeasible placement has to say which wall it hit. A design whose
/// vertices each fit but whose total does not is the common case, and naming
/// the oversubscribed resource with both numbers is what tells a user whether
/// to shrink the design or reach for a bigger part.
#[test]
fn infeasible_placement_names_the_oversubscribed_resource() {
    let graph = vadd_floor_graph();
    // vadd asks for 216 LUT and 273 FF. Ample FF, so only LUT can bind:
    // derating 200 by the 0.95 ceiling leaves 190.
    let device = one_slot_device_with_area(Area {
        lut: 200,
        ff: 100_000,
        ..Area::default()
    });
    let error = place(
        &graph,
        &device,
        Flat,
        ORDINARY,
        &respond(|_, _| LpStatus::Infeasible),
    )
    .expect_err("216 LUT cannot fit 190");

    let message = error.to_string();
    assert!(
        matches!(error, IlpError::Infeasible { limit, .. } if limit == MAX_USAGE_LIMIT),
        "got {message}",
    );
    assert!(message.contains("216 LUT"), "got {message}");
    assert!(message.contains("190 available"), "got {message}");
}

/// When every resource fits, the limit is not the binding constraint, and the
/// message must point at wires and packing rather than invent a resource.
#[test]
fn infeasible_placement_without_an_oversubscribed_resource_says_so() {
    let error = place(
        &vadd_floor_graph(),
        &one_slot_device_with_area(Area {
            lut: 100_000,
            ff: 100_000,
            ..Area::default()
        }),
        Flat,
        ORDINARY,
        &respond(|_, _| LpStatus::Infeasible),
    )
    .expect_err("the solver reports infeasible regardless");
    assert!(
        error
            .to_string()
            .contains("wire capacity or per-slot packing"),
        "got {error}",
    );
}

#[test]
fn zero_area_vertex_fits_a_zero_derated_slot() {
    // A radically small usage limit floors every scaled slot resource to
    // zero; a resource-free vertex still fits (0 <= 0) and must not be
    // rejected as candidate-less.
    let graph = single_task_floor_graph(0);
    let device = one_slot_device(1000);
    let assignment = place(&graph, &device, Flat, fixed(1e-12), &first())
        .expect("the fitting check alone decides a zero-area vertex");
    assert_eq!(assignment.regions.len(), 1);
}

/// The V80 service shell's SLR0 has no fabric for the RM. A weightless
/// vertex (a custom-RTL task has no HLS area) fits it by the numbers, and
/// its first-ranked candidate would win the tie-break, yielding a
/// `USER_SLR_ASSIGNMENT SLR0` outside `pblock_slash`.
#[test]
fn zero_area_vertex_never_lands_in_a_slot_without_fabric() {
    let graph = single_task_floor_graph(0);
    let device = select_device("v80").expect("v80 service");
    assert_eq!(device.slot(0, 0).expect("SLR0").area, Area::default());
    for strategy in [Flat, MultiLevel] {
        let assignment = place(&graph, &device, strategy, ORDINARY, &first())
            .expect("the weightless task places");
        assert_eq!(assignment.regions, [(0, 1)], "{strategy:?}");
    }
}

#[test]
fn refinement_solve_pins_the_primary_objective_and_ranks_candidates() {
    let graph = single_task_floor_graph(1);
    let device = one_slot_device(1000);
    let solver = first();
    place(&graph, &device, Flat, fixed(1.0), &solver).expect("floorplan");

    let models = solver.models.borrow();
    assert_eq!(
        models.len(),
        2,
        "primary solve plus lexicographic refinement"
    );
    let refined = &models[1];
    let pin = row(refined, "lexicographic_pin");
    assert_eq!(pin.op, Comparison::Le);
    assert!(
        (pin.rhs - 1.0).abs() < 1e-5,
        "the edge-less primary objective is its constant 1.0, plus the pin's \
         solver-tolerance slack; got {}",
        pin.rhs,
    );
    assert_eq!(
        pin.expr.constant.to_bits(),
        1.0_f64.to_bits(),
        "the pin row carries the primary objective's constant",
    );
    // The single candidate has rank 0, so the secondary objective is empty.
    assert!(refined.objective.terms.is_empty());
}

#[test]
fn permanent_anchor_conflict_does_not_retry_or_solve() {
    let graph = mmap_floor_graph();
    let device = one_slot_device(1000);
    let solver = respond(|_, _| LpStatus::Infeasible);

    assert!(matches!(
        place(&graph, &device, Flat, ORDINARY, &solver),
        Err(IlpError::AnchorUnplaceable(_))
    ));
    assert_eq!(
        solver.models.borrow().len(),
        0,
        "a utilization increase cannot repair an anchor the device cannot hold"
    );
}

#[test]
fn unsolved_status_is_not_disguised_as_a_utilization_retry() {
    let graph = vadd_floor_graph();
    let device = select_device("u280").expect("u280");
    let solver = respond(|_, _| LpStatus::NotSolved);
    assert!(matches!(
        place(&graph, &device, Flat, ORDINARY, &solver),
        Err(IlpError::NoIncumbent(LpStatus::NotSolved))
    ));
    assert_eq!(
        solver.models.borrow().len(),
        1,
        "only proven infeasibility may trigger a higher-utilization solve"
    );
}
