//! Unit tests for the flattening transforms.

use serde_json::{json, Value};

use super::{flatten, flatten_with_origins, OccurrenceId};
use crate::fixtures::{arg, hls, parse, stream, task_graph, typed_port};
use crate::graph::TaskGraph;
use crate::interconnect::EndpointRef;
use crate::synth_target::SynthTarget;
use crate::task::TaskLevel;

fn scalar(name: &str) -> Value {
    typed_port("scalar", name, "uint64_t", 64)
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
fn a_partial_graph_cannot_forward_two_stream_directions_through_one_argument() {
    let mut tasks = vadd_two_level_graph()["tasks"].take();
    tasks["VecAdd"]["fifos"] = json!({});
    // An RTL header can supply independent fifo_din and fifo_dout ports.
    let root = serde_json::from_value(hls("VecAdd", tasks.clone())).unwrap();
    flatten(&root).unwrap();

    // A caller binds only one direction. Check both uses even when
    // multiple invocations share an index of forwarded names.
    let call = |q| json!({"args": {"fifo": arg(q, "ostream"), "n": arg("n", "scalar")}});
    tasks["Top"] = json!({"level": "upper", "tasks": {"VecAdd": [call("x"), call("y")]}});
    let nested = serde_json::from_value(hls("Top", tasks)).unwrap();
    let error = flatten(&nested).unwrap_err().to_string();
    assert!(
        error.contains("B.in") && error.contains("ostream") && error.contains("istream"),
        "{error}"
    );
}

#[test]
fn flat_endpoint_indices_include_the_entire_u32_range() {
    let mut tasks = json!({"T0": {"level": "lower"}});
    for level in 1..=32 {
        let child = format!("T{}", level - 1);
        tasks[format!("T{level}")] =
            json!({"level": "upper", "tasks": {(child): [{"args": {}}, {"args": {}}]}});
    }
    let mut graph = task_graph("T32", crate::Target::XilinxHls, tasks);
    // A compact tree can span every u32 index. Check the definition
    // summary without allocating the corresponding 2^32 instances.
    assert_eq!(
        super::flat_definitions(&graph).is_ok(),
        usize::BITS > u32::BITS
    );
    let call = graph.tasks["T1"].tasks["T0"][0].clone();
    graph
        .tasks
        .get_mut("T32")
        .expect("root")
        .tasks
        .insert("T0".into(), vec![call.clone()]);
    super::flat_definitions(&graph).expect_err("one direct call exceeds the last index");

    graph
        .tasks
        .get_mut("T32")
        .expect("root")
        .tasks
        .insert("T32".into(), vec![call]);
    let error = super::flat_definitions(&graph).expect_err("cycle in typed input");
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

        let graph = parse(&graph);
        let out = flatten(&graph).expect("flatten");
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

        // External ports do not need FIFO entries. Without one, a second
        // call would drive the same data or read strobe as the first.
        for (task, action) in [("A", "produced"), ("B", "consumed")] {
            let mut repeated = graph.clone();
            let top = repeated.tasks.get_mut("VecAdd").unwrap();
            top.fifos.clear();
            let calls = top.tasks.get_mut(task).unwrap();
            calls.push(calls[0].clone());
            let error = flatten(&repeated).unwrap_err().to_string();
            assert!(
                error.contains(&format!("{action} more than once")),
                "{error}"
            );
        }
    }
}

fn vadd_with_input(boundary_name: &str) -> Value {
    let mut graph = vadd_two_level_graph();
    let top = &mut graph["tasks"]["VecAdd"];
    top["ports"]
        .as_array_mut()
        .expect("ports")
        .push(stream("istream", boundary_name, 32));
    let consumers = top["tasks"]["B"].as_array_mut().expect("consumer task");
    let mut external = consumers[0].clone();
    external["args"]["in"] = arg(boundary_name, "istream");
    consumers.push(external);
    graph
}

#[test]
fn flatten_keeps_a_declared_port_lane_beside_a_local_fifo() {
    // Without a depthless FIFO entry, lifting the base would silently
    // bind the second reader to a different, also declared, input.
    let mut graph = vadd_with_input("fifo[0]");
    graph["tasks"]["VecAdd"]["ports"]
        .as_array_mut()
        .unwrap()
        .push(stream("istream", "fifo_VecAdd[0]", 32));
    let flat = flatten(&parse(&graph)).unwrap();
    let readers = &flat.tasks["VecAdd"].tasks["B"];
    assert_eq!(readers[0].args["in"].name(), Some("fifo_VecAdd"));
    assert_eq!(readers[1].args["in"].name(), Some("fifo[0]"));

    // A reader can take both an internal bank and a top-level frame
    // whose key would otherwise name the crossing's receive bank.
    let boundary = "fifo_VecAdd_recv";
    let mut graph = vadd_with_input(boundary);
    let tasks = &mut graph["tasks"];
    tasks["B"]["ports"][1]["cat"] = "iframes".into();
    tasks["B"]["ports"][1]["frame"] = 2.into();
    for reader in tasks["VecAdd"]["tasks"]["B"].as_array_mut().unwrap() {
        reader["args"]["in"]["cat"] = "iframes".into();
    }
    let flat = flatten(&parse(&graph)).unwrap();
    let top = &flat.tasks["VecAdd"];
    let readers = &top.tasks["B"];
    let local = readers[0].args["in"].name().unwrap();
    assert_eq!(top.tasks["A"][0].args["out"].name(), Some(local));
    assert_eq!(readers[1].args["in"].name(), Some(boundary));
    assert_ne!(crate::frame_channel_half_instance_names(local)[1], boundary);
}

#[test]
fn a_private_frame_bank_stays_distinct_from_a_nested_leaf() {
    let mut port = stream("iframes", "in", 32);
    port["frame"] = 4.into();
    // The scalar forces q onto a private key. The receive bank for that
    // key would have the same name as Reader inside recvFifo.
    let graph = hls(
        "recv",
        json!({
            "recv": {"level": "upper", "ports": [scalar("q_recv")],
                "tasks": {
                    "Writer": [{"args": {"n": arg("q_recv", "scalar"), "out": arg("q", "ostream")}}],
                    "Nest": [{"name": "recvFifo", "args": {"in": arg("q", "istream")}}]
                },
                "fifos": {"q": crate::fixtures::fifo(8, ("Writer", 0), ("Nest", 0))}},
            "Writer": {"level": "lower", "ports": [scalar("n"), stream("ostream", "out", 32)]},
            "Nest": {"level": "upper", "ports": [stream("istream", "in", 32)],
                "tasks": {"Reader": [{"name": "__tapa_fifo_q", "args": {"in": arg("in", "iframes")}}]}},
            "Reader": {"level": "lower", "ports": [port]}
        }),
    );
    let flat = flatten(&parse(&graph)).unwrap();
    let reader = &flat.tasks["recv"].tasks["Reader"][0];
    let fifo = reader.args["in"].name().unwrap();
    let [_, bank] = crate::frame_channel_half_instance_names(fifo);
    assert_ne!(reader.name.as_ref().unwrap(), &bank);
}

#[test]
fn flatten_rejects_external_internal_fifo_name_collision() {
    let boundary_name = "fifo_VecAdd";
    let mut graph = vadd_with_input(boundary_name);
    let flat = flatten(&parse(&graph)).unwrap();
    flat.validate().unwrap();
    let readers = &flat.tasks["VecAdd"].tasks["B"];
    assert_ne!(readers[0].args["in"].name(), Some(boundary_name));
    assert_eq!(readers[1].args["in"].name(), Some(boundary_name));

    // Two explicit FIFO declarations must never merge.
    graph["tasks"]["VecAdd"]["fifos"][boundary_name] = json!({"consumed_by": ["B", 1]});

    let error = flatten(&parse(&graph)).expect_err("distinct FIFOs must not merge");
    assert!(error.to_string().contains(boundary_name), "{error}");
}

#[test]
fn flatten_preserves_top_metadata() {
    let mut graph = vadd_two_level_graph();
    let owner = &mut graph["tasks"]["VecAdd"];
    // This scalar would otherwise acquire the lifted FIFO's endpoints.
    owner["ports"][0]["name"] = json!("fifo_VecAdd");
    for leaf in ["A", "B"] {
        owner["tasks"][leaf][0]["args"]["n"] = arg("fifo_VecAdd", "scalar");
    }
    let out = flatten(&parse(&graph)).expect("flatten ok");
    out.validate().unwrap();
    let top = out.tasks.get("VecAdd").expect("top survives");
    assert_eq!(top.ports.len(), 1);
    assert_eq!(top.ports[0].name, "fifo_VecAdd");
    assert_eq!(out.cflags, vec!["-std=c++14".to_string()]);
    assert!(
        top.srcs.iter().any(|src| src.contains("VecAdd")),
        "top srcs should still mention VecAdd"
    );
    assert_eq!(top.level, TaskLevel::Upper);
    assert_eq!(top.synth, SynthTarget::Hls);
}

/// The forwarded literal survives a same-named local FIFO.
#[test]
fn flatten_propagates_constants_through_upper_tasks() {
    let mut input = hls(
        "Top",
        json!({
            "Top": {"level": "upper", "ports": [scalar("n")], "tasks": {"Mid": [{"args": {
                "n": {"arg": {"width": 64, "value": 16}, "cat": "scalar"}
            }}]}},
            "Mid": {"level": "upper", "ports": [scalar("n")], "fifos": {"n": {"depth": 2}},
                "tasks": {"Leaf": [{"args": {"n": arg("n", "scalar")}}]}},
            "Leaf": {"level": "lower", "ports": [scalar("n")]}
        }),
    );
    let out = flatten(&parse(&input)).expect("flatten ok");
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

    // A missing argument must never capture the unrelated Top.n.
    input["tasks"]["Top"]["tasks"]["Mid"][0]["args"] = json!({});
    let g: TaskGraph = serde_json::from_value(input).unwrap();
    let error = g.validate().unwrap_err().to_string();
    assert!(error.contains("tasks.Top.tasks.Mid[0].args.n"));
    assert_eq!(flatten(&g).unwrap_err().to_string(), error);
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
    for (id, label, port, binding) in [
        (0, "original Inner invocation", "p", "n"),
        (1, "original Leaf invocation", "q", "p"),
    ] {
        let original = projection
            .source_invocation(&g, OccurrenceId(id))
            .expect(label);
        assert_eq!(original.args[port].name(), Some(binding), "{label}");
    }
    assert_eq!(projection.occurrences[1].owner, Some(OccurrenceId(0)));
    assert_eq!(projection.occurrences[1].definition.as_ref(), "Leaf");
    assert_eq!(projection.occurrences[1].source_index, 0);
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
            "Source": {"level": "lower", "ports": [typed_port("ostream", "out", "int", 32)]},
            "Sink": {"level": "lower", "ports": [typed_port("istream", "in", "int", 32)]}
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
    let mut occurrences = projection.occurrences.iter().enumerate();
    let mut next = |owner, task: &str, local, flat| {
        let (id, occurrence) = occurrences.next().expect(task);
        assert_eq!(occurrence.owner, owner);
        assert_eq!(occurrence.source_index, local);
        assert_eq!(occurrence.definition.as_ref(), task);
        assert_eq!(occurrence.flat_index, flat);
        let id = OccurrenceId(id);
        let call = projection.source_invocation(&graph, id).expect(task);
        (Some(id), occurrence.global_name.as_str(), call)
    };

    for (index, cluster, step) in [(0, "west_cluster", -1), (1, "east_cluster", 0)] {
        let (owner, name, call) = next(None, "Cluster", index, None);
        assert_eq!(name, format!("{cluster}_Outer"));
        assert_eq!(call.step, step);

        let (stage, name, call) = next(owner, "compute_stage_west_cluster_Outer", 0, None);
        let scope = format!("compute_stage_{cluster}_Outer");
        assert_eq!(name, scope);
        assert_eq!(call.step, 0);

        // Both leaves survive in definition order under each original stage.
        for (task, port, expected) in [
            ("Sink", "in", format!("Sink_{index}")),
            ("Source", "out", format!("worker_{scope}")),
        ] {
            let (_, name, call) = next(stage, task, 0, Some(index));
            assert_eq!(name, expected);
            assert_eq!(call.step, 0, "children still join their detached owner");
            assert_eq!(call.args.len(), 1);
            assert_eq!(call.args[port].name(), Some("q"));
        }
    }
    assert!(occurrences.next().is_none());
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
    let mut args = json!({});
    let mut outer_fifos = json!({});
    for (i, channel) in (4..8).enumerate() {
        let lane = format!("in_q[{i}]");
        let fifo = format!("qs[{channel}]");
        args[&lane] = arg(&fifo, "istream");
        outer_fifos[fifo] = json!({"depth": 2, "consumed_by": ["Stage", 0]});
    }
    hls(
        "Outer",
        json!({
            "Outer": {"level": "upper",
                "tasks": {"Stage": [{"args": args}]}, "fifos": outer_fifos},
            "Stage": {"level": "upper",
                "ports": [{"cat": "istreams", "name": "in_q", "type": "uint64_t",
                           "width": 64, "chan_count": 4}],
                "tasks": {"Leaf": [{"args": {"pkt_in": arg("in_q[3]", "istream")}}]},
                "fifos": {"in_q[3]": {"consumed_by": ["Leaf", 0]}}},
            "Leaf": {"level": "lower", "ports": [typed_port("istream", "pkt_in", "uint64_t", 64)]}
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

    // Direct lowering must not trust a scalar tag on an array lane.
    let mut wrong = graph.clone();
    wrong["tasks"]["Outer"]["tasks"]["Stage"][0]["args"]["in_q[3]"] =
        json!({"cat": "scalar", "arg": {"width": 64, "value": 1}});
    let raw = serde_json::from_value(wrong).unwrap();
    let error = flatten(&raw).unwrap_err().to_string();
    assert!(error.contains("in_q[3]") && error.contains("constant"));

    // Neither a whole-array argument nor an unindexed parent can
    // identify the channel being forwarded.
    graph["tasks"]["Outer"]["tasks"]["Stage"][0]["args"]["in_q"] = arg("qs[4]", "istreams");
    assert!(matches!(
        TaskGraph::from_json(&graph.to_string()),
        Err(crate::ParseError::Schema { path, message }) if path.ends_with("args.in_q")
            && message.contains("explicit lane")
    ));
}

#[test]
fn sparse_stream_lanes_forward_frames_without_expanding_unused_channels() {
    let mut graph = stream_bundle();
    let tasks = &mut graph["tasks"];
    tasks["Stage"]["ports"][0]["chan_count"] = json!(u32::MAX);
    tasks["Stage"]["fifos"] = json!({});
    tasks["Stage"]["tasks"]["Leaf"] = json!([
        {"args": {"pkt_in": arg("in_q[3]", "iframes")}},
        {"args": {"pkt_in": arg("in_q[0]", "iframes")}}
    ]);
    // Only two lanes of the large array pass through the intermediate task.
    tasks["Relay"] = tasks["Stage"].clone();
    tasks["Stage"]["tasks"] = json!({"Relay": [{"args": {
        "in_q[0]": arg("in_q[0]", "istream"),
        "in_q[3]": arg("in_q[3]", "istream")
    }}]});
    tasks["Leaf"]["ports"][0]["cat"] = json!("iframes");
    tasks["Leaf"]["ports"][0]["frame"] = json!(4);
    let outer = &mut tasks["Outer"];
    outer["fifos"]["qs[4]"]["depth"] = json!(4);
    outer["fifos"]["qs[5]"]["depth"] = json!(4);
    outer["fifos"]["qs[6]"] = json!({"depth": 2});
    outer["tasks"]["Stage"][0]["args"] = json!({
        "in_q[0]": arg("qs[4]", "istream"),
        "in_q[3]": arg("qs[7]", "istream")
    });
    assert!(matches!(
        TaskGraph::from_json(&graph.to_string()),
        Err(crate::ParseError::FrameDepth { stream, frame: 4, depth: 2, .. }) if stream == "qs[7]"
    ));

    graph["tasks"]["Outer"]["fifos"]["qs[7]"] = json!({"depth": 4});
    assert!(matches!(
        TaskGraph::from_json(&graph.to_string()),
        Err(crate::ParseError::Schema { path, .. }) if path.ends_with("qs[7].consumed_by")
    ));
    graph["tasks"]["Outer"]["tasks"]["Stage"][0]["args"]["in_q[3]"] = arg("qs[5]", "istream");
    let raw = parse(&graph);
    assert_eq!(raw.view_frame("Stage", "in_q[3]"), Some(4));
    let flat = flatten(&raw).unwrap();
    assert_eq!(
        flat.tasks["Outer"].tasks["Leaf"][0].args["pkt_in"].name(),
        Some("qs[5]_Outer")
    );
    graph["tasks"]["Stage"]["tasks"]["Relay"][0]["args"]["in_q[0]"] = arg("in_q", "istream");
    assert!(matches!(
        TaskGraph::from_json(&graph.to_string()),
        Err(crate::ParseError::Schema { path, message }) if path.ends_with("args.in_q[0]")
            && message.contains("explicit lane")
    ));

    // Before validation, a named edge still reaches its frame even with a
    // wrong argument category.
    graph["tasks"]["Stage"]["tasks"]["Leaf"] =
        json!([{"args": {"pkt_in": arg("in_q[1]", "scalar")}}]);
    let unchecked: TaskGraph = serde_json::from_value(graph).unwrap();
    assert!(unchecked.validate().is_err());
    assert_eq!(unchecked.view_frame("Stage", "in_q[1]"), Some(4));
}
