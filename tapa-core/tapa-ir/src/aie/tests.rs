use super::*;
use crate::fixtures::{self, arg, fifo, ring_shapes, stream, typed_port};
use crate::ArgCategory::{Istream, Mmap, Ostream, Scalar};
use crate::WireValue;

use serde_json::{json, Value};

fn derive_gmio(graph: &TaskGraph) -> Result<Option<AiePartition>, AieError> {
    AiePartition::derive(graph, TopFrames::Gmio)
}

fn partition_of(graph: &TaskGraph) -> AiePartition {
    derive_gmio(graph).expect("derive").expect("aie")
}

fn kernel_names(partition: &AiePartition) -> Vec<&str> {
    partition.kernels.iter().map(|k| k.name.as_str()).collect()
}

/// Check a partition with only PLIO crossings against the complete PL
/// signature. Element widths and PLIO widths can differ.
#[track_caller]
fn project_plios(
    graph: &TaskGraph,
    partition: &AiePartition,
    ports: &[(&str, ArgCategory, u32, Option<u32>)],
) -> TaskGraph {
    let pl = partition.pl_projection(graph).expect("project");
    let actual: Vec<_> = pl.tasks["Top"]
        .ports
        .iter()
        .map(|p| (p.name.as_str(), p.cat, p.width, p.aie_plio))
        .collect();
    assert_eq!(actual, ports);

    // The PL writes what the AI Engine reads. Only ports with a link
    // width cross fabrics, including a ring's count channel.
    let mut streams = partition.streams.iter();
    for &(name, cat, _, link) in ports {
        let Some(width) = link else { continue };
        let stream = streams.next().expect(name);
        let input = cat == Ostream;
        assert_eq!(stream.name, name);
        assert_eq!(stream.kind, AieStreamKind::Plio { input, width }, "{name}");
    }
    assert!(streams.next().is_none());
    pl
}

fn host_tasks(graph: &TaskGraph) -> Result<Vec<HostTask>, AieError> {
    derive_gmio(graph)?.expect("aie").host_tasks(graph)
}

fn inline(name: &str, invokes: u32) -> HostTask {
    HostTask::Inline {
        name: name.into(),
        invokes,
    }
}

fn leaf(ports: &[Value], synth: &str) -> Value {
    json!({"level": "lower", "synth": synth, "ports": ports})
}

fn scalar(name: &str) -> Value {
    typed_port("scalar", name, "int", 32)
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

fn adder(input: Value, width: u32, synth: &str) -> Value {
    leaf(&[input, stream("ostream", "c", width), scalar("n")], synth)
}

fn vadd_graph(width: u32) -> TaskGraph {
    vadd(&adder(stream("istream", "a", width), width, "aie"), width)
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
                "a_q": fifo(2, ("Load", 0), ("Add", 0)),
                "c_q": fifo(2, ("Add", 0), ("Store", 0))}},
        "Load": leaf(&[stream("ostream", "out", add_width)], "hls"),
        "Add": add,
        "Store": leaf(&[stream("istream", "in", add_width)], "hls"),
    }))
}

#[test]
fn a_pl_only_graph_has_no_partition() {
    let g = vadd(&leaf(&[], "hls"), 32);
    assert_eq!(derive_gmio(&g).expect("derive"), None);

    // A zero-repeat invoke leaves the declaration but no call. A
    // stream-only PL kernel must not be forced to add a control port.
    let mut g = graph(json!({
        "Top": {"level": "upper", "ports": [stream("istream", "src", 32)],
            "tasks": {"Read": [{"args": {"input": arg("src", "istream")}}],
                      "Unused": [], "Wrap": [{"args": {}}]}},
        "Read": leaf(&[stream("istream", "input", 32)], "hls"),
        // A sequential call across fabrics would be illegal if instantiated.
        "Unused": {"level": "upper", "tasks": {"Wrap": [{"args": {}, "step": 1}]}},
        "Wrap": {"level": "upper", "tasks": {"Empty": [{"args": {}}]}},
        "Empty": {"level": "upper", "synth": "aie"},
        "Dormant": leaf(&[], "aie"),
    }));
    g.validate().expect("zero-repeat graph");
    assert!(derive_gmio(&g).unwrap().is_none());
    let (aie, pl) = AiePartition::split(&g, TopFrames::Rings).unwrap();
    assert!(aie.is_none());
    let pl = pl.expect("physical PL");
    pl.validate().expect("no dangling call to Empty");
    assert_eq!(pl.tasks.len(), 2);
    assert_eq!(pl.tasks["Top"].tasks["Read"], g.tasks["Top"].tasks["Read"]);

    // An undeclared call must not disappear along with an empty body.
    g.tasks.remove("Empty");
    let err = derive_gmio(&g).expect_err("missing definition");
    assert!(err.0.contains("tasks.Wrap.tasks.Empty"), "{err}");
}

/// Two owners, each reaching H0 through 32 levels of two calls apiece.
fn doubled_hierarchy(synth: &str, base: &Value) -> Value {
    let pair = json!([{"args": {}}, {"args": {}, "position": 1}]);
    let mut tasks = json!({
        "Top": {"level": "upper", "synth": "hls", "tasks": {"Owner": pair}},
        "Owner": {"level": "upper", "synth": "aie", "tasks": {
            "H32": [{"args": {}}], "Other": [{"args": {}, "position": 1}]}},
        "Other": leaf(&[], "aie"),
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
    // Forward a literal through the mixed stretch to H0's unused parameter.
    for name in ["H0", "H1", "H2", "H3"] {
        tasks[name]["ports"] = json!([scalar("n")]);
    }
    for i in 0..2 {
        tasks["H4"]["tasks"]["H3"][i]["args"]["n"] =
            json!({"arg": {"width": 32, "value": i}, "cat": "scalar"});
        for (parent, child) in [("H3", "H2"), ("H2", "H1"), ("H1", "H0")] {
            tasks[parent]["tasks"][child][i]["args"]["n"] = arg("n", "scalar");
        }
    }
    let mut g = graph(tasks);
    g.validate().unwrap();
    let mut derive = |step| {
        calls_mut(&mut g, "H1", "H0")[0].step = step;
        // A detached call at the bottom must not force 2^32 visits.
        if step <= 0 {
            assert!(expansion(&g).unwrap().live["H32"].body == Body::Empty);
        }
        derive_gmio(&g).map(Option::unwrap)
    };
    let joined = derive(0).unwrap();
    assert_eq!(joined.kernels.len(), 2);
    assert!(!joined.run_forever);
    // A step on a call still applies even if the callee has no work.
    assert!(derive(1).unwrap_err().0.contains("sequentially"));
    let detached = derive(-1).unwrap();
    assert!(detached.run_forever);

    // An unused local FIFO in a saved graph creates no AI Engine net.
    let mut unused = g.clone();
    unused.tasks.get_mut("H0").unwrap().fifos =
        serde_json::from_value(json!({"unused": {"depth": 2}})).unwrap();
    unused.validate().unwrap();
    let plan = expansion(&unused).unwrap();
    assert!(plan.live["H32"].body == Body::Empty);
    assert_eq!(partition_of(&unused), detached);

    // Check the projected calls on a short mixed stretch so a regression
    // fails before the full hierarchy is visited.
    let mut mixed = g.clone();
    for name in ["H2", "H3"] {
        mixed.tasks.get_mut(name).unwrap().synth = SynthTarget::Hls;
    }
    mixed.validate().unwrap();
    let mut projected = expansion(&mixed).unwrap();
    by_fabric(&mixed, &mut projected).unwrap();
    assert!(projected.owners["H4"].tasks.is_empty());
    assert_eq!(partition_of(&mixed), detached);
    calls_mut(&mut mixed, "H4", "H3")[0].step = 1;
    let error = derive_gmio(&mixed).unwrap_err();
    assert!(error.0.contains("invoked sequentially (step 1)"));

    // Named arguments still need resolution whether H1 is retained or lifted.
    calls_mut(&mut g, "H2", "H1")[1].args.clear();
    for synth in [SynthTarget::Aie, SynthTarget::Hls] {
        g.tasks.get_mut("H1").unwrap().synth = synth;
        let error = derive_gmio(&g).unwrap_err();
        assert!(error.0.contains("`n` bound to `H0.n`"));
    }
}

#[test]
fn mixed_inlining_checks_the_last_index_per_owner_and_child() {
    let mut g = graph(doubled_hierarchy("hls", &leaf(&[], "aie")));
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
        json!({"cat": "istream", "name": "a", "type": "vec4f", "width": 128, "frame": 64}),
        32,
        "aie",
    );
    let mut g = vadd(&add, 32);
    g.tasks.get_mut("Load").unwrap().ports[0].width = 128;
    let top = g.tasks.get_mut("Top").unwrap();
    top.fifos.get_mut("a_q").unwrap().depth = Some(64);
    g.validate().expect("matching framed producer");
    let partition = partition_of(&g);
    let [kernel] = partition.kernels.as_slice() else {
        panic!("one kernel")
    };
    assert_eq!(
        (kernel.name.as_str(), kernel.call.as_str()),
        ("Add_0", "Add")
    );
    assert_eq!(partition.streams.len(), 2);
    assert_eq!(kernel.ports.len(), 3);
    for (i, name, input, width, words, frame, frame_words) in [
        (0, "a_q", true, 128, 4, Some(64), Some(256)),
        (1, "c_q", false, 32, 1, None, None),
    ] {
        let stream = &partition.streams[i];
        let port = &kernel.ports[i];
        assert_eq!(
            *stream,
            AieStream {
                name: name.into(),
                fifo: name.into(),
                words,
                frame,
                kind: AieStreamKind::Plio { input, width },
                ring: None,
            }
        );
        assert_eq!(
            port.kind,
            AiePortKind::Streams {
                input,
                channels: AieChannels::Single {
                    stream: i,
                    count: None
                },
                frame_words
            }
        );
        // Both the host transfer and ADF kernel parameter must fit in words.
        assert_eq!(stream.frame_words(), Ok(frame_words), "{name}");
    }
    assert_eq!(
        kernel.ports[2].kind,
        AiePortKind::Scalar {
            ctype: "int".into(),
            width: 32,
            value: ArgSource::Name("n".into())
        }
    );
    assert!(!partition.run_forever);

    g.tasks.get_mut("Add").unwrap().aie_entry = Some("math::Add".into());
    let p = partition_of(&g);
    assert_eq!(p.kernels[0].call, "math::Add");

    let huge = Some(1 << 30);
    g.tasks.get_mut("Add").unwrap().ports[0].frame = huge;
    let top = g.tasks.get_mut("Top").unwrap();
    top.fifos.get_mut("a_q").unwrap().depth = huge;
    let error = derive_gmio(&g).expect_err("kernel frame overflow");
    assert!(
        error.0.contains("frame on `a`") && error.0.contains("exceeding the representable size"),
        "{error}"
    );
}

#[test]
fn an_inferred_upper_port_cannot_change_stream_word_counts() {
    // The physical API can omit the intermediate declaration of Relay.q.
    let mut g = graph(json!({
        "Top": {"level": "upper", "synth": "aie",
            "tasks": {"Emit": [{"args": {"out": arg("wire", "ostream")}}],
                      "Relay": [{"position": 1, "args": {"q": arg("wire", "istream")}}]},
            "fifos": {"wire": fifo(8, ("Emit", 0), ("Relay", 0))}},
        "Emit": leaf(&[stream("ostream", "out", 32)], "aie"),
        "Relay": {"level": "upper", "synth": "aie",
            "tasks": {"Take": [{"args": {"in": arg("q", "istream")}}]}},
        "Take": leaf(&[stream("istream", "in", 32)], "aie")
    }));
    assert_eq!(partition_of(&g).streams[0].words, 1);
    g.tasks.get_mut("Take").unwrap().ports[0].width = 64;
    let error = derive_gmio(&g).unwrap_err();
    assert!(error.0.contains("32-bit and 64-bit"), "{error}");
}

#[test]
fn a_single_lane_stream_array_keeps_channel_zero() {
    let add = adder(stream("istreams", "a", 32), 32, "aie");
    let mut g = vadd(&add, 32);
    let args = &mut calls_mut(&mut g, "Top", "Add")[0].args;
    let input = args.remove("a").expect("input");
    args.insert("a[0]".into(), input);
    g.validate().expect("single-channel array");
    let partition = partition_of(&g);
    assert!(
        matches!(&partition.kernels[0].ports[0].kind,
            AiePortKind::Streams { channels: AieChannels::Array(streams), .. } if streams == &[0]),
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
            "a_q": fifo(2, ("Load", 0), ("Pipe", 0)),
            "c_q": fifo(2, ("Pipe", 0), ("Store", 0))}
    })
}

fn upper_task_graph() -> TaskGraph {
    graph(json!({
        "Top": pipe_top(-1),
        "Load": leaf(&[stream("ostream", "out", 64)], "hls"),
        "Store": leaf(&[stream("istream", "in", 64)], "hls"),
        "Pipe": {"level": "upper", "synth": "aie",
            "ports": [stream("istream", "a", 64), stream("ostream", "c", 64)],
            "tasks": {"Inc": [
                {"args": {"in": arg("a", "istream"), "out": arg("mid", "ostream"),
                          "k": {"arg": {"width": 32, "value": 1}, "cat": "scalar"}}},
                {"args": {"in": arg("mid", "istream"), "out": arg("c", "ostream"),
                          "k": {"arg": {"width": 32, "value": 2}, "cat": "scalar"}}}]},
            "fifos": {"mid": fifo(8, ("Inc", 0), ("Inc", 1))}},
        "Inc": leaf(&[stream("istream", "in", 64), stream("ostream", "out", 64),
                      scalar("k")], "aie"),
    }))
}

#[test]
fn a_local_net_and_a_forwarded_scalar_can_share_a_name() {
    let mut g = upper_task_graph();
    let mut mid = g.tasks["Top"].ports[0].clone();
    mid.name = "mid".into();
    g.tasks.get_mut("Pipe").unwrap().ports.push(mid);
    calls_mut(&mut g, "Top", "Pipe")[0]
        .args
        .insert("mid".into(), Arg::named("n", Scalar));
    calls_mut(&mut g, "Pipe", "Inc")[1]
        .args
        .insert("k".into(), Arg::named("mid", Scalar));

    g.validate()
        .expect("a 64-bit local net beside a 32-bit scalar");
    let ports = PortDeclarations::of_tasks(&g.tasks);
    let fifos = ports.fifo_bindings(&g, "Pipe", &g.tasks["Pipe"]);
    let net = fifos["mid"];
    assert!(net.port.is_none() && net.producer.unwrap().parent_port.is_none());
    let partition = partition_of(&g);
    assert!(matches!(&partition.kernels[1].ports[2].kind,
        AiePortKind::Scalar { value: ArgSource::Name(name), .. } if name == "n"));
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
            "Sink": leaf(&[input], "aie")
        }))
        .tasks,
    );
    let store = &mut calls_mut(&mut g, "Top", "Store")[0];
    store.name = Some(String::new());
    store.args = BTreeMap::from([("a_q".into(), Arg::named("c_q", Istream))]);
    g.validate().unwrap();
    let part = partition_of(&g);
    let pl = part.pl_projection(&g).unwrap();
    assert_eq!(pl.tasks["Top"].port("a_q").unwrap().aie_plio, Some(64));
    let calls = part.host_tasks(&g).unwrap();
    assert!(matches!(calls.last(), Some(HostTask::Aie {streams, ..}) if streams == &[None]));
}

#[test]
fn unnamed_scopes_keep_the_same_fifo_under_both_expansion_orders() {
    let mut g = vadd_graph(64);
    g.tasks.get_mut("Add").unwrap().ports[0].aie_plio = Some(32);
    let args = json!({"n": arg("n", "scalar")});
    let mid = json!({"Mid": [{"name": "", "args": args}]});
    wrap_top(&mut g, "Mid", SynthTarget::Hls, mid);
    // Mid expands before Z but after A. Both must bind their own
    // Mid_0 in the host plan, the PL ports and the PLIO width requests.
    let parents = json!({
        "A": [{"position": 1, "args": args}],
        "Z": [{"args": args}]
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
    for (body, fifo) in [(z, "Z_0_Mid_0_a_q"), (a, "A_0_Mid_0_a_q")] {
        let [_, HostTask::Inline { name, .. }, HostTask::Pl { streams: sent }, HostTask::Aie {
            streams: received, ..
        }, _] = body
        else {
            panic!("unexpected host body: {body:?}");
        };
        assert_eq!(name, "Mid_0");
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
    let partition = partition_of(&g);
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
    let err = derive_gmio(&g).expect_err("conflicting requests for the same crossing");
    assert!(
        err.0.contains("Pipe.a") && err.0.contains("Inc.in"),
        "{err}"
    );
    g.tasks.get_mut("Pipe").expect("upper").ports[0].aie_plio = Some(96);
    let err = derive_gmio(&g).expect_err("explicit PLIO widths cannot be rounded");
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
        serde_json::from_value(fifo(2, ("Load", 1), ("Store", 1))).expect("PL fifo"),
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
            value: ArgSource::Literal(WireValue {
                width: 32,
                value: 2
            })
        }
    );
    let AiePortKind::Streams {
        channels: AieChannels::Single { stream, .. },
        ..
    } = &partition.kernels[1].ports[1].kind
    else {
        panic!("stream port")
    };
    assert_eq!(
        partition.streams[*stream].name, "c_q",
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
    assert_eq!(derive_gmio(&g), Ok(Some(partition)));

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
        "Top": {"level": "upper", "synth": "hls", "tasks": {
            "Block": [{"args": {}, "position": 1}, {"args": {}, "position": 2}],
            "Leaf": [{"args": {}, "position": 0}]}},
        "Block": {"level": "upper", "synth": "hls",
            "tasks": {"Mid": [{"args": {}}], "Pl": [{"args": {}, "position": 1}]}},
        "Pl": leaf(&[], "hls"),
        "Mid": {"level": "upper", "synth": "aie", "tasks": {"Leaf": [{"args": {}}]}},
        "Leaf": {"level": "lower", "synth": "aie",
            "aie_location": [{"col": 22, "row": 0, "instance": 1}]}
    }));
    g.validate().expect("mixed graph");
    // The host invokes Leaf first. Grouping by definition after inlining
    // would also put it before both Mid instances.
    let partition = partition_of(&g);
    assert_eq!(
        kernel_names(&partition),
        ["Block_0_Mid_0_Leaf_0", "Block_1_Mid_0_Leaf_0", "Leaf_0"]
    );
    assert_eq!(partition.kernels[0].location, None);
    assert_eq!(partition.kernels[2].location, None);
    assert_eq!(
        partition.kernels[1].location,
        Some(AieTile { column: 22, row: 0 })
    );

    let pins = &mut g.tasks.get_mut("Leaf").expect("leaf").aie_location;
    pins.push(crate::task::AieLocation { col: 23, ..pins[0] });
    let error = derive_gmio(&g).expect_err("one occurrence cannot be pinned to two tiles");
    assert!(error.0.contains("pinned to both"), "{error}");
}

#[test]
fn an_upper_task_rejects_sequential_children() {
    let mut g = upper_task_graph();
    calls_mut(&mut g, "Pipe", "Inc")[0].step = 1;
    let err = derive_gmio(&g).expect_err("sequential AIE child");
    assert!(err.0.contains("invoked sequentially"), "{err}");
}

#[test]
fn unsupported_shapes_are_rejected_with_the_reason() {
    for bits in [16, 24, 48, u32::MAX] {
        let mut g = vadd_graph(bits);
        let err = derive_gmio(&g).expect_err("partial word");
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
    let err = derive_gmio(&g).expect_err("overflowing depth");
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
    let ports = [
        ("n", Scalar, 32, None),
        ("Mid_0_a_q", Ostream, 32, Some(32)),
        ("Mid_0_c_q", Istream, 32, Some(32)),
    ];
    let pl = project_plios(&g, &partition, &ports);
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

    // A lifted channel can cross the hierarchy with a valid source
    // spelling that gives Vivado a forbidden double underscore.
    let mut labelled = g;
    calls_mut(&mut labelled, "Top", "Mid")[0].name = Some("stage_".into());
    labelled
        .tasks
        .get_mut("Mid")
        .unwrap()
        .rename_fifos(BTreeMap::from([("a_q".into(), "a[0]".into())]));
    let (part, pl) = AiePartition::split(&labelled, TopFrames::Gmio).unwrap();
    let pl = pl.unwrap();
    pl.validate().expect("renamed PL crossings");
    for stream in part.unwrap().streams {
        assert!(!stream.name.contains("__"), "{}", stream.name);
        assert_eq!(pl.tasks["Top"].fifos[&stream.name].depth, None);
    }

    let err = derive_gmio(&vadd_below(1)).expect_err("sequential mixed upper");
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

#[test]
fn inlining_keeps_local_queues_distinct_from_the_top_arguments() {
    let mut g = vadd_below(0);
    let scalar = "Mid_0_a_q";
    g.tasks.get_mut("Top").unwrap().ports[0].name = scalar.into();
    let args = &mut calls_mut(&mut g, "Top", "Mid")[0].args;
    args.get_mut("n").unwrap().arg = ArgSource::Name(scalar.into());
    g.tasks.get_mut("Add").unwrap().ports[0].aie_plio = Some(128);
    g.validate().unwrap();
    let part = partition_of(&g);
    let pin = part.streams[0].name.as_str();
    let pl = part.pl_projection(&g).unwrap();
    pl.validate().unwrap();
    assert_eq!(pl.tasks["Top"].port(pin).unwrap().aie_plio, Some(128));
    let host = part.host_tasks(&g).unwrap();
    assert!(matches!(&host[2], HostTask::Pl { streams } if streams[0].as_deref() == Some(pin)));

    // The same local queue stays entirely on the PL when only Store
    // runs on the array. Its name still cannot capture the scalar.
    let add = g.tasks.get_mut("Add").unwrap();
    add.synth = SynthTarget::Hls;
    add.ports[0].aie_plio = None;
    g.tasks.get_mut("Store").unwrap().synth = SynthTarget::Aie;
    let pl = partition_of(&g).pl_projection(&g).unwrap();
    pl.validate().unwrap();
}

/// A PL leaf inside an AI Engine upper task runs on the PL: the upper's tag
/// is only the default its leaves inherit.
#[test]
fn a_pl_leaf_in_an_aie_upper_task_runs_on_the_pl() {
    let mut g = graph(json!({
        "Top": pipe_top(0),
        "Load": leaf(&[stream("ostream", "out", 32)], "hls"),
        "Store": leaf(&[stream("istream", "in", 32)], "hls"),
        "Pipe": {"level": "upper", "synth": "aie",
            "ports": [stream("istream", "a", 32), stream("ostream", "c", 32)],
            "tasks": {
                "Inc": [{"args": {"in": arg("a", "istream"), "out": arg("mid", "ostream")}}],
                "Dbl": [{"args": {"in": arg("mid", "istream"), "out": arg("c", "ostream")}}]},
            "fifos": {"mid": fifo(8, ("Inc", 0), ("Dbl", 0))}},
        "Inc": leaf(&[stream("istream", "in", 32), stream("ostream", "out", 64)], "aie"),
        "Dbl": leaf(&[stream("istream", "in", 64), stream("ostream", "out", 32)], "hls"),
    }));
    // The mixed upper is inlined, but the width on its input survives.
    g.tasks.get_mut("Pipe").expect("upper").ports[0].aie_plio = Some(128);
    let partition = partition_of(&g);
    assert_eq!(kernel_names(&partition), ["Pipe_0_Inc_0"]);
    let ports = [
        ("n", Scalar, 32, None),
        ("a_q", Ostream, 32, Some(128)),
        ("Pipe_0_mid", Istream, 64, Some(64)),
    ];
    let pl = project_plios(&g, &partition, &ports);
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
    let ports = [
        ("n", Scalar, 32, None),
        ("a_q", Ostream, 32, Some(32)),
        ("c_q", Istream, 32, Some(32)),
    ];
    let pl = project_plios(&g, &partition, &ports);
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
    pl.validate().expect("external PLIO");

    // Projection removes the AI Engine consumer. The original internal
    // FIFO still needs that reference before the split.
    let top = g.tasks.get_mut("Top").unwrap();
    top.fifos.get_mut("a_q").unwrap().consumed_by = None;
    let err = AiePartition::split(&g, TopFrames::Gmio).expect_err("missing AI Engine end");
    assert!(err.0.contains("tasks.Top.fifos.a_q.consumed_by"), "{err}");
}

#[test]
fn lifted_plios_can_move_a_bus_but_keep_the_hls_control_pins() {
    let mut g = vadd_graph(32);
    let top = g.tasks.get_mut("Top").unwrap();
    for name in ["data[0]", "data_0", "data_0_tapa"] {
        let port = typed_port("mmap", name, "float*", 32);
        top.ports.push(serde_json::from_value(port).unwrap());
    }
    top.rename_fifos(BTreeMap::from([
        ("a_q".into(), "data_0_tapa_tapa".into()),
        ("c_q".into(), "data_0_offset".into()),
    ]));
    let pl = partition_of(&g).pl_projection(&g).unwrap();
    let controls = pl.tasks["Top"].control_names(pl.target);
    let bus = controls.memory("data_0");
    assert_eq!(bus, "data_0_tapa_tapa_tapa");
    assert_eq!(controls.offset(&bus), "data_0_tapa_tapa_offset");
    assert_eq!(
        controls.offset(&controls.memory("data[0]")),
        "data_0_offset"
    );
}

/// A hybrid top left with only stream ports packages as `ap_ctrl_none`, a
/// free-running kernel XRT can neither start nor wait on; the projection
/// rejects it, while the same shape with no AI Engine task stays a legal
/// PL-only stream top (`derive` finds no partition to project).
#[test]
fn a_hybrid_stream_only_top_is_rejected_for_lacking_kernel_control() {
    let stream_only = |add_synth: &str| {
        let add = adder(stream("istream", "a", 32), 32, add_synth);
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
        derive_gmio(&stream_only("hls")).expect("derive"),
        None,
        "a PL-only stream top is unaffected"
    );
}

/// Only a kernel a stream cycle runs through keeps its stream accesses in
/// program order; a pipeline stays free to overlap them.
#[test]
fn kernels_on_a_stream_cycle_are_ordered() {
    let add = leaf(
        &[stream("istream", "a", 32), stream("ostream", "c", 32)],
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
                "a_q": fifo(2, ("Load", 0), ("Add", 0)),
                "b_q": fifo(2, ("Echo", 0), ("Add", 0)),
                "c_q": fifo(2, ("Add", 0), ("Echo", 0))}},
        "Load": leaf(&[stream("ostream", "out", 32)], "hls"),
        "Add": leaf(&[stream("istream", "a", 32), stream("istream", "b", 32),
                      stream("ostream", "c", 32)], "aie"),
        "Echo": leaf(&[stream("istream", "in", 32), stream("ostream", "out", 32)], "hls"),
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
                (x): fifo(2, ("Pe", 0), ("Pe", 1)),
                (y): fifo(2, ("Pe", 1), ("Pe", 0))}},
        "Pe": leaf(&[stream("ostream", "out", 32), stream("istream", "in", 32)], "aie"),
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
    let err = derive_gmio(&g).expect_err("duplicate a_b.cc");
    assert!(err.0.contains("kernels `a-b` and `a_b`"), "{err}");

    let g = pe_ring("x[0]", "x_0");
    g.validate().expect("distinct stream names before lowering");
    let err = derive_gmio(&g).expect_err("duplicate n_x_0");
    assert!(err.0.contains("`x_0`") && err.0.contains("`x[0]`"), "{err}");
}

/// The AI Engine task `Scale` reads and writes the top's memory `buf`
/// through an `async_mmap`, served by its two PL movers.
fn memory_tasks() -> Value {
    let memory = typed_port("async_mmap", "mem", "float", 32);
    let mut scale = memory.clone();
    scale["aie_movers"] = json!({"reads": "Reads", "writes": "Writes"});
    let burst = typed_port("istream", "requests", "tapa::burst", 128);
    json!({
        "Top": {"level": "upper", "synth": "hls",
            "ports": [typed_port("mmap", "buf", "float*", 32), scalar("n")],
            "tasks": {"Scale": [{"args": {"mem": arg("buf", "async_mmap"),
                                          "n": arg("n", "scalar")}}]},
            "fifos": {}},
        "Scale": leaf(&[scale, scalar("n")], "aie"),
        "Reads": leaf(&[memory.clone(), burst, stream("ostream", "data", 32)], "hls"),
        // Write requests share one channel with their data, as elements.
        "Writes": leaf(&[memory, stream("istream", "requests", 32),
                        typed_port("ostream", "responses", "uint32_t", 32)], "hls"),
        "Peek": leaf(&[typed_port("mmap", "mem", "float*", 32)], "hls"),
    })
}

#[test]
fn local_queues_stop_plio_forwarding() {
    // The Scale memory makes the host expand Stage. Its "in" FIFO
    // shadows the unused formal fed by Load.
    let mut tasks = memory_tasks();
    let mut input = stream("istream", "in", 32);
    input["aie_plio"] = json!(32);
    tasks["Load"] = leaf(&[stream("ostream", "out", 32)], "hls");
    tasks["Stage"] = json!({"level": "upper", "synth": "aie",
        "ports": [typed_port("mmap", "buf", "float*", 32), scalar("n"), input],
        "tasks": tasks["Top"]["tasks"], "fifos": {"in": {"depth": 2, "consumed_by": ["Scale", 0]}}});
    tasks["Stage"]["tasks"]["Scale"][0]["args"]["in"] = arg("in", "istream");
    input["aie_plio"] = json!(128);
    tasks["Scale"]["ports"].as_array_mut().unwrap().push(input);
    tasks["Top"]["tasks"] = json!({
        "Load": [{"args": {"out": arg("q", "ostream")}}],
        "Stage": [{"position": 1, "args": {"in": arg("q", "istream"), "n": arg("n", "scalar"),
                                           "buf": arg("buf", "mmap")}}]});
    tasks["Top"]["fifos"]["q"] = fifo(2, ("Load", 0), ("Stage", 0));
    let g = graph(tasks);
    g.validate().unwrap();
    let host = host_tasks(&g).expect("independent local width and external PLIO");
    assert!(matches!(host.as_slice(),
        [_, HostTask::Pl { streams: sent }, _, HostTask::Aie { streams: local, .. }]
        if sent[0].as_deref() == Some("q") && local == &[None]
    ));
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
    let err = derive_gmio(&g).expect_err("kernel vector");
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
    assert_eq!(memory.memory.as_ref(), "buf");
    let ports = [
        ("buf", Mmap, 32, None),
        ("n", Scalar, 32, None),
        ("Scale_0_mem_read_addr", Istream, 128, Some(128)),
        ("Scale_0_mem_read_data", Ostream, 32, Some(32)),
        ("Scale_0_mem_write", Istream, 32, Some(32)),
        ("Scale_0_mem_write_resp", Ostream, 32, Some(32)),
    ];
    let pl = project_plios(&g, &partition, &ports);
    let top = &pl.tasks["Top"];
    assert!(top
        .ports
        .iter()
        .all(|p| p.cat.is_stream() == p.aie_plio.is_some()));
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
    let err = derive_gmio(&graph).expect_err("misnamed response");
    assert!(err.0.contains("responses"), "{err}");
    graph.tasks.get_mut("Writes").expect("writer").ports.pop();
    let partition = derive_gmio(&graph)
        .expect("write responses are optional")
        .expect("aie");
    let pl = partition.pl_projection(&graph).expect("projection");
    assert_eq!(pl.tasks["Top"].tasks["Writes"][0].args.len(), 2);

    // A mover has no call in the source graph to expose a bad signature.
    graph.tasks.get_mut("Reads").expect("reader").ports[2].width = 64;
    graph.validate().expect("well-formed task declarations");
    let err = derive_gmio(&graph).expect_err("data width");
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
fn a_generated_mover_does_not_claim_a_private_pl_fifo() {
    let local = "Scale_0_mem_read_addr";
    let mut tasks = memory_tasks();
    tasks["Push"] = leaf(&[stream("ostream", "out", 32)], "hls");
    tasks["Pop"] = leaf(&[stream("istream", "in", 32)], "hls");
    let top = &mut tasks["Top"];
    top["ports"]
        .as_array_mut()
        .unwrap()
        .extend([scalar("tapa_mover_s0"), scalar("tapa_mover_sx0")]);
    top["tasks"]["Push"] = json!([{"position": 1, "args": {"out": arg(local, "ostream")}}]);
    top["tasks"]["Pop"] = json!([{"position": 2, "args": {"in": arg(local, "istream")}}]);
    top["fifos"][local] = fifo(2, ("Push", 0), ("Pop", 0));
    let graph = graph(tasks);
    graph.validate().expect("independent channels");

    let (partition, projected) = AiePartition::split(&graph, TopFrames::Gmio).unwrap();
    let plan = partition.unwrap().host_tasks(&graph).unwrap();
    let [_, HostTask::Aie { memories, .. }, push, pop] = plan.as_slice() else {
        panic!("unexpected plan: {plan:?}");
    };
    let private = HostTask::Pl {
        streams: vec![None],
    };
    assert_eq!([push, pop], [&private; 2]);
    let name = memories[0].read_requests.as_deref().unwrap();
    assert!(!name.contains("__"), "invalid Vivado net: {name}");
    let projected = projected.unwrap();
    projected.validate().expect("projected graph");
    let top = &projected.tasks["Top"];
    assert_eq!(top.fifos[local].depth, Some(2));
    assert_eq!(top.fifos[name].depth, None);
    assert_eq!(top.tasks["Reads"][0].args["requests"].name(), Some(name));

    // An authored crossing also keeps its ADF name when a subscript
    // turns into the same suffix as a generated memory channel.
    let mut crossing = graph.clone();
    crossing.tasks.get_mut("Pop").unwrap().synth = SynthTarget::Aie;
    crossing
        .tasks
        .get_mut("Top")
        .unwrap()
        .rename_fifos(BTreeMap::from([(
            local.into(),
            "Scale[0]_mem_read_addr".into(),
        )]));
    let (part, pl) = AiePartition::split(&crossing, TopFrames::Gmio).unwrap();
    pl.unwrap().validate().unwrap();
    let calls = part.unwrap().host_tasks(&crossing).unwrap();
    assert!(matches!(&calls[2],HostTask::Pl { streams } if streams[0].as_deref() == Some(local)));

    // A legal instance label can produce a forbidden Vivado net even
    // when the generated memory channel would be unique.
    let mut graph = graph;
    calls_mut(&mut graph, "Top", "Scale")[0].name = Some("lane_".into());
    for channel in partition_of(&graph).streams {
        assert!(!channel.name.contains("__"), "{}", channel.name);
    }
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

    // A fresh partition sees the public scalar before allocating the mover.
    let (fresh, pl) = AiePartition::split(&conflict, TopFrames::Gmio).unwrap();
    let pl = pl.unwrap();
    pl.validate().unwrap();
    let plan = fresh.unwrap().host_tasks(&conflict).unwrap();
    let HostTask::Aie { memories, .. } = &plan[1] else {
        panic!("missing memory task")
    };
    let data = &pl.tasks["Top"].tasks["Reads"][0].args["data"];
    assert_eq!(memories[0].read_data.as_deref(), data.name());

    let reject = |partition: &AiePartition, reason: &str| {
        let err = partition.pl_projection(&graph).expect_err(reason);
        assert_eq!(partition.host_tasks(&graph).expect_err(reason), err);
    };
    let mut invalid = partition.clone();
    let AiePortKind::Memory(port) = &mut invalid.kernels[0].ports[0].kind else {
        panic!("missing memory port");
    };
    // An absent direction consumes no IDs, including at nonzero offsets.
    port.movers.reads = None;
    port.first_stream = 2;
    assert_eq!(
        port.channels(),
        [None, None, Some((2, false)), Some((3, true))],
        "write-only channels start at the first assigned stream"
    );
    port.first_stream = usize::MAX;
    reject(&invalid, "overflowing channel range");
    partition.streams[0].kind = AieStreamKind::Plio {
        input: true,
        width: 128,
    };
    reject(&partition, "reversed request channel");
    partition.streams[0].kind = AieStreamKind::Net { depth_words: 2 };
    reject(&partition, "wrong PLIO kind");
    partition.streams.clear();
    reject(&partition, "missing PLIO");
    assert_eq!(
        partition
            .stream_endpoints()
            .expect_err("dangling memory channel")
            .0,
        "AI Engine kernel `Scale_0` refers to unknown stream 0"
    );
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
        typed_port("mmap", "mem", "float*", 32),
        json!({"Scale": invoke(0), "Forward": invoke(1)}),
    );
    tasks["Forward"] = aie_upper(
        typed_port("async_mmap", "mem", "float", 32),
        json!({"Scale": invoke(0)}),
    );
    // Lifting an unused local FIFO must preserve the async memory binding.
    tasks["Forward"]["fifos"] = json!({"mem": {"depth": 2}});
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
    tasks["Idle"] = leaf(&[], "aie");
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
        "Pass": leaf(&[input, output, scalar("n")], "aie"),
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

    let error = derive_gmio(&gmio_graph(None, false)).expect_err("a stream port");
    assert!(error.0.contains("bind it to a frame port"), "{error}");
    let error = derive_gmio(&gmio_graph(Some(16), true)).expect_err("detached");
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
    let mut empty = stream("istreams", "unused", 512);
    empty["chan_count"] = json!(0);
    let stage = |frame| {
        let mut input = stream("istream", "in", 512);
        let mut output = stream("ostream", "out", 512);
        input["frame"] = json!(frame);
        output["frame"] = json!(frame);
        output["aie_plio"] = json!(32);
        leaf(&[input, output], "aie")
    };
    let mut g = graph(json!({
        "Top": {"level": "upper", "synth": "aie",
            "ports": [sources, empty, scalar("n"), sinks],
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
    assert!(top.port("unused").is_none());
    for i in 0..2 {
        let width = |name: &str| top.port(name).expect("PLIO").aie_plio;
        assert_eq!(width(&format!("src_{i}_plio")), Some(64));
        assert_eq!(width(&format!("dst_{i}_plio")), Some(32));
        assert_eq!(width(&format!("dst_{i}_count")), Some(32));
    }

    // Reverse the input lanes again across a second level of forwarding.
    let mut nested = g.clone();
    wrap_top(
        &mut nested,
        "Stage",
        SynthTarget::Aie,
        json!({
            "Stage": [{"args": {
                "src[0]": arg("src[1]", "istream"), "src[1]": arg("src[0]", "istream"),
                "dst[0]": arg("dst[0]", "ostream"), "dst[1]": arg("dst[1]", "ostream"),
                "n": arg("n", "scalar")
            }}]
        }),
    );
    for port in &mut nested.tasks.get_mut("Stage").unwrap().ports {
        port.ring = None;
    }
    nested.validate().expect("each ring follows its input lane");
    let (partition, pl) = AiePartition::split(&nested, TopFrames::Rings).unwrap();
    let rings = nested.rings();
    assert_eq!(rings[0].frame, 8);
    assert_eq!(rings[1].frame, 16);
    assert_eq!(rings, pl.unwrap().rings());
    let host = partition.unwrap().host_tasks(&nested).unwrap();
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

    // Inspection still lists the bound rings beyond a gap, in lane order.
    let mut bound = g.rings();
    // A misplaced array-wide frame must never fill a gap or mask a
    // per-lane frame. Exercise the small gap before widening the array.
    g.tasks.get_mut("Top").unwrap().ports[0].frame = Some(3);
    assert_eq!(g.rings(), bound);
    let top = g.tasks.get_mut("Top").expect("top");
    top.ports[0].chan_count = Some(u32::MAX);
    let last = "src[4294967294]";
    top.tasks.get_mut("First").expect("first")[0]
        .args
        .insert("in".into(), Arg::named(last, Istream));
    bound[1].port = last.into();
    assert_eq!(g.rings(), bound);
}

#[test]
fn where_only_pl_drives_the_graph_a_pl_less_top_gets_rings() {
    let mut g = gmio_graph(Some(16), false);
    // Missing slot metadata must not silently drop a ring and its PLIO.
    let error = AiePartition::split(&g, TopFrames::Rings).expect_err("missing slots");
    assert!(error.0.contains("`src` has no ring slots"), "{error}");
    AiePartition::split(&g, TopFrames::Gmio).unwrap();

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
    let transfers: Vec<_> = partition
        .streams
        .iter()
        .map(|s| (s.fifo.as_str(), s.words, s.frame, s.ring))
        .collect();
    assert_eq!(
        transfers,
        [
            ("src", 1, Some(16), Some(RingPlio::Frames)),
            ("dst", 2, Some(8), Some(RingPlio::Frames)),
            ("dst", 1, None, Some(RingPlio::Count)),
        ]
    );

    // The wrapper owns all three PLIOs, but the count has no host slot.
    let owners = partition.stream_endpoints().expect("bindings");
    assert_eq!(owners[2].0, Some((0, ChannelRole::Auxiliary)));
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
    let ports = [
        ("src", Istream, 32, None),
        ("dst", Ostream, 64, None),
        ("n", Scalar, 32, None),
        ("src_plio", Ostream, 32, Some(64)),
        ("dst_plio", Istream, 64, Some(128)),
        ("dst_count", Istream, 32, Some(32)),
    ];
    let pl = project_plios(&g, &partition, &ports);
    let top = &pl.tasks["Top"];
    assert!(top.tasks.is_empty());
    assert_eq!(top.synth, SynthTarget::Hls);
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
