//! Tests for the `render_rtl` orchestration in `lib.rs`.

mod common;

use common::floorplan::{control_floorplan, empty_floorplan};
use common::graph::{
    axi_range, bound_tasks, channelized, compact_axi_declarations, connect_stream, design, hls,
    hmap_port, ignored, lanes, leaf, memory_parent, memory_tasks, mmap_arg, mmap_leaf, mmap_port,
    nested_shared_mmap, plain, port, task, typed_mmap_port,
};
use common::rtl::RtlAssertions;
use common::run_manifest::{
    flattened, generate_manifest, prepare, reject, rtl_file, run_manifest, with_stubs,
};
use common::{module_src, parse_module, stream_input, stream_output, WritePin, HANDSHAKE};
use serde_json::{json, Value};
use tapa_codegen::render_rtl;
use tapa_codegen::rtl_state::TopologyWithRtl;
use tapa_ir::{
    AxiChannel, AxiEndpoint, FloorplanResult, PipelineRoute, PipelineScheme, RoutedChannel,
};

/// Invocations of one leaf with no arguments.
fn child_design(calls: Value) -> tapa_ir::Design {
    let top = task("top", "upper", |t| t["tasks"]["child"] = calls);
    hls([top, plain("child", "lower")])
}

#[test]
fn test_generate_rtl_simple_design() {
    let prog = child_design(json!([{"args": {}}, {"name": "", "args": {}}]));
    let manifest = run_manifest(prog, &[]);

    rtl_file(&manifest, "top.v").assert_contains(&["child child_0", "child child_1"]);
    rtl_file(&manifest, "top_fsm.v").assert_contains(&[
        "__tapa_state",
        "__tapa_start_q",
        "__tapa_done_q",
    ]);
}

/// Two parents share one upper definition. Reusing their prepared HLS
/// interfaces must never accumulate instances, FSMs or intermediate wires.
#[test]
fn repeated_generation_uses_original_shared_child_interfaces() {
    let calls = |name, children: &[&str]| {
        task(name, "upper", |task| {
            for &child in children {
                task["tasks"][child] = json!([{"args": {}}]);
            }
        })
    };
    let graph = hls([
        calls("top", &["a_parent", "z_parent"]),
        calls("a_parent", &["middle"]),
        calls("z_parent", &["middle"]),
        calls("middle", &["leaf"]),
        plain("leaf", "lower"),
    ]);
    let state = with_stubs(graph, &[]);
    let first = generate_manifest(&state);
    let second = generate_manifest(&state);
    for parent in ["a_parent", "z_parent"] {
        assert_eq!(
            rtl_file(&second, &format!("{parent}.v"))
                .matches("middle middle_0")
                .count(),
            1
        );
    }
    assert_eq!(first.files(), second.files());
}

#[test]
fn generated_tasks_cannot_replace_a_controller_or_support_module() {
    for child in ["top_fsm", "fifo"] {
        let top = task("top", "upper", |task| {
            task["tasks"] = json!({(child): [{"args": {}}]});
        });
        let state = with_stubs(hls([top, plain(child, "upper")]), &[]);
        assert!(matches!(
            render_rtl(&state, None),
            Err(tapa_codegen::error::CodegenError::ConflictingArtifact(path))
                if path == format!("rtl/{child}.v")
        ));
    }
}

/// A detached child starts once per invocation of its parent: the FSM raises
/// its start on the parent's launch and holds it until the child's ready,
/// which the parent therefore binds.
#[test]
fn test_generate_rtl_detached_start_follows_launch_until_ready() {
    let prog = child_design(json!([{"step": -1, "args": {}}]));
    let manifest = run_manifest(prog, &[&module_src("child", &[HANDSHAKE])]);

    let parent_v = rtl_file(&manifest, "top.v");
    let fsm_v = rtl_file(&manifest, "top_fsm.v");
    parent_v
        .assert_contains(&[
            "wire __tapa_i0_ap_start;",
            "wire __tapa_i0_ap_ready;",
            ".ap_start(__tapa_i0_ap_start)",
            ".ap_ready(__tapa_i0_ap_ready)",
        ])
        .assert_excludes(&["reg __tapa_i0_ap_start;", ".ap_done(__tapa_i0_ap_done)"]);
    fsm_v
        .assert_contains(&[
            "output wire __tapa_i0_ap_start",
            "input wire __tapa_i0_ap_ready",
            ".AUTORUN(1)",
            ".DISTRIBUTED(0)",
            ".launch_start(__tapa_start_q)",
            ".child_start(__tapa_i0_ap_start)",
            ".child_ready(__tapa_i0_ap_ready)",
            ".children_done(1'b1)",
        ])
        .assert_excludes(&[".launch_start(ap_start)", "__tapa_i0_is_done"]);
}

#[test]
fn test_generate_rtl_fsm_uses_explicit_instance_names() {
    let prog = child_design(json!([{"name": "child_7", "step": -1, "args": {}}]));
    let manifest = run_manifest(prog, &[]);

    let parent_v = rtl_file(&manifest, "top.v");
    let fsm_v = rtl_file(&manifest, "top_fsm.v");
    parent_v
        .assert_contains(&["child child_7"])
        .assert_excludes(&["child child_0 ("]);
    fsm_v.assert_contains(&[
        "output wire __tapa_i0_ap_start",
        ".child_start(__tapa_i0_ap_start)",
    ]);
}

#[test]
fn test_generate_rtl_sanitizes_explicit_instance_names() {
    let prog = child_design(json!([{"name": "Module1Func#1", "args": {}}]));
    let manifest = run_manifest(prog, &[&module_src("child", &[HANDSHAKE])]);

    let parent_v = rtl_file(&manifest, "top.v");
    let fsm_v = rtl_file(&manifest, "top_fsm.v");
    parent_v
        .assert_contains(&["child Module1Func_1"])
        .assert_excludes(&["Module1Func#1"]);
    fsm_v
        .assert_contains(&[") __tapa_i0_state (", ".child_ready(__tapa_i0_ap_ready)"])
        .assert_excludes(&["Module1Func#1"]);
}

#[test]
fn child_names_that_are_verilog_tokens_keep_their_identity() {
    let prog = child_design(json!([{"name":"wire", "args":{}}, {"name":"$worker", "args":{}}]));
    let manifest = run_manifest(prog, &[&module_src("child", &[HANDSHAKE])]);
    rtl_file(&manifest, "top.v")
        .assert_contains(&["child \\wire (", "child \\$worker ("])
        .assert_excludes(&[" $worker__"]);
}

#[test]
fn test_generate_rtl_rejects_colliding_child_instance_names_before_mutation() {
    for (first, second, identifier) in [
        (Some("worker#1"), Some("worker_1"), "worker_1"),
        (Some("worker"), Some("worker"), "worker"),
        (None, Some("child_0"), "child_0"),
    ] {
        let state = with_stubs(
            child_design(json!([{"name": first, "args": {}}, {"name": second, "args": {}}])),
            &[],
        );
        reject(
            &state,
            None,
            &[
                &format!(
                    "task `top`: `{}` and `{}`",
                    first.unwrap_or("child_0"),
                    second.unwrap_or("child_1")
                ),
                &format!("RTL identifier `{identifier}`"),
            ],
        );
    }
}

fn int_scalar(name: &str) -> Value {
    port("scalar", name, "int", 32)
}

/// A trailing underscore in a child's name and a scalar ending in `_reg`
/// must not make two invocations share one register.
#[test]
fn overlapping_child_names_keep_separate_scalar_registers() {
    let call = |name: &str, port: &str, value: u32| {
        let arg = json!({"arg": {"width": 32, "value": value}, "cat": "scalar"});
        json!({"name": name, "args": {port: arg}})
    };
    let top = task("top", "upper", |task| {
        task["tasks"] = json!({
            "first": [call("worker", "_x_reg", 7)],
            "second": [call("worker_", "x", 11)]
        });
    });
    let child = |name, port| leaf(name, [int_scalar(port)]);
    let manifest = generate_manifest(&prepare(
        hls([top, child("first", "_x_reg"), child("second", "x")]),
        &[&module_src("top", &[])],
    ));
    rtl_file(&manifest, "top.v").assert_contains(&["first worker (", "second worker_ ("]);
    let fsm = rtl_file(&manifest, "top_fsm.v");
    fsm.assert_contains(&[
        "__tapa_i0__x_reg_arg <= __tapa_i0__x_reg_arg_in;",
        "__tapa_i1_x_arg <= __tapa_i1_x_arg_in;",
    ]);
}

#[test]
fn indexed_scalars_require_distinct_inputs() {
    let args = ["p[0]", "p_0"];
    let child = args.map(|name| (int_scalar(name), name));
    let design = hls(bound_tasks("child", args.map(int_scalar), child, 1));
    let pins = [HANDSHAKE, r"input wire [31:0] p_0, \p[0] "];
    let top = module_src("top", &[HANDSHAKE, "input wire [31:0] p_0"]);
    let mut state = prepare(design, &[&top, &module_src("child", &pins)]);
    reject(&state, None, &["duplicate port name", "p_0"]);
    replace_module(&mut state, &module_src("top", &pins));
    rtl_file(&generate_manifest(&state), "top.v").assert_contains(&[
        r".\p[0] (\__tapa_i0_p[0]_arg )",
        ".p_0(__tapa_i0_p_0_arg)",
        r".\__tapa_i0_p[0]_arg_in (\p[0] )",
        ".__tapa_i0_p_0_arg_in(p_0)",
    ]);
}

fn pe_design(arg: Value) -> tapa_ir::Design {
    let id = port("scalar", "pe_id", "uint32_t", 32);
    hls(bound_tasks("child", [], [(id, arg)], 1))
}

#[test]
fn test_generate_rtl_child_scalar_pipeline_preserves_width() {
    for range in [
        "[31:0]",
        "[PE_ID_WIDTH - 1:0]",
        "[(PE_ID_WIDTH / 8) * 8 - 1:0]",
        "[0:0][PE_ID_WIDTH - 1:0]",
    ] {
        let prog = pe_design(json!("1"));
        let rtl = format!(
            "module child #(parameter PE_ID_WIDTH = 32) (\n\
             input wire ap_clk, input wire ap_rst_n, input wire {range} pe_id\n\
             );\nendmodule"
        );
        let manifest = run_manifest(prog, &[&rtl]);
        let top_v = rtl_file(&manifest, "top.v");
        let fsm_v = rtl_file(&manifest, "top_fsm.v");
        top_v.assert_contains(&["wire [31:0] __tapa_i0_pe_id_arg;"]);
        fsm_v.assert_contains(&[
            "input wire [31:0] __tapa_i0_pe_id_arg_in",
            "output reg [31:0] __tapa_i0_pe_id_arg",
        ]);
    }
}

/// A scalar bound to a constant carries `{width, value}` from the frontend;
/// the RTL backend is the only place that spells it as a Verilog literal.
#[test]
fn test_generate_rtl_child_scalar_constant_becomes_a_verilog_literal() {
    let prog = pe_design(json!({"width": 32, "value": 7}));
    let manifest = run_manifest(prog, &[&module_src("child", &["input wire [31:0] pe_id"])]);

    let top_v = rtl_file(&manifest, "top.v");
    top_v
        .assert_contains(&[".__tapa_i0_pe_id_arg_in(32'd7)"])
        .assert_excludes(&["pe_id_arg_in(7)"]);
}

/// A top and one leaf share a port list. Keep bindings and external FIFO
/// metadata explicit so a test can connect a subset of the channels.
fn forwarding_tasks(
    child: &str,
    ports: Vec<Value>,
    args: &Value,
    fifos: Value,
) -> [(String, Value); 2] {
    let top = task("top", "upper", |t| {
        t["ports"] = ports.clone().into();
        t["tasks"][child] = json!([{"args": args}]);
        t["fifos"] = fifos;
    });
    [top, leaf(child, ports)]
}

#[test]
fn test_generate_rtl_upper_output_regs_become_nets() {
    let tasks = forwarding_tasks(
        "child",
        vec![port("ostream", "out_q", "int", 32)],
        &json!({"out_q": {"arg": "out_q", "cat": "ostream"}}),
        json!({}),
    );
    let top = module_src("top", &[&stream_output("out_q", 31, WritePin::Reg)])
        .replace("endmodule", r"reg \ap_idle ; endmodule");
    let child = module_src("child", &[&stream_output("out_q", 31, WritePin::Wire)]);
    let modules = [top.as_str(), child.as_str()];
    let manifest = run_manifest(hls(tasks.clone()), &modules);

    rtl_file(&manifest, "top.v")
        .assert_contains(&["output wire out_q_write", r"wire \ap_idle ;"])
        .assert_excludes(&["output reg out_q_write"]);

    // Either declaration is enough to disprove a reversed binding, even
    // when the other endpoint relies on the RTL header.
    for missing in 0..tasks.len() {
        let mut partial = tasks.clone();
        partial[missing].1["ports"] = json!([]);
        run_manifest(hls(partial.clone()), &modules);
        partial[0].1["tasks"]["child"][0]["args"]["out_q"]["cat"] = "istream".into();
        reject(
            &prepare(hls(partial), &modules),
            None,
            &["`istream` argument cannot bind the `ostream`", "out_q"],
        );
    }
}

#[test]
fn template_skips_empty_arrays_before_claiming_physical_pins() {
    let shell = ignored(
        "shell",
        [
            lanes(port("istreams", "i", "int", 32), 0),
            lanes(port("ostreams", "o", "int", 32), 0),
            int_scalar("i_s_dout"),
        ],
    );
    let top = task("top", "upper", |t| {
        t["tasks"] = json!({"shell": [{"args": {"i_s_dout": {"arg": "1", "cat": "scalar"}}}]});
    });
    let state = prepare(hls([shell, top]), &[&module_src("top", &[HANDSHAKE])]);
    let manifest = generate_manifest(&state);
    let files = manifest.files();
    assert_eq!(files["rtl/shell.v"], files["template/shell.v"]);
    files["template/shell.v"]
        .assert_contains(&["module shell", "input wire [31:0] i_s_dout", "endmodule"])
        .assert_excludes(&["i_s_empty_n", "i_peek", "o_s_", "o_peek"]);
    assert!(!files.contains_key("rtl/shell_fsm.v"));
}

/// A custom-RTL task's template declares the peek ports of each channel of
/// a stream array where its parent binds them, as Vitis HLS spells them:
/// a peeking implementation would otherwise read unconnected inputs.
#[test]
fn test_generate_rtl_template_stream_array_peek_ports_are_bound() {
    let top = task("top", "upper", |t| {
        connect_stream(t, "q[0]", 2, ("prod", "o[0]"), ("cons", "i[0]"));
        connect_stream(t, "q[1]", 2, ("prod", "o[1]"), ("cons", "i[1]"));
    });
    let prog = hls([
        top,
        ignored("prod", [lanes(port("ostreams", "o", "int", 32), 2)]),
        ignored("cons", [lanes(port("istreams", "i", "int", 32), 2)]),
    ]);

    let mut state = prepare(prog, &[&module_src("top", &[HANDSHAKE])]);
    let manifest = generate_manifest(&state);

    manifest.files()["template/cons.v"].assert_contains(&[
        "input wire [32:0] i_peek_1_dout",
        "input wire i_peek_1_empty_n",
    ]);
    rtl_file(&manifest, "top.v").assert_contains(&[
        ".i_peek_0_dout(__tapa_q0_dout)",
        ".i_peek_0_empty_n(__tapa_q0_empty_n)",
        ".i_peek_1_dout(__tapa_q1_dout)",
        ".i_peek_1_empty_n(__tapa_q1_empty_n)",
        ".o_peek_1(33'd0)",
    ]);

    state.design.tasks.get_mut("cons").unwrap().ports[0].chan_count = Some(3);
    reject(
        &state,
        None,
        &["tasks.top.tasks.cons[0].args.i[2]", "no binding"],
    );
}

fn mixed_frame_array() -> tapa_ir::Design {
    let top = task("top", "upper", |t| {
        connect_stream(t, "q[0]", 8, ("source", "out_data"), ("relay", "i[0]"));
        connect_stream(t, "q[1]", 8, ("relay", "i_1_release[0]"), ("relay", "i[1]"));
    });
    let source = ignored("source", [port("ostream", "out_data", "int", 32)]);
    let relay = task("relay", "upper", |t| {
        t["ports"] = json!([
            lanes(port("istreams", "i", "int", 32), 2),
            lanes(port("ostreams", "i_1_release", "int", 32), 1)
        ]);
        t["tasks"] = json!({"leaf": [{"args": {
            "items": {"arg": "i[0]", "cat": "istream"},
            "reader": {"arg": "i[1]", "cat": "iframes"},
            "writer": {"arg": "i_1_release[0]", "cat": "oframes"}
        }}]});
    });
    let framed = |category, name| {
        let mut stream = port(category, name, "int", 32);
        stream["frame"] = 4.into();
        stream
    };
    let leaf = ignored(
        "leaf",
        [
            framed("istream", "items"),
            framed("iframes", "reader"),
            framed("oframes", "writer"),
        ],
    );
    let mut prog = hls([source, top, relay, leaf]);
    prog.schema_version = tapa_ir::graph::SCHEMA_VERSION;
    prog
}

const FRAME_RELAY: &str = "module relay(
        input wire [32:0] i_0_dout, i_peek_0_dout, i_1_dout, i_peek_1_dout, i_1_release_peek,
        input wire i_0_empty_n, i_peek_0_empty_n, i_1_empty_n, i_peek_1_empty_n, i_1_release_full_n,
        output wire i_0_read, i_peek_0_read, i_1_read, i_peek_1_read, i_1_release_write,
        output wire [32:0] i_1_release_din
    ); endmodule";

/// A forwarded interface must address every element in both banks and
/// preserve the reader's payload, even when its relay has wider pins.
#[test]
fn frame_views_resolve_the_bank_pins_below_a_relay() {
    let mut prog = mixed_frame_array();
    prog.tasks.get_mut("leaf").unwrap().synth = tapa_ir::SynthTarget::Hls;
    let leaf = module_src(
        "leaf",
        &[
            HANDSHAKE,
            &stream_input("items", 32),
            "output wire [1:0] reader_buf_address0, input wire [31:0] reader_buf_q0",
            "output wire [31:0] writer_buf_d0, input wire [63:0] reader_buf_d0",
        ],
    );
    let mut design = with_stubs(prog, &[FRAME_RELAY, &leaf]);
    reject(
        &design,
        None,
        &["leaf.reader_buf_address0", "at least 3", "found 2"],
    );
    let wider = leaf.replace("[1:0]", "[4:0]");
    replace_module(
        &mut design,
        &wider.replace("[31:0] reader", "[15:0] reader"),
    );
    reject(
        &design,
        None,
        &["leaf", "reader_buf_q0", "width 16", "width 32"],
    );

    replace_module(
        &mut design,
        &wider.replace("input wire [31:0] reader", "output wire [31:0] reader"),
    );
    reject(&design, None, &["leaf", "reader_buf_q0", "Input", "Output"]);

    // The reader owns only q0. Its unrelated d0 cannot widen the banks.
    replace_module(&mut design, &wider);
    let flat = flattened(design);
    let expected = generate_manifest(&flat);
    rtl_file(&expected, "top.v").assert_contains(&["wire [31:0] __tapa_q1_r_buf_q0;"]);
}

/// A frame view crosses a mixed stream array independently of the
/// neighboring element stream. The singleton output FIFO uses the same
/// names as the new release pins of the input view.
#[test]
fn frame_views_forward_only_their_own_array_channels() {
    let mut prog = mixed_frame_array();
    prog.validate().unwrap();
    let sources = [FRAME_RELAY];
    let manifest = run_manifest(prog.clone(), &sources);
    // A saved graph can record a forwarded port as a depthless FIFO.
    // Frames still live at the caller, and the plain lane keeps its peek.
    let mut saved = prog.clone();
    saved.tasks.get_mut("relay").unwrap().fifos = serde_json::from_value(json!({
        "i[0]": {},
        "i[1]": {},
        "i_1_release[0]": {"produced_by": ["leaf", 0]}
    }))
    .unwrap();
    saved.validate().unwrap();
    assert_eq!(manifest.files(), run_manifest(saved, &sources).files());

    // A pin discarded by the frame lane still supplies the other peek.
    let mut shared = with_stubs(prog.clone(), &sources);
    let relay = std::sync::Arc::make_mut(shared.module_map.get_mut("relay").unwrap());
    relay.fifos = std::sync::Arc::new(
        serde_json::from_value(json!({
            "i[0]": {"primary": "i_0", "peek": "i_1", "writes": false},
            "i[1]": {"primary": "i_1", "peek": "i_peek_1", "writes": false}
        }))
        .unwrap(),
    );
    let retained = generate_manifest(&shared);
    rtl_file(&retained, "relay.v")
        .assert_contains(&["input wire [32:0] i_1_dout", ".items_peek_dout(i_1_dout)"]);
    rtl_file(&retained, "top.v").assert_contains(&[".i_1_dout(__tapa_q0_dout)"]);

    // Element pins alone cannot describe a forwarded bank interface.
    shared.design.tasks.get_mut("relay").unwrap().ports.pop();
    reject(&shared, None, &["relay", "i_1_release[0]", "frame view"]);

    // An out-of-range child lane must not introduce phantom module pins.
    let mut invalid = prog.clone();
    let top = invalid.tasks.get_mut("top").unwrap();
    let args = &mut top.tasks.get_mut("relay").unwrap()[0].args;
    let input = args.remove("i[0]").unwrap();
    args.insert("i[2]".into(), input);
    reject(
        &with_stubs(invalid, &sources),
        None,
        &["declares no port `i[2]`"],
    );

    // Direct codegen must not invent a one-bit wire past the last channel.
    let top = prog.tasks.get_mut("top").unwrap();
    top.tasks.get_mut("relay").unwrap()[0].args.insert(
        "i[1]".into(),
        tapa_ir::Arg::named("q[2]", tapa_ir::ArgCategory::Istream),
    );
    reject(
        &with_stubs(prog, &sources),
        None,
        &["i[1]", "q[2]", "declares no port or FIFO"],
    );
    rtl_file(&manifest, "top.v")
        .assert_contains(&[
            "frame_channel #(",
            ".i_1_buf_q0(__tapa_q1_r_buf_q0)",
            ".i_1_release_0_buf_d0(__tapa_q1_w_buf_d0)",
            ".i_0_dout(__tapa_q0_dout)",
        ])
        .assert_excludes(&["__tapa_q0_r_buf_q0", "__tapa_q1_din"]);
    rtl_file(&manifest, "relay.v")
        .assert_contains(&[
            ".reader_buf_q0(i_1_buf_q0)",
            ".writer_buf_d0(i_1_release_0_buf_d0)",
            ".items_peek_dout(i_peek_0_dout)",
            "input wire [31:0] i_1_buf_q0",
            "output wire [31:0] i_1_release_0_buf_d0",
            "output wire i_1_release_din",
        ])
        .assert_excludes(&[
            "i_1_dout",
            "i_peek_1",
            "[32:0] i_1_release_din",
            "i_1_release_peek",
        ]);
}

/// The HLS header owns the external element pins, while the storage and
/// writer share private frame pins. Moving a pin keeps the placement target.
#[test]
fn an_hls_frame_port_keeps_its_write_enable_off_a_scalar() {
    let output = json!({"cat": "oframes", "name": "o", "type": "int", "width": 32, "frame": 4});
    let flag = |name| port("scalar", name, "bool", 1);
    let ports = [port("ostream", "out", "int", 32), flag("out_w_buf_we0")];
    let args = [(output, "out"), (flag("flag"), "out_w_buf_we0")];
    let [mut top, mut writer] = bound_tasks("writer", ports, args, 1);
    writer.1["synth"] = json!("ignore");
    top.1["fifos"]["out"] = json!({});
    let header = module_src(
        "top",
        &[
            HANDSHAKE,
            "input wire out_w_buf_we0",
            &stream_output("out_s", 32, WritePin::Wire),
        ],
    );
    let rtl = run_manifest(hls([top, writer]), &[&header]);
    rtl_file(&rtl, "top.v")
        .assert_contains(&[
            ".__tapa_i0_flag_arg_in(out_w_buf_we0)",
            ".o_buf_we0(__tapa_q0_w_buf_we0)",
            ") out_fifo (",
            ".w_buf_we0(__tapa_q0_w_buf_we0)",
            "assign out_s_write = (__tapa_q0_empty_n && out_s_full_n);",
        ])
        .assert_excludes(&[".w_buf_we0(out_w_buf_we0)"]);
}

// Top task removes peek ports from istream

#[test]
fn test_generate_rtl_top_task_removes_peek_ports() {
    let top = task("top", "upper", |t| {
        t["ports"] = json!([
            port("istream", "data_in", "float", 32),
            int_scalar("data_in_peek_count"),
            int_scalar("data_in_V_peek_dout")
        ]);
        t["tasks"] = json!({"reader": [{"args": {"input": {"arg": "data_in", "cat": "istream"}}}]});
    });
    let reader = ignored("reader", [port("istream", "input", "float", 32)]);
    let prog = hls([top, reader]);

    // The top module has istream_peek_* ports that should be removed
    let manifest = run_manifest(
        prog,
        &[&module_src(
            "top",
            &[
                "input wire [31:0] data_in_peek_count",
                "data_in_V_peek_dout",
                &stream_input("data_in", 32),
                &stream_input("data_in_peek", 32),
            ],
        )],
    );

    let top_v = rtl_file(&manifest, "top.v");

    // Non-floorplanned builds emit the reset as a plain wire with no
    // synthesis attribute — the max_fanout cap is floorplan-only.
    top_v
        .assert_contains(&["wire ap_rst;"])
        .assert_excludes(&["max_fanout"]);

    // Peek ports should be removed from the emitted module declaration
    let decl_section = top_v.split(");").next().unwrap_or("");
    decl_section.assert_excludes(&[
        "data_in_peek_dout",
        "data_in_peek_empty_n",
        "data_in_peek_read",
    ]);

    // Child peek inputs share the actual FIFO pins after the top's
    // redundant peek interface is removed.
    decl_section.assert_contains(&["data_in_dout", "data_in_peek_count", "data_in_V_peek_dout"]);
    top_v.assert_contains(&[
        ".input_peek_dout(data_in_dout)",
        ".input_peek_empty_n(data_in_empty_n)",
    ]);
}

#[test]
fn mixed_hls_stream_pins_cannot_short_a_scalar_to_the_read_strobe() {
    // HLS can keep the bare data pin and add an infix only to the handshake.
    for (data, scalar, width) in [
        ("in_s_dout", "flag", 1),
        ("in_dout", "in_read", 1),
        ("in_dout", "in_read", 32),
    ] {
        let ty = if width == 1 { "bool" } else { "int" };
        let ports = vec![
            port("istream", "in", "int", 32),
            port("scalar", scalar, ty, width),
        ];
        let upper = |name, child| {
            task(name, "upper", |t| {
                t["ports"] = ports.clone().into();
                t["tasks"][child] = json!([{"args": {
                    "in": {"arg":"in", "cat":"istream"},
                    (scalar): {"arg":scalar, "cat":"scalar"}
                }}]);
                t["fifos"]["in"] = json!({"consumed_by": [child, 0]});
            })
        };
        let msb = width - 1;
        let pins = format!(
            "input [32:0] {data}, input in_s_empty_n, output in_s_read, input [{msb}:0] {scalar}"
        );
        let top = upper("top", "relay");
        let relay = upper("relay", "reader");
        let graph = hls([top, relay, leaf("reader", ports)]);
        let sources = ["top", "relay", "reader"].map(|name| module_src(name, &[HANDSHAKE, &pins]));
        let files = run_manifest(graph, &sources.each_ref().map(String::as_str));
        for file in ["relay.v", "top.v"] {
            rtl_file(&files, file).assert_contains(&[
                &format!(".{data}({data})"),
                ".in_s_empty_n(in_s_empty_n)",
                ".in_s_read(in_s_read)",
                &format!(".__tapa_i0_{scalar}_arg_in({scalar})"),
            ]);
        }
    }
}

/// A queue can have the exact spelling of another queue's optional peek.
#[test]
fn primary_streams_keep_their_pins_before_peeks() {
    let ports = ["q", "q_peek"].map(|name| port("istream", name, "int", 32));
    let tasks = forwarding_tasks(
        "reader",
        ports.into(),
        &json!({
            "q":{"arg":"q","cat":"istream"},
            "q_peek":{"arg":"q_peek","cat":"istream"}
        }),
        json!({"q":{},"q_peek":{}}),
    );
    let q = stream_input("q_s", 32);
    let other = stream_input("q_peek", 32);
    let top = module_src("top", &[&q, &other]);
    let render = |child: &str| prepare(hls(tasks.clone()), &[&top, child]);
    let mut state = render(&module_src("reader", &[&q, &other]));
    rtl_file(&generate_manifest(&state), "top.v")
        .assert_contains(&[".q_peek_dout(q_peek_dout)", ".q_peek_read(q_peek_read)"]);

    // Reporting one group twice must retain the top pin and connect the
    // child's matching primary exactly once, even without a FIFO entry.
    state.design.tasks.get_mut("top").unwrap().fifos.clear();
    for name in ["top", "reader"] {
        let module = std::sync::Arc::make_mut(state.module_map.get_mut(name).unwrap());
        std::sync::Arc::make_mut(&mut module.fifos).insert(
            "q".into(),
            tapa_ir::port::HlsFifo {
                primary: "q_s".into(),
                peek: "q_s".into(),
                writes: false,
            },
        );
    }
    rtl_file(&generate_manifest(&state), "top.v")
        .assert_contains(&["input wire [32:0] q_s_dout", ".q_s_dout(q_s_dout)"]);

    let state = render(&module_src(
        "reader",
        &[
            &q,
            &other,
            &stream_input("q_peek_s", 32),
            &stream_input("q_peek_r", 32),
        ],
    ));
    let rtl = generate_manifest(&state);
    rtl_file(&rtl, "top.v")
        .assert_contains(&[".q_peek_s_dout(q_peek_dout)", ".q_peek_dout(q_s_dout)"]);
    // The optional peek carries the same payload and EoT bit as q.
    let short = module_src(
        "reader",
        &[
            &q,
            &stream_input("q_peek", 15),
            &stream_input("q_peek_s", 32),
        ],
    );
    reject(
        &render(&short),
        None,
        &["reader", "q_peek_dout", "width 16", "width 33"],
    );
    let incomplete = module_src("reader", &[&other]);
    reject(&render(&incomplete), None, &["reader", "q_dout"]);
}

#[test]
fn stream_wire_widths_must_fit_before_rtl_mutation() {
    // Both formals carry floats. Only the measured writer shows that this
    // FIFO has a 32-bit physical word instead of the usual 33 bits.
    let mut state = stream_state(16);
    replace_module(
        &mut state,
        &module_src("consumer", &[&stream_input("in_data", 32)]),
    );
    reject(
        &state,
        None,
        &["consumer", "in_data_dout", "width 33", "width 32"],
    );

    // Only a listed external FIFO imposes the declared payload plus EoT.
    // Removing that record from the projection leaves matching native pins.
    let q = port("istream", "q", "int", 32);
    let [mut top, reader] = bound_tasks("reader", [q.clone()], [(q, "q")], 1);
    top.1["fifos"]["q"] = json!({});
    let headers = ["top", "reader"].map(|name| module_src(name, &[&stream_input("q", 31)]));
    let mut projected = flattened(prepare(
        hls([top, reader]),
        &headers.each_ref().map(String::as_str),
    ));
    reject(&projected, None, &["top", "q_dout", "width 32", "width 33"]);
    let flat = &mut projected.flat_projection.as_mut().unwrap().flat;
    flat.tasks.get_mut("top").unwrap().fifos.clear();
    rtl_file(&generate_manifest(&projected), "top.v").assert_contains(&[".q_dout(q_dout)"]);

    for (target, width) in [("xilinx-vitis", u32::MAX - 6), ("xilinx-hls", u32::MAX)] {
        let top = task("top", "upper", |t| {
            t["ports"] = json!([port("ostream", "out", "T", width)]);
        });
        let state = with_stubs(design("top", target, [top]), &[]);
        reject(&state, None, &["top.out", "exceeds u32"]);
    }
}

/// A lane and a literal can resolve to one physical output group even
/// though their internal wires differ. Check both kinds of producer.
#[test]
fn external_streams_need_distinct_physical_outputs() {
    let fifo = stream_output("q_0", 32, WritePin::Wire);
    let axis = "output wire [31:0] q_0_TDATA, output wire q_0_TVALID,
                input wire q_0_TREADY, output wire q_0_TLAST";
    for cat in ["ostream", "oframes"] {
        let output = |name| {
            let mut p = port(cat, name, "int", 32);
            if cat == "oframes" {
                p["frame"] = 4.into();
            }
            p
        };
        let ports = [
            lanes(port("ostreams", "q", "int", 32), 1),
            port("ostream", "q_0", "int", 32),
        ];
        let args = [(output("lane"), "q[0]"), (output("literal"), "q_0")];
        let [mut top, mut writer] = bound_tasks("writer", ports, args, 1);
        writer.1["synth"] = "ignore".into();
        for name in ["q[0]", "q_0"] {
            top.1["fifos"][name] = json!({"produced_by": ["writer", 0]});
        }
        for (target, pins, reason) in [
            (
                "xilinx-hls",
                fifo.as_str(),
                ["duplicate port name", "q_0_din"],
            ),
            ("xilinx-slash", axis, ["AXIS", "q_0_tapa_TDATA"]),
        ] {
            let prog = design("top", target, [top.clone(), writer.clone()]);
            let mut state = prepare(prog, &[&module_src("top", &[HANDSHAKE, pins])]);
            reject(&state, None, &reason);
            // A direct connection and an inferred frame bank each
            // need their own pins, with or without a FIFO entry.
            for name in ["q[0]", "q_0"] {
                let top = state.design.tasks.get_mut("top").unwrap();
                top.fifos.remove(name);
                reject(&state, None, &reason);
            }
        }

        // An AXIS lane colliding with a literal stream uses its own
        // adapter and pins, whether the child takes a stream or a frame.
        let alias = axis.replace("q_0_", "q_0_tapa_");
        let header = module_src("top", &[HANDSHAKE, axis, &alias]);
        let mut prog = design("top", "xilinx-slash", [top.clone(), writer.clone()]);
        let manifest = run_manifest(prog.clone(), &[&header]);
        prog.tasks.get_mut("top").unwrap().fifos.clear();
        assert_eq!(manifest.files(), run_manifest(prog, &[&header]).files());
        rtl_file(&manifest, "top.v")
            .assert_contains(&[".m_axis_tdata(q_0_tapa_TDATA)", ".m_axis_tdata(q_0_TDATA)"]);

        let header = module_src(
            "top",
            &[
                HANDSHAKE,
                &stream_output("q_s", 32, WritePin::Wire),
                &stream_output("q_0_s", 32, WritePin::Wire),
            ],
        );
        let mut state = prepare(hls([top, writer]), &[&header]);
        let manifest = generate_manifest(&state);
        let rtl = rtl_file(&manifest, "top.v");
        if cat == "oframes" {
            rtl.assert_contains(&[
                ") q_0_fifo (",
                ") __tapa_q1_fifo (",
                ".lane_buf_we0(__tapa_q0_w_buf_we0)",
                ".literal_buf_we0(__tapa_q1_w_buf_we0)",
                "assign q_s_din = __tapa_q0_dout;",
                "assign q_0_s_din = __tapa_q1_dout;",
            ]);

            let mut plan = empty_floorplan("u280", (2, 3));
            plan.regions
                .insert("q[0]".into(), tapa_ir::Coor::slot(0, 0));
            plan.regions
                .insert("__tapa_fifo_1_q_0_fifo".into(), tapa_ir::Coor::slot(0, 0));
            let placed = render_rtl(&state, Some(&plan)).unwrap();
            rtl_file(&placed, "top.v")
                .assert_contains(&[") q_0_fifo (", ") __tapa_fifo_1_q_0_fifo ("]);
            state.design.tasks.get_mut("top").unwrap().fifos.clear();
            let inferred = render_rtl(&state, Some(&plan)).unwrap();
            assert_eq!(placed.files(), inferred.files());
            reject_plan(&state, &plan, "frame bank `q_0`", |plan| {
                plan.regions.insert("q_0".into(), tapa_ir::Coor::slot(1, 0));
            });
        } else {
            rtl.assert_contains(&[".lane_s_din(q_s_din)", ".literal_s_din(q_0_s_din)"]);
        }
    }
}

#[test]
fn test_generate_rtl_vitis_top_streams_use_axis_adapters() {
    let tasks = forwarding_tasks(
        "worker",
        vec![
            port("istream", "a", "uint48_t", 48),
            port("ostream", "c", "uint64_t", 64),
            port("scalar", "c_write", "bool", 1),
        ],
        &json!({
            "a": {"arg": "a", "cat": "istream"},
            "c": {"arg": "c", "cat": "ostream"},
            "c_write": {"arg": "c_write", "cat": "scalar"}
        }),
        json!({
            "a": {"consumed_by": ["worker", 0]},
            "c": {"produced_by": ["worker", 0]}
        }),
    );
    let prog = design("top", "xilinx-vitis", tasks);
    // Extra header pins can spell a native FIFO's data and status pins.
    // Only the AXIS adapter can drive the worker's private input.
    let top = "module top(\n\
                 input wire ap_clk,\n\
                 input wire ap_rst_n,\n\
                 input wire c_write,\n\
                 input wire [48:0] a_dout,\n\
                 input wire a_empty_n,\n\
                 input wire [47:0] a_TDATA,\n\
                 input wire a_TVALID,\n\
                 output wire a_TREADY,\n\
                 input wire [0:0] a_TLAST,\n\
                 output wire [63:0] c_TDATA,\n\
                 output wire c_TVALID,\n\
                 input wire c_TREADY,\n\
                 output wire [0:0] c_TLAST,\n\
                 output wire [7:0] c_TKEEP\n\
                 );\n\
                 reg ap_done;\n\
                 reg ap_idle;\n\
                 reg ap_ready;\n\
                 endmodule";
    let worker = module_src(
        "worker",
        &[
            "input wire c_write",
            &stream_input("a_s", 48),
            &stream_output("c_s", 64, WritePin::Wire),
        ],
    );
    // A misspelled pin otherwise becomes a one-bit implicit wire.
    for pin in ["a_TLAST", "c_TREADY"] {
        let missing = top.replace(pin, "other");
        let state = prepare(prog.clone(), &[&missing, &worker]);
        reject(&state, None, &["AXIS", pin]);
    }
    // A direct scalar cannot take the adapter's valid signal. The same
    // argument on AXI-Lite has an independent register.
    let mut alias = prog.clone();
    let parent = alias.tasks.get_mut("top").unwrap();
    parent.ports[2].name = "a_TVALID".into();
    let child = &mut parent.tasks.get_mut("worker").unwrap()[0];
    child.args.get_mut("c_write").unwrap().arg = tapa_ir::ArgSource::Name("a_TVALID".into());
    let state = prepare(alias.clone(), &[top, &worker]);
    reject(&state, None, &["duplicate port name", "a_TVALID"]);
    let axi = top.replace("input wire c_write,", "input wire s_axi_control_AWVALID,");
    rtl_file(&run_manifest(alias, &[&axi, &worker]), "top.v")
        .assert_contains(&[".__tapa_i0_c_write_arg_in(__tapa_reg_a_TVALID)"]);

    let manifest = run_manifest(prog, &[top, &worker]);
    rtl_file(&manifest, "top.v")
        .assert_contains(&[
            "wire [48:0] __tapa_q0_dout;",
            "axis_to_stream_adapter #(",
            ".DATA_WIDTH(48)",
            ".s_axis_tdata(a_TDATA)",
            ".m_stream_dout(__tapa_q0_dout)",
            "stream_to_axis_adapter #(",
            "input wire c_write",
            ".c_s_write(__tapa_q1_write)",
            ".s_stream_write(__tapa_q1_write)",
            ".DATA_WIDTH(64)",
            ".s_stream_din(__tapa_q1_din)",
            ".__tapa_i0_c_write_arg_in(c_write)",
            ".m_axis_tlast(c_TLAST)",
            "assign c_TKEEP = 8'b11111111;",
            "wire ap_done;",
            "wire ap_idle;",
            "wire ap_ready;",
        ])
        .assert_excludes(&[
            ".s_stream_write(c_write)",
            "assign __tapa_q0_dout = a_dout;",
            "assign __tapa_q0_empty_n = a_empty_n;",
        ]);
}

/// The logical element width and the data pin's upper bound can differ.
#[derive(Clone, Copy)]
struct StreamData {
    ty: &'static str,
    width: u32,
    pin_msb: u32,
}

/// An element with an end-of-transmission bit above its payload.
fn token(ty: &'static str, width: u32) -> StreamData {
    StreamData {
        ty,
        width,
        pin_msb: width,
    }
}

#[derive(Clone, Copy)]
enum StreamPins {
    Input,
    Output(WritePin),
}

/// Keep graph declarations and HLS pins in the same port order.
fn stream_leaf<'a>(
    name: &str,
    suffix: &str,
    pins: StreamPins,
    ports: impl IntoIterator<Item = (&'a str, StreamData)>,
) -> ((String, Value), String) {
    let (signature, declarations): (Vec<_>, Vec<_>) = ports
        .into_iter()
        .map(|(formal, data)| {
            let base = format!("{formal}{suffix}");
            let (cat, pin) = match pins {
                StreamPins::Input => ("istream", stream_input(&base, data.pin_msb)),
                StreamPins::Output(order) => ("ostream", stream_output(&base, data.pin_msb, order)),
            };
            (port(cat, formal, data.ty, data.width), pin)
        })
        .unzip();
    (
        leaf(name, signature),
        module_src(name, &[&declarations.join(",\n")]),
    )
}

/// A top port the AI Engine PL projection adds has no HLS-made AXIS ports
/// (the top's C++ never named it). For a 512-bit element on a 64-bit PLIO,
/// mark only the final beat and keep all eight bytes of every beat.
/// The incoming PLIO and a local queue share the RTL spelling `c_0_q`.
/// Storage for `tapa_axis_a` owns the outgoing adapter's preferred name.
/// The children claim one adapter name and the outgoing data wire.
#[test]
fn test_generate_rtl_plio_ports_mark_the_last_beat_of_each_element() {
    let top = task("top", "upper", |t| {
        t["ports"] = json!([
            {"cat": "ostream", "name": "a_fifo", "type": "vec16i", "width": 512, "aie_plio": 64},
            {"cat": "istream", "name": "c[0]_q", "type": "float", "width": 32, "aie_plio": 32}
        ]);
        t["tasks"] = json!({
            "load": [{"name": "tapa_axis_c_0_q", "args": {
                "out": {"arg": "a_fifo", "cat": "ostream"},
                "link": {"arg": "tapa_axis_a", "cat": "ostream"},
                "side": {"arg": "c_0_q", "cat": "ostream"}
            }}],
            "store": [{"name": "a_fifo_din", "args": {
                "in": {"arg": "c[0]_q", "cat": "istream"},
                "link": {"arg": "tapa_axis_a", "cat": "istream"},
                "side": {"arg": "c_0_q", "cat": "istream"}
            }}]
        });
        t["fifos"] = json!({
            "a_fifo": {"produced_by": ["load", 0]},
            "c[0]_q": {"consumed_by": ["store", 0]},
            "tapa_axis_a": {"produced_by": ["load", 0], "consumed_by": ["store", 0], "depth": 2},
            "c_0_q": {"produced_by": ["load", 0], "consumed_by": ["store", 0], "depth": 2}
        });
    });
    let word = token("float", 32);
    let ports = |first| [first, ("link", word), ("side", word)];
    let outputs = ports(("out", token("vec16i", 512)));
    let (load, writer) = stream_leaf("load", "_s", StreamPins::Output(WritePin::Wire), outputs);
    let (store, reader) = stream_leaf("store", "_s", StreamPins::Input, ports(("in", word)));
    let prog = design("top", "xilinx-vitis", [top, load, store]);
    let manifest = run_manifest(prog, &[&writer, &reader]);
    rtl_file(&manifest, "top.v")
        .assert_contains(&[
            "output wire [63:0] a_fifo_TDATA",
            "input wire a_fifo_TREADY",
            "output wire a_fifo_TLAST",
            "output wire [7:0] a_fifo_TKEEP",
            "assign a_fifo_TKEEP = 8'b11111111;",
            "input wire [31:0] c_0_q_TDATA",
            "output wire c_0_q_TREADY",
            "load tapa_axis_c_0_q (",
            ") tapa_axis_a_fifo (\n  .clk(ap_clk),\n  .reset(ap_rst),\n  .if_dout(__tapa_q3_dout)",
            "store a_fifo_din (",
            ".m_stream_dout(__tapa_q1_dout)",
            ".in_s_read(__tapa_q1_read)",
            ".if_dout(__tapa_q2_dout)",
            ".side_s_read(__tapa_q2_read)",
            ".s_stream_din({1'b1, __tapa_q0_din[511:0]})",
            ".m_axis_tlast(a_fifo_TLAST)",
            ".s_axis_tlast(1'b0)",
        ])
        .assert_excludes(&["assign a_fifo_TLAST", ".s_axis_tlast(c_0_q_TLAST)"]);
}

/// FIFO name, producer output, consumer input and data format.
struct Channel<'a>(&'a str, &'a str, &'a str, StreamData);

fn fifo_state(depth: u32, suffix: &str, channels: &[Channel<'_>]) -> TopologyWithRtl {
    let top = task("top", "upper", |t| {
        for &Channel(fifo, output, input, _) in channels {
            connect_stream(t, fifo, depth, ("producer", output), ("consumer", input));
        }
    });
    let outputs = channels
        .iter()
        .map(|&Channel(_, output, _, data)| (output, data));
    let inputs = channels
        .iter()
        .map(|&Channel(_, _, input, data)| (input, data));
    let write = StreamPins::Output(WritePin::WireBeforeFull);
    let (producer, writes) = stream_leaf("producer", suffix, write, outputs);
    let (consumer, reads) = stream_leaf("consumer", suffix, StreamPins::Input, inputs);
    with_stubs(hls([top, producer, consumer]), &[&writes, &reads])
}

fn stream_state(depth: u32) -> TopologyWithRtl {
    let data = StreamData {
        ty: "float",
        width: 32,
        pin_msb: 31,
    };
    fifo_state(depth, "", &[Channel("fifo_0", "out_data", "in_data", data)])
}

/// A numbered lane and a literal name can have the same RTL spelling.
/// The physical projection must distinguish them before assigning routes.
#[test]
fn indexed_and_literal_fifos_keep_both_ends_of_each_queue() {
    let word = token("int", 32);
    let channels = [
        Channel("q_0", "send", "receive", word),
        Channel("q[0]", "push", "pop", word),
    ];
    let mut state = fifo_state(2, "", &channels);
    let flat = tapa_ir::flatten(&state.design).unwrap();
    add_top_pin(&mut state, "input wire __tapa_q1_fifo");
    rtl_file(&generate_manifest(&state), "top.v").assert_contains(&[
        ") q_0_fifo (",
        "input wire __tapa_q1_fifo",
        ") __tapa__q1_fifo (",
        ".pop_dout(__tapa__q0_dout)",
        ".push_din(__tapa__q0_din)",
        ".receive_dout(__tapa__q1_dout)",
        ".send_din(__tapa__q1_din)",
    ]);

    // A supplied plan requires distinct physical keys up front.
    reject(
        &state,
        Some(&empty_floorplan("u280", (2, 3))),
        &["instance name `q_0_fifo`"],
    );

    let top = &flat.tasks["top"];
    assert!(top.fifos.contains_key("q[0]_top"));
    let private = "__tapa_fifo_1_q_0_top";
    assert!(top.fifos.contains_key(private));
    assert_eq!(
        top.tasks["consumer"][0].args["receive"].name(),
        Some(private)
    );
    assert_eq!(top.tasks["producer"][0].args["send"].name(), Some(private));
}

/// A custom frame producer can address a wider memory than the default
/// computed from the frame length. Its port sets the local address wire.
#[test]
fn frame_channel_resolves_the_producer_address_parameter() {
    // Ordinary FIFOs can have the same stems as a channel's token
    // interface and the copy stream required only on a crossing.
    let word = token("float", 32);
    let channels = [
        Channel("fifo_0", "out_data", "in_data", word),
        Channel("fifo_0_w_acquire", "token", "take", word),
        Channel("fifo_0_send", "peer", "drain", word),
    ];
    let mut state = fifo_state(16, "", &channels);
    let port = &mut state.design.tasks.get_mut("producer").unwrap().ports[0];
    port.cat = tapa_ir::ArgCategory::Oframes;
    port.frame = Some(4);
    let top = state.design.tasks.get_mut("top").unwrap();
    let producer = &mut top.tasks.get_mut("producer").unwrap()[0];
    producer.args.get_mut("out_data").unwrap().cat = tapa_ir::ArgCategory::Oframes;
    let rtl = format!(
        "module producer #(parameter ADDR_BITS = 13) (
        output wire [ADDR_BITS-1:0] out_data_buf_address0,
        output wire out_data_buf_we0,
        output wire [31:0] out_data_buf_d0,
        input wire [7:0] out_data_acquire_dout, {}, {}
    ); endmodule",
        stream_output("token", 32, WritePin::Wire),
        stream_output("peer", 32, WritePin::Wire)
    );
    replace_module(&mut state, &rtl);
    // The original and projected graphs can supply each other's
    // omitted frame declaration. Neither should lose the bank wires.
    let flat = flattened(state.clone());
    let expected = generate_manifest(&flat);
    for original in [true, false] {
        let mut edited = flat.clone();
        let graph = if original {
            &mut edited.design
        } else {
            &mut edited.flat_projection.as_mut().unwrap().flat
        };
        graph.tasks.get_mut("producer").unwrap().ports.remove(0);
        assert_eq!(expected.files(), generate_manifest(&edited).files());
    }
    // The source owns the usual write enable and token strobe. Both
    // queues would otherwise choose the same private token wires.
    let mut routed = state.clone();
    add_top_pin(
        &mut state,
        "input wire fifo_0_w_buf_we0, input wire fifo_0_w_acquire_read",
    );
    let manifest = generate_manifest(&state);
    rtl_file(&manifest, "top.v")
        .assert_contains(&[
            "frame_channel #(",
            ") fifo_0_fifo (",
            ".ADDR_WIDTH(13)",
            "wire [12:0] __tapa_q0_w_buf_address0;",
            "input wire fifo_0_w_buf_we0",
            ".out_data_buf_we0(__tapa_q0_w_buf_we0)",
            ".w_buf_we0(__tapa_q0_w_buf_we0)",
            ".w_acquire_dout(__tapa_q0_w_acquire_dout)",
            ".take_dout(__tapa_q2_dout)",
            ".if_dout(__tapa_q2_dout)",
            ".drain_read(__tapa_q1_read)",
        ])
        .assert_excludes(&[".w_buf_we0(fifo_0_w_buf_we0)"]);
    // A crossing adds a copy stream, with its own read strobe. Keep
    // the storage names used by the floorplan while moving that net.
    let plan = stream_plan(PipelineScheme::Single, Vec::new());
    let mut kernel = routed.clone();
    add_top_pin(&mut routed, "input wire fifo_0_send_read");
    let manifest = render_rtl(&routed, Some(&plan)).unwrap();
    rtl_file(&manifest, "top.v")
        .assert_contains(&[
            "input wire fifo_0_send_read",
            ") fifo_0_send (",
            ") fifo_0_fifo (",
            ".if_read(__tapa_q0_send_read)",
            "assign __tapa_q0_send_read = ",
            ") fifo_0_send_fifo (",
            ".drain_read(__tapa_q1_read)",
            ".if_read(__tapa_q1_read)",
        ])
        .assert_excludes(&[".if_read(fifo_0_send_read)"]);
    // A top-level HLS stream can have the same issue even when the
    // synthesis header spells the public pins with an extra _s.
    let mut port = kernel.design.tasks["consumer"].ports[2].clone();
    port.name = "fifo_0_send".into();
    let top = kernel.design.tasks.get_mut("top").unwrap();
    top.ports.push(port);
    top.tasks.get_mut("producer").unwrap()[0]
        .args
        .remove("peer");
    let peer = top.fifos.get_mut("fifo_0_send").unwrap();
    peer.depth = None;
    peer.produced_by = None;
    add_top_pin(&mut kernel, &stream_input("fifo_0_send_s", 32));
    let manifest = render_rtl(&kernel, Some(&plan)).unwrap();
    rtl_file(&manifest, "top.v")
        .assert_contains(&[
            ") fifo_0_send (",
            ".if_read(__tapa_q0_send_read)",
            ".drain_read(fifo_0_send_s_read)",
        ])
        .assert_excludes(&[".drain_read(__tapa_q0_send_read)"]);
}

#[test]
fn test_generate_rtl_with_fifo() {
    let manifest = generate_manifest(&stream_state(16));
    let top_v = rtl_file(&manifest, "top.v");

    top_v.assert_contains(&[
        "fifo_0_fifo",
        "wire [31:0] __tapa_q0_dout;",
        "wire [31:0] __tapa_q0_din;",
    ]);

    // Direct callers can bypass JSON validation. Omitting the consumer
    // used to leave undeclared, implicitly one-bit wires in the parent.
    let mut missing = stream_state(16);
    let top = missing.design.tasks.get_mut("top").unwrap();
    top.fifos.get_mut("fifo_0").unwrap().consumed_by = None;
    reject(
        &missing,
        None,
        &["tasks.top.fifos.fifo_0.consumed_by", "consumer[0].in_data"],
    );
}

#[test]
fn retained_input_does_not_share_the_routed_fifo_write_strobe() {
    let mut state = stream_state(16);
    let plan = stream_plan(PipelineScheme::Single, Vec::new());
    add_top_pin(&mut state, "input wire fifo_0_write");
    let manifest = render_rtl(&state, Some(&plan)).unwrap();
    rtl_file(&manifest, "top.v")
        .assert_contains(&[
            "input wire fifo_0_write",
            "tapa_hs_pipeline #(",
            ") fifo_0_fifo (",
            ".out_data_write(__tapa_q0_write)",
            ".if_write(__tapa_q0_write)",
            ".in_data_read(__tapa_q0_read)",
            ".if_read(__tapa_q0_read)",
        ])
        .assert_excludes(&[".if_write(fifo_0_write)"]);
}

#[test]
fn child_scalar_and_indexed_fifo_strobe_use_separate_wires() {
    let channel = Channel("consumer[0]_", "out", "data", token("int", 32));
    let mut state = fifo_state(2, "", &[channel]);
    let rtl = module_src("consumer", &[&stream_input("data", 32), "input wire write"]);
    replace_module(&mut state, &rtl);
    let top = state.design.tasks.get_mut("top").unwrap();
    let consumer = &mut top.tasks.get_mut("consumer").unwrap()[0];
    consumer.args.insert(
        "write".into(),
        tapa_ir::Arg {
            cat: tapa_ir::ArgCategory::Scalar,
            arg: tapa_ir::ArgSource::Literal(tapa_ir::WireValue { width: 1, value: 0 }),
        },
    );
    let manifest = generate_manifest(&state);
    rtl_file(&manifest, "top.v")
        .assert_contains(&[".if_write(__tapa_q0_write)", ".write(__tapa_i0_write_arg)"])
        .assert_excludes(&[".write(__tapa_q0_write)"]);
}

#[test]
fn test_generate_rtl_floorplan_crossing_becomes_head_body_tail_pipeline() {
    let top_v = generate_floorplanned_stream_pipeline(PipelineScheme::Double, vec![(0, 0), (0, 1)]);

    top_v.assert_contains(&["tapa_hs_pipeline", "fifo_0_fifo", ".BODY_LEVEL(2)"]);
    // The original DEPTH (16) is passed; the primitive grows Tail storage.
    top_v.assert_contains(&[".DEPTH(16)"]);
}

#[test]
fn test_generate_rtl_adjacent_single_crossing_keeps_head_and_tail() {
    let top_v = generate_floorplanned_stream_pipeline(PipelineScheme::Single, Vec::new());

    top_v
        .assert_contains(&["tapa_hs_pipeline", ".BODY_LEVEL(0)"])
        .assert_excludes(&["relay_station"]);
}

/// One Body-free crossing needs six entries beyond the logical depth.
/// Ambiguous routes and tail overflow must fail before RTL mutation.
#[test]
fn floorplanned_stream_checks_routes_and_tail_capacity() {
    let state = stream_state(16);
    let crossing = stream_plan(PipelineScheme::Single, Vec::new());
    let mut unknown = crossing.clone();
    unknown.routes[0].channel = RoutedChannel::Stream {
        fifo: "missing".into(),
    };
    reject(
        &state,
        Some(&unknown),
        &["unknown internal FIFO", "missing"],
    );
    let mut duplicate = crossing.clone();
    duplicate.routes.push(duplicate.routes[0].clone());
    let mut outside = crossing.clone();
    outside.routes[0].reg_regions.push((1, 1));
    let mut local = crossing.clone();
    local.routes[0].route[1] = (0, 0);
    let mut reversed = crossing.clone();
    reversed
        .regions
        .insert("producer_0".into(), tapa_ir::Coor::slot(0, 0));
    reversed
        .regions
        .insert("consumer_0".into(), tapa_ir::Coor::slot(0, 1));
    reversed.routes[0].route.reverse();
    let mut missing = reversed.clone();
    missing.routes.clear();
    let mut overlap = missing.clone();
    overlap
        .regions
        .insert("producer_0".into(), tapa_ir::Coor::span(0, 0, 0, 1));
    let rtl = render_rtl(&state, Some(&overlap)).expect("both ends can occupy slot (0, 1)");
    rtl.files()["rtl/top.v"].assert_contains(&["fifo_almost_full"]);
    // Only the consumer has a control pipeline. The producer must
    // share the global slot even though its rectangle covers both.
    let mut remote = control_floorplan(
        [(0, 0), (1, 0)],
        PipelineScheme::Single,
        &[("consumer_0", true)],
    );
    remote
        .regions
        .insert("producer_0".into(), tapa_ir::Coor::span(0, 0, 1, 0));
    reject(&state, Some(&remote), &["fifo_0", "missing its route"]);
    // A crossing pins the producer to (0, 0), even in a wider region.
    // An unplaced consumer still permits a sparse plan.
    let word = token("int", 32);
    let channels = [
        Channel("fifo_0", "a", "a", word),
        Channel("fifo_1", "b", "b", word),
    ];
    let pair = fifo_state(2, "", &channels);
    let mut pinned = overlap;
    pinned.routes = crossing.routes.clone();
    reject(&pair, Some(&pinned), &["fifo_1", "missing its route"]);
    let sink = pinned.regions.remove("consumer_0").unwrap();
    render_rtl(&pair, Some(&pinned)).unwrap();
    pinned
        .regions
        .insert(tapa_ir::global_controller_instance_name().into(), sink);
    reject(
        &pair,
        Some(&pinned),
        &["producer_0", "missing its Launch route"],
    );

    let overflow = stream_state(u32::MAX);
    for (invalid, plan, reason) in [
        (&overflow, &crossing, "Tail depth overflows u32"),
        (&state, &duplicate, "more than one route"),
        (
            &state,
            &outside,
            "Body region `SLOT_X1Y1` is not on its route",
        ),
        (&state, &local, "co-located endpoints"),
        (&state, &reversed, "conflicts with producer placement"),
        (&state, &missing, "missing its route"),
    ] {
        reject(invalid, Some(plan), &["fifo_0", reason]);
    }
}

fn generate_floorplanned_stream_pipeline(
    scheme: PipelineScheme,
    reg_regions: Vec<tapa_ir::floorplan::Slot>,
) -> String {
    let plan = stream_plan(scheme, reg_regions);
    let state = stream_state(16);
    let manifest = render_rtl(&state, Some(&plan)).unwrap();
    manifest.files()["rtl/top.v"].to_owned()
}

fn stream_plan(
    scheme: PipelineScheme,
    reg_regions: Vec<tapa_ir::floorplan::Slot>,
) -> FloorplanResult {
    FloorplanResult {
        routes: vec![PipelineRoute {
            channel: RoutedChannel::Stream {
                fifo: "fifo_0".to_string(),
            },
            route: vec![(0, 0), (0, 1)],
            scheme,
            reg_regions,
        }],
        ..empty_floorplan("u280", (2, 3))
    }
}

fn distributed_control_state() -> (TopologyWithRtl, FloorplanResult) {
    use tapa_ir::{local_controller_instance_name, Coor};

    let count = port("scalar", "count", "uint32_t", 17);
    let n = port("scalar", "n", "uint32_t", 17);
    let [mut top, worker] = bound_tasks("worker", [n], [(count, "n")], 1);
    top.1["tasks"]["worker"][0]["name"] = "worker#0".into();
    top.1["tasks"]["daemon"] = json!([{"name": "daemon#0", "step": -1, "args": {}}]);
    let graph = hls([top, worker, plain("daemon", "lower")]);
    // A detached child still accepts start through an ordinary ap_ctrl_hs.
    let state = prepare(
        graph,
        &[
            &module_src("top", &[HANDSHAKE, "input wire [16:0] n"]),
            &module_src("worker", &[HANDSHAKE, "input wire [16:0] count"]),
            &module_src("daemon", &[HANDSHAKE]),
        ],
    );

    let mut plan = control_floorplan(
        [(0, 0), (1, 0)],
        PipelineScheme::Double,
        &[("worker#0", true)],
    );
    // The return path takes one more register than Launch and Reset.
    plan.routes
        .last_mut()
        .unwrap()
        .reg_regions
        .insert(0, (1, 0));
    let central = Coor::slot(0, 0);
    plan.regions.extend([
        ("daemon#0".into(), central),
        (local_controller_instance_name("daemon#0"), central),
    ]);
    (state, plan)
}

fn lint_distributed_top(state: &TopologyWithRtl, top: &str) {
    if !common::verilator::available() {
        eprintln!(
            "skipping generated distributed-top lint: verilator not found via VERILATOR_BIN \
             or PATH"
        );
        return;
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let mut command = common::verilator::command();
    command.current_dir(dir.path()).args([
        "--lint-only",
        "--top-module",
        "top",
        "-Wno-UNUSEDSIGNAL",
        "-Wno-fatal",
    ]);
    let control = tapa_codegen::support_assets::FILES["rtl/tapa_control.v"];
    for (file, source) in [
        ("tapa_control.v", control.as_bytes()),
        ("worker.v", state.module_map["worker"].source().as_bytes()),
        ("daemon.v", state.module_map["daemon"].source().as_bytes()),
        ("top.v", top.as_bytes()),
    ] {
        std::fs::write(dir.path().join(file), source).expect("write lint input");
        command.arg(file);
    }
    let lint = command.output().expect("spawn verilator");
    assert!(
        lint.status.success(),
        "generated distributed top failed Verilator lint:\n{}\n{}",
        String::from_utf8_lossy(&lint.stdout),
        String::from_utf8_lossy(&lint.stderr),
    );
}

#[test]
fn test_generate_rtl_distributes_floorplanned_control() {
    let (state, plan) = distributed_control_state();
    // One slot can be written as either a bare slot or a rectangle. The
    // local controller and its task must compare equal across spellings.
    let mut plan = serde_json::to_value(plan).unwrap();
    plan["regions"]["worker#0"] = "SLOT_X1Y0".into();
    let plan = serde_json::from_value(plan).unwrap();
    let manifest = render_rtl(&state, Some(&plan)).unwrap();
    let top = rtl_file(&manifest, "top.v");

    assert!(
        !manifest.files().contains_key("rtl/top_fsm.v"),
        "distributed control must replace the monolithic FSM module"
    );
    top.assert_contains(&[
        "__tapa_global_controller",
        "__tapa_local_controller_worker_0",
        "__tapa_local_controller_daemon_0",
        "__tapa_control_worker_0_launch",
        "__tapa_control_worker_0_reset",
        "__tapa_control_worker_0_completion",
    ]);
    assert_eq!(top.matches("tapa_control_pipeline #(").count(), 3, "{top}");
    top.assert_contains(&[
        ".WIDTH(19)",
        "wire [16:0] __tapa_ctl_worker_0__field0;",
        "assign __tapa_ctl_worker_0__field0 = n;",
        ".in_data({__tapa_ctl_worker_0__field0, __tapa_ctl_release, __tapa_ctl_start})",
        ".out_data({__tapa_i1_count_arg, __tapa_ctl_worker_0__release, \
            __tapa_ctl_worker_0__start})",
        ".FLUSH_CYCLES(7)",
        "assign ap_rst = !__tapa_ctl_fabric_reset_n",
        ".fabric_reset_n(__tapa_ctl_fabric_reset_n)",
        "(* max_fanout = 256 *) wire ap_rst;",
        ".ap_rst_n(__tapa_ctl_worker_0__reset_n)",
        ".launch_start(__tapa_ctl_worker_0__start)",
        ".launch_release(__tapa_ctl_worker_0__release)",
        ".AUTORUN(1)",
        ".reset_n(ap_rst_n)",
        ".launch_start(__tapa_ctl_start)",
        ".child_ready(__tapa_i0_ap_ready)",
        ".ap_ready(__tapa_i0_ap_ready)",
    ])
    .assert_excludes(&[
        "__tapa_control_daemon_0_completion",
        "__tapa_ctl_daemon_0__",
        ".ap_done(__tapa_i0_ap_done)",
    ]);
    lint_distributed_top(&state, top);
}

/// Change the physical HLS interface of an existing task in a prepared fixture.
fn replace_module(state: &mut TopologyWithRtl, source: &str) {
    let module = parse_module(source);
    let slot = state.module_map.get_mut(&module.name).unwrap();
    *slot = module.into();
}

fn add_top_pin(state: &mut TopologyWithRtl, pin: &str) {
    let pins = parse_module(&format!("module top({pin}); endmodule"));
    std::sync::Arc::make_mut(state.module_map.get_mut("top").unwrap())
        .ports
        .extend(pins.ports);
}

#[test]
fn the_routed_reset_is_derived_from_the_instance_name() {
    // A retained input owns the usual worker reset spelling. The routed
    // reset must stay private. The co-located daemon uses the parent reset.
    let (mut state, plan) = distributed_control_state();
    add_top_pin(&mut state, "input __tapa_ctl_worker_0__reset_n");
    let manifest = render_rtl(&state, Some(&plan)).unwrap();
    let top = rtl_file(&manifest, "top.v");
    top.assert_contains(&[
        "input wire __tapa_ctl_worker_0__reset_n",
        ".ap_rst_n(__tapa__ctl_worker_0__reset_n)",
        "daemon daemon_0 (\n  .ap_clk(ap_clk),\n  .ap_rst_n(ap_rst_n)",
        "__tapa_control_worker_0_reset (",
    ])
    .assert_excludes(&[".ap_rst_n(__tapa_ctl_worker_0__reset_n)"]);
    lint_distributed_top(&state, top);
}

/// The second pipeline name ends in the first child's local completion.
#[test]
fn routed_completion_keeps_the_physical_pipeline_name() {
    let graph = child_design(json!([
        {"name":"worker","args":{}}, {"name":"worker__local","args":{}}
    ]));
    let state = prepare(
        graph,
        &[
            &module_src("top", &[HANDSHAKE]),
            &module_src("child", &[HANDSHAKE]),
        ],
    );
    let plan = control_floorplan(
        [(0, 0), (1, 0)],
        PipelineScheme::Single,
        &[("worker", true), ("worker__local", true)],
    );
    rtl_file(&render_rtl(&state, Some(&plan)).unwrap(), "top.v").assert_contains(&[
        ") __tapa_control_worker__local_completion (",
        ".completion(__tapa_ctl_worker__local_completion)",
    ]);
}

/// Start each malformed placement from the same valid HLS interfaces.
#[track_caller]
fn reject_plan(
    state: &TopologyWithRtl,
    valid: &FloorplanResult,
    expected: &str,
    change: impl FnOnce(&mut FloorplanResult),
) {
    let mut plan = valid.clone();
    change(&mut plan);
    reject(state, Some(&plan), &[expected]);
}

#[test]
fn test_generate_rtl_rejects_malformed_control_without_mutation() {
    // Empty original uppers have no planned control vertex. An original
    // invocation of an empty upper still owns a scope, even with no leaves.
    for (groups, has_scope) in [
        (json!({}), false),
        (json!({"empty": []}), false),
        (json!({"empty": [{"args": {}}]}), true),
    ] {
        let source = hls([
            task("top", "upper", |top| top["tasks"] = groups),
            plain("empty", "upper"),
        ]);
        let state = flattened(prepare(source, &[&module_src("top", &[HANDSHAKE])]));
        let plan = empty_floorplan("u280", (2, 1));
        if has_scope {
            reject(
                &state,
                Some(&plan),
                &["missing global controller placement"],
            );
        } else {
            let manifest = render_rtl(&state, Some(&plan))
                .expect("empty source top has no distributed controller to place");
            assert!(manifest.files().contains_key("rtl/top_fsm.v"));
        }
    }

    // Matching RTL widths cannot turn a stream declaration into a scalar.
    let (valid, plan) = distributed_control_state();
    let mut stream = valid.clone();
    stream.design.tasks.get_mut("worker").unwrap().ports[0].cat = tapa_ir::ArgCategory::Istream;
    let mismatch = "a `scalar` argument cannot bind the `istream` port `worker.count`";
    reject(&stream, Some(&plan), &[mismatch]);
    reject(&stream, None, &[mismatch]);

    let mut missing = valid.clone();
    // Preparing a custom RTL shell before this failure must leave no header behind.
    missing.design.tasks.get_mut("worker").unwrap().synth = tapa_ir::SynthTarget::Ignore;
    missing.module_map.remove("worker");
    let mut incomplete = plan.clone();
    incomplete.routes.remove(1);
    reject(&missing, Some(&incomplete), &["missing its Reset route"]);

    reject_plan(&valid, &plan, "more than one Launch route", |plan| {
        plan.routes.push(plan.routes[0].clone());
    });
    reject_plan(&valid, &plan, "inconsistent direction", |plan| {
        plan.routes[0].route.reverse();
    });
    // Equal latencies and endpoints do not imply equal register placement.
    reject_plan(
        &valid,
        &plan,
        "Launch and Reset routes must be identical",
        |plan| {
            plan.routes[1].reg_regions[0] = (1, 0);
        },
    );
    reject_plan(
        &valid,
        &plan,
        "unexpected control_s_axi_U placement",
        |plan| {
            plan.regions
                .insert("control_s_axi_U".into(), tapa_ir::Coor::slot(0, 0));
        },
    );

    let mut missing_s_axi = valid;
    let header = module_src(
        "top",
        &[
            HANDSHAKE,
            "input wire s_axi_control_AWVALID",
            "input wire [16:0] n",
        ],
    );
    replace_module(&mut missing_s_axi, &header);
    reject(
        &missing_s_axi,
        Some(&plan),
        &["missing placement 'control_s_axi_U'"],
    );
}

#[test]
fn test_generate_rtl_rejects_control_scalar_width_mismatch_without_mutation() {
    for msb in ["15", "COUNT_WIDTH - 1"] {
        let (mut state, plan) = distributed_control_state();
        let rtl = format!(
            "module worker #(parameter COUNT_WIDTH = 16) (\n\
             input wire ap_clk, input wire ap_rst_n, input wire ap_start,\n\
             output wire ap_done, output wire ap_idle, output wire ap_ready,\n\
             input wire [{msb}:0] count\n\
             );\nendmodule"
        );
        replace_module(&mut state, &rtl);
        reject(
            &state,
            Some(&plan),
            &["scalar width mismatch for `worker.count`: topology is 17 bits but RTL is 16 bits"],
        );
    }
}

/// The global controller and HBM occupy slot 1. The child and its local
/// controller occupy slot 0. Data routes precede control routes.
fn memory_floorplan(
    instance: &str,
    routes: impl IntoIterator<Item = PipelineRoute>,
) -> FloorplanResult {
    let mut plan = control_floorplan(
        [(1, 0), (0, 0)],
        PipelineScheme::Single,
        &[(instance, true)],
    );
    plan.routes.splice(0..0, routes);
    plan
}

#[test]
fn test_generate_rtl_control_launch_packs_direct_mmap_offset() {
    let state = direct_axi_state();
    let plan = memory_floorplan("reader#0", direct_axi_routes());

    let manifest = render_rtl(&state, Some(&plan)).unwrap();
    let top = rtl_file(&manifest, "top.v");
    top.assert_contains(&[
        ".WIDTH(66)",
        "assign __tapa_ctl_reader_0__field0 = mem_offset_r;",
        ".in_data({__tapa_ctl_reader_0__field0, __tapa_ctl_release, __tapa_ctl_start})",
        ".out_data({__tapa_i0_data_offset, __tapa_ctl_reader_0__release, \
            __tapa_ctl_reader_0__start})",
        ".FLUSH_CYCLES(8)",
    ]);
}

fn direct_axi_endpoint() -> AxiEndpoint {
    AxiEndpoint {
        instance: "reader#0".to_string(),
        port: "data".to_string(),
        top_port: "mem".to_string(),
    }
}

/// An HLS child in slot 0 talks to HBM in slot 1.
fn axi_route(
    endpoint: &AxiEndpoint,
    channel: AxiChannel,
    scheme: PipelineScheme,
    registers: usize,
) -> PipelineRoute {
    use tapa_ir::MemoryBank;
    let route = match channel {
        AxiChannel::ReadAddress | AxiChannel::WriteAddress | AxiChannel::WriteData => {
            vec![(0, 0), (1, 0)]
        }
        AxiChannel::ReadData | AxiChannel::WriteResponse => vec![(1, 0), (0, 0)],
    };
    PipelineRoute {
        channel: RoutedChannel::Axi {
            endpoint: endpoint.clone(),
            bank: MemoryBank::Hbm { index: 0 },
            channel,
        },
        route,
        scheme,
        reg_regions: vec![(0, 0); registers],
    }
}

fn direct_axi_routes() -> Vec<PipelineRoute> {
    let endpoint = direct_axi_endpoint();
    [
        AxiChannel::ReadAddress,
        AxiChannel::ReadData,
        AxiChannel::WriteAddress,
        AxiChannel::WriteData,
        AxiChannel::WriteResponse,
    ]
    .into_iter()
    .enumerate()
    .map(|(index, channel)| axi_route(&endpoint, channel, PipelineScheme::Double, index))
    .collect()
}

fn compact_axi_module(name: &str, bus: &str, data_width: u32, offset_ports: &str) -> String {
    module_src(
        name,
        &[
            HANDSHAKE,
            &format!("input wire [63:0] {offset_ports}"),
            &compact_axi_declarations(bus, data_width, "2").join(",\n  "),
        ],
    )
}

fn reader_module(bus_width: u32) -> String {
    compact_axi_module("reader", "data", bus_width, "data_offset")
}

fn direct_axi_state() -> TopologyWithRtl {
    direct_axi_state_with(32, &reader_module(32))
}

/// HLS may give `reader` a bus wider than the elements of its mmap.
fn direct_axi_state_with(element_width: u32, reader_src: &str) -> TopologyWithRtl {
    let port = |name| typed_mmap_port(name, "int*", element_width);
    let [mut top, reader] = memory_tasks("reader", port("mem"), port("data"), 1);
    top.1["tasks"]["reader"][0]["name"] = "reader#0".into();
    prepare(
        hls([top, reader]),
        &[
            &module_src("top", &[HANDSHAKE, "input wire [63:0] mem_offset_r"]),
            reader_src,
        ],
    )
}

fn direct_axi_plan(routes: Vec<PipelineRoute>) -> FloorplanResult {
    use std::collections::BTreeMap;
    FloorplanResult {
        regions: BTreeMap::from([(direct_axi_endpoint().instance, tapa_ir::Coor::slot(0, 0))]),
        routes,
        ..empty_floorplan("u280", (2, 1))
    }
}

/// Each enabled channel has one pipeline. Both address channels need
/// one driver per optional output, even when only reads are routed.
#[track_caller]
fn check_axi_pipelines(top: &str, bus: &str, enabled: &[&str]) {
    let pipelines = top.matches("tapa_hs_pipeline #(").count();
    assert_eq!(pipelines, enabled.len(), "{top}");
    assert_eq!(top.matches(".DEPTH(2)").count(), pipelines, "{top}");
    for channel in ["ar", "r", "aw", "w", "b"] {
        let name = format!("__tapa_axi_{bus}_{channel}");
        let expected = usize::from(enabled.contains(&channel));
        assert_eq!(top.matches(&name).count(), expected, "{name}\n{top}");
    }
    for channel in ["AW", "AR"] {
        for (signal, value) in [
            ("LOCK", "1'b0"),
            ("CACHE", "4'b0011"),
            ("PROT", "3'b000"),
            ("QOS", "4'b0000"),
        ] {
            let assign = format!("assign m_axi_{bus}_{channel}{signal} =");
            assert_eq!(top.matches(&assign).count(), 1, "{assign}\n{top}");
            top.assert_contains(&[&format!("{assign} {value};")]);
        }
    }
}

#[test]
fn test_generate_rtl_floorplanned_direct_axi_pipelines_all_five_channels() {
    // Two-bit write IDs use the low bits of the three-bit fabric.
    let child = reader_module(32)
        .replace("[2:0] m_axi_data_AWID", "[1:0] m_axi_data_AWID")
        .replace("[2:0] m_axi_data_BID", "[1:0] m_axi_data_BID");
    let state = direct_axi_state_with(32, &child);
    let plan = direct_axi_plan(direct_axi_routes());
    let manifest = render_rtl(&state, Some(&plan)).unwrap();
    let top_v = rtl_file(&manifest, "top.v");

    check_axi_pipelines(top_v, "mem", &["ar", "r", "aw", "w", "b"]);
    for body_level in 0..5 {
        top_v.assert_contains(&[&format!(".BODY_LEVEL({body_level})")]);
    }
    top_v.assert_contains(&[
        ".m_axi_data_ARADDR(__tapa_bus_pipe_mem_child_ARADDR)",
        ".if_full_n(__tapa_bus_pipe_mem_child_ARREADY)",
        ".if_write(__tapa_bus_pipe_mem_child_ARVALID)",
        ".if_empty_n(m_axi_mem_ARVALID)",
        ".if_read(m_axi_mem_ARREADY)",
        ".if_full_n(m_axi_mem_RREADY)",
        ".if_write(m_axi_mem_RVALID)",
        ".if_empty_n(__tapa_bus_pipe_mem_child_RVALID)",
        ".if_read(__tapa_bus_pipe_mem_child_RREADY)",
        ".if_din({__tapa_bus_pipe_mem_child_ARADDR, __tapa_bus_pipe_mem_child_ARBURST, \
            __tapa_bus_pipe_mem_child_ARID, __tapa_bus_pipe_mem_child_ARLEN, \
            __tapa_bus_pipe_mem_child_ARSIZE})",
        "output wire [2:0] m_axi_mem_ARID",
        ".m_axi_data_AWID(__tapa_bus_pipe_mem_child_AWID[1:0])",
        ".m_axi_data_BID(__tapa_bus_pipe_mem_child_BID[1:0])",
        "assign __tapa_bus_pipe_mem_child_AWID[2:2] = 1'd0;",
    ]);
}

/// HLS gives an mmap of 96-bit elements a 128-bit M-AXI bus, as AXI moves a
/// power of two bytes a beat. The top's port is that bus: one as wide as the
/// element cut off the leaf's upper data bits, and a platform rejects it
/// ("Unsupported AXI-MM data width: 96").
#[test]
fn test_generate_rtl_m_axi_port_takes_the_leafs_bus_width() {
    let reader = reader_module(128);
    for child in [
        reader.replace("[127:0]", "[128 - 1:0]"),
        reader.replace("[127:0]", "[(1_28 /* bus */ - 1):0]"),
        reader.replace("[127:0]", "[2*64-1:0]"),
        reader.replace("[127:0]", "[$clog2(9'b1_0000_0000)*16-1:0]"),
        reader,
    ] {
        let state = direct_axi_state_with(96, &child);
        let manifest = generate_manifest(&state);
        rtl_file(&manifest, "top.v")
            .assert_contains(&[
                "input wire [127:0] m_axi_mem_RDATA",
                "output wire [127:0] m_axi_mem_WDATA",
                "output wire [15:0] m_axi_mem_WSTRB",
            ])
            .assert_excludes(&["[95:0]"]);
    }

    // A retained upper task can have a host address and no active child.
    let port = |name| typed_mmap_port(name, "Triple*", 96);
    let mid = memory_parent("mid", port("data"), &[]);
    let top = memory_parent("top", port("mem"), &[("mid", "data")]);
    let shell = module_src("mid", &["input [63:0] data_offset"]);
    let rtl = run_manifest(hls([top, mid]), &[&shell]);
    rtl_file(&rtl, "mid.v").assert_contains(&["input wire [127:0] m_axi_data_RDATA"]);
    rtl_file(&rtl, "top.v").assert_contains(&["output wire [15:0] m_axi_mem_WSTRB"]);

    // The direct catalog and ordinary wiring must agree on declared pins.
    for (pin, replacement, expected) in [
        (
            "input wire m_axi_data_ARREADY",
            "output wire m_axi_data_ARREADY",
            &["m_axi_data_ARREADY", "expected Input"][..],
        ),
        (
            "input wire [63:0] data_offset",
            "output wire [63:0] data_offset",
            &["data_offset", "Output", "Input"],
        ),
        (
            "[63:0] data_offset",
            "[31:0] data_offset",
            &["data_offset", "width at least 64"],
        ),
        (
            "[63:0] m_axi_data_AWADDR",
            "[31:0] m_axi_data_AWADDR",
            &["m_axi_data_AWADDR", "expected 64"],
        ),
        (
            "[2:0] m_axi_data_ARID",
            "[UNKNOWN-1:0] m_axi_data_ARID",
            &["cannot resolve ID width", "m_axi_data_ARID"],
        ),
        (
            "[2:0] m_axi_data_RID",
            "[1:0] m_axi_data_RID",
            &["conflicting ID widths", "m_axi_data_RID"],
        ),
        (
            "[127:0] m_axi_data_WDATA",
            "[$bits(int)*4-1:0] m_axi_data_WDATA",
            &["cannot resolve", "m_axi_data_WDATA"],
        ),
        (
            "[127:0] m_axi_data_WDATA",
            "[63:0] m_axi_data_WDATA",
            &[
                "conflicting data widths",
                "m_axi_data_WDATA",
                "64 bits",
                "128",
            ],
        ),
        (
            "[15:0] m_axi_data_WSTRB",
            "[7:0] m_axi_data_WSTRB",
            &["m_axi_data_WSTRB", "16 bits"],
        ),
    ] {
        let child = reader_module(128).replace(pin, replacement);
        let state = direct_axi_state_with(96, &child);
        state
            .interfaces()
            .direct_mmap_interfaces("top")
            .unwrap_err()
            .to_string()
            .assert_contains(expected);
        for plan in [None, Some(direct_axi_plan(Vec::new()))] {
            reject(&state, plan.as_ref(), expected);
        }
    }
}

/// An existing upper HLS pin may only provide the generated interface
/// when its direction and resolved physical width match the leaf bus.
#[test]
fn generated_axi_rejects_conflicting_upper_ports() {
    for declaration in [
        "input [127:0]",
        "output [63:0]",
        "output [4294967295:0]",
        "output [$bits(longint)-1:0]",
    ] {
        let child = reader_module(128);
        let mut state = direct_axi_state_with(96, &child);
        add_top_pin(&mut state, &format!("{declaration} m_axi_mem_WDATA"));
        reject(
            &state,
            None,
            &["module `top`", "output wire [127:0] m_axi_mem_WDATA"],
        );
    }

    // A type-compatible input can provide the bus pin until a separate
    // scalar argument claims that very same input.
    let mut state = direct_axi_state();
    let pin = "m_axi_mem_RDATA";
    add_top_pin(&mut state, &format!("input [31:0] {pin}"));
    generate_manifest(&state);
    let top = state.design.tasks.get_mut("top").unwrap();
    top.ports
        .push(serde_json::from_value(int_scalar(pin)).unwrap());
    reject(&state, None, &["duplicate port name", pin]);
}

#[test]
fn test_generate_rtl_co_located_direct_axi_preserves_original_wiring() {
    let state = direct_axi_state();
    let without_manifest = generate_manifest(&state);
    let plan = direct_axi_plan(Vec::new());
    let co_located_manifest = render_rtl(&state, Some(&plan)).unwrap();

    assert_eq!(
        rtl_file(&without_manifest, "top.v"),
        rtl_file(&co_located_manifest, "top.v"),
        "a co-located endpoint must preserve the direct RTL byte-for-byte"
    );
}

#[test]
fn test_generate_rtl_rejects_incomplete_or_inconsistent_direct_axi_routes() {
    let valid = direct_axi_state();
    let plan = direct_axi_plan(direct_axi_routes());
    reject_plan(&valid, &plan, "partial AXI route set", |plan| {
        plan.routes.pop();
    });
    reject_plan(&valid, &plan, "more than one ReadAddress route", |plan| {
        plan.routes.push(plan.routes[0].clone());
    });
    reject_plan(&valid, &plan, "unknown direct M-AXI endpoint", |plan| {
        let RoutedChannel::Axi { endpoint, .. } = &mut plan.routes[0].channel else {
            panic!("expected an AXI channel");
        };
        endpoint.top_port = "other".into();
    });
    reject_plan(
        &valid,
        &plan,
        "Body region `SLOT_X1Y1` is not on its route",
        |plan| {
            plan.grid = (2, 2);
            plan.routes[0].reg_regions.push((1, 1));
        },
    );
    reject_plan(&valid, &plan, "route must start at child slot", |plan| {
        plan.routes[0].route.reverse();
    });
}

#[test]
fn test_generate_rtl_does_not_reemit_lower_modules() {
    let prog = child_design(json!([{"args": {}}]));
    let manifest = run_manifest(
        prog,
        &[
            "module child(\n  input wire ap_clk,\n  output wire ap_done\n);\n\
                 reg ap_done;\n\
                 always @(*) begin ap_done = 1'b1; end\n\
                 endmodule",
        ],
    );

    assert!(
        !manifest.files().contains_key("rtl/child.v"),
        "lower HLS modules are copied from the original files; re-emitting \
         them drops legal port-reg redeclarations"
    );
}

#[test]
fn test_generate_rtl_fifo_width_uses_bound_producer_port() {
    let channels = [
        Channel("small_fifo", "small", "small_in", token("uint8_t", 8)),
        Channel("wide_fifo", "wide", "wide_in", token("uint32_t", 32)),
    ];
    let mut state = fifo_state(2, "_s", &channels);
    let manifest = generate_manifest(&state);
    rtl_file(&manifest, "top.v").assert_contains(&[
        "small_fifo_fifo",
        ".DATA_WIDTH(9)",
        "wire [8:0] __tapa_q0_dout;",
        "wire [8:0] __tapa_q0_din;",
        "wide_fifo_fifo",
        ".DATA_WIDTH(33)",
        "wire [32:0] __tapa_q1_dout;",
        "wire [32:0] __tapa_q1_din;",
    ]);
    // Matching RTL pins can hide conflicting logical widths.
    state.design.tasks.get_mut("consumer").unwrap().ports[1].width = 64;
    let conflict = "every endpoint of a stream has one element width";
    reject(&state, None, &["wide_fifo", "32-bit", "64-bit", conflict]);
    assert!(tapa_ir::flatten(&state.design)
        .unwrap_err()
        .to_string()
        .contains(conflict));
}

// Multi-thread mmap: two children sharing an mmap arg

#[test]
fn test_generate_rtl_multithread_mmap() {
    let top = memory_parent("top", mmap_port("mem"), &[("worker", "data"); 2]);
    let worker = mmap_leaf("worker", "data");
    let manifest = run_manifest(hls([top, worker]), &[]);

    rtl_file(&manifest, "top.v").assert_contains(&[
        "axi_crossbar #(",
        ".S_COUNT(2)",
        ".M_COUNT(1)",
        ".s_axi_araddr({__tapa_bus_slave_mem_s1_ARADDR, __tapa_bus_slave_mem_s0_ARADDR})",
    ]);
    assert!(manifest.files().contains_key("rtl/axi_crossbar.v"));
    assert!(!manifest
        .design_files()
        .any(|(path, _)| path == "rtl/axi_crossbar_2x1.v"));
}

#[test]
fn crossbar_slaves_keep_public_memories_and_pins_separate() {
    let top = task("top", "upper", |t| {
        t["ports"] = json!([
            mmap_port("mem"),
            mmap_port("mem_s0"),
            mmap_port("mem_s0_tapa"),
            port("scalar", "m_axi_mem_s1_ARADDR", "uint64_t", 64)
        ]);
        let calls = ["mem", "mem", "mem_s0", "mem_s0_tapa"];
        t["tasks"]["reader"] = json!(calls.map(|arg| json!({"args": {"data": mmap_arg(arg)}})));
    });
    let prog = hls([top, mmap_leaf("reader", "data")]);
    let header = module_src(
        "top",
        &[
            HANDSHAKE,
            "input wire [63:0] mem_offset, mem_s0_offset, mem_s0_tapa_offset, m_axi_mem_s1_ARADDR",
        ],
    );
    let mut state = prepare(prog, &[&header, &reader_module(32)]);
    let manifest = generate_manifest(&state);
    let top = rtl_file(&manifest, "top.v");
    // The child signatures alone imply the same public masters.
    state.design.tasks.get_mut("top").unwrap().ports.clear();
    let sparse = generate_manifest(&state);
    assert_eq!(top, rtl_file(&sparse, "top.v"));
    top.assert_contains(&[
        ".s_axi_araddr({__tapa_bus_slave_mem_s1_ARADDR, __tapa_bus_slave_mem_s0_ARADDR})",
        "output wire [63:0] m_axi_mem_s0_ARADDR",
        "output wire [63:0] m_axi_mem_s0_tapa_ARADDR",
        "input wire [63:0] m_axi_mem_s1_ARADDR",
    ]);
    // Request and response must reach the same reader in both directions.
    let buses = [
        "__tapa_bus_slave_mem_s0",
        "__tapa_bus_slave_mem_s1",
        "m_axi_mem_s0",
        "m_axi_mem_s0_tapa",
    ];
    for (i, bus) in buses.into_iter().enumerate() {
        let (_, body) = top.split_once(&format!("reader reader_{i} (")).unwrap();
        let (pins, _) = body.split_once(");").unwrap();
        for pin in ["ARADDR", "ARREADY", "RDATA", "RREADY"] {
            pins.assert_contains(&[&format!(".m_axi_data_{pin}({bus}_{pin})")]);
        }
    }
}

#[test]
fn test_generate_rtl_nested_shared_mmap_threads() {
    let prog = nested_shared_mmap(mmap_port("mem"), "d");
    let manifest = run_manifest(prog, &[]);
    // The top shares its port between a leaf and mid, in task order.
    rtl_file(&manifest, "mid.v").assert_contains(&[".S_THREADS({32'd1, 32'd1})"]);
    rtl_file(&manifest, "top.v").assert_contains(&[".S_COUNT(2)", ".S_THREADS({32'd2, 32'd1})"]);

    // A sole source still carries both leaf IDs when it fans out to banks.
    let mut prog = nested_shared_mmap(hmap_port("mem", 2), "d");
    prog.tasks.get_mut("top").unwrap().tasks.remove("leaf");
    let manifest = run_manifest(prog, &[]);
    rtl_file(&manifest, "top.v").assert_contains(&[
        ".S_COUNT(1)",
        ".M_COUNT(2)",
        ".S_THREADS(32'd2)",
        ".S_ID_WIDTH(2)",
        ".M_ID_WIDTH(2)",
        ".M_ADDR_WIDTH({2{32'd12}})",
    ]);
}

/// A whole `mmaps` and a direct `mmap` keep independent addresses across
/// nested upper tasks, even when each task spells the collision differently.
#[test]
fn test_generate_rtl_upper_child_takes_whole_mmaps() {
    let top = task("top", "upper", |t| {
        t["ports"] = json!([mmap_port("a_0"), mmap_port("a[0]"), mmap_port("a[1]")]);
        t["tasks"] = json!({"mid": [{"args": {
            "m[0]": mmap_arg("a[0]"), "m[1]": mmap_arg("a[1]"), "m_1": mmap_arg("a_0")
        }}]});
    });
    let mid = task("mid", "upper", |t| {
        t["ports"] = json!([mmap_port("m[0]"), mmap_port("m[1]"), mmap_port("m_1")]);
        t["tasks"] = json!({"leaf": [
            {"args": {"d": mmap_arg("m[0]")}},
            {"args": {"d": mmap_arg("m[1]")}},
            {"args": {"d": mmap_arg("m_1")}}
        ]});
    });
    let manifest = run_manifest(hls([top, mid, mmap_leaf("leaf", "d")]), &[]);
    let top = rtl_file(&manifest, "top.v");
    let mid = rtl_file(&manifest, "mid.v");
    for (i, (a, m)) in [("a_0", "m_0"), ("a_1", "m_1"), ("a_0_tapa", "m_1_tapa")]
        .into_iter()
        .enumerate()
    {
        top.assert_contains(&[
            &format!(".m_axi_{m}_ARADDR(m_axi_{a}_ARADDR)"),
            &format!(".{m}_offset(__tapa_i0_{m}_offset)"),
            &format!(".__tapa_i0_{m}_offset_in({a}_offset)"),
        ])
        .assert_excludes(&["m[", "a["]);
        mid.assert_contains(&[
            &format!(".m_axi_d_ARADDR(m_axi_{m}_ARADDR)"),
            &format!(".d_offset(__tapa_i{i}_d_offset)"),
            &format!(".__tapa_i{i}_d_offset_in({m}_offset)"),
        ])
        .assert_excludes(&["m["]);
    }
    rtl_file(&manifest, "top_fsm.v")
        .assert_contains(&[
            "__tapa_i0_m_0_offset_in",
            "__tapa_i0_m_1_offset",
            "__tapa_i0_m_1_tapa_offset",
        ])
        .assert_excludes(&["m["]);
}

fn hmap_workers(channels: u32, workers: usize) -> tapa_ir::Design {
    let tasks = memory_tasks(
        "worker",
        hmap_port("mem", channels),
        mmap_port("data"),
        workers,
    );
    hls(tasks)
}

/// An upper task takes its parent's hmap whole, through one M-AXI port a
/// channel: each is a slave of the parent's crossbar, based where its
/// channel starts in the hmap the parent's tasks address from 0, beside a
/// task of the parent's taking the hmap whole as one memory.
#[test]
fn test_generate_rtl_upper_child_takes_whole_hmap() {
    let top = memory_parent("top", hmap_port("h", 2), &[("leaf", "data"), ("mid", "g")]);
    let mid = memory_parent("mid", hmap_port("g", 2), &[("leaf", "data"); 2]);
    let leaf = mmap_leaf("leaf", "data");
    let prog = hls([top, mid, leaf]);

    // HLS widened the reader to sixteen floats per beat. Both
    // crossbars must still split the host buffer every 1024 floats.
    let reader = compact_axi_module("leaf", "data", 512, "data_offset");
    let shell = module_src(
        "mid",
        &[HANDSHAKE, "input g_0_offset, input [12:0] g_1_offset"],
    );
    let mut state = with_stubs(prog, &[&shell, &reader]);
    let manifest = generate_manifest(&state);

    rtl_file(&manifest, "top.v")
        .assert_contains(&[
            ".DATA_WIDTH(512)",
            ".M_BASE_ADDR({64'd4096, 64'd0})",
            ".S_COUNT(3)",
            ".M_COUNT(2)",
            ".S_THREADS({32'd2, 32'd2, 32'd1})",
            ".m_axi_data_ARADDR(__tapa_bus_slave_h_s0_ARADDR)",
            ".m_axi_g_0_ARADDR(__tapa_bus_slave_h_s1_ARADDR)",
            ".m_axi_g_1_ARADDR(__tapa_bus_slave_h_s2_ARADDR)",
            ".g_0_offset(__tapa_i1_g_0_offset)",
            ".g_1_offset(__tapa_i1_g_1_offset)",
            ".__tapa_i1_g_0_offset_in(64'd0)",
            ".__tapa_i1_g_1_offset_in(64'd4096)",
        ])
        .assert_excludes(&["m_axi_g_ARADDR"]);
    rtl_file(&manifest, "mid.v").assert_contains(&[
        ".S_COUNT(2)",
        ".M_COUNT(2)",
        "assign m_axi_g_1_ARADDR = (g_1_offset + __tapa_bus_raw_m_axi_g_1_ARADDR[11:0]);",
    ]);

    // Zero fits in a single bit. The next channel starts at byte 4096.
    replace_module(&mut state, &shell.replace("[12:0]", "[11:0]"));
    reject(&state, None, &["g_1_offset", "width at least 13"]);
}

/// Flattening keeps each upper task's control registers, even for a
/// memory with no physical users. A leaf mmap addresses the hmap from zero.
#[test]
fn flattened_hmap_offsets_follow_the_original_control_scopes() {
    let top = task("top", "upper", |t| {
        t["ports"] = json!([hmap_port("h", 2), hmap_port("spare", 2)]);
        t["tasks"] = json!({
            "outer": [{"args": {
                "s": mmap_arg("h"), "unused": mmap_arg("spare"), "plain": mmap_arg("spare")
            }}]
        });
    });
    let outer = task("outer", "upper", |t| {
        t["ports"] = json!([
            hmap_port("s", 2),
            hmap_port("unused", 2),
            mmap_port("plain")
        ]);
        t["tasks"] = json!({"mid": [{"args": {"g": mmap_arg("s")}}]});
    });
    let mid = memory_parent("mid", hmap_port("g", 2), &[("leaf", "d")]);
    let leaf = mmap_leaf("leaf", "d");
    let mut prog = hls([top, outer, mid, leaf]);
    prog.schema_version = tapa_ir::graph::SCHEMA_VERSION;
    prog.validate().unwrap();
    let shell = module_src("top", &["input [63:0] spare_0_offset, spare_1_offset"]);
    let state = flattened(with_stubs(prog, &[&shell]));
    state.data_design().validate().unwrap();

    rtl_file(&generate_manifest(&state), "top.v")
        .assert_contains(&[
            "assign m_axi_spare_0_ARVALID = 0;",
            "assign m_axi_spare_1_AWVALID = 0;",
            "assign m_axi_spare_1_WVALID = 0;",
            "__tapa_i0_s_0_offset <= 64'd0;",
            "__tapa_i0_s_1_offset <= 64'd4096;",
            "__tapa_i0_unused_1_offset <= 64'd4096;",
            "__tapa_i0_plain_offset <= 64'd0;",
            "__tapa_i1_g_0_offset <= __tapa_i0_s_0_offset;",
            "__tapa_i1_g_1_offset <= __tapa_i0_s_1_offset;",
            "assign __tapa_i2_d_offset = 64'd0;",
        ])
        .assert_excludes(&["__tapa_i1_g_offset"]);
}

/// One task taking a memory through two ports reaches it through a crossbar
/// slave a port, as two tasks sharing it would; so does a task taking an
/// hmap through two ports.
#[test]
fn test_generate_rtl_two_ports_of_one_task_share_a_memory() {
    for chan_count in [None, Some(2)] {
        let port = |name| typed_mmap_port(name, "int*", 32);
        let mem = port("mem");
        let mem = match chan_count {
            Some(count) => channelized(mem, count, 1024),
            None => mem,
        };
        let args = [(port("src"), "mem"), (port("dst"), "mem")];
        let tasks = bound_tasks("copy", [mem], args, 1);
        let manifest = run_manifest(hls(tasks), &[]);

        let crossbar = format!(".M_COUNT({})", chan_count.unwrap_or(1));
        rtl_file(&manifest, "top.v").assert_contains(&[
            ".S_COUNT(2)",
            &crossbar,
            ".m_axi_dst_ARADDR(__tapa_bus_slave_mem_s0_ARADDR)",
            ".m_axi_src_ARADDR(__tapa_bus_slave_mem_s1_ARADDR)",
            ".m_axi_dst_RREADY(__tapa_bus_slave_mem_s0_RREADY)",
            ".m_axi_src_RREADY(__tapa_bus_slave_mem_s1_RREADY)",
        ]);
    }
}

/// The address participates in the same case-insensitive namespace as
/// surrounding scalars, both at the top and in an upper child.
#[test]
fn upper_memory_inputs_follow_the_projected_hls_signature() {
    let ports = [
        int_scalar("MEM_OFFSET"),
        mmap_port("mem"),
        int_scalar("Mem_Offset"),
    ];
    let shell = |name, child: &str| {
        task(name, "upper", |t| {
            t["ports"] = ports.clone().into();
            t["tasks"] = json!({(child):[{"args":{
                "mem":mmap_arg("mem"), "MEM_OFFSET":{"cat":"scalar","arg":"MEM_OFFSET"},
                "Mem_Offset":{"cat":"scalar","arg":"Mem_Offset"}
            }}]});
        })
    };
    let prog = hls([
        shell("top", "mid"),
        shell("mid", "leaf"),
        leaf("leaf", ports.clone()),
    ]);
    let rtl = |name| {
        module_src(
            name,
            &[
                HANDSHAKE,
                "input wire [31:0] MEM_OFFSET, Mem_Offset_r_r",
                "input wire [63:0] mem_offset_r",
            ],
        )
    };
    let manifest = run_manifest(prog, &[&rtl("top"), &rtl("mid")]);
    rtl_file(&manifest, "top.v").assert_contains(&[
        ".mem_offset_r(__tapa_i0_mem_offset)",
        ".__tapa_i0_mem_offset_in(mem_offset_r)",
        ".Mem_Offset_r_r(__tapa_i0_Mem_Offset_arg)",
        ".__tapa_i0_Mem_Offset_arg_in(Mem_Offset_r_r)",
    ]);
    rtl_file(&manifest, "mid.v").assert_contains(&[".__tapa_i0_mem_offset_in(mem_offset_r)"]);
}

/// Only the four ID pins are needed to size the shared crossbar.
fn axi_id_module(name: &str, bus: &str, bits: u32) -> String {
    let width = axi_range(bits);
    module_src(
        name,
        &[
            &format!("output wire{width} m_axi_{bus}_ARID"),
            &format!("output wire{width} m_axi_{bus}_AWID"),
            &format!("input wire{width} m_axi_{bus}_BID"),
            &format!("input wire{width} m_axi_{bus}_RID"),
        ],
    )
}

#[test]
fn test_generate_rtl_single_child_mmap_preserves_child_id_width() {
    let mid = memory_parent("mid", mmap_port("data"), &[]);
    let top = memory_parent("top", mmap_port("elems"), &[("mid", "data")]);
    let manifest = run_manifest(hls([mid, top]), &[&axi_id_module("mid", "data", 2)]);

    rtl_file(&manifest, "top.v").assert_contains(&[
        "output wire [1:0] m_axi_elems_ARID",
        ".m_axi_data_ARID(m_axi_elems_ARID)",
    ]);
}

/// A one-bit client and a two-bit client share a crossbar. Only the
/// narrow client's outgoing IDs need zero extension.
#[track_caller]
fn check_crossbar_ids(top: &str, child: &str, narrow: &str, wide: &str) {
    for id in ["ARID", "AWID", "BID", "RID"] {
        let signal = format!("{narrow}_{id}");
        top.assert_contains(&[
            &format!("wire [1:0] {signal};"),
            &format!(".{child}_{id}({signal}[0:0])"),
            &format!(".m_axi_data_{id}({wide}_{id})"),
        ])
        .assert_excludes(&[&format!(".{child}_{id}({signal})")]);
    }
    for id in ["ARID", "AWID"] {
        top.assert_contains(&[&format!("assign {narrow}_{id}[1:1] = 1'd0;")])
            .assert_excludes(&[&format!("assign {wide}_{id}[1:1]")]);
    }
}

#[test]
fn test_generate_rtl_parent_crossbar_zero_extends_narrow_child_ids() {
    let leaf = mmap_leaf("leaf", "mmap");
    let mid = memory_parent("mid", mmap_port("data"), &[]);
    let top = memory_parent(
        "top",
        mmap_port("elems"),
        &[("leaf", "mmap"), ("mid", "data")],
    );
    let manifest = run_manifest(
        hls([leaf, mid, top]),
        &[
            &axi_id_module("leaf", "mmap", 1),
            &axi_id_module("mid", "data", 2),
        ],
    );

    let top_v = rtl_file(&manifest, "top.v");
    check_crossbar_ids(
        top_v,
        "m_axi_mmap",
        "__tapa_bus_slave_elems_s0",
        "__tapa_bus_slave_elems_s1",
    );
}

/// An `async_mmap` bridge on a crossbar slave whose ID wires are wider than
/// its own takes their low bits, as a narrow direct child does, so only the
/// crossbar's padding drives the upper ones.
#[test]
fn test_generate_rtl_parent_crossbar_slices_async_mmap_bridge_ids() {
    let [mut top, copy] = async_copy_tasks("mem", "mem", 1);
    top.1["tasks"]["mid"] = json!([{"args": {"data": mmap_arg("mem")}}]);
    let data = elem_memory("data");
    let mid = memory_parent("mid", data, &[]);
    let manifest = run_manifest(
        hls([top, copy, mid]),
        &[
            &module_src("top", &[HANDSHAKE]),
            ASYNC_COPY_MODULE_SRC,
            &axi_id_module("mid", "data", 2),
        ],
    );

    let top_v = rtl_file(&manifest, "top.v");
    check_crossbar_ids(
        top_v,
        "m_axi",
        "__tapa_bus_slave_mem_s0",
        "__tapa_bus_slave_mem_s1",
    );
}

#[test]
fn test_generate_rtl_parent_crossbar_slices_generated_narrow_upper_child_ids() {
    let awide = mmap_leaf("Awide", "data");
    let leaf = mmap_leaf("Leaf", "mmap");
    let store = memory_parent("Store", mmap_port("mmap"), &[("Leaf", "mmap")]);
    let vec_top = memory_parent(
        "VecTop",
        mmap_port("elems"),
        &[("Awide", "data"), ("Store", "mmap")],
    );
    let prog = design("VecTop", "xilinx-hls", [awide, leaf, store, vec_top]);

    let manifest = run_manifest(
        prog,
        &[
            &axi_id_module("Awide", "data", 2),
            &axi_id_module("Leaf", "mmap", 1),
        ],
    );

    let top_v = rtl_file(&manifest, "VecTop.v");
    check_crossbar_ids(
        top_v,
        "m_axi_mmap",
        "__tapa_bus_slave_elems_s1",
        "__tapa_bus_slave_elems_s0",
    );
}

#[test]
fn test_generate_rtl_hmap_uses_parent_channels() {
    let prog = hmap_workers(2, 2);
    let manifest = run_manifest(
        prog,
        &[&module_src(
            "top",
            &[
                "input wire [63:0] mem_0_offset",
                "input wire [63:0] mem_1_offset",
                "input wire [63:0] m_axi_mem_0_ARADDR_raw, m_axi_mem_0_ARADDR_raw_tapa",
            ],
        )],
    );

    rtl_file(&manifest, "top.v").assert_contains(&[
        "m_axi_mem_0_ARADDR",
        "m_axi_mem_1_ARADDR",
        ".m_axi_data_ARADDR(__tapa_bus_slave_mem_s0_ARADDR)",
        ".m_axi_data_ARADDR(__tapa_bus_slave_mem_s1_ARADDR)",
        "axi_crossbar__mem",
        "input wire [63:0] m_axi_mem_0_ARADDR_raw,",
        ".m_axi_araddr({__tapa_bus_raw_m_axi_mem_1_ARADDR, __tapa_bus_raw_m_axi_mem_0_ARADDR})",
        "assign m_axi_mem_0_ARADDR = (mem_0_offset + __tapa_bus_raw_m_axi_mem_0_ARADDR[11:0])",
        "assign m_axi_mem_1_ARADDR = (mem_1_offset + __tapa_bus_raw_m_axi_mem_1_ARADDR[11:0])",
        ".__tapa_i0_data_offset_in(64'd0)",
        ".__tapa_i1_data_offset_in(64'd0)",
    ]);
}

/// The generated master and child use the same stem. The original
/// shell has no AXI declarations.
#[test]
fn generated_master_prefix_keeps_child_scalars_off_the_bus() {
    let args = [
        (mmap_port("data"), "mem_"),
        (int_scalar("s0_WDATA"), "32'd7"),
    ];
    let [mut top, worker] = bound_tasks("worker", [hmap_port("mem_", 1)], args, 1);
    top.1["tasks"]["worker"][0]["name"] = "m_axi_mem".into();
    let manifest = run_manifest(hls([top, worker]), &[]);
    rtl_file(&manifest, "top.v")
        .assert_contains(&[
            ".s_axi_wdata(__tapa_bus_slave_mem__s0_WDATA)",
            ".s0_WDATA(__tapa_i0_s0_WDATA_arg)",
        ])
        .assert_excludes(&[".s0_WDATA(m_axi_mem__s0_WDATA)"]);
}

#[test]
fn test_generate_rtl_single_channel_hmap_keeps_indexed_channel() {
    let prog = hmap_workers(1, 1);
    let manifest = run_manifest(
        prog,
        &[&module_src("top", &["input wire [63:0] mem_0_offset"])],
    );

    rtl_file(&manifest, "top.v")
        .assert_contains(&[
            "m_axi_mem_0_ARADDR",
            "__tapa_bus_raw_m_axi_mem_0_ARADDR",
            "assign m_axi_mem_0_ARADDR = (mem_0_offset + __tapa_bus_raw_m_axi_mem_0_ARADDR[11:0])",
            ".__tapa_i0_data_offset_in(64'd0)",
        ])
        .assert_excludes(&["output wire [63:0] m_axi_mem_ARADDR"]);
}

/// An hmap's crossbar decodes each channel as an address region, and the
/// crossbar (`axi_crossbar_addr.v`) takes no region under 4 KiB: a smaller
/// channel is a codegen error, never RTL whose crossbar cannot route it.
#[test]
fn test_generate_rtl_rejects_hmap_channels_below_the_crossbar_region() {
    for bytes in [1, 2048] {
        let port = |name| typed_mmap_port(name, "char*", 8);
        let memory = channelized(port("mem"), 2, bytes);
        let tasks = memory_tasks("worker", memory, port("data"), 1);
        reject(
            &with_stubs(hls(tasks), &[]),
            None,
            &[&format!("`mem` has {bytes}-byte channels"), "4096"],
        );
    }
}

/// HLS-style RTL of a task `copy` that only reads its `async_mmap` `mem`.
const ASYNC_COPY_MODULE_SRC: &str = "module copy(\n\
     input wire ap_clk,\n\
     input wire ap_rst_n,\n\
     input wire ap_start,\n\
     output wire ap_done,\n\
     output wire ap_idle,\n\
     output wire ap_ready,\n\
     output wire [63:0] mem_read_addr_s_din,\n\
     input wire mem_read_addr_s_full_n,\n\
     output wire mem_read_addr_s_write,\n\
     input wire [63:0] mem_read_addr_offset,\n\
     input wire [512:0] mem_read_data_s_dout,\n\
     input wire mem_read_data_s_empty_n,\n\
     output wire mem_read_data_s_read,\n\
     output wire mem_write_addr_s_write,\n\
     output wire mem_write_data_s_write,\n\
     output wire mem_write_resp_s_read\n\
     );\n\
     assign mem_write_addr_s_write = 1'b0;\n\
     assign mem_write_data_s_write = 1'b0;\n\
     assign mem_write_resp_s_read = 1'b0;\n\
     endmodule";

fn elem_memory(name: &str) -> Value {
    typed_mmap_port(name, "Elem*", 512)
}

fn async_memory(name: &str) -> Value {
    port("async_mmap", name, "Elem*", 512)
}

/// A 512-bit memory read by one or more async copies.
fn async_copy_tasks(memory: &str, port: &str, copies: usize) -> [(String, Value); 2] {
    memory_tasks("copy", elem_memory(memory), async_memory(port), copies)
}

fn async_mmap_state(tasks: [(String, Value); 2], child: &str) -> TopologyWithRtl {
    prepare(hls(tasks), &[&module_src("top", &[HANDSHAKE]), child])
}

fn async_plan(port: &str) -> FloorplanResult {
    use tapa_ir::{async_mmap_bridge_instance_name, Coor};

    let endpoint = AxiEndpoint {
        instance: "copy_0".to_string(),
        port: port.to_owned(),
        top_port: "chan[0]".to_string(),
    };
    let data_routes = [AxiChannel::ReadAddress, AxiChannel::ReadData]
        .map(|channel| axi_route(&endpoint, channel, PipelineScheme::Single, 0));
    let mut plan = memory_floorplan(&endpoint.instance, data_routes);
    plan.regions
        .insert(async_mmap_bridge_instance_name("chan[0]"), Coor::slot(0, 0));
    plan
}

#[test]
fn an_async_binding_inheriting_a_plain_mmap_width_still_needs_one_beat() {
    let tasks = async_copy_tasks("chan[0]", "mem", 1);
    let mut state = async_mmap_state(tasks, ASYNC_COPY_MODULE_SRC);
    state.design.tasks.get_mut("copy").unwrap().ports.clear();
    state.design.tasks.get_mut("top").unwrap().ports[0].width = 2048;
    let err = state.interfaces().connections("top").unwrap_err();
    assert!(err.to_string().contains("one AXI beat"), "{err}");
}

#[test]
fn async_bridge_checks_the_same_pins_for_placement_and_wiring() {
    for (original, replacement, pin) in [
        ("[512:0]", "[510:0]", "mem_read_data_s_dout"),
        ("[63:0]", "[62:0]", "mem_read_addr_s_din"),
        (
            "input wire mem_read_data_s",
            "output wire mem_read_data_s",
            "mem_read_data_s_empty_n",
        ),
        (
            "output wire mem_read_data_s",
            "output wire [1:0] mem_read_data_s",
            "mem_read_data_s_read",
        ),
        (
            "output wire mem_write_resp_s_read",
            "input wire [6:0] mem_write_resp_peek_dout, output wire mem_write_resp_s_read",
            "mem_write_resp_peek_dout",
        ),
    ] {
        let tasks = async_copy_tasks("chan[0]", "mem", 1);
        let child = ASYNC_COPY_MODULE_SRC.replacen(original, replacement, 1);
        let state = async_mmap_state(tasks, &child);
        let err = state
            .interfaces()
            .direct_mmap_interfaces("top")
            .unwrap_err();
        assert!(err.to_string().contains(pin), "{err}");
        reject(&state, None, &[pin]);
    }
}

#[test]
fn indexed_async_child_uses_the_rtl_name_for_both_sides_of_the_bridge() {
    let child = ASYNC_COPY_MODULE_SRC.replace("mem_", "mem_0_");
    for planned in [false, true] {
        let tasks = async_copy_tasks("chan[0]", "mem[0]", 1);
        let state = async_mmap_state(tasks, &child);
        let plan = planned.then(|| async_plan("mem[0]"));
        rtl_file(&render_rtl(&state, plan.as_ref()).unwrap(), "top.v")
            .assert_contains(&[
                "async_mmap #(",
                ".mem_0_read_addr_s_din(",
                ".mem_0_read_addr_offset(__tapa_i0_mem_0_offset)",
            ])
            .assert_excludes(&["mem[0]"]);
    }
}

/// The reader and its parent expose the same HLS pin groups.
fn reader_manifest(
    ports: Vec<Value>,
    args: &Value,
    fifos: Value,
    pins: &str,
) -> tapa_codegen::ArtifactManifest {
    let tasks = forwarding_tasks("reader", ports, args, fifos);
    let source = |name: &str| format!("module {name}({pins}); endmodule");
    run_manifest(hls(tasks), &[&source("top"), &source("reader")])
}

#[test]
fn overlapping_infixes_cannot_displace_a_primary() {
    let pins = ["q_s", "q_peek", "q_peek_s"].map(|s| stream_input(s, 32));
    for (middle, name) in [
        (port("istream", "q_peek", "int", 32), "q_peek"),
        (lanes(port("istreams", "q_peek", "int", 32), 1), "q_peek[0]"),
    ] {
        let ports = vec![
            port("istream", "q", "int", 32),
            middle,
            port("istream", "q_peek_s", "int", 32),
        ];
        let mut args = json!({});
        for lane in ["q", name, "q_peek_s"] {
            args[lane] = json!({"arg":lane,"cat":"istream"});
        }
        let manifest = reader_manifest(ports, &args, json!({}), &pins.join(", "));
        rtl_file(&manifest, "top.v")
            .assert_contains(&[".q_peek_dout(q_peek_dout)", ".q_peek_s_dout(q_peek_s_dout)"]);
    }
}

/// HLS collapses one-element arrays. All three streams still own
/// distinct data, handshake and peek groups at both levels.
#[test]
fn indexed_and_single_streams_with_the_same_stem_bind_separately() {
    for (count, array, peek) in [(1, "q_s", "q_peek"), (2, "q_0", "q_peek_0")] {
        let ports = vec![
            port("istream", "q_0", "int", 32),
            lanes(port("istreams", "q", "int", 32), count),
            port("istream", "q_0_s", "int", 32),
        ];
        let mut args = json!({});
        let mut fifos = json!({});
        for name in ["q[0]", "q_0", "q_0_s"] {
            args[name] = json!({"arg":name,"cat":"istream"});
            // A depthless input can omit the consumer reference.
            fifos[name] = json!({});
        }
        let groups = [
            [array, peek],
            ["q_0_s", "q_0_peek"],
            ["q_0_s_s", "q_0_s_peek"],
        ];
        let pins = groups
            .into_iter()
            .flatten()
            .map(|pin| format!("input [32:0] {pin}_dout, input {pin}_empty_n, output {pin}_read"))
            .collect::<Vec<_>>()
            .join(", ");
        let files = reader_manifest(ports, &args, fifos, &pins);
        let rtl = rtl_file(&files, "top.v");
        for [primary, peek] in groups {
            rtl.assert_contains(&[
                &format!(".{primary}_read({primary}_read)"),
                &format!(".{primary}_empty_n({primary}_empty_n)"),
                &format!(".{peek}_dout({primary}_dout)"),
            ]);
        }
    }
}

/// Vitis HLS 2025.2 gives the second owner of `q_peek_0` the `_r` suffix.
/// The top keeps the primary group and feeds the child's peek from q[0].
#[test]
fn overlapping_stream_arrays_use_declaration_order_for_peek() {
    let args = json!({
        "q[0]":{"arg":"q[0]","cat":"istream"},
        "q_peek[0]":{"arg":"q_peek[0]","cat":"istream"}
    });
    for (order, primary, peek, alias) in [
        (["q", "q_peek"], "q_peek_0_r", "q_peek_0", "q_peek_0_r"),
        (["q_peek", "q"], "q_peek_0", "q_peek_0_r", "q_peek_0_r"),
        (["q", "q_peek"], "q_peek_0", "q_0_peek", "q_0_peek"),
    ] {
        let pins = format!(
            "
        input [32:0] q_0_dout, q_peek_0_dout, {alias}_dout,
        input q_0_empty_n, q_peek_0_empty_n, {alias}_empty_n,
        output q_0_read, q_peek_0_read, {alias}_read
    "
        );
        let ports = order.map(|name| lanes(port("istreams", name, "int", 32), 2));
        let files = reader_manifest(ports.into(), &args, json!({}), &pins);
        rtl_file(&files, "top.v")
            .assert_contains(&[
                &format!("input wire [32:0] {primary}_dout"),
                &format!(".{primary}_read({primary}_read)"),
                &format!(".{peek}_dout(q_0_dout)"),
            ])
            .assert_excludes(&[&format!("input wire [32:0] {peek}_dout")]);
    }
}

/// HLS keeps a colliding FIFO pin and renames the scalar. A collision
/// with the peek base can also rename all three pins of that FIFO.
#[test]
fn stream_and_scalar_aliases_bind_once_to_their_own_pins() {
    let mut ports = vec![port("istream", "items", "int", 32)];
    let mut args = json!({"items":{"cat":"istream","arg":"items"}});
    for name in [
        "ap_start",
        "ap_start_",
        "ap_start_r",
        "ap_done",
        "AP_DONE",
        "AP_DONE_r",
        "ap_done_r",
        "logic",
        "LOGIC",
        "s_axi_control_AWVALID",
        "items_V_dout",
        "items_s_empty_n",
        "items_s_empty_n_r",
        "items_peek",
    ] {
        ports.push(int_scalar(name));
        args[name] = json!({"cat":"scalar","arg":name});
    }
    // Vitis HLS 2025.2 reserves logic first, then gives ap_done the pin
    // vacated by ap_done_r. Escaped scalar and peek names still bind.
    let pins = r"
        input ap_start, output ap_done,
        input [31:0] ap_done_r, AP_DONE_r31, AP_DONE_r_r, ap_done_r_r_r, logic_r, LOGIC_r_r,
        input [31:0] \ap_start_r_r , ap_start_, ap_start_r, s_axi_control_AWVALID,
        input [32:0] items_s_dout, \items_peek7_dout ,
        input items_s_empty_n, items_peek7_empty_n,
        output items_s_read, items_peek7_read,
        input [31:0] items_V_dout, items_s_empty_n_r_r, items_s_empty_n_r, items_peek_r
    ";
    let manifest = reader_manifest(ports, &args, json!({}), pins);
    rtl_file(&manifest, "top.v")
        .assert_contains(&[
            ".ap_start(__tapa_i0_ap_start)",
            r".\ap_start_r_r (__tapa_i0_ap_start_arg)",
            ".ap_start_r(__tapa_i0_ap_start_r_arg)",
            ".ap_start_(__tapa_i0_ap_start__arg)",
            ".ap_done_r(__tapa_i0_ap_done_arg)",
            ".AP_DONE_r31(__tapa_i0_AP_DONE_arg)",
            ".AP_DONE_r_r(__tapa_i0_AP_DONE_r_arg)",
            ".ap_done_r_r_r(__tapa_i0_ap_done_r_arg)",
            ".logic_r(__tapa_i0_logic_arg)",
            ".LOGIC_r_r(__tapa_i0_LOGIC_arg)",
            r".__tapa_i0_ap_start_arg_in(\ap_start_r_r )",
            ".s_axi_control_AWVALID(__tapa_i0_s_axi_control_AWVALID_arg)",
            ".items_s_dout(items_s_dout)",
            ".items_s_empty_n(items_s_empty_n)",
            r".\items_peek7_dout (items_s_dout)",
            ".items_peek7_empty_n(items_s_empty_n)",
            ".items_V_dout(__tapa_i0_items_V_dout_arg)",
            ".items_s_empty_n_r_r(__tapa_i0_items_s_empty_n_arg)",
            ".items_s_empty_n_r(__tapa_i0_items_s_empty_n_r_arg)",
            ".items_peek_r(__tapa_i0_items_peek_arg)",
            ".__tapa_i0_items_s_empty_n_arg_in(items_s_empty_n_r_r)",
            ".__tapa_i0_items_peek_arg_in(items_peek_r)",
        ])
        .assert_excludes(&[
            "control_s_axi_U",
            r"input wire [32:0] \items_peek7_dout",
            "input wire items_peek7_empty_n",
            "output wire items_peek7_read",
        ]);
}

/// Vitis HLS 2025.2 keeps these scalars on a FIFO leaf. On a direct
/// interface, `mem_r` becomes `mem_r_r` and the base address becomes `mem_r1`.
#[test]
fn scalar_pins_cannot_select_or_drive_a_memory_interface() {
    let direct = compact_axi_module("copy", "mem", 512, "mem_r1");
    for (fifo, rtl, offset, scalar) in [
        (true, ASYNC_COPY_MODULE_SRC, "mem_read_addr_offset", "mem_r"),
        (false, direct.as_str(), "mem_r1", "mem_r_r"),
    ] {
        let inputs = format!(
            "input wire [31:0] mem_offset, {scalar}, mem_read_addr_tag_din, input wire ap_clk"
        );
        let rtl = rtl.replace("input wire ap_clk", &inputs);
        let n = json!({"width": 32, "value": 7});
        let args = [
            (async_memory("mem"), "chan[0]".into()),
            (int_scalar("mem_offset"), n.clone()),
            (int_scalar("mem_r"), n.clone()),
            (int_scalar("mem_read_addr_tag_din"), n),
        ];
        let tasks = bound_tasks("copy", [elem_memory("chan[0]")], args, 1);
        let state = async_mmap_state(tasks, &rtl);
        let plan = fifo.then(|| async_plan("mem"));
        let bus = state.interfaces().direct_mmap_interfaces("top").unwrap();
        assert_eq!(bus[0].bridge_instance().is_some(), fifo);
        let manifest = render_rtl(&state, plan.as_ref()).unwrap();
        let top = rtl_file(&manifest, "top.v");
        assert_eq!(top.matches(".mem_read_addr_tag_din(").count(), 1, "{top}");
        top.assert_contains(&[
            ".mem_offset(__tapa_i0_mem_offset_arg)",
            &format!(".{scalar}(__tapa_i0_mem_r_arg)"),
            &format!(".{offset}(__tapa_i0_mem_offset)"),
        ]);
    }
}

#[test]
fn direct_memory_owns_its_offset_in_an_async_shell() {
    let [mut top, mut copy] = async_copy_tasks("data", "mem", 1);
    top.1["ports"] = json!([top.1["ports"][0], mmap_port("other")]);
    top.1["tasks"]["copy"][0]["args"]["mem_read_addr_aux"] = mmap_arg("other");
    copy.1["synth"] = "ignore".into();
    let fifo = copy.1["ports"][0].take();
    let direct = mmap_port("mem_read_addr_aux");
    for ports in [[&direct, &fifo], [&fifo, &direct]] {
        copy.1["ports"] = json!(ports);
        let state = with_stubs(hls([top.clone(), copy.clone()]), &[]);
        rtl_file(&generate_manifest(&state), "top.v")
            .assert_contains(&[
                ".mem_read_addr_offset(__tapa_i0_mem_offset)",
                ".mem_read_addr_aux_offset(__tapa_i0_mem_read_addr_aux_offset)",
            ])
            .assert_excludes(&[".mem_read_addr_aux_offset(__tapa_i0_mem_offset)"]);
    }
}

/// In Vitis HLS 2025.2 each memory claims a master and then an address.
/// The last scalar's simple _r alias belongs to that address.
#[test]
fn direct_memory_and_scalar_aliases_follow_signature_order() {
    let n = json!({"width": 32, "value": 7});
    let args = [
        (int_scalar("mem"), n.clone()),
        (int_scalar("mem_r"), n.clone()),
        (mmap_port("MEM"), "data".into()),
        (int_scalar("MEM_r_r"), n),
    ];
    let tasks = bound_tasks("reader", [mmap_port("data")], args, 1);
    let rtl = compact_axi_module(
        "reader",
        "MEM_r_r",
        32,
        "MEM_r_r_r, input wire [31:0] mem, mem_r, MEM_r_r_r_r",
    );
    let state = with_stubs(hls(tasks), &[&rtl]);
    let bus = state.interfaces().direct_mmap_interfaces("top").unwrap();
    assert_eq!(bus[0].id_width(), 3);
    let manifest = generate_manifest(&state);
    rtl_file(&manifest, "top.v").assert_contains(&[
        ".m_axi_MEM_r_r_ARID(m_axi_data_ARID)",
        ".MEM_r_r_r(__tapa_i0_MEM_offset)",
        ".MEM_r_r_r_r(__tapa_i0_MEM_r_r_arg)",
    ]);
}

#[test]
fn direct_async_mmap_has_one_bus_driver_even_with_a_residual_fifo_pin() {
    let source = compact_axi_module(
        "copy",
        "mem",
        512,
        "mem_offset, output wire mem_read_addr_s_write",
    );
    let tasks = async_copy_tasks("chan[0]", "mem", 1);
    let state = async_mmap_state(tasks, &source);

    rtl_file(&generate_manifest(&state), "top.v")
        .assert_contains(&[".m_axi_mem_ARADDR(m_axi_chan_0_ARADDR)"])
        .assert_excludes(&["async_mmap #(", ".m_axi_ARADDR(m_axi_chan_0_ARADDR)"]);

    // A stale source shape would select indexed AXI pins on an unindexed master.
    let mut edited = flattened(state);
    let port = &mut edited.design.tasks.get_mut("copy").unwrap().ports[0];
    port.chan_count = Some(2);
    port.chan_size = Some(1024);
    let error = ["tasks.copy.ports[0].chan_size", "only an hmap"];
    reject(&edited, None, &error);
    let flat = &mut edited.flat_projection.as_mut().unwrap().flat;
    flat.tasks.remove("copy");
    reject(&edited, None, &error);
}

/// A stream array owns its lanes. Its base can name a separate async
/// bridge FIFO, including the bridge's unindexed peek.
#[test]
fn stream_array_leaves_the_async_memory_its_unindexed_fifo() {
    let top = task("top", "upper", |t| {
        t["ports"] = json!([mmap_port("data")]);
        t["tasks"]["worker"] = json!([{"args": {
            "mem": {"cat": "async_mmap", "arg": "data"}
        }}]);
        for i in 0..2 {
            connect_stream(
                t,
                &format!("q[{i}]"),
                2,
                ("prod", &format!("o[{i}]")),
                ("worker", &format!("mem_read_data[{i}]")),
            );
        }
    });
    let graph = hls([
        top,
        ignored("prod", [lanes(port("ostreams", "o", "int", 32), 2)]),
        ignored(
            "worker",
            [
                port("async_mmap", "mem", "float*", 32),
                lanes(port("istreams", "mem_read_data", "int", 32), 2),
            ],
        ),
    ]);
    let files = run_manifest(graph, &[&module_src("top", &[HANDSHAKE])]);
    rtl_file(&files, "top.v").assert_contains(&[
        ".mem_read_data_0_s_dout(__tapa_q0_dout)",
        ".mem_read_data_1_s_dout(__tapa_q1_dout)",
        ".mem_read_data_s_dout({1'b0, __tapa_bus_async_data_read_data__dout})",
        ".mem_read_data_peek_dout({1'b0, __tapa_bus_async_data_read_data__dout})",
        ".mem_read_data_s_read(__tapa_bus_async_data_read_data__read)",
    ]);
}

#[test]
fn test_generate_rtl_instantiates_async_mmap_bridge() {
    // An unrelated output can precede the disabled write FIFO in the HLS
    // header. It must neither enable AXI writes nor get wired twice.
    let stream = "mem_write_data_s";
    let aux = "mem_write_data_aux";
    let other = "mem_write_data_aux_write_data";
    let other_pins = stream_output(&format!("{other}_s"), 32, WritePin::Wire);
    let rtl = ASYNC_COPY_MODULE_SRC.replace("input wire ap_clk", &format!(
        "output wire [32:0] {stream}_s_din, input wire {stream}_s_full_n, output wire {stream}_s_write,
         {other_pins}, input wire [32:0] {other}_peek,
         output wire [63:0] {aux}_read_addr_s_din, input wire {aux}_read_addr_s_full_n, output wire {aux}_read_addr_s_write,
         input wire ap_clk"
    ));
    let [output, extra] = [stream, other].map(|name| port("ostream", name, "int", 32));
    let ports = [
        elem_memory("chan[0]"),
        elem_memory(aux),
        output.clone(),
        extra.clone(),
    ];
    let args = [
        (async_memory("mem"), "chan[0]"),
        (async_memory(aux), aux),
        (output, stream),
        (extra, other),
    ];
    let tasks = bound_tasks("copy", ports, args, 1);
    let outputs = [stream, other].map(|name| stream_output(name, 32, WritePin::Wire));
    let top = module_src("top", &[HANDSHAKE, &outputs.join(",\n")]);
    let state = prepare(hls(tasks), &[&top, &rtl]);
    let bus = state.interfaces().direct_mmap_interfaces("top").unwrap();
    assert_eq!(bus.len(), 2);
    assert!(bus
        .iter()
        .all(|b| b.physical_width(AxiChannel::WriteData) == 0));
    let manifest = generate_manifest(&state);

    let top_v = rtl_file(&manifest, "top.v");
    assert_eq!(top_v.matches(".mem_write_data_s_s_write(").count(), 1);
    assert_eq!(
        top_v
            .matches(".mem_write_data_aux_read_addr_s_write(")
            .count(),
        1
    );
    top_v
        .assert_contains(&[
            ".mem_write_data_aux_write_data_peek(33'd0)",
            "async_mmap #(",
            "chan_0__m_axi",
            ".rst(ap_rst)",
            ".EnableWriteChannel(0)",
            "wire [63:0] __tapa_bus_async_chan_0_read_addr__din;",
            ".m_axi_ARADDR(m_axi_chan_0_ARADDR)",
            ".read_data_dout(__tapa_bus_async_chan_0_read_data__dout)",
            ".mem_read_addr_s_din(__tapa_bus_async_chan_0_read_addr__din)",
            ".mem_read_data_s_dout({1'b0, __tapa_bus_async_chan_0_read_data__dout})",
        ])
        .assert_excludes(&[".m_axi_mem_ARADDR"]);
}

/// A memory named `out_ring` and a ring on `out` share a default FIFO
/// prefix. A scalar can claim one of their request wires. A scalar
/// or child can also occupy the ring's default element FIFO name.
#[test]
fn bridge_fifos_keep_scalar_child_and_ring_requests_separate() {
    let output = stream_output("o_s", 32, WritePin::Wire);
    let leaf =
        ASYNC_COPY_MODULE_SRC.replace("input wire ap_clk", &format!("{output}, input wire ap_clk"));
    for (pin, child, storage) in [
        ("count", "copy_0", "out_fifo"),
        ("out_fifo", "copy_0", "__tapa_q0_fifo"),
        ("out_fifo", "out", "__tapa_q0_fifo"),
        ("out_ring_read_addr__din", "out_fifo", "__tapa_q0_fifo"),
    ] {
        let ports = [
            elem_memory("out_ring"),
            port("scalar", pin, "uint64_t", 64),
            json!({"cat": "ostream", "name": "out", "type": "int", "width": 32, "ring": 4}),
        ];
        let output = json!({"cat": "ostream", "name": "o", "type": "int", "width": 32, "frame": 4});
        let args = [(async_memory("mem"), "out_ring"), (output, "out")];
        let [mut top, copy] = bound_tasks("copy", ports, args, 1);
        top.1["tasks"]["copy"][0]["name"] = child.into();
        top.1["fifos"]["out"] = json!({"produced_by": ["copy", 0]});
        let scalars = format!("input wire [63:0] {pin}, out_ring_offset");
        let source = module_src("top", &[HANDSHAKE, &scalars]);
        let graph = design("top", "xilinx-vitis", [top, copy]);
        let state = prepare(graph, &[&source, &leaf]);
        let manifest = generate_manifest(&state);
        let rtl = rtl_file(&manifest, "top.v");
        // A key for the child named out leaves the ring's element buffer movable.
        let mut plan = empty_floorplan("u280", (2, 1));
        plan.regions.insert(child.into(), tapa_ir::Coor::slot(0, 0));
        let placed = render_rtl(&state, Some(&plan)).unwrap();
        rtl_file(&placed, "top.v")
            .assert_contains(&[&format!("copy {child} ("), &format!(") {storage} (")]);
        let address = |port: &str| rtl.rsplit_once(port).unwrap().1.split_once(')').unwrap().0;
        let read = address(".mem_read_addr_s_din(");
        let write = address(".write_addr_din(");
        assert_ne!(read, pin);
        assert_eq!(rtl.matches(&format!(".write_addr_din({write})")).count(), 2);
        rtl.assert_contains(&[
            &format!("input wire [63:0] {pin}"),
            &format!("wire [63:0] {read};"),
            &format!("wire [95:0] {write};"),
            &format!(".read_addr_din({read})"),
            ") out_ring__m_axi (",
            ") out_ring_mmap (",
            ".read_addr_din(96'd0)",
            ".read_addr_full_n(1'd0)",
            ".read_data_dout(32'd0)",
            &format!("copy {child} ("),
            &format!(") {storage} ("),
        ])
        .assert_excludes(&[&format!(".read_addr_din({pin})")]);
    }
}

#[test]
fn shared_bridges_keep_inferred_masters_distinct() {
    let [mut top, copy] = async_copy_tasks("mem", "mem", 3);
    // Only this binding declares the third master's physical bridge.
    top.1["tasks"]["copy"][2]["args"]["mem"]["arg"] = "__tapa_bus_slave_mem_s0".into();
    let manifest = run_manifest(
        hls([top, copy]),
        &[&module_src("top", &[HANDSHAKE]), ASYNC_COPY_MODULE_SRC],
    );
    let rtl = rtl_file(&manifest, "top.v");
    assert_eq!(rtl.matches("async_mmap #(").count(), 3, "{rtl}");
    rtl.assert_contains(&[
        ") __tapa__bus_slave_mem_s0__m_axi (",
        ") __tapa__bus_slave_mem_s1__m_axi (",
        ") __tapa_bus_slave_mem_s0__m_axi (",
    ]);
}

#[test]
fn crossbar_slaves_keep_explicit_names_for_async_children() {
    let [mut top, copy] = async_copy_tasks("mem", "mem", 2);
    top.1["tasks"]["copy"][0]["name"] = "__tapa_bus_slave_mem_s0__m_axi".into();
    top.1["tasks"]["copy"][1]["name"] = "__tapa__bus_slave_mem_s1_ARADDR".into();
    let manifest = run_manifest(hls([top, copy]), &[ASYNC_COPY_MODULE_SRC]);
    rtl_file(&manifest, "top.v").assert_contains(&[
        "copy __tapa_bus_slave_mem_s0__m_axi (",
        "copy __tapa__bus_slave_mem_s1_ARADDR (",
        ") __tapa___bus_slave_mem_s0__m_axi (",
        ") __tapa___bus_slave_mem_s1__m_axi (",
        ".s_axi_araddr({__tapa___bus_slave_mem_s1_ARADDR, __tapa___bus_slave_mem_s0_ARADDR})",
    ]);
}

#[test]
fn test_generate_rtl_pipelines_only_enabled_async_mmap_channels() {
    let tasks = async_copy_tasks("chan[0]", "mem", 1);
    let mut state = async_mmap_state(tasks, ASYNC_COPY_MODULE_SRC);
    let plan = async_plan("mem");
    let manifest = render_rtl(&state, Some(&plan)).unwrap();

    let top_v = rtl_file(&manifest, "top.v");
    check_axi_pipelines(top_v, "chan_0", &["ar", "r"]);
    top_v
        .assert_contains(&[
            "async_mmap #(",
            "chan_0__m_axi",
            ".rst(!__tapa_ctl_copy_0__reset_n)",
            ".ap_rst_n(__tapa_ctl_copy_0__reset_n)",
            ".m_axi_ARADDR(__tapa_bus_pipe_chan_0_child_ARADDR)",
            ".m_axi_AWADDR(m_axi_chan_0_AWADDR)",
            ".m_axi_ARLOCK()",
            ".m_axi_AWLOCK()",
        ])
        .assert_excludes(&[
            ".rst(ap_rst)",
            "__tapa_bus_pipe_chan_0_child__m_axi",
            "__tapa_bus_pipe_chan_0_child_ARLOCK",
            "__tapa_bus_pipe_chan_0_child_AWLOCK",
        ]);

    // Rebinding private nets must reach both ends of the bridge and leave
    // the hierarchy names used by XDC intact.
    let source = module_src("top", &[HANDSHAKE]).replace(
        "endmodule",
        "wire __tapa_bus_pipe_chan_0_child_ARADDR; parameter __tapa_ctl_fabric_reset_n=1; endmodule",
    );
    replace_module(&mut state, &source);
    let rebound = render_rtl(&state, Some(&plan)).unwrap();
    let top = rtl_file(&rebound, "top.v");
    check_axi_pipelines(top, "chan_0", &["ar", "r"]);
    top.assert_contains(&[
        "wire __tapa_bus_pipe_chan_0_child_ARADDR;",
        ".m_axi_ARADDR(__tapa__bus_pipe_chan_0_child_ARADDR)",
        ".if_din({__tapa__bus_pipe_chan_0_child_ARADDR,",
        "__tapa_axi_chan_0_ar (",
        ".rst(!__tapa__ctl_copy_0__reset_n)",
        ".ap_rst_n(__tapa__ctl_copy_0__reset_n)",
        ".fabric_reset_n(__tapa__ctl_fabric_reset_n)",
        "assign ap_rst = !__tapa__ctl_fabric_reset_n",
    ]);
}

fn s_axi_top(body: &str) -> String {
    format!(
        "module top #(
    parameter C_S_AXI_CONTROL_ADDR_WIDTH = 6,
    parameter C_S_AXI_CONTROL_DATA_WIDTH = 32
) (
    input wire ap_clk,
    input wire ap_rst_n,
    input wire s_axi_control_AWVALID,
    output wire s_axi_control_AWREADY,
    input wire [C_S_AXI_CONTROL_ADDR_WIDTH-1:0] s_axi_control_AWADDR,
    input wire s_axi_control_WVALID,
    output wire s_axi_control_WREADY,
    input wire [C_S_AXI_CONTROL_DATA_WIDTH-1:0] s_axi_control_WDATA,
    input wire [3:0] s_axi_control_WSTRB,
    input wire s_axi_control_ARVALID,
    output wire s_axi_control_ARREADY,
    input wire [C_S_AXI_CONTROL_ADDR_WIDTH-1:0] s_axi_control_ARADDR,
    output wire s_axi_control_RVALID,
    input wire s_axi_control_RREADY,
    output wire [C_S_AXI_CONTROL_DATA_WIDTH-1:0] s_axi_control_RDATA,
    output wire [1:0] s_axi_control_RRESP,
    output wire s_axi_control_BVALID,
    input wire s_axi_control_BREADY,
    output wire [1:0] s_axi_control_BRESP,
    output wire interrupt
);
    wire ap_start;
    wire ap_done;
    wire ap_idle;
    wire ap_ready;
    {body}
endmodule"
    )
}

#[test]
fn test_generate_rtl_top_instantiates_control_s_axi() {
    // Vitis folds names for register constants. With n and n_r taken,
    // N becomes N_r_r_r, numbered to make room for the later N_r_r_r.
    let names = ["n", "n_r", "N", "N_r_r"];
    let scalar = |name| port("scalar", name, "uint64_t", 64);
    let mut ports = vec![mmap_port("mem")];
    ports.extend(names.map(scalar));
    let mut args = vec![(mmap_port("data"), "mem")];
    args.extend(names.map(|name| (scalar(name), name)));
    let tasks = bound_tasks("worker", ports, args, 1);
    let manifest = run_manifest(
        hls(tasks),
        &[
            &s_axi_top(
                "wire [63:0] mem_offset;
                     wire [63:0] n, n_r, N_r_r1, N_r_r_r;
                     reg [1:0] ap_CS_fsm;
                     always @(posedge ap_clk) begin
                        if (ap_CS_fsm == 2'd0) begin
                        end else begin
                        end
                     end
                     assign ap_done = ap_start;
                     assign ap_ready = ap_start;
                     assign ap_idle = 1'b1;",
            ),
            &module_src(
                "worker",
                &[
                    HANDSHAKE,
                    "input wire [63:0] data_offset",
                    "input wire [63:0] n, n_r, N_r_r71, N_r_r_r",
                ],
            ),
        ],
    );

    rtl_file(&manifest, "top.v")
        .assert_contains(&[
            "top_control_s_axi",
            "control_s_axi_U",
            ".mem_offset(__tapa_reg_mem_offset)",
            ".n(__tapa_reg_n)",
            ".N_r_r1(__tapa_reg_N)",
            ".N_r_r_r(__tapa_reg_N_r_r)",
            ".__tapa_i0_N_arg_in(__tapa_reg_N)",
            ".__tapa_i0_N_r_r_arg_in(__tapa_reg_N_r_r)",
            ".N_r_r71(__tapa_i0_N_arg)",
            ".N_r_r_r(__tapa_i0_N_r_r_arg)",
        ])
        .assert_excludes(&[
            "assign ap_done = ap_start",
            "assign ap_ready = ap_start",
            "ap_CS_fsm",
        ]);
}

#[test]
fn test_generate_rtl_top_control_unrolls_hmap_offsets() {
    let mut prog = hmap_workers(2, 1);
    // C++ escapes an exact collision. HLS resolves a case-only collision
    // according to declaration order, independently of the wire names.
    let scalar = |name| serde_json::from_value(int_scalar(name)).unwrap();
    let top = prog.tasks.get_mut("top").unwrap();
    top.ports.insert(0, scalar("MEM_1_OFFSET"));
    top.ports.push(scalar("mem_0_offset"));
    top.ports.push(scalar("s_axi_control_AWVALID"));
    top.ports.push(scalar("interrupt"));
    // A control output can be absent from the original shell.
    top.ports.push(scalar("m_axi_mem_1_RDATA"));
    top.ports.push(scalar("m_axi_mem_1_AWADDR_raw"));
    top.ports.push(scalar("m_axi_mem_s0_WDATA"));
    let manifest = run_manifest(
        prog,
        &[&s_axi_top(
            "wire [31:0] MEM_1_OFFSET, mem_0_offset, s_axi_control_AWVALID_r, interrupt_r;
                 wire [63:0] mem_0_offset_tapa, mem_1_offset_r;",
        )],
    );

    rtl_file(&manifest, "top.v")
        .assert_contains(&[
            ".m_axi_mem_1_RDATA(__tapa_reg_m_axi_mem_1_RDATA)",
            ".s_axi_control_AWVALID_r(__tapa_reg_s_axi_control_AWVALID)",
            ".interrupt_r(__tapa_reg_interrupt)",
            ".mem_0_offset(__tapa_reg_mem_0_offset)",
            ".mem_0_offset_tapa(__tapa_reg_mem_0_offset_tapa)",
            ".MEM_1_OFFSET(__tapa_reg_MEM_1_OFFSET)",
            ".mem_1_offset_r(__tapa_reg_mem_1_offset)",
            "assign m_axi_mem_0_ARADDR = (__tapa_reg_mem_0_offset_tapa + ",
            ".m_axi_mem_s0_WDATA(__tapa_reg_m_axi_mem_s0_WDATA)",
            ".s_axi_wdata(__tapa_bus_slave_mem_s0_WDATA)",
            ".m_axi_mem_1_AWADDR_raw(__tapa_reg_m_axi_mem_1_AWADDR_raw)",
            "assign m_axi_mem_1_AWADDR = (__tapa_reg_mem_1_offset + __tapa_bus_raw_m_axi_mem_1_AWADDR[11:0])",
        ])
        .assert_excludes(&[".mem_offset(mem_offset)"]);
}
