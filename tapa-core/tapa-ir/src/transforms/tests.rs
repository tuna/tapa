//! Unit tests for the flattening transforms.

use serde_json::{json, Value};

use super::{flatten, flatten_with_origins, OccurrenceId};
use crate::fixtures::{arg, hls, stream};
use crate::graph::TaskGraph;
use crate::interconnect::EndpointRef;
use crate::synth_target::SynthTarget;
use crate::task::TaskLevel;

fn parse(graph: &Value) -> TaskGraph {
    TaskGraph::from_json(&graph.to_string()).expect("parse")
}

fn scalar(name: &str) -> Value {
    json!({"cat": "scalar", "name": name, "type": "uint64_t", "width": 64})
}

fn vadd_two_level_graph() -> Value {
    let mut graph = hls(
        "VecAdd",
        json!({
            "VecAdd": {"level": "upper", "ports": [scalar("n")],
                "tasks": {
                    "A": [{"args": {"n": arg("n", "scalar"), "out": arg("fifo", "ostream")}}],
                    "B": [{"args": {"n": arg("n", "scalar"), "in": arg("fifo", "istream")}}]
                },
                "fifos": {"fifo": {"depth": 2, "consumed_by": ["B", 0], "produced_by": ["A", 0]}}},
            "A": {"level": "lower", "ports": [scalar("n"), stream("ostream", "out", 32)]},
            "B": {"level": "lower", "ports": [scalar("n"), stream("istream", "in", 32)]}
        }),
    );
    graph["cflags"] = json!(["-std=c++14"]);
    graph
}

#[test]
fn flatten_collapses_two_level_hierarchy() {
    let out = flatten(&parse(&vadd_two_level_graph())).expect("flatten ok");
    assert_eq!(out.top, "VecAdd");
    let new_top = out.tasks.get("VecAdd").expect("top survives");
    let a_inst = &new_top.tasks["A"][0];
    assert_eq!(a_inst.args["out"].name(), Some("fifo_VecAdd"));
    assert_eq!(a_inst.args["n"].name(), Some("n"));
    let b_inst = &new_top.tasks["B"][0];
    assert_eq!(b_inst.args["in"].name(), Some("fifo_VecAdd"));
    let fifo = new_top.fifos.get("fifo_VecAdd").expect("fifo renamed");
    assert_eq!(fifo.consumed_by, Some(EndpointRef("B".to_string(), 0)));
    assert_eq!(fifo.produced_by, Some(EndpointRef("A".to_string(), 0)));
    assert_eq!(fifo.depth, Some(2));
}

#[test]
fn flat_endpoint_indices_include_the_entire_u32_range() {
    let mut tasks = json!({"T0": {"level": "lower"}});
    for level in 1..=32 {
        let child = format!("T{}", level - 1);
        tasks[format!("T{level}")] =
            json!({"level": "upper", "tasks": {(child): [{"args": {}}, {"args": {}}]}});
    }
    let mut graph = parse(&hls("T32", tasks));
    // A compact tree can span every u32 index. Check the definition
    // summary without allocating the corresponding 2^32 instances.
    assert_eq!(
        super::flat_definitions(&graph, None).is_ok(),
        usize::BITS > u32::BITS
    );
    let call = graph.tasks["T1"].tasks["T0"][0].clone();
    graph
        .tasks
        .get_mut("T32")
        .expect("root")
        .tasks
        .insert("T0".into(), vec![call.clone()]);
    super::flat_definitions(&graph, None).expect_err("one direct call exceeds the last index");

    graph
        .tasks
        .get_mut("T32")
        .expect("root")
        .tasks
        .insert("T32".into(), vec![call]);
    let error = super::flat_definitions(&graph, None).expect_err("cycle in typed input");
    assert!(error.to_string().contains("cycle"), "{error}");
}

/// Kernel stream ports retain their boundary names when hierarchy flattening
/// promotes their child bindings; only internal FIFOs need a scope suffix.
#[test]
fn flatten_preserves_external_stream_boundary_names() {
    for (input, output, read, write) in [
        ("input", "output", "istream", "ostream"),
        ("input[0]", "output[0]", "istreams", "ostreams"),
    ] {
        let mut graph = vadd_two_level_graph();
        let top = &mut graph["tasks"]["VecAdd"];
        top["ports"]
            .as_array_mut()
            .expect("ports")
            .extend([stream(read, "input", 32), stream(write, "output", 32)]);
        top["tasks"]["A"][0]["args"]["out"] = arg(output, "ostream");
        top["tasks"]["B"][0]["args"]["in"] = arg(input, "istream");
        top["fifos"] = json!({
            (input): {"consumed_by": ["B", 0]},
            (output): {"produced_by": ["A", 0]}
        });

        let out = flatten(&parse(&graph)).expect("flatten");
        let top = &out.tasks["VecAdd"];
        assert!(top.fifos.contains_key(input), "external input {input}");
        assert!(top.fifos.contains_key(output), "external output {output}");
        assert_eq!(top.tasks["B"][0].args["in"].name(), Some(input));
        assert_eq!(top.tasks["A"][0].args["out"].name(), Some(output));
        assert_eq!(
            top.fifos[input].consumed_by,
            Some(EndpointRef("B".into(), 0))
        );
        assert_eq!(
            top.fifos[output].produced_by,
            Some(EndpointRef("A".into(), 0))
        );
    }
}

/// A boundary port can have the same spelling as another FIFO's global name;
/// flattening must report the collision before it overwrites either connection.
#[test]
fn flatten_rejects_external_internal_fifo_name_collision() {
    let mut graph = vadd_two_level_graph();
    let boundary_name = "fifo_VecAdd";
    let top = &mut graph["tasks"]["VecAdd"];
    top["ports"]
        .as_array_mut()
        .expect("ports")
        .push(stream("istream", boundary_name, 32));
    let consumers = top["tasks"]["B"].as_array_mut().expect("consumer task");
    let mut external = consumers[0].clone();
    external["args"]["in"] = arg(boundary_name, "istream");
    consumers.push(external);
    top["fifos"][boundary_name] = json!({"consumed_by": ["B", 1]});

    let error = flatten(&parse(&graph)).expect_err("distinct FIFOs must not merge");
    assert!(error.to_string().contains(boundary_name), "{error}");
}

#[test]
fn flatten_preserves_top_metadata() {
    let out = flatten(&parse(&vadd_two_level_graph())).expect("flatten ok");
    let top = out.tasks.get("VecAdd").expect("top survives");
    assert_eq!(top.ports.len(), 1);
    assert_eq!(top.ports[0].name, "n");
    assert_eq!(out.cflags, vec!["-std=c++14".to_string()]);
    assert!(
        top.srcs.iter().any(|src| src.contains("VecAdd")),
        "top srcs should still mention VecAdd"
    );
    assert_eq!(top.level, TaskLevel::Upper);
    assert_eq!(top.synth, SynthTarget::Hls);
}

/// A constant bound at an upper-task invoke site must reach the leaves
/// below it: with name-only bindings the leaf's arg stayed a dangling
/// `Name` of the middle task's port — a wire that exists nowhere.
#[test]
fn flatten_propagates_constants_through_upper_tasks() {
    let g = parse(&hls(
        "Top",
        json!({
            "Top": {"level": "upper", "tasks": {"Mid": [{"args": {
                "n": {"arg": {"width": 64, "value": 16}, "cat": "scalar"}
            }}]}},
            "Mid": {"level": "upper", "ports": [scalar("n")],
                "tasks": {"Leaf": [{"args": {"n": arg("n", "scalar")}}]}},
            "Leaf": {"level": "lower", "ports": [scalar("n")]}
        }),
    ));
    let out = flatten(&g).expect("flatten ok");
    let top = out.tasks.get("Top").expect("top survives");
    let leaf = &top.tasks["Leaf"][0];
    assert_eq!(
        leaf.args["n"].arg,
        crate::instance::ArgSource::Literal(crate::instance::WireValue {
            width: 64,
            value: 16
        }),
        "the invoke-site constant must reach the leaf, not dangle as a port name"
    );
}

/// Even an empty nested upper task must flatten without an error.
#[test]
fn flatten_accepts_nested_upper_without_error() {
    let g = parse(&hls(
        "Outer",
        json!({
            "Outer": {"level": "upper", "tasks": {"Inner": [{"args": {}}]}},
            "Inner": {"level": "upper", "tasks": {}, "fifos": {}}
        }),
    ));
    let out = flatten(&g).expect("recursive flatten ok");
    assert_eq!(out.top, "Outer");
    // Inner has no tasks → no leaves, top's `tasks` map is empty.
    assert!(out.tasks["Outer"].tasks.is_empty());
}

/// End-to-end nested flatten: a top that indirects through an upper
/// child holding a leaf must produce the leaf at the flattened top.
/// Matches the `recursive_get_interconnect_insts` +
/// `get_leaf_tasks_insts` shape.
#[test]
fn flatten_hoists_leaf_under_nested_upper() {
    let g = parse(&hls(
        "Outer",
        json!({
            "Outer": {"level": "upper", "ports": [scalar("n")],
                "tasks": {"Inner": [{"args": {"p": arg("n", "scalar")}}]}},
            "Inner": {"level": "upper", "ports": [scalar("p")],
                "tasks": {"Leaf": [{"args": {"q": arg("p", "scalar")}}]}},
            "Leaf": {"level": "lower", "ports": [scalar("q")]}
        }),
    ));
    let projection = flatten_with_origins(&g).expect("recursive flatten");
    let top = projection.flat.tasks.get("Outer").expect("top");
    let leaf_insts = top.tasks.get("Leaf").expect("leaf hoisted under top");
    assert_eq!(leaf_insts.len(), 1);
    // The leaf's `q` arg must resolve to the outermost `n` binding
    // (promoted through `p` in Inner → `n` in Outer).
    let arg = leaf_insts[0].args.get("q").expect("q arg present");
    assert_eq!(
        arg.name(),
        Some("n"),
        "nested scalar arg must promote to Outer's external port"
    );
    // Control lowering must still see both original forwarding boundaries:
    // Outer.n -> Inner.p -> Leaf.q, rather than the substituted leaf binding.
    assert_eq!(
        projection
            .source_invocation(&g, OccurrenceId(1))
            .expect("original Inner invocation")
            .args["p"]
            .name(),
        Some("n")
    );
    assert_eq!(
        projection
            .source_invocation(&g, OccurrenceId(2))
            .expect("original Leaf invocation")
            .args["q"]
            .name(),
        Some("p")
    );
    assert_eq!(projection.occurrences[2].parent, Some(OccurrenceId(1)));
}

fn worker(output: &str) -> Value {
    json!({"name": "worker", "args": {"out": arg(output, "ostream")}})
}

fn nested_clusters() -> Value {
    hls(
        "Outer",
        json!({
            "Outer": {"level": "upper", "tasks": {"Cluster": [
                {"name": "west_cluster", "args": {}},
                {"name": "east_cluster", "args": {}}
            ]}},
            "Cluster": {"level": "upper", "tasks": {
                "compute_stage_west_cluster_Outer": [{"name": "compute_stage", "args": {}}]
            }},
            "compute_stage_west_cluster_Outer": {"level": "upper", "srcs": ["Stage.cpp"],
                "tasks": {
                    "Source": [worker("q")],
                    "Sink": [{"args": {"in": arg("q", "istream")}}]
                },
                "fifos": {"q": {"depth": 4, "consumed_by": ["Sink", 0], "produced_by": ["Source", 0]}}},
            "Source": {"level": "lower", "ports": [
                {"cat": "ostream", "name": "out", "type": "int", "width": 32}]},
            "Sink": {"level": "lower", "ports": [
                {"cat": "istream", "name": "in", "type": "int", "width": 32}]}
        }),
    )
}

/// Reused upper definitions have separate original owners even though their
/// local child references are identical. Detach belongs to the immediate
/// invocation; it must not replace the joined children inside that scope.
#[test]
fn flat_projection_preserves_repeated_upper_control_ownership() {
    let mut graph = nested_clusters();
    graph["tasks"]["Outer"]["tasks"]["Cluster"][0]["step"] = json!(-1);
    let graph = parse(&graph);
    let projection = flatten_with_origins(&graph).expect("projection");
    assert_eq!(projection.occurrences[0].parent, None);
    assert_eq!(projection.occurrences[0].source, None);
    assert_eq!(projection.occurrences[0].global_name, "Outer");
    assert_eq!(projection.source_invocation(&graph, OccurrenceId(0)), None);

    for (index, cluster_name, step) in [(0, "west_cluster", -1), (1, "east_cluster", 0)] {
        let cluster = projection
            .occurrences
            .iter()
            .position(|occurrence| occurrence.source == Some(EndpointRef("Cluster".into(), index)))
            .map(OccurrenceId)
            .expect("cluster occurrence");
        assert_eq!(
            projection.occurrences[cluster.0].parent,
            Some(OccurrenceId(0))
        );
        assert_eq!(
            projection
                .source_invocation(&graph, cluster)
                .expect("cluster invocation")
                .step,
            step
        );
        let stage = projection
            .occurrences
            .iter()
            .position(|occurrence| occurrence.parent == Some(cluster))
            .map(OccurrenceId)
            .expect("stage occurrence");
        assert_eq!(
            projection.occurrences[cluster.0].global_name,
            format!("{cluster_name}_Outer")
        );
        assert_eq!(
            projection.occurrences[stage.0].source,
            Some(EndpointRef("compute_stage_west_cluster_Outer".into(), 0))
        );
        assert_eq!(
            projection
                .source_invocation(&graph, stage)
                .expect("stage invocation")
                .step,
            0
        );
        assert_eq!(
            projection
                .occurrences
                .iter()
                .filter(|occurrence| occurrence.parent == Some(stage))
                .count(),
            2,
            "both original leaf occurrences must survive"
        );
        for (id, leaf) in projection
            .occurrences
            .iter()
            .enumerate()
            .filter(|(_, occurrence)| occurrence.parent == Some(stage))
        {
            let source = leaf.source.as_ref().expect("original leaf endpoint");
            assert_eq!(source.1, 0, "original index belongs to the repeated stage");
            assert_eq!(
                leaf.flat_endpoint,
                Some(EndpointRef(source.0.clone(), index))
            );
            let invocation = projection
                .source_invocation(&graph, OccurrenceId(id))
                .expect("leaf invocation");
            assert_eq!(
                invocation.step, 0,
                "children still join their detached owner"
            );
            assert_eq!(
                invocation
                    .args
                    .values()
                    .next()
                    .expect("stream binding")
                    .name(),
                Some("q")
            );
            let expected_name = if source.0 == "Source" {
                format!("worker_compute_stage_{cluster_name}_Outer")
            } else {
                format!("Sink_{index}")
            };
            assert_eq!(leaf.global_name, expected_name);
        }
    }
}

#[test]
fn flatten_uses_instance_paths_for_nested_fifos_and_named_leaves() {
    // The nested definition equals its west instance's full scope path;
    // only graph.top identifies the root scope.
    let mut graph = nested_clusters();
    let mut port = graph["tasks"]["Source"]["ports"][0].clone();
    port["name"] = json!("direct_out");
    let top = &mut graph["tasks"]["Outer"];
    top["tasks"]["Source"] = json!([worker("direct_out")]);
    top["ports"] = json!([port]);
    top["fifos"] = json!({"direct_out": {"produced_by": ["Source", 0]}});

    let flattened = flatten(&parse(&graph)).expect("flatten");
    let top = &flattened.tasks["Outer"];
    for (index, cluster) in [(0, "west_cluster"), (1, "east_cluster")] {
        let scope = format!("compute_stage_{cluster}_Outer");
        let fifo = format!("q_{scope}");
        let source = &top.tasks["Source"][index as usize];
        let sink = &top.tasks["Sink"][index as usize];
        assert_eq!(source.name, Some(format!("worker_{scope}")));
        assert_eq!(source.args["out"].name(), Some(fifo.as_str()));
        assert_eq!(sink.args["in"].name(), Some(fifo.as_str()));
        assert_eq!(
            top.fifos[&fifo].produced_by,
            Some(EndpointRef("Source".into(), index))
        );
        assert_eq!(
            top.fifos[&fifo].consumed_by,
            Some(EndpointRef("Sink".into(), index))
        );
    }
    assert_eq!(top.tasks["Source"][2].name.as_deref(), Some("worker"));
    for instance in &top.tasks["Sink"] {
        assert_eq!(instance.name, None);
    }
    assert_eq!(
        top.fifos["direct_out"].produced_by,
        Some(EndpointRef("Source".to_owned(), 2))
    );
}

fn stream_bundle() -> Value {
    hls(
        "Outer",
        json!({
            "Outer": {"level": "upper",
                "tasks": {"Stage": [{"args": {
                    "in_q[0]": arg("qs[4]", "istream"),
                    "in_q[1]": arg("qs[5]", "istream"),
                    "in_q[2]": arg("qs[6]", "istream"),
                    "in_q[3]": arg("qs[7]", "istream")
                }}]},
                "fifos": {
                    "qs[4]": {"depth": 2, "consumed_by": ["Stage", 0]},
                    "qs[5]": {"depth": 2, "consumed_by": ["Stage", 0]},
                    "qs[6]": {"depth": 2, "consumed_by": ["Stage", 0]},
                    "qs[7]": {"depth": 2, "consumed_by": ["Stage", 0]}
                }},
            "Stage": {"level": "upper",
                "ports": [{"cat": "istreams", "name": "in_q", "type": "uint64_t",
                           "width": 64, "chan_count": 4}],
                "tasks": {"Leaf": [{"args": {"pkt_in": arg("in_q[3]", "istream")}}]},
                "fifos": {
                    "in_q[0]": {"consumed_by": ["Leaf", 0]},
                    "in_q[1]": {"consumed_by": ["Leaf", 0]},
                    "in_q[2]": {"consumed_by": ["Leaf", 0]},
                    "in_q[3]": {"consumed_by": ["Leaf", 0]}
                }},
            "Leaf": {"level": "lower", "ports": [
                {"cat": "istream", "name": "pkt_in", "type": "uint64_t", "width": 64}]}
        }),
    )
}

#[test]
fn flatten_resolves_indexed_stream_bundle_args_through_parent_binding() {
    let mut graph = stream_bundle();
    let out = flatten(&parse(&graph)).expect("flatten");
    let top = out.tasks.get("Outer").expect("top survives");
    let leaf = &top.tasks["Leaf"][0];
    assert_eq!(
        leaf.args["pkt_in"].name(),
        Some("qs[7]_Outer"),
        "leaf indexed stream arg must resolve through Stage.in_q[3] -> qs[7]"
    );

    let fifo = top.fifos.get("qs[7]_Outer").expect("fifo renamed");
    assert_eq!(fifo.consumed_by, Some(EndpointRef("Leaf".to_string(), 0)));

    // A whole bundle can instead name its first channel. An offset
    // through that binding must never wrap around to an unrelated FIFO.
    let forward = |graph: &mut Value, base: &str| {
        graph["tasks"]["Outer"]["tasks"]["Stage"][0]["args"] =
            json!({"in_q": arg(base, "istreams")});
        flatten(&parse(graph))
    };
    assert_eq!(forward(&mut graph, "qs[4]").expect("bundle"), out);
    graph["tasks"]["Outer"]["fifos"]["qs[4294967293]"] =
        json!({"depth": 2, "consumed_by": ["Stage", 0]});
    let err = forward(&mut graph, "qs[4294967293]").expect_err("offset must not wrap");
    assert!(matches!(
        err,
        super::TransformError::ArrayOffset { offset: 3, .. }
    ));
    parse(&graph)
        .explicit_stream_bindings()
        .expect_err("wiring must not wrap either");
}

#[test]
fn compact_streams_check_forwarded_frames_and_respect_explicit_lanes() {
    let mut graph = stream_bundle();
    let tasks = &mut graph["tasks"];
    tasks["Stage"]["ports"][0]["chan_count"] = json!(u32::MAX);
    tasks["Stage"]["fifos"] = json!({});
    tasks["Stage"]["tasks"]["Leaf"] = json!([
        {"args": {"pkt_in": arg("in_q[3]", "iframes")}},
        {"args": {"pkt_in": arg("in_q[0]", "iframes")}}
    ]);
    // One more compact slice must not erase overrides in the outer call.
    tasks["Relay"] = tasks["Stage"].clone();
    tasks["Stage"]["tasks"] = json!({"Relay": [{"args": {
        "in_q": arg("in_q[0]", "istreams")
    }}]});
    tasks["Leaf"]["ports"][0]["cat"] = json!("iframes");
    tasks["Leaf"]["ports"][0]["frame"] = json!(4);
    let outer = &mut tasks["Outer"];
    outer["fifos"]["qs[4]"]["depth"] = json!(4);
    outer["fifos"]["qs[5]"]["depth"] = json!(4);
    outer["tasks"]["Stage"][0]["args"] = json!({"in_q": arg("qs[4]", "istreams")});
    assert!(matches!(
        TaskGraph::from_json(&graph.to_string()),
        Err(crate::ParseError::FrameDepth { stream, frame: 4, depth: 2, .. }) if stream == "qs[7]"
    ));

    graph["tasks"]["Outer"]["fifos"]["qs[7]"] = json!({"depth": 4});
    assert!(matches!(
        TaskGraph::from_json(&graph.to_string()),
        Err(crate::ParseError::Schema { path, .. }) if path.ends_with("qs[7].consumed_by")
    ));
    // The explicit lane bypasses the unbound FIFO. Lane zero still uses the base.
    graph["tasks"]["Outer"]["tasks"]["Stage"][0]["args"]["in_q[3]"] = arg("qs[5]", "istream");
    let raw = parse(&graph);
    let wired = raw.explicit_stream_bindings().unwrap();
    let args = &wired.tasks["Outer"].tasks["Stage"][0].args;
    assert_eq!(args.len(), 2);
    assert_eq!(args["in_q[0]"].name(), Some("qs[4]"));
    assert_eq!(args["in_q[3]"].name(), Some("qs[5]"));
    assert_eq!(raw.view_frame("Stage", "in_q[3]"), Some(4));
    let flat = flatten(&raw).unwrap();
    assert_eq!(
        flat.tasks["Outer"].tasks["Leaf"][0].args["pkt_in"].name(),
        Some("qs[5]_Outer")
    );
    assert!(matches!(
        wired.explicit_stream_bindings().unwrap(),
        std::borrow::Cow::Borrowed(_)
    ));
    assert!(raw.tasks["Outer"].tasks["Stage"][0]
        .args
        .contains_key("in_q"));

    // A single FIFO can supply lane zero while an override supplies lane three.
    let outer = &mut graph["tasks"]["Outer"];
    outer["fifos"]["first"] = json!({"depth": 4, "consumed_by": ["Stage", 0]});
    outer["tasks"]["Stage"][0]["args"]["in_q"] = arg("first", "istreams");
    let flat = flatten(&parse(&graph)).unwrap();
    assert_eq!(
        flat.tasks["Outer"].tasks["Leaf"][1].args["pkt_in"].name(),
        Some("first_Outer")
    );

    // Before validation, a named edge still reaches its frame even with a
    // wrong argument category. Resolving the sibling slice must not hide it.
    graph["tasks"]["Stage"]["tasks"]["Leaf"] =
        json!([{"args": {"pkt_in": arg("in_q[1]", "scalar")}}]);
    let unchecked: TaskGraph = serde_json::from_value(graph).unwrap();
    assert!(unchecked.validate().is_err());
    assert_eq!(unchecked.view_frame("Stage", "in_q[1]"), Some(4));
}
