use std::cell::RefCell;
use std::collections::HashMap;

use super::*;
use crate::device::model::{test_grid, DeviceAnchor, DEFAULT_USAGE_LIMIT};
use crate::device::select::select_device;
use crate::graph::fixtures::{design, stream_graph, vadd_graph};
use crate::solver::{LpSolution, VarKind};
use crate::ExactInt;

fn named_terms(model: &LpModel, expr: &LinExpr) -> BTreeMap<String, f64> {
    let mut terms = BTreeMap::new();
    for &(coefficient, var) in &expr.terms {
        let index = usize::try_from(var.0).expect("variable index fits usize");
        let label = model.vars[index].label.clone();
        *terms.entry(label).or_insert(0.0) += coefficient;
    }
    terms
}

fn assert_row<'a>(
    model: &LpModel,
    name: &str,
    op: Comparison,
    rhs: f64,
    expected_terms: impl IntoIterator<Item = (f64, &'a str)>,
) {
    let row = model
        .constraints
        .iter()
        .find(|row| row.name == name)
        .unwrap_or_else(|| panic!("missing model row `{name}`"));
    assert_eq!(row.op, op, "comparison drifted for `{name}`");
    assert_eq!(
        row.rhs.to_bits(),
        rhs.to_bits(),
        "right-hand side drifted for `{name}`"
    );
    assert_eq!(
        named_terms(model, &row.expr),
        expected_terms
            .into_iter()
            .map(|(coefficient, label)| (label.to_string(), coefficient))
            .collect(),
        "coefficients drifted for `{name}`"
    );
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
        let mut solution = LpSolution {
            status,
            objective: 0.0,
            values: HashMap::new(),
        };
        if status != LpStatus::Optimal {
            return Ok(solution);
        }
        let values = &mut solution.values;
        for index in 0..u32::try_from(model.num_vars()).expect("small test model") {
            values.insert(LpVar(index), 0.0);
        }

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

/// The capacities of every region a domain list mentions.
fn domain_budgets(device: &Device, domains: &[Vec<Coor>]) -> RegionBudgets {
    let regions: Vec<Coor> = domains
        .iter()
        .flatten()
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    derate(
        &region_capacities(device, &regions).expect("capacities"),
        |_, _| DEFAULT_USAGE_LIMIT,
    )
}

fn two_slot_golden_model(graph: &FloorGraph) -> FloorplanModel {
    let bottom = Coor::slot(0, 0);
    let top = Coor::slot(0, 1);
    let device = two_slot_golden_device();
    let domains = vec![vec![bottom, top]; graph.vertices().len()];
    FloorplanModel::build(
        graph,
        &device,
        &domains,
        &domain_budgets(&device, &domains),
        &[Cut {
            name: "y=0".to_string(),
            lhs: vec![bottom],
            rhs: vec![top],
            capacity: 34,
        }],
    )
    .expect("golden model")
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
    let graph = vadd_floor_graph();
    let bottom = Coor::slot(0, 0);
    let top = Coor::slot(0, 1);
    let model = two_slot_golden_model(&graph);
    let lp = &model.lp;

    let bottom_name = bottom.region_name();
    let top_name = top.region_name();
    let producer_x = [format!("x_A_0_{bottom_name}"), format!("x_A_0_{top_name}")];
    let consumer_x = [format!("x_B_0_{bottom_name}"), format!("x_B_0_{top_name}")];
    let route_y = ["y_0_0_0", "y_0_0_1", "y_0_1_0", "y_0_1_1"];

    assert_eq!(lp.num_vars(), 8, "four sparse x plus four sparse y");
    assert!(lp.vars.iter().all(|var| var.kind == VarKind::Binary
        && var.lower.to_bits() == 0.0_f64.to_bits()
        && var.upper.to_bits() == 1.0_f64.to_bits()));
    assert_eq!(
        lp.vars
            .iter()
            .map(|var| var.label.as_str())
            .collect::<BTreeSet<_>>(),
        producer_x
            .iter()
            .chain(&consumer_x)
            .map(String::as_str)
            .chain(route_y.iter().copied())
            .collect()
    );

    assert_eq!(lp.num_constraints(), 18);
    for (name, vars) in [("vertex_A_0", &producer_x), ("vertex_B_0", &consumer_x)] {
        assert_row(
            lp,
            name,
            Comparison::Eq,
            1.0,
            vars.iter().map(|label| (1.0, label.as_str())),
        );
    }
    assert_row(
        lp,
        "route_0",
        Comparison::Eq,
        1.0,
        route_y.iter().map(|label| (1.0, *label)),
    );
    for (name, terms) in [
        (
            "edge_0_src_0",
            [(1.0, route_y[0]), (1.0, route_y[1]), (-1.0, &producer_x[0])],
        ),
        (
            "edge_0_src_1",
            [(1.0, route_y[2]), (1.0, route_y[3]), (-1.0, &producer_x[1])],
        ),
        (
            "edge_0_dst_0",
            [(1.0, route_y[0]), (1.0, route_y[2]), (-1.0, &consumer_x[0])],
        ),
        (
            "edge_0_dst_1",
            [(1.0, route_y[1]), (1.0, route_y[3]), (-1.0, &consumer_x[1])],
        ),
    ] {
        assert_row(lp, name, Comparison::Eq, 0.0, terms);
    }

    assert_eq!(
        lp.constraints
            .iter()
            .filter(|row| row.name.starts_with("node_"))
            .count(),
        10,
        "five resource rows per active slot"
    );
    assert_row(
        lp,
        "cut_y=0_capacity",
        Comparison::Le,
        34.0,
        [(35.0, route_y[1]), (35.0, route_y[2])],
    );

    assert_eq!(lp.objective.constant.to_bits(), 1.0_f64.to_bits());
    assert_eq!(
        named_terms(lp, &lp.objective),
        BTreeMap::from([
            (route_y[1].to_string(), 10_500.0),
            (route_y[2].to_string(), 10_500.0),
        ]),
        "35-bit width times the vertically penalized 150-unit distance"
    );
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

    let model = FloorplanModel::build(
        &graph,
        &device,
        &domains,
        &domain_budgets(&device, &domains),
        &[],
    )
    .expect("model");

    assert_eq!(model.lp.objective.constant.to_bits(), 1.0_f64.to_bits());
    assert_eq!(
        named_terms(&model.lp, &model.lp.objective),
        BTreeMap::from([
            ("y_0_0_0".to_string(), 378_600.0),
            ("y_0_1_0".to_string(), 63_100.0),
        ]),
        "1262-bit width times the anchored quarter-unit distances to the \
         bottom and top reader candidates"
    );
}

/// Each active region gets one capacity row per resource. The logic rows are
/// where a crossing's generated Head registers are reserved, so that cost is
/// visible to placement rather than discovered after routing.
#[test]
fn resource_rows_reserve_task_area_and_crossing_head_registers() {
    let graph = vadd_floor_graph();
    let model = two_slot_golden_model(&graph);
    let lp = &model.lp;
    let bottom_name = Coor::slot(0, 0).region_name();
    let top_name = Coor::slot(0, 1).region_name();
    let producer_x = [format!("x_A_0_{bottom_name}"), format!("x_A_0_{top_name}")];
    let consumer_x = [format!("x_B_0_{bottom_name}"), format!("x_B_0_{top_name}")];

    assert_eq!(
        lp.constraints
            .iter()
            .filter(|row| row.name.starts_with("node_"))
            .count(),
        10,
        "five resource rows per active slot"
    );
    for (region, producer, consumer) in [
        (&bottom_name, &producer_x[0], &consumer_x[0]),
        (&top_name, &producer_x[1], &consumer_x[1]),
    ] {
        assert_row(
            lp,
            &format!("node_{region}_LUT_usage"),
            Comparison::Le,
            700.0,
            [(100.0, producer.as_str()), (116.0, consumer.as_str())],
        );
    }
    // A -> B is 35 wires and its Head lands wherever A does, so the crossing
    // term appears in A's region row, not B's.
    for (region, producer, consumer, crossing) in [
        (&bottom_name, &producer_x[0], &consumer_x[0], "y_0_0_1"),
        (&top_name, &producer_x[1], &consumer_x[1], "y_0_1_0"),
    ] {
        assert_row(
            lp,
            &format!("node_{region}_FF_usage"),
            Comparison::Le,
            700.0,
            [
                (200.0, producer.as_str()),
                (73.0, consumer.as_str()),
                (35.0, crossing),
            ],
        );
    }
}

#[test]
fn parallel_streams_share_one_placement_edge_plane() {
    let graph = parallel_floor_graph(2);
    let model = two_slot_golden_model(&graph);
    let route_y = ["y_0_0_0", "y_0_0_1", "y_0_1_0", "y_0_1_1"];

    assert_eq!(graph.streams().len(), 2);
    assert_eq!(graph.placement_edges().len(), 1);
    assert_eq!(graph.placement_edges()[0].width, 70);
    assert_eq!(
        model
            .lp
            .vars
            .iter()
            .filter(|var| var.label.starts_with("y_"))
            .count(),
        4,
        "one endpoint pair allocates one sparse y plane"
    );
    assert_row(
        &model.lp,
        "cut_y=0_capacity",
        Comparison::Le,
        34.0,
        [(70.0, route_y[1]), (70.0, route_y[2])],
    );
    assert_eq!(
        named_terms(&model.lp, &model.lp.objective),
        BTreeMap::from([
            (route_y[1].to_string(), 21_000.0),
            (route_y[2].to_string(), 21_000.0),
        ])
    );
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
        &domains,
        &budgets,
        &find_cuts_for_regions(&device, &regions),
    )
    .expect("model");
    let x_count = model
        .lp
        .vars
        .iter()
        .filter(|var| var.label.starts_with("x_"))
        .count();
    assert_eq!(
        x_count, 13,
        "six candidates per movable task and one exact bank terminal"
    );

    let stream_graph = vadd_floor_graph();
    let a = stream_graph.index_of("A_0").expect("A");
    let b = stream_graph.index_of("B_0").expect("B");
    let mut sparse_domains = vec![Vec::new(); stream_graph.vertices().len()];
    sparse_domains[a] = vec![Coor::slot(0, 0), Coor::slot(1, 0)];
    sparse_domains[b] = vec![Coor::slot(0, 0), Coor::slot(1, 0)];
    let sparse_model = FloorplanModel::build(
        &stream_graph,
        &device,
        &sparse_domains,
        &domain_budgets(&device, &sparse_domains),
        &[],
    )
    .expect("sparse model");
    let y_count = sparse_model
        .lp
        .vars
        .iter()
        .filter(|var| var.label.starts_with("y_"))
        .count();
    assert_eq!(
        y_count, 4,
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
    let result = floorplan_with_strategy(
        &graph,
        &device,
        DEFAULT_USAGE_LIMIT,
        (DEFAULT_USAGE_LIMIT).max(MAX_USAGE_LIMIT),
        PartitionStrategy::MultiLevel,
        &solver,
        &SolveOpts::default(),
    )
    .expect("multilevel floorplan");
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

    let result = floorplan_with_strategy(
        &graph,
        &device,
        1.0,
        1.0_f64.max(MAX_USAGE_LIMIT),
        PartitionStrategy::MultiLevel,
        &solver,
        &SolveOpts::default(),
    )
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

    floorplan_with_exact_resource_caps(
        &graph,
        &device,
        logic_limit,
        block_limit,
        PartitionStrategy::MultiLevel,
        &solver,
        &SolveOpts::default(),
    )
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
        &domains,
        &budgets,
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
    let model = FloorplanModel::build(
        &graph,
        &device,
        &domains,
        &domain_budgets(&device, &domains),
        &[],
    )
    .expect("model");

    let missing = LpSolution {
        status: LpStatus::Optimal,
        objective: 0.0,
        values: HashMap::new(),
    };
    assert!(matches!(
        model.read_back(&graph, &domains, &missing),
        Err(IlpError::InvalidSolution(_))
    ));

    let mut values = HashMap::new();
    for row in &model.x {
        values.insert(row[0], 0.5);
        values.insert(row[1], 0.5);
    }
    let fractional = LpSolution {
        status: LpStatus::Optimal,
        objective: 0.0,
        values,
    };
    assert!(matches!(
        model.read_back(&graph, &domains, &fractional),
        Err(IlpError::InvalidSolution(_))
    ));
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
    let model = FloorplanModel::build(&graph, &device, &domains, &budgets, &[]).expect("model");
    let total_lut = device.island_area(&region).expect("area").lut.as_f64();
    let max = model
        .lp
        .constraints
        .iter()
        .find(|constraint| constraint.name == format!("node_{}_LUT_usage", region.region_name()))
        .expect("max");
    assert!(
        total_lut.mul_add(-0.5, max.rhs).abs() < f64::EPSILON,
        "slot-specific maximum is based on total, not globally derated, capacity"
    );
}

#[test]
fn exact_multilevel_caps_apply_to_row_and_atomic_resource_rows() {
    let graph = vadd_floor_graph();
    let device = select_device("u280").expect("u280");
    let solver = first();
    let logic_limit = 0.7;
    let block_limit = 0.8;

    floorplan_with_exact_resource_caps(
        &graph,
        &device,
        logic_limit,
        block_limit,
        PartitionStrategy::MultiLevel,
        &solver,
        &SolveOpts::default(),
    )
    .expect("exact multilevel floorplan");

    let baseline_solver = first();
    floorplan_with_strategy(
        &graph,
        &device,
        logic_limit,
        logic_limit,
        PartitionStrategy::MultiLevel,
        &baseline_solver,
        &SolveOpts::default(),
    )
    .expect("single-cap multilevel floorplan");

    let models = solver.models.borrow();
    let baseline_models = baseline_solver.models.borrow();
    assert_eq!(
        models.len(),
        4,
        "row and atomic iterations, each a primary solve and its refinement"
    );
    assert_eq!(baseline_models.len(), models.len());
    for ((model, baseline), region) in models
        .iter()
        .step_by(2)
        .zip(baseline_models.iter().step_by(2))
        .zip([Coor::span(0, 0, device.cols - 1, 0), Coor::slot(0, 0)])
    {
        assert_eq!(model.num_vars(), baseline.num_vars());
        assert_eq!(model.num_constraints(), baseline.num_constraints());
        assert_eq!(
            model
                .vars
                .iter()
                .map(|variable| variable.label.as_str())
                .collect::<Vec<_>>(),
            baseline
                .vars
                .iter()
                .map(|variable| variable.label.as_str())
                .collect::<Vec<_>>(),
            "the cap policy must not add or remove variables",
        );
        assert_eq!(model.objective, baseline.objective);
        for row in &model.constraints {
            let baseline_row = baseline
                .constraints
                .iter()
                .find(|candidate| candidate.name == row.name)
                .expect("baseline row");
            assert_eq!(row.op, baseline_row.op);
            assert_eq!(row.expr, baseline_row.expr);
        }

        let area = device.island_area(&region).expect("region area");
        for resource in Resource::ALL {
            let row = model
                .constraints
                .iter()
                .find(|row| {
                    row.name == format!("node_{}_{}_usage", region.region_name(), resource.name())
                })
                .expect("resource row");
            // Both groups floor onto whole resources, exactly as the candidate
            // filter does; only the fraction they floor differs.
            let expected = match resource {
                Resource::Ff | Resource::Lut => {
                    scaled_amount(resource.amount(&area), logic_limit).as_f64()
                }
                Resource::Bram18k | Resource::Dsp | Resource::Uram => {
                    scaled_amount(resource.amount(&area), block_limit).as_f64()
                }
            };
            assert_eq!(
                row.rhs.to_bits(),
                expected.to_bits(),
                "{} cap drifted for {}",
                resource.name(),
                region.region_name(),
            );
        }
    }
}

#[test]
fn exact_flat_candidates_keep_one_resource_cap() {
    let graph = vadd_floor_graph();
    let device = select_device("u280").expect("u280");
    let solver = first();
    let logic_limit = 0.7;

    floorplan_with_exact_resource_caps(
        &graph,
        &device,
        logic_limit,
        0.8,
        PartitionStrategy::Flat,
        &solver,
        &SolveOpts::default(),
    )
    .expect("exact flat floorplan");

    let models = solver.models.borrow();
    assert_eq!(
        models.len(),
        2,
        "primary solve plus lexicographic refinement"
    );
    let region = Coor::slot(0, 0);
    let area = device.island_area(&region).expect("slot area");
    for resource in Resource::ALL {
        let row = models[0]
            .constraints
            .iter()
            .find(|row| {
                row.name == format!("node_{}_{}_usage", region.region_name(), resource.name())
            })
            .expect("resource row");
        let expected = scaled_amount(resource.amount(&area), logic_limit).as_f64();
        assert_eq!(
            row.rhs.to_bits(),
            expected.to_bits(),
            "flat {} unexpectedly received a block margin",
            resource.name(),
        );
    }
}

#[test]
fn exact_multilevel_candidate_filter_honors_block_overrides() {
    let graph = single_task_floor_graph_with_area(Area {
        bram_18k: 75,
        ..Area::default()
    });
    let mut device = one_slot_device(1_000);
    device.slots[0].area.bram_18k = 100;

    floorplan_with_exact_resource_caps(
        &graph,
        &device,
        0.7,
        0.8,
        PartitionStrategy::MultiLevel,
        &first(),
        &SolveOpts::default(),
    )
    .expect("the block margin must keep the task in the candidate domain");

    assert!(matches!(
        floorplan_with_exact_resource_caps(
            &graph,
            &device,
            0.7,
            0.8,
            PartitionStrategy::Flat,
            &first(),
            &SolveOpts::default(),
        ),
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
    let model = FloorplanModel::build(
        &graph,
        &device,
        &domains,
        &domain_budgets(&device, &domains),
        &[],
    )
    .expect("model");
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
    assert_eq!(select_strategy(&u280, 299), PartitionStrategy::Flat);
    assert_eq!(select_strategy(&u280, 300), PartitionStrategy::MultiLevel);
    assert_eq!(select_strategy(&u280, 801), PartitionStrategy::MultiLevel);

    let vck = select_device("vck190").expect("vck190");
    assert_eq!(select_strategy(&vck, 300), PartitionStrategy::Flat);
}

#[test]
fn auto_strategy_counts_unique_endpoint_pairs() {
    let graph = parallel_floor_graph(300);
    let device = select_device("u280").expect("u280");

    assert_eq!(graph.streams().len(), 300);
    assert_eq!(graph.placement_edges().len(), 1);
    assert_eq!(
        resolve_strategy(&graph, &device, PartitionStrategy::Auto),
        PartitionStrategy::Flat,
        "parallel FIFOs form one placement edge for schedule selection"
    );
}

#[test]
fn flat_floorplan_assigns_every_vertex_without_cbc() {
    let graph = vadd_floor_graph();
    let device = select_device("u280").expect("u280");
    let result = floorplan_with_strategy(
        &graph,
        &device,
        DEFAULT_USAGE_LIMIT,
        (DEFAULT_USAGE_LIMIT).max(MAX_USAGE_LIMIT),
        PartitionStrategy::Flat,
        &first(),
        &SolveOpts::default(),
    )
    .expect("placement");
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
        let result = floorplan_with_strategy(
            &single_task_floor_graph(1),
            &device,
            DEFAULT_USAGE_LIMIT,
            MAX_USAGE_LIMIT,
            PartitionStrategy::Flat,
            &solver,
            &SolveOpts::default(),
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

    floorplan_with_strategy(
        &graph,
        &device,
        DEFAULT_USAGE_LIMIT,
        MAX_USAGE_LIMIT,
        PartitionStrategy::MultiLevel,
        &solver,
        &SolveOpts::default(),
    )
    .expect("multilevel placement");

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
        floorplan_with_strategy(
            &graph,
            &device,
            0.0,
            0.0_f64.max(MAX_USAGE_LIMIT),
            PartitionStrategy::Flat,
            &first(),
            &SolveOpts::default()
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
        let result = floorplan_with_strategy(
            &graph,
            &one_slot_device(1000),
            DEFAULT_USAGE_LIMIT,
            (DEFAULT_USAGE_LIMIT).max(MAX_USAGE_LIMIT),
            PartitionStrategy::Flat,
            &first(),
            &SolveOpts::default(),
        )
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
        floorplan_with_strategy(&graph, &device, DEFAULT_USAGE_LIMIT, (DEFAULT_USAGE_LIMIT).max(MAX_USAGE_LIMIT), PartitionStrategy::Flat, &ordinary_solver, &SolveOpts::default()),
        Err(IlpError::Infeasible { limit, .. }) if limit == MAX_USAGE_LIMIT
    ));
    assert!(
        ordinary_solver.models.borrow().len() > 1,
        "ordinary floorplanning must retain utilization retries",
    );

    let exact_solver = respond(|_, _| LpStatus::Infeasible);
    assert!(matches!(
        floorplan_with_strategy(
            &graph,
            &device,
            DEFAULT_USAGE_LIMIT,
            DEFAULT_USAGE_LIMIT,
            PartitionStrategy::Flat,
            &exact_solver,
            &SolveOpts::default(),
        ),
        Err(IlpError::Infeasible { limit, .. }) if limit == DEFAULT_USAGE_LIMIT
    ));
    assert_eq!(
        exact_solver.models.borrow().len(),
        1,
        "an exact DSE candidate must perform only its requested solve",
    );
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
    let error = floorplan_with_strategy(
        &graph,
        &device,
        DEFAULT_USAGE_LIMIT,
        MAX_USAGE_LIMIT,
        PartitionStrategy::Flat,
        &respond(|_, _| LpStatus::Infeasible),
        &SolveOpts::default(),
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
    let error = floorplan_with_strategy(
        &vadd_floor_graph(),
        &one_slot_device_with_area(Area {
            lut: 100_000,
            ff: 100_000,
            ..Area::default()
        }),
        DEFAULT_USAGE_LIMIT,
        MAX_USAGE_LIMIT,
        PartitionStrategy::Flat,
        &respond(|_, _| LpStatus::Infeasible),
        &SolveOpts::default(),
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
    let assignment = floorplan_with_strategy(
        &graph,
        &device,
        1e-12,
        1e-12,
        PartitionStrategy::Flat,
        &first(),
        &SolveOpts::default(),
    )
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
    for strategy in [PartitionStrategy::Flat, PartitionStrategy::MultiLevel] {
        let assignment = floorplan_with_strategy(
            &graph,
            &device,
            DEFAULT_USAGE_LIMIT,
            MAX_USAGE_LIMIT,
            strategy,
            &first(),
            &SolveOpts::default(),
        )
        .expect("the weightless task places");
        assert_eq!(assignment.regions, [(0, 1)], "{strategy:?}");
    }
}

#[test]
fn refinement_solve_pins_the_primary_objective_and_ranks_candidates() {
    let graph = single_task_floor_graph(1);
    let device = one_slot_device(1000);
    let solver = first();
    floorplan_with_strategy(
        &graph,
        &device,
        1.0,
        1.0,
        PartitionStrategy::Flat,
        &solver,
        &SolveOpts::default(),
    )
    .expect("floorplan");

    let models = solver.models.borrow();
    assert_eq!(
        models.len(),
        2,
        "primary solve plus lexicographic refinement"
    );
    let refined = &models[1];
    let pin = refined
        .constraints
        .iter()
        .find(|constraint| constraint.name == "lexicographic_pin")
        .expect("the primary objective must be pinned");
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
        floorplan_with_strategy(
            &graph,
            &device,
            DEFAULT_USAGE_LIMIT,
            (DEFAULT_USAGE_LIMIT).max(MAX_USAGE_LIMIT),
            PartitionStrategy::Flat,
            &solver,
            &SolveOpts::default(),
        ),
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
        floorplan_with_strategy(
            &graph,
            &device,
            DEFAULT_USAGE_LIMIT,
            (DEFAULT_USAGE_LIMIT).max(MAX_USAGE_LIMIT),
            PartitionStrategy::Flat,
            &solver,
            &SolveOpts::default()
        ),
        Err(IlpError::NoIncumbent(LpStatus::NotSolved))
    ));
    assert_eq!(
        solver.models.borrow().len(),
        1,
        "only proven infeasibility may trigger a higher-utilization solve"
    );
}
