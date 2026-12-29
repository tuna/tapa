//! Conformance and round-trip tests for the `tapa-ir` task-graph model.
//!
//! `Graph` and `Design` are aliases of the same `TaskGraph`, so one suite
//! covers both of its roles: the `tapacc`-output fixtures under
//! `testdata/task-graph/` and the post-synthesis design fixture under
//! `testdata/golden/vadd/`.

use serde_json::{json, Value};
use tapa_ir::port::ArgCategory;
use tapa_ir::task::TaskLevel;
use tapa_ir::{ParseError, TaskGraph};

const VADD_GRAPH: &str = "task-graph/vadd.json";
const VADD_DESIGN: &str = "golden/vadd/design.json";
const MMAP_PORTS: &str = "task-graph/mmap_ports.json";

fn fixture(name: &str) -> String {
    let path = format!("{}/../testdata/{name}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {path}: {e}"))
}

fn design(path: &str) -> TaskGraph {
    TaskGraph::from_json(&fixture(path)).unwrap_or_else(|e| panic!("parse {path}: {e}"))
}

/// Start schema checks from a complete analyzer document. Edit the raw
/// fields so defaults and validation still run at the parsing boundary.
fn vadd_document() -> Value {
    serde_json::from_str(&fixture(VADD_GRAPH)).expect("read graph fixture")
}

fn reject(doc: &Value, expected_path: &str, detail: &str) {
    let error = TaskGraph::from_json(&doc.to_string()).expect_err(detail);
    let ParseError::Schema { path, message } = error else {
        panic!("expected schema error for {detail}, got {error}");
    };
    assert_eq!(path, expected_path, "{message}");
    assert!(message.contains(detail), "{path}: {message}");
}

fn to_json(graph: &TaskGraph) -> String {
    serde_json::to_string_pretty(graph).expect("serialize design")
}

/// The compact wire form pins field order, sorted task keys and the
/// omission of absent annotations on the upper task. The lower task
/// exercises emitted clock and area fields.
fn canonical_design_json() -> &'static str {
    concat!(
        r#"{"schema_version":4,"top":"VecAdd","target":"xilinx-vitis","cflags":["-std=c++17"],"tasks":"#,
        r#"{"Add":{"level":"lower","srcs":["Add.cpp"],"include_dirs":[],"defines":[],"readable_name":"Add","#,
        r#""synth":"hls","ports":[{"cat":"istream","name":"a","type":"float","#,
        r#""width":32}],"tasks":{},"fifos":{},"clock_period":2342,"#,
        r#""self_area":{"lut":414,"ff":0,"bram_18k":0,"dsp":0,"uram":0},"#,
        r#""total_area":{"lut":414,"ff":0,"bram_18k":0,"dsp":0,"uram":0}},"#,
        r#""VecAdd":{"level":"upper","srcs":["VecAdd.cpp"],"include_dirs":[],"defines":[],"#,
        r#""readable_name":"VecAdd","synth":"hls","ports":[],"#,
        r#""tasks":{"Add":[{"args":{"a":{"arg":"a_q","cat":"istream"}},"step":0,"position":0}]},"#,
        r#""fifos":{"a_q":{"depth":2,"consumed_by":["Add",0],"#,
        r#""produced_by":null}}}}}"#,
    )
}

/// Both the analyzer graph and the annotated design preserve this topology.
#[test]
fn vadd_structure_and_round_trip() {
    for path in [VADD_GRAPH, VADD_DESIGN] {
        let graph = design(path);
        assert_eq!(graph.top, "VecAdd", "{path}");
        assert_eq!(graph.target.as_str(), "xilinx-hls", "{path}");
        assert_eq!(graph.tasks.len(), 4, "{path}");

        let top = &graph.tasks["VecAdd"];
        assert_eq!(top.level, TaskLevel::Upper, "{path}");
        assert_eq!(top.ports.len(), 4, "{path}");
        assert_eq!(top.tasks.len(), 3, "{path}");
        assert_eq!(top.fifos.len(), 3, "{path}");

        let add = &graph.tasks["Add"];
        assert_eq!(add.level, TaskLevel::Lower, "{path}");
        assert!(add.tasks.is_empty() && add.fifos.is_empty(), "{path}");
        assert_eq!(add.ports.len(), 4, "{path}");
        let [call] = top.tasks["Add"].as_slice() else {
            panic!("expected one Add call in {path}")
        };
        assert_eq!(call.args.len(), 4, "{path}");
        assert_eq!(call.args["a"].name(), Some("a_q"), "{path}");
        assert_eq!(call.args["a"].cat, ArgCategory::Istream, "{path}");

        let fifo = &top.fifos["a_q"];
        assert_eq!(fifo.depth, Some(2), "{path}");
        let consumer = fifo.consumed_by.as_ref().expect("consumer");
        assert_eq!((consumer.0.as_str(), consumer.1), ("Add", 0), "{path}");
        assert_eq!(
            fifo.produced_by.as_ref().expect("producer").0,
            "Mmap2Stream",
            "{path}"
        );
        assert_round_trip(&graph);
    }
}

#[test]
fn vadd_rtl_annotations_preserved() {
    let d = design(VADD_DESIGN);
    let m2s = &d.tasks["Mmap2Stream"];
    let area = m2s.self_area.expect("has self area");
    assert_eq!(area.lut, 414, "LUT value");
    assert_eq!(m2s.total_area, Some(area), "leaf total area");
    assert_eq!(
        m2s.clock_period,
        Some(tapa_ir::ClockPeriod::from_picoseconds(2342)),
        "clock_period"
    );
}

/// An empty area lacks counts. A single measured zero supplies one.
#[test]
fn empty_area_annotation_reads_as_unannotated() {
    let d = design(VADD_DESIGN);
    let stream2mmap = &d.tasks["Stream2Mmap"];
    assert_eq!(stream2mmap.self_area, None, "empty self_area is no data");
    let top = &d.tasks["VecAdd"];
    assert_eq!(top.total_area, None, "empty total_area is no data");
    let mut doc = serde_json::to_value(d).unwrap();
    doc["tasks"]["VecAdd"]["total_area"] = json!({"lut": 0});
    let graph = TaskGraph::from_json(&doc.to_string()).unwrap();
    assert_eq!(
        graph.tasks["VecAdd"].total_area,
        Some(tapa_ir::Area::default())
    );
}

#[test]
fn one_binding_cannot_name_two_declared_ports() {
    let mut graph = design(VADD_GRAPH);
    let ports = &mut graph.tasks.get_mut("Add").expect("child").ports;
    ports.push(ports[0].clone());
    let error = TaskGraph::from_json(&to_json(&graph)).expect_err("duplicate input");
    let message = error.to_string();
    assert!(message.contains("tasks.Add.ports[4].name"), "{message}");
    assert!(message.contains("declares port `a` twice"), "{message}");
}

#[test]
fn repeated_graph_keys_cannot_overwrite_the_first_binding() {
    let graph = vadd_document();
    let compact = graph.to_string();
    for (path, key) in [
        ("/tasks", "Add"),
        ("/tasks/VecAdd/tasks", "Add"),
        ("/tasks/VecAdd/fifos", "a_q"),
        ("/tasks/VecAdd/tasks/Add/0/args", "a"),
    ] {
        let member = format!(r#""{key}":{}"#, graph.pointer(path).unwrap()[key]);
        let raw = compact.replacen(&member, &format!("{member},{member}"), 1);
        let error = TaskGraph::from_json(&raw).expect_err(path).to_string();
        assert!(
            error.contains(&format!("duplicate key `{key}`")),
            "{path}: {error}"
        );
    }
}

#[test]
fn channelized_mmap_port_deserializes() {
    let g = design(MMAP_PORTS);
    let top = &g.tasks["Top"];
    let data_port = top
        .ports
        .iter()
        .find(|p| p.name == "data")
        .expect("data port");
    assert_eq!(data_port.cat, ArgCategory::Mmap, "data is an mmap port");
    assert_eq!(data_port.chan_count, Some(4), "chan_count preserved");
    assert_eq!(data_port.chan_size, Some(1024), "chan_size preserved");
}

#[test]
fn all_category_variants_in_fixture() {
    let g = design(MMAP_PORTS);
    let ports = &g.tasks["Top"].ports;
    let cats: Vec<_> = ports.iter().map(|p| p.cat).collect();
    assert!(cats.contains(&ArgCategory::Mmap), "has mmap");
    assert!(cats.contains(&ArgCategory::AsyncMmap), "has async_mmap");
    assert!(cats.contains(&ArgCategory::Istreams), "has istreams");
    assert!(cats.contains(&ArgCategory::Ostreams), "has ostreams");
}

#[test]
fn negative_step_accepted() {
    let mut doc = vadd_document();
    doc["tasks"]["Idle"] = json!({
        "level":"lower", "synth":"hls", "readable_name":"Idle",
        "srcs":["Idle.cpp"], "include_dirs":[], "defines":[], "ports":[]
    });
    doc["tasks"]["VecAdd"]["tasks"]["Idle"] = json!([{"args":{}, "step":-1}]);
    let graph = TaskGraph::from_json(&doc.to_string()).expect("parse negative step");
    assert_eq!(graph.tasks["VecAdd"].tasks["Idle"][0].step, -1);
}

/// Template specializations and plain task names use the same field.
#[test]
fn readable_name_is_typed_and_round_trips() {
    let mut doc = vadd_document();
    doc["tasks"]["VecAdd"]["readable_name"] = json!("Compute<float, 4>");
    let graph = TaskGraph::from_json(&doc.to_string()).expect("parse readable name");
    assert_eq!(graph.tasks["VecAdd"].readable_name, "Compute<float, 4>");
    assert_eq!(graph.tasks["Add"].readable_name, "Add");
    assert_round_trip(&graph);
}

/// Missing analyzer metadata must identify both the task and the field.
#[test]
fn readable_name_and_source_manifest_fields_are_required() {
    for field in ["readable_name", "srcs", "include_dirs", "defines"] {
        let mut doc = vadd_document();
        doc["tasks"]["Add"]
            .as_object_mut()
            .unwrap()
            .remove(field)
            .unwrap();
        reject(&doc, "tasks.Add", field);
    }
}

#[test]
fn consumer_only_fifo() {
    let mut doc: Value = serde_json::from_str(canonical_design_json()).unwrap();
    doc["tasks"]["VecAdd"]["fifos"]["a_q"] = json!({"consumed_by": ["Add", 0]});
    let graph = TaskGraph::from_json(&doc.to_string()).expect("parse consumer-only FIFO");
    let fifo = &graph.tasks["VecAdd"].fifos["a_q"];
    assert_eq!(fifo.consumed_by.as_ref().expect("consumer").0, "Add");
    assert_eq!(fifo.produced_by, None);
    assert_eq!(fifo.depth, None);
}

#[test]
fn mmap_port_category_round_trips() {
    let json = r#"{
        "schema_version": 4,
        "top": "T", "target": "xilinx-hls",
        "tasks": {"T": {"level": "lower", "srcs": ["T.cpp"], "include_dirs": [], "defines": [], "synth": "hls",
            "readable_name": "T",
            "ports": [{"cat": "mmap", "name": "data", "type": "float*", "width": 32}]}}
    }"#;
    let d = TaskGraph::from_json(json).expect("parse mmap port");
    assert_eq!(d.tasks["T"].ports[0].cat, ArgCategory::Mmap);
    let serialized = to_json(&d);
    assert!(serialized.contains(r#""mmap""#), "round-trips as mmap");
}

fn assert_round_trip(graph: &TaskGraph) {
    let decoded = TaskGraph::from_json(&to_json(graph)).expect("reparse");
    assert_eq!(graph, &decoded, "round-trip equality");
}

#[test]
fn mmap_ports_round_trip() {
    assert_round_trip(&design(MMAP_PORTS));
}

#[test]
fn round_trip_byte_equal() {
    let json = canonical_design_json();
    let design = TaskGraph::from_json(json).expect("parse canonical task graph");
    assert_eq!(
        serde_json::to_string(&design).expect("serialize"),
        json,
        "round-trip must preserve the byte sequence",
    );
}

/// `tasks` is a `BTreeMap`, so keys come out alphabetically — the sorted
/// order `tapa analyze` writes — regardless of the order they arrived in.
/// The payload here lists `VecAdd` before `Add` on purpose: an insertion-
/// ordered map (`IndexMap`) would echo the input order and fail.
#[test]
fn task_order_is_sorted_not_as_written() {
    let json = concat!(
        r#"{"schema_version": 4, "top": "VecAdd", "target": "xilinx-hls", "cflags": [], "tasks": {"#,
        r#""VecAdd": {"level": "upper", "srcs": ["VecAdd.cpp"], "include_dirs": [], "defines": [], "readable_name": "VecAdd", "#,
        r#""synth": "hls", "ports": [], "tasks": {}, "fifos": {}}, "#,
        r#""Add": {"level": "lower", "srcs": ["Add.cpp"], "include_dirs": [], "defines": [], "readable_name": "Add", "#,
        r#""synth": "hls", "ports": [], "tasks": {}, "fifos": {}}}}"#,
    );
    let design = TaskGraph::from_json(json).expect("parse");
    let names: Vec<&str> = design.tasks.keys().map(String::as_str).collect();
    assert_eq!(
        names,
        vec!["Add", "VecAdd"],
        "task keys must sort alphabetically, not follow input order",
    );

    // The emitted form is sorted too, not just the in-memory map.
    let json = serde_json::to_string(&design).expect("serialize");
    let reparsed = TaskGraph::from_json(&json).expect("reparse");
    let emitted: Vec<&str> = reparsed.tasks.keys().map(String::as_str).collect();
    assert_eq!(emitted, vec!["Add", "VecAdd"], "sorted order survives emit");
}

/// A frontend payload is one JSON document. Trailing output must not be
/// discarded after a valid graph prefix.
#[test]
fn graph_parser_rejects_trailing_data() {
    for path in [VADD_GRAPH, VADD_DESIGN] {
        let json = fixture(path);
        let graph = TaskGraph::from_json(&json).expect("parse valid fixture");
        let padded = format!("{json}\n\t\r ");
        assert_eq!(
            TaskGraph::from_json(&padded).expect("trailing whitespace is valid"),
            graph,
            "JSON whitespace must not change the graph",
        );

        for suffix in [json.as_str(), "\nnot-json", " []"] {
            let malformed = format!("{json}{suffix}");
            TaskGraph::from_json(&malformed)
                .expect_err("a graph must consume the entire JSON payload");
        }
    }
}

#[test]
fn unknown_fields_are_rejected_at_their_own_scope() {
    let mut doc = vadd_document();
    doc["bogus"] = json!(true);
    reject(&doc, "bogus", "unknown field `bogus`");

    let mut doc = vadd_document();
    doc["tasks"]["Add"]["bogus_field"] = json!(1);
    reject(&doc, "tasks.Add.bogus_field", "unknown field `bogus_field`");
}

#[test]
fn missing_top_field() {
    let mut doc = vadd_document();
    doc.as_object_mut().unwrap().remove("top").unwrap();
    reject(&doc, ".", "missing field `top`");
}

#[test]
fn invalid_level_rejected() {
    let mut doc = vadd_document();
    doc["tasks"]["Add"]["level"] = json!("invalid");
    reject(&doc, "tasks.Add.level", "invalid");
}
