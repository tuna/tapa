use super::*;
use crate::fixtures::{self, arg};

use serde_json::{json, Value};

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

fn stream(cat: &str, name: &str, width: u32) -> Value {
    json!({"cat": cat, "name": name, "type": "float", "width": width})
}

fn scalar(name: &str) -> Value {
    json!({"cat": "scalar", "name": name, "type": "int", "width": 32})
}

fn graph(tasks: Value) -> TaskGraph {
    serde_json::from_value(fixtures::graph("Top", crate::Target::XilinxVitis, tasks))
        .expect("graph fixture")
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
        "Add": add.clone(),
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
fn doubled_hierarchy(synth: &str, base: &Value) -> TaskGraph {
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
    graph(tasks)
}

#[test]
fn empty_upper_bodies_do_not_expand_into_billions_of_calls() {
    // H0's invoke<tapa::join, 0> creates no instances. Other still runs.
    let mut g = doubled_hierarchy("aie", &json!({"level": "upper", "synth": "aie"}));
    g.validate().unwrap();
    assert!(expansion(&g).unwrap().live["H32"].kind == ScopeKind::Empty);
    let mut derive = |step| {
        let calls = &mut g.tasks.get_mut("H32").unwrap().tasks;
        calls.get_mut("H31").unwrap()[0].step = step;
        AiePartition::derive(&g, TopFrames::Gmio).map(Option::unwrap)
    };
    assert_eq!(derive(0).unwrap().kernels.len(), 2);
    // A step on a call still applies even if the callee has no work.
    assert!(derive(-1).unwrap().run_forever);
    assert!(derive(1).unwrap_err().0.contains("sequentially"));
}

#[test]
fn mixed_inlining_checks_the_last_index_per_owner_and_child() {
    let mut g = doubled_hierarchy("hls", &leaf(&json!([]), "aie"));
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
    let add = leaf(
        &json!([
            {"cat": "istream", "name": "a", "type": "vec4f", "width": 128, "frame": 64},
            stream("ostream", "c", 32),
            scalar("n"),
        ]),
        "aie",
    );
    let partition = AiePartition::derive(&vadd(&add, 32), TopFrames::Gmio)
        .expect("derive")
        .expect("aie");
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
    let p = AiePartition::derive(&vadd(&specialized, 32), TopFrames::Gmio)
        .expect("derive")
        .expect("aie");
    assert_eq!(p.kernels[0].call, "math::Add");

    let mut huge = add;
    huge["ports"][0]["frame"] = json!(1 << 30);
    let p = AiePartition::derive(&vadd(&huge, 32), TopFrames::Gmio)
        .expect("derive")
        .expect("aie");
    p.streams[0].frame_words().expect_err("host frame overflow");
    p.kernels[0].ports[0]
        .frame_words()
        .expect_err("kernel frame overflow");
}

#[test]
fn archived_plural_port_without_a_count_keeps_channel_zero() {
    let add = leaf(
        &json!([
            stream("istreams", "a", 32),
            stream("ostream", "c", 32),
            scalar("n")
        ]),
        "aie",
    );
    let mut g = vadd(&add, 32);
    let top = g.tasks.get_mut("Top").expect("top");
    let args = &mut top.tasks.get_mut("Add").expect("Add")[0].args;
    let input = args.remove("a").expect("input");
    args.insert("a[0]".into(), input);
    g.validate().expect("archived single-channel array");
    let partition = AiePartition::derive(&g, TopFrames::Gmio)
        .expect("derive")
        .expect("aie");
    assert!(
        matches!(&partition.kernels[0].ports[0].kind,
            AiePortKind::Streams { plural: true, streams, .. } if streams == &[0]),
        "the indexed parameter must carry the PLIO for a_q"
    );

    let load = &mut g.tasks.get_mut("Load").expect("loader").ports[0];
    load.cat = ArgCategory::Ostreams;
    load.chan_count = Some(u32::MAX);
    let args = &mut g
        .tasks
        .get_mut("Top")
        .expect("top")
        .tasks
        .get_mut("Load")
        .expect("loader")[0]
        .args;
    let output = args.remove("out").expect("first channel");
    args.insert("out[0]".into(), output);
    let err = host_tasks(&g).expect_err("incomplete host bundle");
    assert!(err.0.contains("Load.out[1]"), "{err}");
}

fn upper_task_graph() -> TaskGraph {
    graph(json!({
        "Top": {"level": "upper", "synth": "hls", "ports": [scalar("n")],
            "tasks": {
                "Load": [{"args": {"out": arg("a_q", "ostream")}}],
                "Pipe": [{"step": -1, "args": {"a": arg("a_q", "istream"),
                                               "c": arg("c_q", "ostream")}}],
                "Store": [{"args": {"in": arg("c_q", "istream")}}]},
            "fifos": {
                "a_q": {"depth": 2, "produced_by": ["Load", 0], "consumed_by": ["Pipe", 0]},
                "c_q": {"depth": 2, "produced_by": ["Pipe", 0], "consumed_by": ["Store", 0]}}},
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
fn plio_widths_follow_only_the_instances_on_each_crossing() {
    let mut g = upper_task_graph();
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
    let top = g.tasks.get_mut("Top").expect("top");
    top.tasks.get_mut("Load").expect("load").push(
        serde_json::from_value(json!({"args": {"out": arg("mid", "ostream")}}))
            .expect("load instance"),
    );
    top.tasks.get_mut("Store").expect("store").push(
        serde_json::from_value(json!({"args": {"in": arg("mid", "istream")}}))
            .expect("store instance"),
    );
    top.fifos.insert(
        "mid".into(),
        serde_json::from_value(json!({"depth": 2, "produced_by": ["Load", 1],
                                      "consumed_by": ["Store", 1]}))
        .expect("PL fifo"),
    );
    let partition = AiePartition::derive(&g, TopFrames::Gmio)
        .expect("derive")
        .expect("aie");
    assert!(partition.run_forever, "the detached invoke runs forever");
    assert_eq!(
        partition
            .kernels
            .iter()
            .map(|k| k.name.as_str())
            .collect::<Vec<_>>(),
        ["Pipe_0_Inc_0", "Pipe_0_Inc_1"]
    );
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
    g.tasks
        .get_mut("Pipe")
        .expect("pipe")
        .tasks
        .get_mut("Inc")
        .expect("inc")[0]
        .step = 1;
    let err = AiePartition::derive(&g, TopFrames::Gmio).expect_err("sequential AIE child");
    assert!(err.0.contains("invoked sequentially"), "{err}");
}

#[test]
fn unsupported_shapes_are_rejected_with_the_reason() {
    let design = |bits| {
        let add = leaf(
            &json!([
                stream("istream", "a", bits),
                stream("ostream", "c", bits),
                scalar("n")
            ]),
            "aie",
        );
        vadd(&add, bits)
    };
    for bits in [16, 24, 48, u32::MAX] {
        let mut g = design(bits);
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
    let g = design(32);
    let mut p = AiePartition::derive(&g, TopFrames::Gmio).unwrap().unwrap();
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
    let add = leaf(
        &json!([
            stream("istream", "a", 32),
            stream("ostream", "c", 32),
            scalar("n")
        ]),
        "aie",
    );
    let mut g = vadd(&add, 32);
    let mut mid = g.tasks.remove("Top").expect("top");
    mid.synth = SynthTarget::Hls;
    let mut top = mid.clone();
    top.tasks = BTreeMap::from([(
        "Mid".into(),
        vec![
            serde_json::from_value(json!({"step": step, "args": {"n": arg("n", "scalar")}}))
                .expect("Mid instance"),
        ],
    )]);
    top.fifos = BTreeMap::new();
    g.tasks.insert("Mid".into(), mid);
    g.tasks.insert("Top".into(), top);
    g
}

/// An AI Engine leaf below a PL upper task: the upper task mixes the
/// fabrics, so it is inlined and its FIFOs become PLIOs the top declares.
#[test]
fn an_upper_task_mixing_fabrics_is_inlined_into_its_parent() {
    let g = vadd_below(0);
    let partition = AiePartition::derive(&g, TopFrames::Gmio)
        .expect("derive")
        .expect("aie");
    assert_eq!(
        partition
            .kernels
            .iter()
            .map(|k| k.name.as_str())
            .collect::<Vec<_>>(),
        ["Mid_0_Add_0"]
    );
    assert_eq!(
        partition
            .streams
            .iter()
            .map(|s| (s.name.as_str(), s.kind))
            .collect::<Vec<_>>(),
        [
            (
                "Mid_0_a_q",
                AieStreamKind::Plio {
                    input: true,
                    width: 32
                }
            ),
            (
                "Mid_0_c_q",
                AieStreamKind::Plio {
                    input: false,
                    width: 32
                }
            ),
        ]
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
    let mids = twice
        .tasks
        .get_mut("Top")
        .and_then(|top| top.tasks.get_mut("Mid"))
        .expect("Mid instances");
    mids.push(mids[0].clone());
    let err = host_tasks(&twice).expect_err("same position");
    assert!(err.0.contains("re-run `tapa analyze`"), "{err}");
    twice
        .tasks
        .get_mut("Top")
        .expect("top")
        .tasks
        .get_mut("Mid")
        .expect("Mid")[0]
        .position = 1;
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
        "Top": {"level": "upper", "synth": "hls", "ports": [scalar("n")],
            "tasks": {
                "Load": [{"args": {"out": arg("a_q", "ostream")}}],
                "Pipe": [{"args": {"a": arg("a_q", "istream"), "c": arg("c_q", "ostream")}}],
                "Store": [{"args": {"in": arg("c_q", "istream")}}]},
            "fifos": {
                "a_q": {"depth": 2, "produced_by": ["Load", 0], "consumed_by": ["Pipe", 0]},
                "c_q": {"depth": 2, "produced_by": ["Pipe", 0], "consumed_by": ["Store", 0]}}},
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
    let partition = AiePartition::derive(&g, TopFrames::Gmio)
        .expect("derive")
        .expect("aie");
    assert_eq!(
        partition
            .kernels
            .iter()
            .map(|k| k.name.as_str())
            .collect::<Vec<_>>(),
        ["Pipe_0_Inc_0"]
    );
    assert_eq!(
        partition
            .streams
            .iter()
            .map(|s| (s.name.as_str(), s.kind))
            .collect::<Vec<_>>(),
        [
            (
                "a_q",
                AieStreamKind::Plio {
                    input: true,
                    width: 128
                }
            ),
            (
                "Pipe_0_mid",
                AieStreamKind::Plio {
                    input: false,
                    width: 64
                }
            ),
        ]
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
    let add = leaf(
        &json!([
            stream("istream", "a", 32),
            stream("ostream", "c", 32),
            scalar("n")
        ]),
        "aie",
    );
    let g = vadd(&add, 32);
    let partition = AiePartition::derive(&g, TopFrames::Gmio)
        .expect("derive")
        .expect("aie");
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
}

/// A hybrid top left with only stream ports packages as `ap_ctrl_none`, a
/// free-running kernel XRT can neither start nor wait on; the projection
/// rejects it, while the same shape with no AI Engine task stays a legal
/// PL-only stream top (`derive` finds no partition to project).
#[test]
fn a_hybrid_stream_only_top_is_rejected_for_lacking_kernel_control() {
    let stream_only = |add_synth: &str| {
        let add = leaf(
            &json!([
                stream("istream", "a", 32),
                stream("ostream", "c", 32),
                scalar("n"),
            ]),
            add_synth,
        );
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
    let partition = AiePartition::derive(&g, TopFrames::Gmio)
        .expect("derive")
        .expect("aie");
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
    let chain = AiePartition::derive(&vadd(&add, 32), TopFrames::Gmio)
        .expect("derive")
        .expect("aie");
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
    let partition = AiePartition::derive(&through_pl, TopFrames::Gmio)
        .expect("derive")
        .expect("aie");
    assert!(partition.kernels[0].ordered);

    // Two kernels exchanging over nets, as cannon's PEs do.
    let ring = pe_ring("x", "y");
    let partition = AiePartition::derive(&ring, TopFrames::Gmio)
        .expect("derive")
        .expect("aie");
    assert!(partition.kernels.iter().all(|kernel| kernel.ordered));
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
    let top = g.tasks.get_mut("Top").expect("top");
    let kernels = top.tasks.get_mut("Pe").expect("PEs");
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
fn memory_graph(also_on_pl: bool) -> TaskGraph {
    let memory = json!({"cat": "async_mmap", "name": "mem", "type": "float", "width": 32,
        "aie_movers": {"reads": "Reads", "writes": "Writes"}});
    let burst = json!({"cat": "istream", "name": "requests", "type": "tapa::burst",
        "width": 128});
    let mut top_tasks = json!({"Scale": [{"args": {"mem": arg("buf", "async_mmap"),
        "n": arg("n", "scalar")}}]});
    if also_on_pl {
        top_tasks["Peek"] = json!([{"args": {"mem": arg("buf", "mmap")}}]);
    }
    graph(json!({
        "Top": {"level": "upper", "synth": "hls",
            "ports": [{"cat": "mmap", "name": "buf", "type": "float*", "width": 32},
                      scalar("n")],
            "tasks": top_tasks, "fifos": {}},
        "Scale": leaf(&json!([memory, scalar("n")]), "aie"),
        "Reads": leaf(&json!([{"cat": "async_mmap", "name": "mem", "type": "float",
            "width": 32}, burst, stream("ostream", "data", 32)]), "hls"),
        // Write requests share one channel with their data, as elements.
        "Writes": leaf(&json!([{"cat": "async_mmap", "name": "mem", "type": "float",
            "width": 32}, stream("istream", "requests", 32),
            {"cat": "ostream", "name": "responses", "type": "uint32_t", "width": 32}]), "hls"),
        "Peek": leaf(&json!([{"cat": "mmap", "name": "mem", "type": "float*",
            "width": 32}]), "hls"),
    }))
}

#[test]
fn retained_aie_scopes_bound_kernel_and_host_vectors_separately() {
    let mut g = memory_graph(false);
    let partition = AiePartition::derive(&g, TopFrames::Gmio)
        .expect("partition")
        .expect("aie");
    // Each owner has only two calls. They share a top memory, so the host
    // visits every occurrence even though the upper scopes stay on AIE.
    for level in 0..usize::BITS {
        let mut upper = g.tasks["Top"].clone();
        upper.synth = SynthTarget::Aie;
        let calls = upper.tasks.values_mut().next().unwrap();
        calls.push(TaskInstance {
            position: 1,
            ..calls[0].clone()
        });
        let name = format!("U{level}");
        g.tasks.get_mut("Top").unwrap().tasks = serde_json::from_value(json!({
            (name.clone()): [{"args": {"buf": arg("buf", "mmap"), "n": arg("n", "scalar")}}]
        }))
        .unwrap();
        g.tasks.insert(name, upper);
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
    let g = memory_graph(false);
    let partition = AiePartition::derive(&g, TopFrames::Gmio)
        .expect("derive")
        .expect("aie");
    let kernel = &partition.kernels[0];
    assert!(kernel.ordered, "a memory round trip orders the kernel");
    let AiePortKind::Memory(memory) = &kernel.ports[0].kind else {
        panic!("memory port: {:?}", kernel.ports[0]);
    };
    assert_eq!(memory.memory, "buf");
    let names: Vec<(&str, bool, u32)> = partition
        .streams
        .iter()
        .map(|s| match s.kind {
            AieStreamKind::Plio { input, width } => (s.name.as_str(), input, width),
            AieStreamKind::Net { .. } | AieStreamKind::Gmio { .. } => {
                panic!("not a PLIO: {}", s.name)
            }
        })
        .collect();
    assert_eq!(
        names,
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

    let g = memory_graph(true);
    let partition = AiePartition::derive(&g, TopFrames::Gmio)
        .expect("derive")
        .expect("aie");
    let err = partition
        .pl_projection(&g)
        .expect_err("shared with a PL task");
    assert!(err.0.contains("nothing orders their accesses"), "{err}");
}

/// Two direct leaves have no enclosing inlined task. The host still
/// selects each memory by its invoke position in the top.
#[test]
fn direct_memory_crossings_require_distinct_invoke_positions() {
    let mut graph = memory_graph(false);
    let top = graph.tasks.get_mut("Top").expect("top");
    let calls = top.tasks.get_mut("Scale").expect("scale");
    calls.push(calls[0].clone());
    let err = host_tasks(&graph).expect_err("ambiguous memory owner");
    assert!(err.0.contains("same position"), "{err}");
}

#[test]
fn mover_channels_match_the_generated_pl_ports() {
    let mut graph = memory_graph(false);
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
    let graph = memory_graph(false);
    let mut partition = AiePartition::derive(&graph, TopFrames::Gmio)
        .expect("derive")
        .expect("aie");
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
    let mut g = memory_graph(false);
    let aie_upper = |mem: Value, tasks: Value| {
        json!({"level": "upper", "synth": "aie", "ports": [mem, scalar("n")],
            "tasks": tasks, "fifos": {}})
    };
    let invoke = |cat: &str, position: u32| {
        json!([{"args": {"mem": arg("mem", cat), "n": arg("n", "scalar")},
            "position": position}])
    };
    let more = graph(json!({
        "Top": {"level": "upper", "synth": "hls",
            "ports": [{"cat": "mmap", "name": "buf", "type": "float*", "width": 32},
                      scalar("n")],
            "tasks": {"Split": [{"args": {"mem": arg("buf", "mmap"),
                "n": arg("n", "scalar")}}]},
            "fifos": {}},
        "Split": aie_upper(
            json!({"cat": "mmap", "name": "mem", "type": "float*", "width": 32}),
            json!({"Scale": invoke("async_mmap", 0), "Forward": invoke("async_mmap", 1)})),
        "Forward": aie_upper(
            json!({"cat": "async_mmap", "name": "mem", "type": "float", "width": 32}),
            json!({"Scale": invoke("async_mmap", 0)})),
    }));
    g.tasks.extend(more.tasks);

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
    let project = |g: &TaskGraph| {
        AiePartition::derive(g, TopFrames::Gmio)
            .expect("derive")
            .expect("aie")
            .pl_projection(g)
            .expect("projection")
    };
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
    let mut g = memory_graph(false);
    let mut stage = g.tasks["Top"].clone();
    stage.synth = SynthTarget::Aie;
    stage.tasks.get_mut("Scale").expect("scale")[0].name = Some("Step[4]".into());
    g.tasks.insert("Stage".into(), stage);
    g.tasks.extend(
        graph(json!({
            "Other": {"level": "upper", "synth": "aie", "tasks": {"Idle": [{"args": {}}]}},
            "Idle": leaf(&json!([]), "aie")
        }))
        .tasks,
    );
    g.tasks.get_mut("Top").expect("top").tasks = serde_json::from_value(json!({
        "Stage": [{"name": "Stage[3]", "position": 1, "args": {"buf": arg("buf", "mmap"), "n": arg("n", "scalar")}}],
        "Other": [{"name": "Stage_3_Step_4", "args": {}}]
    })).expect("top calls");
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
    let partition = AiePartition::derive(&gmio_graph(Some(16), false), TopFrames::Gmio)
        .expect("derive")
        .expect("aie");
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
    let shapes: Vec<_> = rings
        .iter()
        .map(|r| (r.port.as_str(), r.input, r.frame, r.slots))
        .collect();
    assert_eq!(
        shapes,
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
    let rings: Vec<_> = pl
        .rings()
        .into_iter()
        .map(|r| (r.port, r.input, r.frame, r.slots))
        .collect();
    assert_eq!(
        rings,
        [
            ("src".to_string(), true, 16, 4),
            ("dst".to_string(), false, 8, 4)
        ]
    );
    g.tasks.get_mut("Forward").expect("upper").ports[1].aie_plio = Some(32);
    let error = AiePartition::derive(&g, TopFrames::Rings).expect_err("conflicting widths");
    assert!(
        error.0.contains("Top.dst") && error.0.contains("Forward.out"),
        "{error}"
    );
}
