use super::*;
use crate::fixtures::{self, arg, ring_shapes, stream};

use serde_json::{json, Value};

fn partition_of(graph: &TaskGraph) -> AiePartition {
    AiePartition::derive(graph, TopFrames::Gmio)
        .expect("derive")
        .expect("aie")
}

fn kernel_names(partition: &AiePartition) -> Vec<&str> {
    partition.kernels.iter().map(|k| k.name.as_str()).collect()
}

fn plios(partition: &AiePartition) -> Vec<(&str, bool, u32)> {
    partition
        .streams
        .iter()
        .map(|s| match s.kind {
            AieStreamKind::Plio { input, width } => (s.name.as_str(), input, width),
            AieStreamKind::Net { .. } | AieStreamKind::Gmio { .. } => {
                panic!("not a PLIO: {}", s.name)
            }
        })
        .collect()
}

fn host_tasks(graph: &TaskGraph) -> Result<Vec<HostTask>, AieError> {
    AiePartition::derive(graph, TopFrames::Gmio)?
        .expect("aie")
        .host_tasks(graph)
}

fn inline(name: &str, invokes: u32) -> HostTask {
    HostTask::Inline {
        name: name.into(),
        invokes,
    }
}

fn leaf(ports: &Value, synth: &str) -> Value {
    json!({"level": "lower", "synth": synth, "ports": ports})
}

fn scalar(name: &str) -> Value {
    json!({"cat": "scalar", "name": name, "type": "int", "width": 32})
}

fn graph(tasks: Value) -> TaskGraph {
    serde_json::from_value(fixtures::graph("Top", crate::Target::XilinxVitis, tasks))
        .expect("graph fixture")
}

fn calls_mut<'a>(graph: &'a mut TaskGraph, parent: &str, task: &str) -> &'a mut Vec<TaskInstance> {
    let owner = graph.tasks.get_mut(parent).expect(parent);
    owner.tasks.get_mut(task).expect(task)
}

/// Move the top's body under an upper task with the same ports.
fn wrap_top(g: &mut TaskGraph, name: &str, synth: SynthTarget, calls: Value) {
    let top = g.tasks.get_mut("Top").expect("top");
    let mut body = top.clone();
    body.synth = synth;
    top.tasks = serde_json::from_value(calls).expect("top calls");
    top.fifos.clear();
    g.tasks.insert(name.into(), body);
}

fn adder(input: &Value, width: u32, synth: &str) -> Value {
    leaf(
        &json!([input, stream("ostream", "c", width), scalar("n")]),
        synth,
    )
}

fn vadd_graph(width: u32) -> TaskGraph {
    vadd(&adder(&stream("istream", "a", width), width, "aie"), width)
}

/// A PL loader feeds the AI Engine task `add`; a PL storer drains it.
fn vadd(add: &Value, add_width: u32) -> TaskGraph {
    graph(json!({
        "Top": {"level": "upper", "synth": "hls", "ports": [scalar("n")],
            "tasks": {
                "Load": [{"args": {"out": arg("a_q", "ostream")}}],
                "Add": [{"position": 1, "args": {"a": arg("a_q", "istream"), "c": arg("c_q", "ostream"),
                                  "n": arg("n", "scalar")}}],
                "Store": [{"position": 2, "args": {"in": arg("c_q", "istream")}}]},
            "fifos": {
                "a_q": {"depth": 2, "produced_by": ["Load", 0], "consumed_by": ["Add", 0]},
                "c_q": {"depth": 2, "produced_by": ["Add", 0], "consumed_by": ["Store", 0]}}},
        "Load": leaf(&json!([stream("ostream", "out", add_width)]), "hls"),
        "Add": add,
        "Store": leaf(&json!([stream("istream", "in", add_width)]), "hls"),
    }))
}

#[test]
fn a_pl_only_graph_has_no_partition() {
    let g = vadd(&leaf(&json!([]), "hls"), 32);
    assert_eq!(
        AiePartition::derive(&g, TopFrames::Gmio).expect("derive"),
        None
    );

    // A zero-repeat invoke leaves the declaration but no call. A
    // stream-only PL kernel must not be forced to add a control port.
    let g = graph(json!({
        "Top": {"level": "upper", "ports": [stream("istream", "src", 32)],
            "tasks": {"Read": [{"args": {"input": arg("src", "istream")}}],
                      "Unused": [], "Wrap": [{"args": {}}]}},
        "Read": leaf(&json!([stream("istream", "input", 32)]), "hls"),
        // A sequential call across fabrics would be illegal if instantiated.
        "Unused": {"level": "upper", "tasks": {"Wrap": [{"args": {}, "step": 1}]}},
        "Wrap": {"level": "upper", "tasks": {"Empty": [{"args": {}}]}},
        "Empty": {"level": "upper", "synth": "aie"},
        "Dormant": leaf(&json!([]), "aie"),
    }));
    g.validate().expect("zero-repeat graph");
    assert!(AiePartition::derive(&g, TopFrames::Gmio).unwrap().is_none());
    let (aie, pl) = AiePartition::split(&g, TopFrames::Rings).unwrap();
    assert!(aie.is_none());
    let pl = pl.expect("physical PL");
    pl.validate().expect("no dangling call to Empty");
    assert_eq!(pl.tasks.len(), 2);
    assert_eq!(pl.tasks["Top"].tasks["Read"], g.tasks["Top"].tasks["Read"]);
}

/// Two owners, each reaching H0 through 32 levels of two calls apiece.
fn doubled_hierarchy(synth: &str, base: &Value) -> Value {
    let pair = json!([{"args": {}}, {"args": {}, "position": 1}]);
    let mut tasks = json!({
        "Top": {"level": "upper", "synth": "hls", "tasks": {"Owner": pair}},
        "Owner": {"level": "upper", "synth": "aie", "tasks": {
            "H32": [{"args": {}}], "Other": [{"args": {}, "position": 1}]}},
        "Other": leaf(&json!([]), "aie"),
        "H0": base
    });
    for level in 1..=32 {
        let child = format!("H{}", level - 1);
        tasks[format!("H{level}")] = json!({
            "level": "upper", "synth": synth, "tasks": {(child): pair}
        });
    }
    tasks
}

#[test]
fn empty_upper_bodies_do_not_expand_into_billions_of_calls() {
    // H0's invoke<tapa::join, 0> creates no instances. Other still runs.
    let mut tasks = doubled_hierarchy("aie", &json!({"level": "upper", "synth": "aie"}));
    // A literal from H2 passes through H1 to H0's unused parameter.
    for name in ["H0", "H1"] {
        tasks[name]["ports"] = json!([scalar("n")]);
    }
    for i in 0..2 {
        tasks["H2"]["tasks"]["H1"][i]["args"]["n"] =
            json!({"arg": {"width": 32, "value": i}, "cat": "scalar"});
        tasks["H1"]["tasks"]["H0"][i]["args"]["n"] = arg("n", "scalar");
    }
    let mut g = graph(tasks);
    g.validate().unwrap();
    let mut derive = |step| {
        calls_mut(&mut g, "H1", "H0")[0].step = step;
        // A detached call at the bottom must not force 2^32 visits.
        if step <= 0 {
            assert!(expansion(&g).unwrap().live["H32"].empty_inputs.is_some());
        }
        AiePartition::derive(&g, TopFrames::Gmio).map(Option::unwrap)
    };
    let joined = derive(0).unwrap();
    assert_eq!(joined.kernels.len(), 2);
    assert!(!joined.run_forever);
    // A step on a call still applies even if the callee has no work.
    assert!(derive(1).unwrap_err().0.contains("sequentially"));
    let detached = derive(-1).unwrap();
    assert!(detached.run_forever);

    // Check the projected calls on a short mixed stretch so a regression
    // fails before the full hierarchy is visited.
    let mut mixed = g.clone();
    for name in ["H2", "H3"] {
        mixed.tasks.get_mut(name).unwrap().synth = SynthTarget::Hls;
    }
    mixed.validate().unwrap();
    let projected = by_fabric(&mixed, &expansion(&mixed).unwrap()).unwrap();
    assert!(projected.tasks["H4"].tasks.is_empty());
    assert_eq!(partition_of(&mixed), detached);
    calls_mut(&mut mixed, "H4", "H3")[0].step = 1;
    let error = AiePartition::derive(&mixed, TopFrames::Gmio).unwrap_err();
    assert!(error.0.contains("invoked sequentially (step 1)"));

    // Named arguments still need resolution whether H1 is retained or lifted.
    calls_mut(&mut g, "H2", "H1")[1].args.clear();
    for synth in [SynthTarget::Aie, SynthTarget::Hls] {
        g.tasks.get_mut("H1").unwrap().synth = synth;
        let error = AiePartition::derive(&g, TopFrames::Gmio).unwrap_err();
        assert!(error.0.contains("`n` bound to `H0.n`"));
    }
}

#[test]
fn mixed_inlining_checks_the_last_index_per_owner_and_child() {
    let mut g = graph(doubled_hierarchy("hls", &leaf(&json!([]), "aie")));
    // Two retained owners each have 2^32 H0 calls and a distinct Other.
    // Check the same preflight used by the host and hardware, without allocating them.
    expansion(&g).expect("the last H0 index is u32::MAX");
    let owner = &mut g.tasks.get_mut("Owner").unwrap().tasks;
    let extra = owner.remove("Other").unwrap();
    owner.insert("H0".into(), extra);
    let error = expansion(&g).err().expect("one more H0 would overflow");
    assert_eq!(
        error.0,
        "the last instance of task `H0` exceeds a 32-bit endpoint index"
    );
}

#[test]
fn boundary_streams_become_plios_and_scalars_runtime_parameters() {
    let add = adder(
        &json!({"cat": "istream", "name": "a", "type": "vec4f", "width": 128, "frame": 64}),
        32,
        "aie",
    );
    let partition = partition_of(&vadd(&add, 32));
    assert_eq!(
        partition.streams,
        [
            AieStream {
                name: "a_q".into(),
                fifo: "a_q".into(),
                words: 4,
                frame: Some(64),
                kind: AieStreamKind::Plio {
                    input: true,
                    width: 128
                },
                ring: None,
            },
            AieStream {
                name: "c_q".into(),
                fifo: "c_q".into(),
                words: 1,
                frame: None,
                kind: AieStreamKind::Plio {
                    input: false,
                    width: 32
                },
                ring: None,
            },
        ]
    );
    let [kernel] = partition.kernels.as_slice() else {
        panic!("one kernel")
    };
    assert_eq!(
        (kernel.name.as_str(), kernel.call.as_str()),
        ("Add_0", "Add")
    );
    assert_eq!(
        kernel.ports.iter().map(|p| &p.kind).collect::<Vec<_>>(),
        [
            &AiePortKind::Streams {
                input: true,
                plural: false,
                streams: vec![0],
                words: 4,
                frame: Some(64)
            },
            &AiePortKind::Streams {
                input: false,
                plural: false,
                streams: vec![1],
                words: 1,
                frame: None
            },
            &AiePortKind::Scalar {
                ctype: "int".into(),
                width: 32,
                value: ScalarBinding::Runtime("n".into())
            },
        ]
    );
    assert!(!partition.run_forever);

    // Both the host transfer and ADF kernel parameter must fit in words.
    assert_eq!(partition.streams[0].frame_words(), Ok(Some(256)));
    assert_eq!(kernel.ports[0].frame_words(), Ok(Some(256)));
    assert_eq!(partition.streams[1].frame_words(), Ok(None));
    assert_eq!(kernel.ports[1].frame_words(), Ok(None));

    let mut specialized = add.clone();
    specialized["aie_entry"] = json!("math::Add");
    let p = partition_of(&vadd(&specialized, 32));
    assert_eq!(p.kernels[0].call, "math::Add");

    let mut huge = add;
    huge["ports"][0]["frame"] = json!(1 << 30);
    let p = partition_of(&vadd(&huge, 32));
    p.streams[0].frame_words().expect_err("host frame overflow");
    p.kernels[0].ports[0]
        .frame_words()
        .expect_err("kernel frame overflow");
}

#[test]
fn archived_plural_port_without_a_count_keeps_channel_zero() {
    let add = adder(&stream("istreams", "a", 32), 32, "aie");
    let mut g = vadd(&add, 32);
    let args = &mut calls_mut(&mut g, "Top", "Add")[0].args;
    let input = args.remove("a").expect("input");
    args.insert("a[0]".into(), input);
    g.validate().expect("archived single-channel array");
    let partition = partition_of(&g);
    assert!(
        matches!(&partition.kernels[0].ports[0].kind,
            AiePortKind::Streams { plural: true, streams, .. } if streams == &[0]),
        "the indexed parameter must carry the PLIO for a_q"
    );

    let load = &mut g.tasks.get_mut("Load").expect("loader").ports[0];
    load.cat = ArgCategory::Ostreams;
    load.chan_count = Some(u32::MAX);
    let args = &mut calls_mut(&mut g, "Top", "Load")[0].args;
    let output = args.remove("out").expect("first channel");
    args.insert("out[0]".into(), output);
    let err = host_tasks(&g).expect_err("incomplete host bundle");
    assert!(err.0.contains("Load.out[1]"), "{err}");
}

fn pipe_top(step: i64) -> Value {
    json!({
        "level": "upper", "synth": "hls", "ports": [scalar("n")],
        "tasks": {
            "Load": [{"args": {"out": arg("a_q", "ostream")}}],
            "Pipe": [{"step": step, "args": {"a": arg("a_q", "istream"),
                                           "c": arg("c_q", "ostream")}}],
            "Store": [{"args": {"in": arg("c_q", "istream")}}]},
        "fifos": {
            "a_q": {"depth": 2, "produced_by": ["Load", 0], "consumed_by": ["Pipe", 0]},
            "c_q": {"depth": 2, "produced_by": ["Pipe", 0], "consumed_by": ["Store", 0]}}
    })
}

fn upper_task_graph() -> TaskGraph {
    graph(json!({
        "Top": pipe_top(-1),
        "Load": leaf(&json!([stream("ostream", "out", 64)]), "hls"),
        "Store": leaf(&json!([stream("istream", "in", 64)]), "hls"),
        "Pipe": {"level": "upper", "synth": "aie",
            "ports": [stream("istream", "a", 64), stream("ostream", "c", 64)],
            "tasks": {"Inc": [
                {"args": {"in": arg("a", "istream"), "out": arg("mid", "ostream"),
                          "k": {"arg": {"width": 32, "value": 1}, "cat": "scalar"}}},
                {"args": {"in": arg("mid", "istream"), "out": arg("c", "ostream"),
                          "k": {"arg": {"width": 32, "value": 2}, "cat": "scalar"}}}]},
            "fifos": {"mid": {"depth": 8, "produced_by": ["Inc", 0],
                              "consumed_by": ["Inc", 1]}}},
        "Inc": leaf(&json!([stream("istream", "in", 64), stream("ostream", "out", 64),
                           scalar("k")]), "aie"),
    }))
}

#[test]
fn an_empty_instance_name_keeps_its_own_stream_bindings() {
    // Store calls an AI Engine sink on the private Add -> Store net.
    // Its formal a_q shadows the unrelated Load -> Add crossing.
    let mut g = vadd_graph(64);
    let mut input = stream("istream", "in", 64);
    input["aie_plio"] = json!(128);
    g.tasks.extend(
        graph(json!({
            "Store": {"level": "upper", "ports": [stream("istream", "a_q", 64)],
                "tasks": {"Sink": [{"args": {"in": arg("a_q", "istream")}}]}},
            "Sink": leaf(&json!([input]), "aie")
        }))
        .tasks,
    );
    let store = &mut calls_mut(&mut g, "Top", "Store")[0];
    store.name = Some(String::new());
    store.args = BTreeMap::from([("a_q".into(), Arg::named("c_q", ArgCategory::Istream))]);
    g.validate().unwrap();
    let part = partition_of(&g);
    let pl = part.pl_projection(&g).unwrap();
    assert_eq!(pl.tasks["Top"].port("a_q").unwrap().aie_plio, Some(64));
    let calls = part.host_tasks(&g).unwrap();
    assert!(matches!(calls.last(), Some(HostTask::Aie {streams, ..}) if streams == &[None]));
}

#[test]
fn nested_empty_names_follow_the_physical_fifo_in_both_expansion_orders() {
    let mut g = vadd_graph(64);
    g.tasks.get_mut("Add").unwrap().ports[0].aie_plio = Some(32);
    let args = json!({"n": arg("n", "scalar")});
    let mid = json!({"Mid": [{"name": "", "args": args}]});
    wrap_top(&mut g, "Mid", SynthTarget::Hls, mid);
    // A has already lifted Mid when Top expands A. Top lifts Z before
    // expanding Mid, so its empty name still has a prefix. The two paths
    // share every local name but reach different physical FIFOs.
    let parents = json!({
        "A": [{"name": "scope", "position": 1, "args": args}],
        "Z": [{"name": "scope", "args": args}]
    });
    wrap_top(&mut g, "A", SynthTarget::Hls, parents);
    g.tasks.insert("Z".into(), g.tasks["A"].clone());
    g.validate().unwrap();
    let (partition, pl) = AiePartition::split(&g, TopFrames::Gmio).unwrap();
    let pl = pl.unwrap();
    pl.validate().unwrap();
    let calls = partition.unwrap().host_tasks(&g).unwrap();
    let ([z, a], []) = calls[1..].as_chunks::<5>() else {
        panic!("expected two nested vadds: {calls:?}");
    };
    for (body, fifo) in [(z, "scope__a_q"), (a, "scope_a_q")] {
        let [_, _, HostTask::Pl { streams: sent }, HostTask::Aie {
            streams: received, ..
        }, _] = body
        else {
            panic!("unexpected host body: {body:?}");
        };
        assert_eq!(sent[0].as_deref(), Some(fifo));
        assert_eq!(received[0].as_deref(), Some(fifo));
        assert_eq!(pl.tasks["Top"].port(fifo).unwrap().aie_plio, Some(32));
    }
}

#[test]
fn plio_widths_follow_only_the_instances_on_each_crossing() {
    let mut g = upper_task_graph();
    // Width requests on Pipe must not expand an unrelated inlined
    // hierarchy that reaches an empty body 2^32 times.
    let empty = json!({"level":"upper", "synth":"aie"});
    let tree = graph(doubled_hierarchy("hls", &empty)).tasks;
    let top = &mut g.tasks.get_mut("Top").unwrap().tasks;
    top.insert("H32".into(), tree["Owner"].tasks["H32"].clone());
    g.tasks
        .extend(tree.into_iter().filter(|(name, _)| name.starts_with('H')));

    let inc = g.tasks.get_mut("Inc").expect("leaf");
    inc.ports[0].aie_plio = Some(128);
    inc.ports[1].aie_plio = Some(32);
    g.tasks.get_mut("Pipe").expect("upper").ports[1].aie_plio = Some(32);
    g.validate().expect("stream graph");
    let derive = |g: &TaskGraph| AiePartition::derive(g, TopFrames::Gmio);
    let partition = derive(&g).expect("derive").expect("AI Engine");
    let pl = partition.pl_projection(&g).expect("project");
    for (name, width) in [("a_q", 128), ("c_q", 32)] {
        let port = pl.tasks["Top"].port(name).expect("PL crossing");
        assert_eq!((port.width, port.aie_plio), (64, Some(width)));
        assert_eq!(port.plio_axis_width(), Some(width.min(64)));
    }
    // Both Inc instances carry the settings. The net between them has
    // no PLIO, so its ends' different settings cannot conflict.
    assert!(partition
        .streams
        .iter()
        .any(|s| matches!(s.kind, AieStreamKind::Net { depth_words: 16 })));
    g.tasks.get_mut("Pipe").expect("upper").ports[0].aie_plio = Some(64);
    let err = derive(&g).expect_err("conflicting requests for the same crossing");
    assert!(
        err.0.contains("Pipe.a") && err.0.contains("Inc.in"),
        "{err}"
    );
    g.tasks.get_mut("Pipe").expect("upper").ports[0].aie_plio = Some(96);
    let err = derive(&g).expect_err("explicit PLIO widths cannot be rounded");
    assert!(err.0.contains("96"), "{err}");
}

#[test]
fn an_upper_task_flattens_into_kernels_and_nets() {
    let mut g = upper_task_graph();
    // A PL-only stream in the top scope may reuse the AIE-local name `mid`.
    for (task, port, cat) in [("Load", "out", "ostream"), ("Store", "in", "istream")] {
        let call = serde_json::from_value(json!({"args": {(port): arg("mid", cat)}})).expect(task);
        calls_mut(&mut g, "Top", task).push(call);
    }
    let top = g.tasks.get_mut("Top").expect("top");
    top.fifos.insert(
        "mid".into(),
        serde_json::from_value(json!({"depth": 2, "produced_by": ["Load", 1],
                                      "consumed_by": ["Store", 1]}))
        .expect("PL fifo"),
    );
    let partition = partition_of(&g);
    assert!(partition.run_forever, "the detached invoke runs forever");
    assert_eq!(kernel_names(&partition), ["Pipe_0_Inc_0", "Pipe_0_Inc_1"]);
    let net = partition
        .streams
        .iter()
        .find(|s| s.fifo == "mid")
        .expect("net");
    assert_eq!(net.name, "Pipe_0_mid");
    assert_eq!(
        net.kind,
        AieStreamKind::Net { depth_words: 16 },
        "8 elements of 2 words"
    );
    assert_eq!(
        partition.kernels[1].ports[2].kind,
        AiePortKind::Scalar {
            ctype: "int".into(),
            width: 32,
            value: ScalarBinding::Constant(WireValue {
                width: 32,
                value: 2
            })
        }
    );
    let AiePortKind::Streams { streams, .. } = &partition.kernels[1].ports[1].kind else {
        panic!("stream port")
    };
    assert_eq!(
        partition.streams[streams[0]].name, "c_q",
        "the upper's port binding"
    );
    let pl = partition.pl_projection(&g).expect("project");
    let mid = &pl.tasks["Top"].fifos["mid"];
    assert_eq!(mid.produced_by, Some(crate::EndpointRef("Load".into(), 1)));
    assert_eq!(mid.consumed_by, Some(crate::EndpointRef("Store".into(), 1)));

    // Recording the forwarding endpoint does not introduce a local
    // net or disconnect the second kernel from the PLIO.
    let pipe = g.tasks.get_mut("Pipe").expect("pipe");
    pipe.fifos.insert(
        "c".into(),
        InterconnectDefinition {
            depth: None,
            produced_by: Some(EndpointRef("Inc".into(), 1)),
            consumed_by: None,
        },
    );
    g.validate().expect("forwarded stream");
    assert_eq!(
        AiePartition::derive(&g, TopFrames::Gmio),
        Ok(Some(partition))
    );

    // Simulator transfers on both PLIOs must span a leaf frame even
    // though Pipe forwards plain streams.
    let inc = g.tasks.get_mut("Inc").expect("leaf");
    inc.ports[0].frame = Some(2);
    inc.ports[1].frame = Some(2);
    g.validate().expect("forwarded frames");
    let partition = partition_of(&g);
    for name in ["a_q", "c_q"] {
        let stream = partition
            .streams
            .iter()
            .find(|s| s.fifo == name)
            .expect(name);
        assert_eq!(stream.frame_words(), Ok(Some(4)), "{name}");
    }
}

#[test]
fn tile_pins_select_one_occurrence_across_reused_upper_tasks() {
    let mut g = graph(json!({
        "Top": {"level": "upper", "synth": "aie",
            "tasks": {"Mid": [{"args": {}}, {"args": {}, "position": 1}]}},
        "Mid": {"level": "upper", "synth": "aie", "tasks": {"Leaf": [{"args": {}}]}},
        "Leaf": {"level": "lower", "synth": "aie",
            "aie_location": [{"col": 22, "row": 0, "instance": 1}]}
    }));
    let derive = |g: &TaskGraph| AiePartition::derive(g, TopFrames::Gmio);
    let partition = derive(&g).expect("derive").expect("AI Engine");
    assert_eq!(partition.kernels[0].location, None);
    assert_eq!(partition.kernels[1].name, "Mid_1_Leaf_0");
    assert_eq!(
        partition.kernels[1].location,
        Some(AieTile { column: 22, row: 0 })
    );

    let pins = &mut g.tasks.get_mut("Leaf").expect("leaf").aie_location;
    pins.push(crate::task::AieLocation { col: 23, ..pins[0] });
    let error = derive(&g).expect_err("one occurrence cannot be pinned to two tiles");
    assert!(error.0.contains("pinned to both"), "{error}");
}

#[test]
fn an_upper_task_rejects_sequential_children() {
    let mut g = upper_task_graph();
    calls_mut(&mut g, "Pipe", "Inc")[0].step = 1;
    let err = AiePartition::derive(&g, TopFrames::Gmio).expect_err("sequential AIE child");
    assert!(err.0.contains("invoked sequentially"), "{err}");
}

#[test]
fn unsupported_shapes_are_rejected_with_the_reason() {
    for bits in [16, 24, 48, u32::MAX] {
        let mut g = vadd_graph(bits);
        let err = AiePartition::derive(&g, TopFrames::Gmio).expect_err("partial word");
        assert!(err.0.contains("multiple of 32 bits"), "{err}");
        let error = g.validate().expect_err("partial word in serialized graph");
        assert!(
            error.to_string().contains("tasks.Add.ports[0].width"),
            "{error}"
        );
        g.tasks.get_mut("Add").expect("adder").synth = SynthTarget::Hls;
        g.validate().expect("unrestricted PL stream width");
    }

    // A public partition can exceed the width of a graph port. In u32
    // bits this would alias the 32-bit declaration and pass the check.
    let g = vadd_graph(32);
    let mut p = partition_of(&g);
    p.streams[0].words = (1 << 27) + 1;
    assert_eq!(p.streams[0].plio_axis_width(), Some(32));
    let err = p.pl_projection(&g).expect_err("oversized PLIO");
    assert!(err.0.contains("4294967328-bit"), "{err}");

    // The two-word net would wrap to zero, silently dropping its depth.
    let mut g = upper_task_graph();
    let pipe = g.tasks.get_mut("Pipe").expect("pipe");
    pipe.fifos.get_mut("mid").expect("internal FIFO").depth = Some(1 << 31);
    g.validate()
        .expect("valid stream widths before lowering to words");
    let err = AiePartition::derive(&g, TopFrames::Gmio).expect_err("overflowing depth");
    assert!(
        err.0.contains("`mid`") && err.0.contains("32-bit words"),
        "{err}"
    );
}

/// `vadd` with its whole body moved into the PL upper task `Mid`.
fn vadd_below(step: i64) -> TaskGraph {
    let mut g = vadd_graph(32);
    let calls = json!({"Mid": [{"step": step, "args": {"n": arg("n", "scalar")}}]});
    wrap_top(&mut g, "Mid", SynthTarget::Hls, calls);
    g
}

/// An AI Engine leaf below a PL upper task: the upper task mixes the
/// fabrics, so it is inlined and its FIFOs become PLIOs the top declares.
#[test]
fn an_upper_task_mixing_fabrics_is_inlined_into_its_parent() {
    let g = vadd_below(0);
    let partition = partition_of(&g);
    assert_eq!(kernel_names(&partition), ["Mid_0_Add_0"]);
    assert_eq!(
        plios(&partition),
        [("Mid_0_a_q", true, 32), ("Mid_0_c_q", false, 32),]
    );
    let pl = partition.pl_projection(&g).expect("project");
    assert!(!pl.tasks.contains_key("Mid"), "the inlined task is gone");
    let top = &pl.tasks["Top"];
    assert_eq!(
        top.tasks.keys().map(String::as_str).collect::<Vec<_>>(),
        ["Load", "Store"]
    );
    assert_eq!(
        top.fifos["Mid_0_a_q"].produced_by,
        Some(crate::EndpointRef("Load".into(), 0))
    );
    assert_eq!(
        top.ports
            .iter()
            .filter_map(|p| p.aie_plio.map(|_| p.name.as_str()))
            .collect::<Vec<_>>(),
        ["Mid_0_a_q", "Mid_0_c_q"]
    );

    let err =
        AiePartition::derive(&vadd_below(1), TopFrames::Gmio).expect_err("sequential mixed upper");
    assert!(err.0.contains("invoked sequentially (step 1)"), "{err}");

    // A host program finds each inlined instance by where its parent
    // invokes it, so the positions must tell the parent's invokes apart.
    let mut twice = vadd_below(0);
    let mids = calls_mut(&mut twice, "Top", "Mid");
    mids.push(mids[0].clone());
    let err = host_tasks(&twice).expect_err("same position");
    assert!(err.0.contains("re-run `tapa analyze`"), "{err}");
    calls_mut(&mut twice, "Top", "Mid")[0].position = 1;
    let mut expected = vec![inline("", 2)];
    for name in ["Mid_1", "Mid_0"] {
        let input = Some(format!("{name}_a_q"));
        let output = Some(format!("{name}_c_q"));
        expected.extend([
            inline(name, 3),
            HostTask::Pl {
                streams: vec![input.clone()],
            },
            HostTask::Aie {
                streams: vec![input, output.clone()],
                memories: vec![],
            },
            HostTask::Pl {
                streams: vec![output],
            },
        ]);
    }
    assert_eq!(host_tasks(&twice).expect("host calls"), expected);
}

/// A PL leaf inside an AI Engine upper task runs on the PL: the upper's tag
/// is only the default its leaves inherit.
#[test]
fn a_pl_leaf_in_an_aie_upper_task_runs_on_the_pl() {
    let mut g = graph(json!({
        "Top": pipe_top(0),
        "Load": leaf(&json!([stream("ostream", "out", 32)]), "hls"),
        "Store": leaf(&json!([stream("istream", "in", 32)]), "hls"),
        "Pipe": {"level": "upper", "synth": "aie",
            "ports": [stream("istream", "a", 32), stream("ostream", "c", 32)],
            "tasks": {
                "Inc": [{"args": {"in": arg("a", "istream"), "out": arg("mid", "ostream")}}],
                "Dbl": [{"args": {"in": arg("mid", "istream"), "out": arg("c", "ostream")}}]},
            "fifos": {"mid": {"depth": 8, "produced_by": ["Inc", 0],
                              "consumed_by": ["Dbl", 0]}}},
        "Inc": leaf(&json!([stream("istream", "in", 32), stream("ostream", "out", 64)]), "aie"),
        "Dbl": leaf(&json!([stream("istream", "in", 64), stream("ostream", "out", 32)]), "hls"),
    }));
    // The mixed upper is inlined, but the width on its input survives.
    g.tasks.get_mut("Pipe").expect("upper").ports[0].aie_plio = Some(128);
    let partition = partition_of(&g);
    assert_eq!(kernel_names(&partition), ["Pipe_0_Inc_0"]);
    assert_eq!(
        plios(&partition),
        [("a_q", true, 128), ("Pipe_0_mid", false, 64),]
    );
    let pl = partition.pl_projection(&g).expect("project");
    let top = &pl.tasks["Top"];
    assert_eq!(
        top.tasks["Dbl"][0].name.as_deref(),
        Some("Pipe_0_Dbl_0"),
        "the PL leaf joins the PL kernel"
    );
    assert_eq!(
        top.fifos["c_q"].produced_by,
        Some(crate::EndpointRef("Dbl".into(), 0))
    );
}

#[test]
fn the_pl_projection_turns_plios_into_top_axis_ports() {
    let mut g = vadd_graph(32);
    let partition = partition_of(&g);
    let pl = partition.pl_projection(&g).expect("project");
    assert!(!pl.tasks.contains_key("Add"), "the AI Engine task is gone");
    let top = &pl.tasks["Top"];
    assert!(!top.tasks.contains_key("Add"), "and so is its instance");
    let a_q = &top.fifos["a_q"];
    assert_eq!(
        (a_q.depth, a_q.consumed_by.as_ref()),
        (None, None),
        "an external FIFO"
    );
    assert_eq!(a_q.produced_by, Some(crate::EndpointRef("Load".into(), 0)));
    let ports: Vec<_> = top
        .ports
        .iter()
        .map(|p| (p.name.as_str(), p.cat, p.width, p.aie_plio))
        .collect();
    assert_eq!(
        ports,
        [
            ("n", ArgCategory::Scalar, 32, None),
            ("a_q", ArgCategory::Ostream, 32, Some(32)),
            ("c_q", ArgCategory::Istream, 32, Some(32)),
        ],
        "the top writes what the AI Engine reads, and reads what it writes"
    );
    pl.validate().expect("external PLIO");

    // Projection removes the AI Engine consumer. The original internal
    // FIFO still needs that reference before the split.
    let top = g.tasks.get_mut("Top").unwrap();
    top.fifos.get_mut("a_q").unwrap().consumed_by = None;
    let err = AiePartition::split(&g, TopFrames::Gmio).expect_err("missing AI Engine end");
    assert!(err.0.contains("tasks.Top.fifos.a_q.consumed_by"), "{err}");
}

/// A hybrid top left with only stream ports packages as `ap_ctrl_none`, a
/// free-running kernel XRT can neither start nor wait on; the projection
/// rejects it, while the same shape with no AI Engine task stays a legal
/// PL-only stream top (`derive` finds no partition to project).
#[test]
fn a_hybrid_stream_only_top_is_rejected_for_lacking_kernel_control() {
    let stream_only = |add_synth: &str| {
        let add = adder(&stream("istream", "a", 32), 32, add_synth);
        let mut g = vadd(&add, 32);
        let top = g.tasks.get_mut("Top").expect("top");
        top.ports.clear();
        top.tasks.get_mut("Add").expect("add")[0].args.insert(
            "n".into(),
            serde_json::from_value(json!({"arg": {"width": 32, "value": 64}, "cat": "scalar"}))
                .expect("constant"),
        );
        g
    };

    let g = stream_only("aie");
    let partition = partition_of(&g);
    let err = partition.pl_projection(&g).expect_err("stream-only top");
    assert!(err.0.contains("the top task `Top`"), "{err}");
    assert!(err.0.contains("ap_ctrl_hs"), "{err}");

    assert_eq!(
        AiePartition::derive(&stream_only("hls"), TopFrames::Gmio).expect("derive"),
        None,
        "a PL-only stream top is unaffected"
    );
}

/// Only a kernel a stream cycle runs through keeps its stream accesses in
/// program order; a pipeline stays free to overlap them.
#[test]
fn kernels_on_a_stream_cycle_are_ordered() {
    let add = leaf(
        &json!([stream("istream", "a", 32), stream("ostream", "c", 32)]),
        "aie",
    );
    let chain = partition_of(&vadd(&add, 32));
    assert!(!chain.kernels[0].ordered);

    // `Add` writes `c_q` to the PL task `Echo`, which writes `b_q` back.
    let through_pl = graph(json!({
        "Top": {"level": "upper", "synth": "hls", "ports": [],
            "tasks": {
                "Load": [{"args": {"out": arg("a_q", "ostream")}}],
                "Add": [{"args": {"a": arg("a_q", "istream"), "b": arg("b_q", "istream"),
                                  "c": arg("c_q", "ostream")}}],
                "Echo": [{"args": {"in": arg("c_q", "istream"), "out": arg("b_q", "ostream")}}]},
            "fifos": {
                "a_q": {"depth": 2, "produced_by": ["Load", 0], "consumed_by": ["Add", 0]},
                "b_q": {"depth": 2, "produced_by": ["Echo", 0], "consumed_by": ["Add", 0]},
                "c_q": {"depth": 2, "produced_by": ["Add", 0], "consumed_by": ["Echo", 0]}}},
        "Load": leaf(&json!([stream("ostream", "out", 32)]), "hls"),
        "Add": leaf(&json!([stream("istream", "a", 32), stream("istream", "b", 32),
                            stream("ostream", "c", 32)]), "aie"),
        "Echo": leaf(&json!([stream("istream", "in", 32), stream("ostream", "out", 32)]), "hls"),
    }));
    let partition = partition_of(&through_pl);
    assert!(partition.kernels[0].ordered);

    // Two kernels exchanging over nets, as cannon's PEs do.
    let ring = pe_ring("x", "y");
    let partition = partition_of(&ring);
    assert!(partition.kernels.iter().all(|kernel| kernel.ordered));

    // A path from a two-kernel cycle to a self-loop does not order the bridge.
    let edges = vec![vec![1], vec![0, 2], vec![3], vec![3]];
    assert_eq!(cycle_members(edges), [true, true, false, true]);
}

fn pe_ring(x: &str, y: &str) -> TaskGraph {
    graph(json!({
        "Top": {"level": "upper", "synth": "hls", "ports": [],
            "tasks": {"Pe": [
                {"args": {"out": arg(x, "ostream"), "in": arg(y, "istream")}},
                {"args": {"out": arg(y, "ostream"), "in": arg(x, "istream")}}]},
            "fifos": {
                (x): {"depth": 2, "produced_by": ["Pe", 0], "consumed_by": ["Pe", 1]},
                (y): {"depth": 2, "produced_by": ["Pe", 1], "consumed_by": ["Pe", 0]}}},
        "Pe": leaf(&json!([stream("ostream", "out", 32), stream("istream", "in", 32)]), "aie"),
    }))
}

#[test]
fn aie_identifiers_distinguish_kernel_files_and_stream_connections() {
    let mut g = pe_ring("x", "y");
    let kernels = calls_mut(&mut g, "Top", "Pe");
    kernels[0].name = Some("a-b".into());
    kernels[1].name = Some("a_b".into());
    g.validate()
        .expect("distinct instance names before lowering");
    let err = AiePartition::derive(&g, TopFrames::Gmio).expect_err("duplicate a_b.cc");
    assert!(err.0.contains("kernels `a-b` and `a_b`"), "{err}");

    let g = pe_ring("x[0]", "x_0");
    g.validate().expect("distinct stream names before lowering");
    let err = AiePartition::derive(&g, TopFrames::Gmio).expect_err("duplicate n_x_0");
    assert!(err.0.contains("`x_0`") && err.0.contains("`x[0]`"), "{err}");
}

/// The AI Engine task `Scale` reads and writes the top's memory `buf`
/// through an `async_mmap`, served by its two PL movers.
fn memory_tasks() -> Value {
    let memory = json!({"cat": "async_mmap", "name": "mem", "type": "float", "width": 32});
    let mut scale = memory.clone();
    scale["aie_movers"] = json!({"reads": "Reads", "writes": "Writes"});
    let burst = json!({"cat": "istream", "name": "requests", "type": "tapa::burst",
        "width": 128});
    json!({
        "Top": {"level": "upper", "synth": "hls",
            "ports": [{"cat": "mmap", "name": "buf", "type": "float*", "width": 32},
                      scalar("n")],
            "tasks": {"Scale": [{"args": {"mem": arg("buf", "async_mmap"),
                                          "n": arg("n", "scalar")}}]},
            "fifos": {}},
        "Scale": leaf(&json!([scale, scalar("n")]), "aie"),
        "Reads": leaf(&json!([memory, burst, stream("ostream", "data", 32)]), "hls"),
        // Write requests share one channel with their data, as elements.
        "Writes": leaf(&json!([memory, stream("istream", "requests", 32),
            {"cat": "ostream", "name": "responses", "type": "uint32_t", "width": 32}]), "hls"),
        "Peek": leaf(&json!([{"cat": "mmap", "name": "mem", "type": "float*",
            "width": 32}]), "hls"),
    })
}

#[test]
fn retained_aie_scopes_bound_kernel_and_host_vectors_separately() {
    let mut g = graph(memory_tasks());
    let partition = partition_of(&g);
    // Each owner has only two calls. They share a top memory, so the host
    // visits every occurrence even though the upper scopes stay on AIE.
    for level in 0..usize::BITS {
        let name = format!("U{level}");
        let forwarded = json!({
            (name.clone()): [{"args": {"buf": arg("buf", "mmap"), "n": arg("n", "scalar")}}]
        });
        wrap_top(&mut g, &name, SynthTarget::Aie, forwarded);
        let upper = g.tasks.get_mut(&name).expect("new owner");
        let calls = upper.tasks.values_mut().next().unwrap();
        calls.push(TaskInstance {
            position: 1,
            ..calls[0].clone()
        });
    }
    g.validate().expect("valid repeated calls");
    let plan = &expansion(&g).expect("no endpoint overflows").live["Top"];
    assert_eq!(
        (plan.kernels.0, plan.host_entries.0),
        (usize::MAX, usize::MAX)
    );
    let err = AiePartition::derive(&g, TopFrames::Gmio).expect_err("kernel vector");
    assert!(err.0.contains("too many AI Engine kernels"), "{err}");
    let err = partition.host_tasks(&g).expect_err("host vector");
    assert!(err.0.contains("too many calls"), "{err}");
}

#[test]
fn an_async_mmap_port_is_served_by_pl_movers_over_plio() {
    let g = graph(memory_tasks());
    let partition = partition_of(&g);
    let kernel = &partition.kernels[0];
    assert!(kernel.ordered, "a memory round trip orders the kernel");
    let AiePortKind::Memory(memory) = &kernel.ports[0].kind else {
        panic!("memory port: {:?}", kernel.ports[0]);
    };
    assert_eq!(memory.memory, "buf");
    assert_eq!(
        plios(&partition),
        [
            ("Scale_0_mem_read_addr", false, 128),
            ("Scale_0_mem_read_data", true, 32),
            ("Scale_0_mem_write", false, 32),
            ("Scale_0_mem_write_resp", true, 32),
        ]
    );

    let pl = partition.pl_projection(&g).expect("projection");
    let top = &pl.tasks["Top"];
    let reads = &top.tasks["Reads"][0];
    assert_eq!(reads.name.as_deref(), Some("Scale_0__mem_reads"));
    assert_eq!(reads.args["mem"].arg, ArgSource::Name("buf".into()));
    assert_eq!(
        reads.args["data"].arg,
        ArgSource::Name("Scale_0_mem_read_data".into())
    );
    assert_eq!(top.tasks["Writes"][0].args.len(), 3);
    // The AXIS port comes from an external FIFO the mover drives.
    let fifo = &top.fifos["Scale_0_mem_read_data"];
    assert_eq!(fifo.produced_by, Some(EndpointRef("Reads".into(), 0)));
    assert_eq!((fifo.depth, &fifo.consumed_by), (None, &None));
    let axis: Vec<(&str, ArgCategory, Option<u32>)> = top
        .ports
        .iter()
        .filter(|p| p.cat.is_stream())
        .map(|p| (p.name.as_str(), p.cat, p.aie_plio))
        .collect();
    assert_eq!(
        axis,
        [
            ("Scale_0_mem_read_addr", ArgCategory::Istream, Some(128)),
            ("Scale_0_mem_read_data", ArgCategory::Ostream, Some(32)),
            ("Scale_0_mem_write", ArgCategory::Istream, Some(32)),
            ("Scale_0_mem_write_resp", ArgCategory::Ostream, Some(32)),
        ]
    );

    assert_eq!(
        host_tasks(&g).expect("crossings"),
        [
            inline("", 1),
            HostTask::Aie {
                streams: vec![],
                memories: vec![MemoryCrossing {
                    param: 0,
                    read_requests: Some("Scale_0_mem_read_addr".into()),
                    read_data: Some("Scale_0_mem_read_data".into()),
                    write_requests: Some("Scale_0_mem_write".into()),
                    write_responses: Some("Scale_0_mem_write_resp".into()),
                }]
            }
        ]
    );

    let mut tasks = memory_tasks();
    tasks["Top"]["tasks"]["Peek"] = json!([{"args": {"mem": arg("buf", "mmap")}}]);
    let g = graph(tasks);
    let partition = partition_of(&g);
    let err = partition
        .pl_projection(&g)
        .expect_err("shared with a PL task");
    assert!(err.0.contains("nothing orders their accesses"), "{err}");
}

/// Two direct leaves have no enclosing inlined task. The host still
/// selects each memory by its invoke position in the top.
#[test]
fn direct_memory_crossings_require_distinct_invoke_positions() {
    let mut graph = graph(memory_tasks());
    let calls = calls_mut(&mut graph, "Top", "Scale");
    calls.push(calls[0].clone());
    let err = host_tasks(&graph).expect_err("ambiguous memory owner");
    assert!(err.0.contains("same position"), "{err}");
}

#[test]
fn mover_channels_match_the_generated_pl_ports() {
    let mut graph = graph(memory_tasks());
    graph.tasks.get_mut("Writes").expect("writer").ports[2].name = "other".into();
    let err = AiePartition::derive(&graph, TopFrames::Gmio).expect_err("misnamed response");
    assert!(err.0.contains("responses"), "{err}");
    graph.tasks.get_mut("Writes").expect("writer").ports.pop();
    let partition = AiePartition::derive(&graph, TopFrames::Gmio)
        .expect("write responses are optional")
        .expect("aie");
    let pl = partition.pl_projection(&graph).expect("projection");
    assert_eq!(pl.tasks["Top"].tasks["Writes"][0].args.len(), 2);

    // A mover has no call in the source graph to expose a bad signature.
    graph.tasks.get_mut("Reads").expect("reader").ports[2].width = 64;
    graph.validate().expect("well-formed task declarations");
    let err = AiePartition::derive(&graph, TopFrames::Gmio).expect_err("data width");
    assert!(
        err.0.contains("Reads.data") && err.0.contains("32-bit"),
        "{err}"
    );
    assert_eq!(
        partition.pl_projection(&graph).expect_err("changed mover"),
        err
    );
}

#[test]
fn pl_movers_require_distinct_top_ports_and_valid_plio_indices() {
    let graph = graph(memory_tasks());
    let mut partition = partition_of(&graph);
    let mut conflict = graph.clone();
    let top = conflict.tasks.get_mut("Top").expect("top");
    let mut scalar = top.port("n").expect("scalar").clone();
    scalar.name = "Scale_0_mem_read_data".into();
    top.ports.push(scalar);
    conflict.validate().expect("distinct user ports");
    let err = partition
        .pl_projection(&conflict)
        .expect_err("mover shadows a user port");
    assert!(err.0.contains("`Scale_0_mem_read_data` twice"), "{err}");

    let reject = |partition: &AiePartition, reason: &str| {
        let err = partition.pl_projection(&graph).expect_err(reason);
        assert_eq!(partition.host_tasks(&graph).expect_err(reason), err);
    };
    partition.streams[0].kind = AieStreamKind::Plio {
        input: true,
        width: 128,
    };
    reject(&partition, "reversed request channel");
    partition.streams[0].kind = AieStreamKind::Net { depth_words: 2 };
    reject(&partition, "wrong PLIO kind");
    partition.streams.clear();
    reject(&partition, "missing PLIO");
}

/// The top's memory `buf` reaches `Scale` twice through AI Engine upper
/// tasks: `Split` takes it as an `mmap` and invokes `Scale` and `Forward`,
/// which hands it on as its `async_mmap`.
#[test]
fn an_ai_engine_upper_task_hands_memory_to_its_tasks() {
    let mut tasks = memory_tasks();
    let aie_upper = |mem: Value, tasks: Value| {
        json!({"level": "upper", "synth": "aie", "ports": [mem, scalar("n")],
            "tasks": tasks, "fifos": {}})
    };
    let invoke = |position: u32| {
        json!([{"args": {"mem": arg("mem", "async_mmap"), "n": arg("n", "scalar")},
            "position": position}])
    };
    tasks["Top"]["tasks"] = json!({"Split": [{"args": {
        "mem": arg("buf", "mmap"), "n": arg("n", "scalar")}}]});
    tasks["Split"] = aie_upper(
        json!({"cat": "mmap", "name": "mem", "type": "float*", "width": 32}),
        json!({"Scale": invoke(0), "Forward": invoke(1)}),
    );
    tasks["Forward"] = aie_upper(
        json!({"cat": "async_mmap", "name": "mem", "type": "float", "width": 32}),
        json!({"Scale": invoke(0)}),
    );
    let mut g = graph(tasks);

    let tasks = host_tasks(&g).expect("host bindings");
    let [top, split, HostTask::Aie {
        memories: first, ..
    }, forward, HostTask::Aie {
        memories: second, ..
    }] = tasks.as_slice()
    else {
        panic!("unexpected plan: {tasks:?}");
    };
    assert_eq!(*top, inline("", 1));
    assert_eq!(*split, inline("Split_0", 2));
    assert_eq!(*forward, inline("Forward_0", 1));
    for (memories, name) in [
        (first, "Split_0_Scale_0_mem_read_data"),
        (second, "Split_0_Forward_0_Scale_0_mem_read_data"),
    ] {
        assert_eq!(memories.len(), 1);
        assert_eq!(memories[0].param, 0);
        assert_eq!(memories[0].read_data.as_deref(), Some(name));
    }
    // Each Scale gets its own movers on the one memory.
    let project = |g: &TaskGraph| partition_of(g).pl_projection(g).expect("projection");
    let pl = project(&g);
    let reads = &pl.tasks["Top"].tasks["Reads"];
    assert_eq!(reads.len(), 2);
    assert!(reads
        .iter()
        .all(|r| r.args["mem"].arg == ArgSource::Name("buf".into())));
    // `v++` names the block-design net of a PL-to-AI Engine stream after
    // the PL kernel's AXIS port, and Vivado rejects `__` in such names.
    assert!(pl.tasks["Top"]
        .ports
        .iter()
        .filter(|p| p.aie_plio.is_some())
        .all(|p| !p.name.contains("__")));

    // Flattening before partition keeps the definitions without adding calls.
    let flat = crate::flatten(&g).expect("flatten");
    let projected = project(&flat);
    for name in ["Reads", "Writes"] {
        assert_eq!(flat.tasks[name], g.tasks[name]);
        assert!(!flat.tasks["Top"].tasks.contains_key(name));
        assert_eq!(projected.tasks["Top"].tasks[name].len(), 2);
    }

    // Dissolving a PL upper with AI Engine children must retain the
    // same mover definitions and produce the same PL invocations.
    g.tasks.get_mut("Split").expect("upper").synth = SynthTarget::Hls;
    g.validate().expect("valid mixed graph");
    let mixed = project(&g);
    assert_eq!(mixed.tasks["Top"], pl.tasks["Top"]);
}

/// The generated name of the nested Scale kernel is also the name
/// of an earlier upper. Only the leaf is a memory invoke site.
#[test]
fn host_memory_bindings_follow_the_generated_kernel_path() {
    let mut tasks = memory_tasks();
    tasks["Other"] = json!({"level": "upper", "synth": "aie", "tasks": {"Idle": [{"args": {}}]}});
    tasks["Idle"] = leaf(&json!([]), "aie");
    let mut g = graph(tasks);
    let calls = json!({
        "Stage": [{"name": "Stage[3]", "position": 1,
                   "args": {"buf": arg("buf", "mmap"), "n": arg("n", "scalar")}}],
        "Other": [{"name": "Stage_3_Step_4", "args": {}}]
    });
    wrap_top(&mut g, "Stage", SynthTarget::Aie, calls);
    calls_mut(&mut g, "Stage", "Scale")[0].name = Some("Step[4]".into());
    g.validate().expect("distinct generated kernel names");
    let tasks = host_tasks(&g).expect("host sites");
    let [_, HostTask::Aie {
        memories: other, ..
    }, stage, HostTask::Aie { memories, .. }] = tasks.as_slice()
    else {
        panic!("unexpected plan: {tasks:?}");
    };
    assert_eq!(*stage, inline("Stage[3]", 1));
    assert!(other.is_empty());
    let site = &memories[0];
    assert_eq!(
        site.read_data.as_deref(),
        Some("Stage_3_Step_4_mem_read_data")
    );
}

/// A top on the AI Engine whose stream arguments reach the frame ports of
/// `Pass` through `Forward` (`in_frame` elements per frame, `None` for
/// a stream port), joined or `detached`.
fn gmio_graph(in_frame: Option<u32>, detached: bool) -> TaskGraph {
    let mut input = stream("istream", "in", 32);
    if let Some(frame) = in_frame {
        input["frame"] = json!(frame);
    }
    let mut output = stream("ostream", "out", 64);
    output["frame"] = json!(8);
    graph(json!({
        "Top": {"level": "upper", "synth": "aie",
            "ports": [stream("istream", "src", 32), stream("ostream", "dst", 64), scalar("n")],
            "tasks": {"Forward": [{"args": {"in": arg("src", "istream"),
                "out": arg("dst", "ostream"), "n": arg("n", "scalar")}}]}},
        "Forward": {"level": "upper", "synth": "aie",
            "ports": [stream("istream", "in", 32), stream("ostream", "out", 64), scalar("n")],
            "tasks": {"Pass": [{"step": -i64::from(detached),
                "args": {"in": arg("in", "istream"), "out": arg("out", "ostream"),
                         "n": arg("n", "scalar")}}]}},
        "Pass": leaf(&json!([input, output, scalar("n")]), "aie"),
    }))
}

#[test]
fn a_top_on_the_ai_engine_moves_its_stream_arguments_over_gmio() {
    let partition = partition_of(&gmio_graph(Some(16), false));
    assert!(partition.pl_less);
    let gmios: Vec<(&str, u32, Option<u32>, AieStreamKind)> = partition
        .streams
        .iter()
        .map(|s| (s.name.as_str(), s.words, s.frame, s.kind))
        .collect();
    assert_eq!(
        gmios,
        [
            ("src", 1, Some(16), AieStreamKind::Gmio { input: true }),
            ("dst", 2, Some(8), AieStreamKind::Gmio { input: false }),
        ]
    );

    let error =
        AiePartition::derive(&gmio_graph(None, false), TopFrames::Gmio).expect_err("a stream port");
    assert!(error.0.contains("bind it to a frame port"), "{error}");
    let error =
        AiePartition::derive(&gmio_graph(Some(16), true), TopFrames::Gmio).expect_err("detached");
    assert!(error.0.contains("invoke each task joined"), "{error}");
}

#[test]
fn rings_keep_lane_order_and_individual_frames_when_the_leaves_are_reversed() {
    let mut sources = stream("istreams", "src", 512);
    let mut sinks = stream("ostreams", "dst", 512);
    for port in [&mut sources, &mut sinks] {
        port["chan_count"] = json!(2);
        port["ring"] = json!(8);
    }
    sources["aie_plio"] = json!(64);
    let stage = |frame| {
        let mut input = stream("istream", "in", 512);
        let mut output = stream("ostream", "out", 512);
        input["frame"] = json!(frame);
        output["frame"] = json!(frame);
        output["aie_plio"] = json!(32);
        leaf(&json!([input, output]), "aie")
    };
    let mut g = graph(json!({
        "Top": {"level": "upper", "synth": "aie",
            "ports": [sources, scalar("n"), sinks],
            "tasks": {
                "First": [{"args": {"in": arg("src[1]", "istream"), "out": arg("dst[0]", "ostream")}}],
                "Second": [{"args": {"in": arg("src[0]", "istream"), "out": arg("dst[1]", "ostream")}}]}},
        "First": stage(8), "Second": stage(16),
    }));
    g.validate().expect("each lane reaches a frame");
    let graph = AiePartition::derive(&g, TopFrames::Rings)
        .expect("partition")
        .expect("array")
        .pl_projection(&g)
        .expect("PL shell");
    let rings = graph.rings();
    assert_eq!(rings, g.rings());
    assert_eq!(
        ring_shapes(&rings),
        [
            ("src[0]", true, 16, 8),
            ("src[1]", true, 8, 8),
            ("dst[0]", false, 8, 8),
            ("dst[1]", false, 16, 8),
        ]
    );
    let top = &graph.tasks["Top"];
    for i in 0..2 {
        let width = |name: &str| top.port(name).expect("PLIO").aie_plio;
        assert_eq!(width(&format!("src_{i}_plio")), Some(64));
        assert_eq!(width(&format!("dst_{i}_plio")), Some(32));
        assert_eq!(width(&format!("dst_{i}_count")), Some(32));
    }

    // Reverse the input lanes a second time, overriding only the end
    // of a slice that would otherwise run past the array.
    let mut compact = g.clone();
    wrap_top(
        &mut compact,
        "Stage",
        SynthTarget::Aie,
        json!({
            "Stage": [{"args": {
                "src": arg("src[1]", "istreams"), "src[1]": arg("src[0]", "istream"),
                "dst": arg("dst[0]", "ostreams"), "n": arg("n", "scalar")
            }}]
        }),
    );
    for port in &mut compact.tasks.get_mut("Stage").unwrap().ports {
        port.ring = None;
    }
    compact.validate().expect("override before offset");
    let (partition, pl) = AiePartition::split(&compact, TopFrames::Rings).unwrap();
    let rings = compact.rings();
    assert_eq!(rings[0].frame, 8);
    assert_eq!(rings[1].frame, 16);
    assert_eq!(rings, pl.unwrap().rings());
    let host = partition.unwrap().host_tasks(&compact).unwrap();
    let [_, HostTask::Aie { streams, .. }] = host.as_slice() else {
        panic!("unexpected plan: {host:?}");
    };
    assert_eq!(
        streams,
        &["src_1_plio", "src_0_plio", "dst_0_plio", "dst_1_plio"].map(|name| Some(name.to_owned()))
    );

    // Direct projection can receive an unchecked graph. Stop at the first
    // missing lane, even when the declared channel count is much larger.
    g.tasks.get_mut("Top").expect("top").ports[0].chan_count = Some(3);
    let error = AiePartition::split(&g, TopFrames::Rings).expect_err("missing ring lane");
    assert!(error.0.contains("src[2]"), "{error}");
}

#[test]
fn where_only_pl_drives_the_graph_a_pl_less_top_gets_rings() {
    let mut g = gmio_graph(Some(16), false);
    g.tasks.get_mut("Pass").expect("leaf").ports[0].aie_plio = Some(64);
    g.tasks.get_mut("Top").expect("top").ports[1].aie_plio = Some(128);
    for port in &mut g.tasks.get_mut("Top").expect("top").ports {
        if port.cat.is_stream() {
            port.ring = Some(4);
        }
    }
    let partition = AiePartition::derive(&g, TopFrames::Rings)
        .expect("derive")
        .expect("aie");
    let streams: Vec<_> = partition
        .streams
        .iter()
        .map(|s| {
            (
                s.name.as_str(),
                s.fifo.as_str(),
                s.words,
                s.frame,
                s.kind,
                s.ring,
            )
        })
        .collect();
    let plio = |input, width| AieStreamKind::Plio { input, width };
    let frames = Some(RingPlio::Frames);
    let count = Some(RingPlio::Count);
    assert_eq!(
        streams,
        [
            ("src_plio", "src", 1, Some(16), plio(true, 64), frames),
            ("dst_plio", "dst", 2, Some(8), plio(false, 128), frames),
            ("dst_count", "dst", 1, None, plio(false, 32), count),
        ]
    );

    // The output count comes from the runtime, so it has no host slot.
    assert_eq!(
        partition.host_tasks(&g).expect("ring slots"),
        [
            inline("", 1),
            HostTask::Aie {
                streams: vec![Some("src_plio".into()), Some("dst_plio".into())],
                memories: vec![],
            },
        ]
    );

    // The PL kernel: the rings and the scalar, then one AXIS port per PLIO.
    let pl = partition.pl_projection(&g).expect("project");
    let top = &pl.tasks["Top"];
    assert!(top.tasks.is_empty());
    assert_eq!(top.synth, SynthTarget::Hls);
    let ports: Vec<_> = top
        .ports
        .iter()
        .map(|p| (p.name.as_str(), p.cat, p.aie_plio))
        .collect();
    assert_eq!(
        ports,
        [
            ("src", ArgCategory::Istream, None),
            ("dst", ArgCategory::Ostream, None),
            ("n", ArgCategory::Scalar, None),
            ("src_plio", ArgCategory::Ostream, Some(64)),
            ("dst_plio", ArgCategory::Istream, Some(128)),
            ("dst_count", ArgCategory::Istream, Some(32)),
        ]
    );
    assert_eq!(
        ring_shapes(&pl.rings()),
        [("src", true, 16, 4), ("dst", false, 8, 4)]
    );
    g.tasks.get_mut("Forward").expect("upper").ports[1].aie_plio = Some(32);
    let error = AiePartition::derive(&g, TopFrames::Rings).expect_err("conflicting widths");
    assert!(
        error.0.contains("Top.dst") && error.0.contains("Forward.out"),
        "{error}"
    );
}
