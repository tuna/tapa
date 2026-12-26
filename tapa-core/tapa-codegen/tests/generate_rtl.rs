//! Tests for the `generate_rtl` orchestration in `lib.rs`.

mod common;

use common::graph::{
    axi_range, channelized, compact_axi_declarations, design, hmap_port, memory_parent,
    memory_tasks, mmap_arg, mmap_leaf, mmap_port, nested_shared_mmap, plain, task, typed_mmap_port,
};
use common::run_manifest::{
    generate_manifest, prepare, reject_preserving_modules, rtl_file, run_manifest,
};
use common::{module_src, parse_module, stream_input, stream_output, stub, WritePin, HANDSHAKE};
use serde_json::{json, Value};
use tapa_codegen::rtl_state::TopologyWithRtl;
use tapa_codegen::{generate_rtl, render_rtl};
use tapa_ir::{
    AxiChannel, AxiEndpoint, FloorplanResult, PipelineRoute, PipelineScheme, RoutedChannel,
};

/// Assert that `rtl` contains every `contains` needle and none of the
/// `rejects`, printing the RTL once on failure.
#[track_caller]
fn check(rtl: &str, contains: &[&str], rejects: &[&str]) {
    for needle in contains {
        assert!(rtl.contains(needle), "missing '{needle}':\n{rtl}");
    }
    for needle in rejects {
        assert!(!rtl.contains(needle), "unexpected '{needle}':\n{rtl}");
    }
}

/// Invocations of one leaf with no arguments.
fn child_design(calls: Value) -> tapa_ir::Design {
    let top = task("top", "upper", |t| t["tasks"]["child"] = calls);
    design("top", "xilinx-hls", [top, plain("child", "lower")])
}

#[test]
fn test_generate_rtl_simple_design() {
    let prog = child_design(json!([{"args": {}}]));
    let manifest = run_manifest(prog, &[&stub("top"), &stub("child")]);

    check(rtl_file(&manifest, "top.v"), &["child child_0"], &[]);
    check(
        rtl_file(&manifest, "top_fsm.v"),
        &["__tapa_state", "__tapa_start_q", "__tapa_done_q"],
        &[],
    );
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
    let graph = design(
        "top",
        "xilinx-hls",
        [
            calls("top", &["a_parent", "z_parent"]),
            calls("a_parent", &["middle"]),
            calls("z_parent", &["middle"]),
            calls("middle", &["leaf"]),
            plain("leaf", "lower"),
        ],
    );
    let mut state = prepare(
        graph,
        &[
            &stub("top"),
            &stub("a_parent"),
            &stub("z_parent"),
            &stub("middle"),
            &stub("leaf"),
        ],
    );
    let headers = state.module_map.clone();
    let first = generate_manifest(&mut state);
    let second = generate_manifest(&mut state);
    assert_eq!(state.module_map, headers);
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
        let graph = design("top", "xilinx-hls", [top, plain(child, "upper")]);
        let mut state = prepare(graph, &[&stub("top"), &stub(child)]);
        assert!(matches!(
            generate_rtl(&mut state),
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
    let manifest = run_manifest(prog, &[&stub("top"), &module_src("child", &[HANDSHAKE])]);

    let parent_v = rtl_file(&manifest, "top.v");
    let fsm_v = rtl_file(&manifest, "top_fsm.v");
    check(
        parent_v,
        &[
            "wire child_0__ap_start;",
            "wire child_0__ap_ready;",
            ".ap_start(child_0__ap_start)",
            ".ap_ready(child_0__ap_ready)",
        ],
        &["reg child_0__ap_start;", ".ap_done(child_0__ap_done)"],
    );
    check(
        fsm_v,
        &[
            "output wire child_0__ap_start",
            "input wire child_0__ap_ready",
            ".AUTORUN(1)",
            ".DISTRIBUTED(0)",
            ".launch_start(__tapa_start_q)",
            ".child_start(child_0__ap_start)",
            ".child_ready(child_0__ap_ready)",
            ".children_done(1'b1)",
        ],
        &[".launch_start(ap_start)", "child_0__is_done"],
    );
}

#[test]
fn test_generate_rtl_fsm_uses_explicit_instance_names() {
    let prog = child_design(json!([{"name": "child_7", "step": -1, "args": {}}]));
    let manifest = run_manifest(prog, &[&stub("top"), &stub("child")]);

    let parent_v = rtl_file(&manifest, "top.v");
    let fsm_v = rtl_file(&manifest, "top_fsm.v");
    check(parent_v, &["child child_7"], &[]);
    check(
        fsm_v,
        &[
            "output wire child_7__ap_start",
            ".child_start(child_7__ap_start)",
        ],
        &["child_0__ap_start"],
    );
}

#[test]
fn test_generate_rtl_sanitizes_explicit_instance_names() {
    let prog = child_design(json!([{"name": "Module1Func#1", "args": {}}]));
    let manifest = run_manifest(prog, &[&stub("top"), &module_src("child", &[HANDSHAKE])]);

    let parent_v = rtl_file(&manifest, "top.v");
    let fsm_v = rtl_file(&manifest, "top_fsm.v");
    check(parent_v, &["child Module1Func_1"], &["Module1Func#1"]);
    check(
        fsm_v,
        &[
            ") Module1Func_1__state (",
            ".child_ready(Module1Func_1__ap_ready)",
        ],
        &["Module1Func#1"],
    );
}

#[test]
fn child_names_that_are_verilog_tokens_keep_their_identity() {
    let prog = child_design(json!([{"name":"wire", "args":{}}, {"name":"$worker", "args":{}}]));
    let manifest = run_manifest(prog, &[&stub("top"), &module_src("child", &[HANDSHAKE])]);
    check(
        rtl_file(&manifest, "top.v"),
        &["child \\wire (", "child \\$worker ("],
        &[" $worker__"],
    );
}

#[test]
fn empty_physical_child_name_is_diagnosed_before_mutation() {
    let mut prog = child_design(json!([{"name": "", "args": {}}]));
    prog.schema_version = tapa_ir::graph::SCHEMA_VERSION;
    prog.validate().unwrap();
    reject_preserving_modules(
        prepare(prog, &[&stub("top"), &stub("child")]),
        &["task `top`", "`child` instance 0", "empty RTL name"],
    );
}

#[test]
fn test_generate_rtl_rejects_colliding_child_instance_names_before_mutation() {
    for (first, second, identifier) in [
        (Some("worker#1"), Some("worker_1"), "worker_1"),
        (Some("worker"), Some("worker"), "worker"),
        (None, Some("child_0"), "child_0"),
    ] {
        let state = prepare(
            child_design(json!([{"name": first, "args": {}}, {"name": second, "args": {}}])),
            &[&stub("top"), &stub("child")],
        );
        reject_preserving_modules(
            state,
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
    json!({"cat": "scalar", "name": name, "type": "int", "width": 32})
}

/// The first scalar's output and second scalar's register both default
/// to `worker___x_reg`. A shared wire would have two drivers.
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
    let child = |name, port| task(name, "lower", |t| t["ports"] = json!([int_scalar(port)]));
    let graph = design(
        "top",
        "xilinx-hls",
        [top, child("first", "_x_reg"), child("second", "x")],
    );
    let manifest = run_manifest(graph, &[&stub("top")]);
    check(
        rtl_file(&manifest, "top.v"),
        &["first worker (", "second worker_ ("],
        &[],
    );
    let fsm = rtl_file(&manifest, "top_fsm.v");
    assert_eq!(fsm.matches("output wire [31:0]").count(), 2, "{fsm}");
    assert_eq!(fsm.matches("reg [31:0]").count(), 2, "{fsm}");
}

fn pe_design(arg: &Value) -> tapa_ir::Design {
    let top = task("top", "upper", |t| {
        t["tasks"] = json!({"child": [{"args": {"pe_id": {"arg": arg, "cat": "scalar"}}}]});
    });
    let child = task("child", "lower", |t| {
        t["ports"] = json!([
            {"cat": "scalar", "name": "pe_id", "type": "uint32_t", "width": 32}
        ]);
    });
    design("top", "xilinx-hls", [top, child])
}

#[test]
fn test_generate_rtl_child_scalar_pipeline_preserves_width() {
    for msb in ["31", "PE_ID_WIDTH - 1", "(PE_ID_WIDTH / 8) * 8 - 1"] {
        let prog = pe_design(&json!("1"));
        let rtl = format!(
            "module child #(parameter PE_ID_WIDTH = 32) (\n\
             input wire ap_clk, input wire ap_rst_n, input wire [{msb}:0] pe_id\n\
             );\nendmodule"
        );
        let manifest = run_manifest(prog, &[&stub("top"), &rtl]);
        let top_v = rtl_file(&manifest, "top.v");
        let fsm_v = rtl_file(&manifest, "top_fsm.v");
        check(top_v, &["wire [31:0] child_0__pe_id;"], &[]);
        check(
            fsm_v,
            &[
                "input wire [31:0] child_0__pe_id_in",
                "output wire [31:0] child_0__pe_id",
                "reg [31:0] child_0__pe_id_reg;",
            ],
            &[],
        );
    }
}

/// A scalar bound to a constant carries `{width, value}` from the frontend;
/// the RTL backend is the only place that spells it as a Verilog literal.
#[test]
fn test_generate_rtl_child_scalar_constant_becomes_a_verilog_literal() {
    let prog = pe_design(&json!({"width": 32, "value": 7}));
    let manifest = run_manifest(
        prog,
        &[
            &stub("top"),
            &module_src("child", &["input wire [31:0] pe_id"]),
        ],
    );

    let top_v = rtl_file(&manifest, "top.v");
    check(top_v, &[".child_0__pe_id_in(32'd7)"], &["pe_id_in(7)"]);
}

/// A top and one leaf share a port list. Keep bindings and external FIFO
/// metadata explicit so a test can connect a subset of the channels.
fn forwarding_tasks(child: &str, ports: Value, args: &Value, fifos: Value) -> [(String, Value); 2] {
    let top = task("top", "upper", |t| {
        t["ports"] = ports.clone();
        t["tasks"][child] = json!([{"args": args}]);
        t["fifos"] = fifos;
    });
    let leaf = task(child, "lower", |t| t["ports"] = ports);
    [top, leaf]
}

#[test]
fn test_generate_rtl_upper_output_regs_become_nets() {
    let tasks = forwarding_tasks(
        "child",
        json!([{"cat": "ostream", "name": "out_q", "type": "int", "width": 32}]),
        &json!({"out_q": {"arg": "out_q", "cat": "ostream"}}),
        json!({}),
    );
    let prog = design("top", "xilinx-hls", tasks);
    let top = module_src("top", &[&stream_output("out_q", 31, WritePin::Reg)])
        .replace("endmodule", r"reg \ap_idle ; endmodule");
    let manifest = run_manifest(
        prog,
        &[
            &top,
            &module_src("child", &[&stream_output("out_q", 31, WritePin::Wire)]),
        ],
    );

    let top_v = rtl_file(&manifest, "top.v");
    check(
        top_v,
        &["output wire out_q_write", r"wire \ap_idle ;"],
        &["output reg out_q_write"],
    );
}

// Ignored task: custom RTL port shell

#[test]
fn test_generate_rtl_template_task() {
    let shell = task("shell", "lower", |t| {
        t["synth"] = json!("ignore");
        t["ports"] = json!([int_scalar("n")]);
    });
    let top = task("top", "upper", |t| {
        t["tasks"] = json!({"shell": [{"args": {"n": {"arg": "1", "cat": "scalar"}}}]});
    });
    let prog = design("top", "xilinx-hls", [shell, top]);

    let mut state = prepare(prog, &[&module_src("top", &[HANDSHAKE])]);
    let rendered = render_rtl(&state, None).unwrap();
    assert!(!state.module_map.contains_key("shell"));
    let manifest = generate_manifest(&mut state);
    assert!(state.module_map.contains_key("shell"));
    assert_eq!(manifest.files(), rendered.files());

    // The ignored task is emitted both as a package placeholder and as an
    // author-facing template. It must not create an FSM implementation.
    assert!(
        manifest.files().contains_key("rtl/shell.v"),
        "should emit a shell placeholder, got keys: {:?}",
        manifest.files().keys().collect::<Vec<_>>(),
    );
    let template_v = &manifest.files()["template/shell.v"];
    check(template_v, &["module shell", "endmodule"], &[]);

    // NO FSM module should be generated for a template task
    assert!(
        !manifest.files().contains_key("rtl/shell_fsm.v"),
        "template task should not have an FSM module, got keys: {:?}",
        manifest.files().keys().collect::<Vec<_>>()
    );
}

/// A custom-RTL task's template declares the peek ports of each channel of
/// a stream array where its parent binds them, as Vitis HLS spells them:
/// a peeking implementation would otherwise read unconnected inputs.
#[test]
fn test_generate_rtl_template_stream_array_peek_ports_are_bound() {
    let ignored = |name: &str, cat: &str, port: &str| {
        task(name, "lower", |t| {
            t["synth"] = json!("ignore");
            t["ports"] = json!([
                {"cat": cat, "name": port, "type": "int", "width": 32, "chan_count": 2}
            ]);
        })
    };
    let top = task("top", "upper", |t| {
        t["tasks"] = json!({
            "prod": [{"args": {
                "o[0]": {"arg": "q[0]", "cat": "ostream"},
                "o[1]": {"arg": "q[1]", "cat": "ostream"}
            }}],
            "cons": [{"args": {
                "i[0]": {"arg": "q[0]", "cat": "istream"},
                "i[1]": {"arg": "q[1]", "cat": "istream"}
            }}]
        });
        t["fifos"] = json!({
            "q[0]": {"depth": 2, "produced_by": ["prod", 0], "consumed_by": ["cons", 0]},
            "q[1]": {"depth": 2, "produced_by": ["prod", 0], "consumed_by": ["cons", 0]}
        });
    });
    let prog = design(
        "top",
        "xilinx-hls",
        [
            top,
            ignored("prod", "ostreams", "o"),
            ignored("cons", "istreams", "i"),
        ],
    );

    let manifest = run_manifest(prog, &[&module_src("top", &[HANDSHAKE])]);

    check(
        &manifest.files()["template/cons.v"],
        &[
            "input wire [32:0] i_peek_1_dout",
            "input wire i_peek_1_empty_n",
        ],
        &[],
    );
    check(
        rtl_file(&manifest, "top.v"),
        &[
            ".i_peek_0_dout(q_0_dout)",
            ".i_peek_0_empty_n(q_0_empty_n)",
            ".i_peek_1_dout(q_1_dout)",
            ".i_peek_1_empty_n(q_1_empty_n)",
            ".o_peek_1(33'd0)",
        ],
        &[],
    );
}

fn mixed_frame_array() -> tapa_ir::Design {
    let top = task("top", "upper", |t| {
        t["tasks"] = json!({
            "source": [{"args": {"out_data": {"arg": "q[0]", "cat": "ostream"}}}],
            "relay": [{"args": {
                "i[0]": {"arg": "q[0]", "cat": "istream"},
                "i[1]": {"arg": "q[1]", "cat": "istream"},
                "i_1_release[0]": {"arg": "q[1]", "cat": "ostream"}
            }}]
        });
        t["fifos"] = json!({
            "q[0]": {"depth": 8, "produced_by": ["source", 0], "consumed_by": ["relay", 0]},
            "q[1]": {"depth": 8, "produced_by": ["relay", 0], "consumed_by": ["relay", 0]}
        });
    });
    let source = task("source", "lower", |t| {
        t["synth"] = json!("ignore");
        t["ports"] = json!([{"cat": "ostream", "name": "out_data", "type": "int", "width": 32}]);
    });
    let relay = task("relay", "upper", |t| {
        t["ports"] = json!([
            {"cat": "istreams", "name": "i", "type": "int", "width": 32, "chan_count": 2},
            {"cat": "ostreams", "name": "i_1_release", "type": "int", "width": 32, "chan_count": 1}
        ]);
        t["tasks"] = json!({"leaf": [{"args": {
            "items": {"arg": "i[0]", "cat": "istream"},
            "reader": {"arg": "i[1]", "cat": "iframes"},
            "writer": {"arg": "i_1_release[0]", "cat": "oframes"}
        }}]});
    });
    let leaf = task("leaf", "lower", |t| {
        t["synth"] = json!("ignore");
        t["ports"] = json!([
            {"cat": "istream", "name": "items", "type": "int", "width": 32, "frame": 4},
            {"cat": "iframes", "name": "reader", "type": "int", "width": 32, "frame": 4},
            {"cat": "oframes", "name": "writer", "type": "int", "width": 32, "frame": 4}
        ]);
    });
    let mut prog = design("top", "xilinx-hls", [source, top, relay, leaf]);
    prog.schema_version = tapa_ir::graph::SCHEMA_VERSION;
    prog
}

/// A frame view crosses a mixed stream array independently of the
/// neighboring element stream. The singleton output FIFO uses the same
/// names as the new release pins of the input view.
#[test]
fn frame_views_forward_only_their_own_array_channels() {
    let mut prog = mixed_frame_array();
    prog.validate().unwrap();
    let rtl = "module relay(
        input wire [32:0] i_0_dout, i_peek_0_dout, i_1_dout, i_peek_1_dout, i_1_release_peek,
        input wire i_0_empty_n, i_peek_0_empty_n, i_1_empty_n, i_peek_1_empty_n, i_1_release_full_n,
        output wire i_0_read, i_peek_0_read, i_1_read, i_peek_1_read, i_1_release_write,
        output wire [32:0] i_1_release_din
    ); endmodule";
    let sources = [&*stub("top"), rtl];
    let manifest = run_manifest(prog.clone(), &sources);
    let top = prog.tasks.get_mut("top").unwrap();
    top.tasks.get_mut("relay").unwrap()[0].args = serde_json::from_value(json!({
        "i": {"arg": "q[0]", "cat": "istreams"},
        "i_1_release": {"arg": "q[0]", "cat": "ostreams"},
        "i_1_release[0]": {"arg": "q[1]", "cat": "ostream"}
    }))
    .unwrap();
    // A saved graph can record a forwarded port as a depthless FIFO.
    // Frames still live at the caller, and the plain lane keeps its peek.
    let mut saved = prog.clone();
    saved.tasks.get_mut("relay").unwrap().fifos = serde_json::from_value(json!({
        "i[0]": {},
        "i[1]": {},
        "i_1_release[0]": {"produced_by": ["leaf", 0]}
    }))
    .unwrap();
    for variant in [prog.clone(), saved] {
        variant.validate().unwrap();
        assert_eq!(manifest.files(), run_manifest(variant, &sources).files());
    }

    // Direct codegen must not invent a one-bit wire past the last channel.
    let top = prog.tasks.get_mut("top").unwrap();
    top.tasks.get_mut("relay").unwrap()[0].args.insert(
        "i".into(),
        tapa_ir::Arg::named("q[1]", tapa_ir::ArgCategory::Istreams),
    );
    reject_preserving_modules(
        prepare(prog, &sources),
        &["i[1]", "q[2]", "declares no port or FIFO"],
    );
    check(
        rtl_file(&manifest, "top.v"),
        &[
            "frame_channel #(",
            ".i_1_buf_q0(q_1_r_buf_q0)",
            ".i_1_release_0_buf_d0(q_1_w_buf_d0)",
            ".i_0_dout(q_0_dout)",
        ],
        &["q_0_r_buf_q0", "q_1_din"],
    );
    check(
        rtl_file(&manifest, "relay.v"),
        &[
            ".reader_buf_q0(i_1_buf_q0)",
            ".writer_buf_d0(i_1_release_0_buf_d0)",
            ".items_peek_dout(i_peek_0_dout)",
            "input wire [31:0] i_1_buf_q0",
            "output wire [31:0] i_1_release_0_buf_d0",
            "output wire i_1_release_din",
        ],
        &[
            "i_1_dout",
            "i_peek_1",
            "[32:0] i_1_release_din",
            "i_1_release_peek",
        ],
    );
}

/// The HLS header owns the external element pins, while the storage and
/// writer share private frame pins. Moving a pin keeps the placement target.
#[test]
fn an_hls_frame_port_keeps_its_write_enable_off_a_scalar() {
    let [mut top, mut writer] = forwarding_tasks(
        "writer",
        json!([
            {"cat": "oframes", "name": "o", "type": "int", "width": 32, "frame": 4},
            {"cat": "scalar", "name": "flag", "type": "bool", "width": 1}
        ]),
        &json!({
            "o": {"arg": "out", "cat": "oframes"},
            "flag": {"arg": "out_w_buf_we0", "cat": "scalar"}
        }),
        json!({"out": {"produced_by": ["writer", 0]}}),
    );
    writer.1["synth"] = json!("ignore");
    top.1["ports"][0] = json!({"cat": "ostream", "name": "out", "type": "int", "width": 32});
    top.1["ports"][1]["name"] = json!("out_w_buf_we0");
    let header = module_src(
        "top",
        &[
            HANDSHAKE,
            "input wire out_w_buf_we0",
            &stream_output("out_s", 32, WritePin::Wire),
        ],
    );
    let rtl = run_manifest(design("top", "xilinx-hls", [top, writer]), &[&header]);
    check(
        rtl_file(&rtl, "top.v"),
        &[
            ".writer_0__flag_in(out_w_buf_we0)",
            ".o_buf_we0(__tapa_plio_out_w_buf_we0)",
            ") out_fifo (",
            ".w_buf_we0(__tapa_plio_out_w_buf_we0)",
            "assign out_s_write = __tapa_plio_out_write;",
        ],
        &[".w_buf_we0(out_w_buf_we0)"],
    );
}

// Top task removes peek ports from istream

#[test]
fn test_generate_rtl_top_task_removes_peek_ports() {
    let top = task("top", "upper", |t| {
        t["ports"] = json!([
            {"cat": "istream", "name": "data_in", "type": "float", "width": 32},
            {"cat": "scalar", "name": "data_in_peek_count", "type": "int", "width": 32},
            {"cat": "scalar", "name": "data_in_V_peek_dout", "type": "int", "width": 32}
        ]);
        t["tasks"] = json!({"reader": [{"args": {"input": {"arg": "data_in", "cat": "istream"}}}]});
    });
    let reader = task("reader", "lower", |t| {
        t["synth"] = json!("ignore");
        t["ports"] = json!([{"cat": "istream", "name": "input", "type": "float", "width": 32}]);
    });
    let prog = design("top", "xilinx-hls", [top, reader]);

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
    check(top_v, &["wire ap_rst;"], &["max_fanout"]);

    // Peek ports should be removed from the emitted module declaration
    let decl_section = top_v.split(");").next().unwrap_or("");
    check(
        decl_section,
        &[],
        &[
            "data_in_peek_dout",
            "data_in_peek_empty_n",
            "data_in_peek_read",
        ],
    );

    // Child peek inputs share the actual FIFO pins after the top's
    // redundant peek interface is removed.
    check(
        decl_section,
        &["data_in_dout", "data_in_peek_count", "data_in_V_peek_dout"],
        &[],
    );
    check(
        top_v,
        &[
            ".input_peek_dout(data_in_dout)",
            ".input_peek_empty_n(data_in_empty_n)",
        ],
        &[],
    );
}

#[test]
fn test_generate_rtl_external_istream_aliases_hls_s_ports() {
    let tasks = forwarding_tasks(
        "consumer",
        json!([{"cat": "istream", "name": "data_stream", "type": "uint64_t", "width": 64}]),
        &json!({"data_stream": {"arg": "data_stream", "cat": "istream"}}),
        json!({"data_stream": {"consumed_by": ["consumer", 0]}}),
    );
    let prog = design("top", "xilinx-hls", tasks);
    let input = stream_input("data_stream_s", 64);
    let pins = [input.as_str()];
    let manifest = run_manifest(
        prog,
        &[&module_src("top", &pins), &module_src("consumer", &pins)],
    );
    let top_v = rtl_file(&manifest, "top.v");

    check(
        top_v,
        &[
            "wire [64:0] data_stream_dout;",
            "assign data_stream_dout = data_stream_s_dout;",
            "assign data_stream_s_read = data_stream_read;",
            ".data_stream_s_dout(data_stream_dout)",
        ],
        &[],
    );
}

#[test]
fn stream_wire_widths_must_fit_before_rtl_mutation() {
    for (target, width) in [("xilinx-vitis", u32::MAX - 6), ("xilinx-hls", u32::MAX)] {
        let top = task("top", "upper", |t| {
            t["ports"] = json!([
                {"cat": "ostream", "name": "out", "type": "T", "width": width}
            ]);
        });
        let state = prepare(design("top", target, [top]), &[&stub("top")]);
        reject_preserving_modules(state, &["top.out", "exceeds u32"]);
    }
}

#[test]
fn test_generate_rtl_vitis_top_streams_use_axis_adapters() {
    let tasks = forwarding_tasks(
        "worker",
        json!([
            {"cat": "istream", "name": "a", "type": "uint48_t", "width": 48},
            {"cat": "ostream", "name": "c", "type": "uint64_t", "width": 64},
            {"cat": "scalar", "name": "c_write", "type": "bool", "width": 1}
        ]),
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
    let manifest = run_manifest(
        prog,
        &[
            "module top(\n\
                 input wire ap_clk,\n\
                 input wire ap_rst_n,\n\
                 input wire c_write,\n\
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
                 endmodule",
            &module_src(
                "worker",
                &[
                    "input wire c_write",
                    &stream_input("a_s", 48),
                    &stream_output("c_s", 64, WritePin::Wire),
                ],
            ),
        ],
    );
    let top_v = rtl_file(&manifest, "top.v");

    check(
        top_v,
        &[
            "wire [48:0] a_dout;",
            "axis_to_stream_adapter #(",
            ".DATA_WIDTH(48)",
            ".s_axis_tdata(a_TDATA)",
            ".m_stream_dout(a_dout)",
            "stream_to_axis_adapter #(",
            "input wire c_write",
            ".c_s_write(__tapa_plio_c_write)",
            ".s_stream_write(__tapa_plio_c_write)",
            ".DATA_WIDTH(64)",
            ".s_stream_din(__tapa_plio_c_din)",
            ".worker_0__c_write_in(c_write)",
            ".m_axis_tlast(c_TLAST)",
            "assign c_TKEEP = 8'b11111111;",
            "wire ap_done;",
            "wire ap_idle;",
            "wire ap_ready;",
        ],
        &[".s_stream_write(c_write)"],
    );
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
    let load = task("load", "lower", |t| {
        t["ports"] = json!([
            {"cat": "ostream", "name": "out", "type": "vec16i", "width": 512},
            {"cat": "ostream", "name": "link", "type": "float", "width": 32},
            {"cat": "ostream", "name": "side", "type": "float", "width": 32}
        ]);
    });
    let store = task("store", "lower", |t| {
        t["ports"] = json!([
            {"cat": "istream", "name": "in", "type": "float", "width": 32},
            {"cat": "istream", "name": "link", "type": "float", "width": 32},
            {"cat": "istream", "name": "side", "type": "float", "width": 32}
        ]);
    });
    let prog = design("top", "xilinx-vitis", [top, load, store]);
    let manifest = run_manifest(
        prog,
        &[
            &stub("top"),
            &module_src(
                "load",
                &[
                    &stream_output("out_s", 512, WritePin::Wire),
                    &stream_output("link_s", 32, WritePin::Wire),
                    &stream_output("side_s", 32, WritePin::Wire),
                ],
            ),
            &module_src(
                "store",
                &[
                    &stream_input("in_s", 32),
                    &stream_input("link_s", 32),
                    &stream_input("side_s", 32),
                ],
            ),
        ],
    );
    let top_v = rtl_file(&manifest, "top.v");
    check(
        top_v,
        &[
            "output wire [63:0] a_fifo_TDATA",
            "input wire a_fifo_TREADY",
            "output wire a_fifo_TLAST",
            "output wire [7:0] a_fifo_TKEEP",
            "assign a_fifo_TKEEP = 8'b11111111;",
            "input wire [31:0] c_0_q_TDATA",
            "output wire c_0_q_TREADY",
            "load tapa_axis_c_0_q (",
            ") tapa_axis_a_fifo (\n  .clk(ap_clk),\n  .reset(ap_rst),\n  .if_dout(tapa_axis_a_dout)",
            "store a_fifo_din (",
            ".m_stream_dout(__tapa_plio_c_0_q_dout)",
            ".in_s_read(__tapa_plio_c_0_q_read)",
            ".if_dout(c_0_q_dout)",
            ".side_s_read(c_0_q_read)",
            ".s_stream_din({1'b1, __tapa_plio_a_fifo_din[511:0]})",
            ".m_axis_tlast(a_fifo_TLAST)",
            ".s_axis_tlast(1'b0)",
        ],
        &["assign a_fifo_TLAST", ".s_axis_tlast(c_0_q_TLAST)"],
    );
}

/// Each FIFO connects a producer output to a consumer input, in port order.
/// Keep the logical element width separate from the physical data range.
struct Channel {
    fifo: &'static str,
    output: &'static str,
    input: &'static str,
    element: (&'static str, u32),
    pin_msb: u32,
}

fn fifo_state(depth: u32, suffix: &str, channels: &[Channel]) -> TopologyWithRtl {
    let mut outputs = Vec::new();
    let mut inputs = Vec::new();
    let mut writes = Vec::new();
    let mut reads = Vec::new();
    let top = task("top", "upper", |t| {
        t["tasks"] = json!({"producer": [{"args": {}}], "consumer": [{"args": {}}]});
        for channel in channels {
            let (fifo, output, input) = (channel.fifo, channel.output, channel.input);
            let (ty, width) = channel.element;
            t["fifos"][fifo] = json!({
                "depth": depth, "produced_by": ["producer", 0], "consumed_by": ["consumer", 0]
            });
            t["tasks"]["producer"][0]["args"][output] = json!({"arg": fifo, "cat": "ostream"});
            t["tasks"]["consumer"][0]["args"][input] = json!({"arg": fifo, "cat": "istream"});
            outputs.push(json!({"cat": "ostream", "name": output, "type": ty, "width": width}));
            inputs.push(json!({"cat": "istream", "name": input, "type": ty, "width": width}));
            writes.push(stream_output(
                &format!("{output}{suffix}"),
                channel.pin_msb,
                WritePin::WireBeforeFull,
            ));
            reads.push(stream_input(&format!("{input}{suffix}"), channel.pin_msb));
        }
    });
    let producer = task("producer", "lower", |t| t["ports"] = Value::Array(outputs));
    let consumer = task("consumer", "lower", |t| t["ports"] = Value::Array(inputs));
    prepare(
        design("top", "xilinx-hls", [top, producer, consumer]),
        &[
            &stub("top"),
            &module_src("producer", &[&writes.join(",\n")]),
            &module_src("consumer", &[&reads.join(",\n")]),
        ],
    )
}

fn stream_state(depth: u32) -> TopologyWithRtl {
    let stream = Channel {
        fifo: "fifo_0",
        output: "out_data",
        input: "in_data",
        element: ("float", 32),
        pin_msb: 31,
    };
    fifo_state(depth, "", &[stream])
}

/// A custom frame producer can address a wider memory than the default
/// computed from the frame length. Its port sets the local address wire.
#[test]
fn frame_channel_resolves_the_producer_address_parameter() {
    // Ordinary FIFOs can have the same stems as a channel's token
    // interface and the copy stream required only on a crossing.
    let channel = |fifo, output, input| Channel {
        fifo,
        output,
        input,
        element: ("float", 32),
        pin_msb: 32,
    };
    let channels = [
        channel("fifo_0", "out_data", "in_data"),
        channel("fifo_0_w_acquire", "token", "take"),
        channel("fifo_0_send", "peer", "drain"),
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
    state
        .module_map
        .insert("producer".into(), parse_module(&rtl).into());
    // The source owns the usual write enable and token strobe. Both
    // queues would otherwise choose the same private token wires.
    let mut routed = state.clone();
    add_top_pin(
        &mut state,
        "input wire fifo_0_w_buf_we0, input wire fifo_0_w_acquire_read",
    );
    let manifest = generate_manifest(&mut state);
    check(
        rtl_file(&manifest, "top.v"),
        &[
            "frame_channel #(",
            ") fifo_0_fifo (",
            ".ADDR_WIDTH(13)",
            "wire [12:0] __tapa_fifo_fifo_0_w_buf_address0;",
            "input wire fifo_0_w_buf_we0",
            ".out_data_buf_we0(__tapa_fifo_fifo_0_w_buf_we0)",
            ".w_buf_we0(__tapa_fifo_fifo_0_w_buf_we0)",
            ".w_acquire_dout(__tapa_fifo_fifo_0_w_acquire_dout)",
            ".take_dout(__tapa_channel_2_fifo_0_w_acquire_dout)",
            ".if_dout(__tapa_channel_2_fifo_0_w_acquire_dout)",
            ".drain_read(fifo_0_send_read)",
        ],
        &[".w_buf_we0(fifo_0_w_buf_we0)"],
    );
    // A crossing adds a copy stream, with its own read strobe. Keep
    // the storage names used by the floorplan while moving that net.
    routed.floorplan = floorplanned_stream_state(16, PipelineScheme::Single, Vec::new()).floorplan;
    let mut kernel = routed.clone();
    add_top_pin(&mut routed, "input wire fifo_0_send_read");
    let manifest = generate_manifest(&mut routed);
    check(
        rtl_file(&manifest, "top.v"),
        &[
            "input wire fifo_0_send_read",
            ") fifo_0_send (",
            ") fifo_0_fifo (",
            ".if_read(__tapa_fifo_fifo_0_send_read)",
            "assign __tapa_fifo_fifo_0_send_read = ",
            ") fifo_0_send_fifo (",
            ".drain_read(__tapa_channel_1_fifo_0_send_read)",
            ".if_read(__tapa_channel_1_fifo_0_send_read)",
        ],
        &[".if_read(fifo_0_send_read)"],
    );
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
    let manifest = generate_manifest(&mut kernel);
    check(
        rtl_file(&manifest, "top.v"),
        &[
            ") fifo_0_send (",
            ".if_read(fifo_0_send_read)",
            ".drain_read(__tapa_channel_1_fifo_0_send_read)",
            "assign fifo_0_send_s_read = __tapa_channel_1_fifo_0_send_read;",
        ],
        &[".drain_read(fifo_0_send_read)"],
    );
}

#[test]
fn test_generate_rtl_with_fifo() {
    let manifest = generate_manifest(&mut stream_state(16));
    let top_v = rtl_file(&manifest, "top.v");

    // Should contain a FIFO instance (parameterized: "fifo #(...) fifo_0_fifo")
    check(top_v, &["fifo_0_fifo"], &[]);

    // Should contain wire declarations for the FIFO
    assert!(
        top_v.contains("fifo_0_dout") || top_v.contains("fifo_0_din"),
        "parent should contain FIFO wire declarations, got:\n{top_v}"
    );

    // Direct callers can bypass JSON validation. Omitting the consumer
    // used to leave undeclared, implicitly one-bit wires in the parent.
    let mut missing = stream_state(16);
    let top = missing.design.tasks.get_mut("top").unwrap();
    top.fifos.get_mut("fifo_0").unwrap().consumed_by = None;
    reject_preserving_modules(
        missing,
        &["tasks.top.fifos.fifo_0.consumed_by", "consumer[0].in_data"],
    );
}

#[test]
fn retained_input_does_not_share_the_routed_fifo_write_strobe() {
    let mut state = floorplanned_stream_state(16, PipelineScheme::Single, Vec::new());
    add_top_pin(&mut state, "input wire fifo_0_write");
    let manifest = generate_manifest(&mut state);
    check(
        rtl_file(&manifest, "top.v"),
        &[
            "input wire fifo_0_write",
            "tapa_hs_pipeline #(",
            ") fifo_0_fifo (",
            ".out_data_write(__tapa_fifo_fifo_0_write)",
            ".if_write(__tapa_fifo_fifo_0_write)",
            ".in_data_read(__tapa_fifo_fifo_0_read)",
            ".if_read(__tapa_fifo_fifo_0_read)",
        ],
        &[".if_write(fifo_0_write)"],
    );
}

#[test]
fn child_scalar_and_indexed_fifo_strobe_use_separate_wires() {
    let channel = Channel {
        fifo: "consumer[0]_",
        output: "out",
        input: "data",
        element: ("int", 32),
        pin_msb: 32,
    };
    let mut state = fifo_state(2, "", &[channel]);
    let rtl = module_src("consumer", &[&stream_input("data", 32), "input wire write"]);
    state
        .module_map
        .insert("consumer".into(), parse_module(&rtl).into());
    let top = state.design.tasks.get_mut("top").unwrap();
    let consumer = &mut top.tasks.get_mut("consumer").unwrap()[0];
    consumer.args.insert(
        "write".into(),
        tapa_ir::Arg {
            cat: tapa_ir::ArgCategory::Scalar,
            arg: tapa_ir::ArgSource::Literal(tapa_ir::WireValue { width: 1, value: 0 }),
        },
    );
    let manifest = generate_manifest(&mut state);
    check(
        rtl_file(&manifest, "top.v"),
        &[".if_write(consumer_0__write)", ".write(__tapa_child_"],
        &[".write(consumer_0__write)"],
    );
}

#[test]
fn test_generate_rtl_floorplan_crossing_becomes_head_body_tail_pipeline() {
    let top_v = generate_floorplanned_stream_pipeline(PipelineScheme::Double, vec![(0, 0), (0, 1)]);

    check(
        &top_v,
        &["tapa_hs_pipeline", "fifo_0_fifo", ".BODY_LEVEL(2)"],
        &[],
    );
    // The original DEPTH (16) is passed; the primitive grows Tail storage.
    check(&top_v, &[".DEPTH(16)"], &[]);
}

#[test]
fn test_generate_rtl_adjacent_single_crossing_keeps_head_and_tail() {
    let top_v = generate_floorplanned_stream_pipeline(PipelineScheme::Single, Vec::new());

    check(
        &top_v,
        &["tapa_hs_pipeline", ".BODY_LEVEL(0)"],
        &["relay_station"],
    );
}

/// One Body-free crossing needs six entries beyond the logical depth.
/// Ambiguous routes and tail overflow must fail before RTL mutation.
#[test]
fn floorplanned_stream_checks_routes_and_tail_capacity() {
    let crossing = |depth| floorplanned_stream_state(depth, PipelineScheme::Single, Vec::new());
    let mut duplicate = crossing(16);
    let routes = &mut duplicate.floorplan.as_mut().unwrap().routes;
    routes.push(routes[0].clone());
    let mut stale = crossing(16);
    stale.design.tasks.get_mut("top").unwrap().fifos.clear();
    let mut outside = crossing(16);
    outside.floorplan.as_mut().unwrap().routes[0]
        .reg_regions
        .push((1, 1));
    let mut local = crossing(16);
    local.floorplan.as_mut().unwrap().routes[0].route[1] = (0, 0);
    for (invalid, reason) in [
        (crossing(u32::MAX), "Tail depth overflows u32"),
        (duplicate, "more than one route"),
        (stale, "unknown internal FIFO"),
        (outside, "Body region `SLOT_X1Y1` is not on its route"),
        (local, "co-located endpoints"),
    ] {
        reject_preserving_modules(invalid, &["fifo_0", reason]);
    }
}

fn generate_floorplanned_stream_pipeline(
    scheme: PipelineScheme,
    reg_regions: Vec<tapa_ir::floorplan::Slot>,
) -> String {
    let mut state = floorplanned_stream_state(16, scheme, reg_regions);
    let manifest = generate_manifest(&mut state);
    let plan = state.floorplan.take().unwrap();
    let rendered = render_rtl(&state, Some(&plan)).unwrap();
    assert_eq!(
        rendered.files(),
        manifest.files(),
        "the borrowed placement must drive the same FIFO routing"
    );
    manifest.files()["rtl/top.v"].clone()
}

fn floorplanned_stream_state(
    depth: u32,
    scheme: PipelineScheme,
    reg_regions: Vec<tapa_ir::floorplan::Slot>,
) -> TopologyWithRtl {
    let mut state = stream_state(depth);
    state.floorplan = Some(FloorplanResult {
        routes: vec![PipelineRoute {
            channel: RoutedChannel::Stream {
                fifo: "fifo_0".to_string(),
            },
            route: vec![(0, 0), (0, 1)],
            scheme,
            reg_regions,
        }],
        ..common::empty_floorplan((2, 3))
    });
    state
}

fn distributed_control_state() -> TopologyWithRtl {
    use tapa_ir::{local_controller_instance_name, Coor};

    let top = task("top", "upper", |task| {
        task["ports"] = json!([
            {"cat": "scalar", "name": "n", "type": "uint32_t", "width": 17}
        ]);
        task["tasks"] = json!({
            "worker": [{
                "name": "worker#0",
                "args": {"count": {"arg": "n", "cat": "scalar"}}
            }],
            "daemon": [{"name": "daemon#0", "step": -1, "args": {}}]
        });
    });
    let worker = task("worker", "lower", |task| {
        task["ports"] = json!([
            {"cat": "scalar", "name": "count", "type": "uint32_t", "width": 17}
        ]);
    });
    let graph = design("top", "xilinx-hls", [top, worker, plain("daemon", "lower")]);
    // A detached child still accepts start through an ordinary ap_ctrl_hs.
    let mut state = prepare(
        graph,
        &[
            &module_src("top", &[HANDSHAKE, "input wire [16:0] n"]),
            &module_src("worker", &[HANDSHAKE, "input wire [16:0] count"]),
            &module_src("daemon", &[HANDSHAKE]),
        ],
    );

    let mut plan = common::control_floorplan(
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
    state.floorplan = Some(plan);
    state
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
    let root = dir.path();
    let asset = tapa_codegen::support_assets::VerilogAssets::get("tapa_control.v")
        .expect("embedded control RTL");
    std::fs::write(root.join("tapa_control.v"), &asset.data).expect("write control RTL");
    std::fs::write(root.join("top.v"), top).expect("write generated top");
    for child in ["worker", "daemon"] {
        std::fs::write(
            root.join(format!("{child}.v")),
            state.module_map[child].source(),
        )
        .expect("write child RTL");
    }

    let lint = common::verilator::command()
        .current_dir(root)
        .args([
            "--lint-only",
            "--top-module",
            "top",
            "-Wno-UNUSEDSIGNAL",
            "-Wno-fatal",
            "tapa_control.v",
            "worker.v",
            "daemon.v",
            "top.v",
        ])
        .output()
        .expect("spawn verilator");
    assert!(
        lint.status.success(),
        "generated distributed top failed Verilator lint:\n{}\n{}",
        String::from_utf8_lossy(&lint.stdout),
        String::from_utf8_lossy(&lint.stderr),
    );
}

#[test]
fn test_generate_rtl_distributes_floorplanned_control() {
    let mut state = distributed_control_state();
    // One slot can be written as either a bare slot or a rectangle. The
    // local controller and its task must compare equal across spellings.
    let mut plan = serde_json::to_value(state.floorplan.take()).unwrap();
    plan["regions"]["worker#0"] = "SLOT_X1Y0".into();
    state.floorplan = serde_json::from_value(plan).unwrap();
    let manifest = generate_rtl(&mut state).unwrap();
    let top = rtl_file(&manifest, "top.v");

    assert!(
        !manifest.files().contains_key("rtl/top_fsm.v"),
        "distributed control must replace the monolithic FSM module"
    );
    check(
        top,
        &[
            "__tapa_global_controller",
            "__tapa_local_controller_worker_0",
            "__tapa_local_controller_daemon_0",
            "__tapa_control_worker_0_launch",
            "__tapa_control_worker_0_reset",
            "__tapa_control_worker_0_completion",
        ],
        &[],
    );
    assert_eq!(top.matches("tapa_control_pipeline #(").count(), 3, "{top}");
    check(top, &[".WIDTH(19)", "wire [16:0] __tapa_control_worker_0__field0;", "assign __tapa_control_worker_0__field0 = n;", "assign __tapa_control_worker_0__launch_input = {__tapa_control_worker_0__field0, __tapa_control_release, __tapa_control_start}", "assign worker_0__count = __tapa_control_worker_0__launch_output[18:2]", ".FLUSH_CYCLES(7)", "assign ap_rst = !__tapa_control_fabric_reset_n", ".fabric_reset_n(__tapa_control_fabric_reset_n)", "(* max_fanout = 256 *) wire ap_rst;", ".ap_rst_n(__tapa_control_worker_0__reset_n)", "assign __tapa_control_daemon_0__reset_n = ap_rst_n", ".AUTORUN(1)", ".launch_start(__tapa_control_daemon_0__launch_output)", ".child_ready(daemon_0__ap_ready)", ".ap_ready(daemon_0__ap_ready)",], &["__tapa_control_daemon_0_completion", ".ap_done(daemon_0__ap_done)"]);
    lint_distributed_top(&state, top);
}

fn add_top_pin(state: &mut TopologyWithRtl, pin: &str) {
    let pins = parse_module(&format!("module top({pin}); endmodule"));
    std::sync::Arc::make_mut(state.module_map.get_mut("top").unwrap())
        .ports
        .extend(pins.ports);
}

#[test]
fn the_routed_reset_is_derived_from_the_instance_name() {
    // A retained input owns the usual worker reset spelling. Both children
    // must keep distinct, private resets and their physical instance names.
    let mut state = distributed_control_state();
    add_top_pin(&mut state, "input __tapa_control_worker_0__reset_n");
    let manifest = generate_manifest(&mut state);
    let top = rtl_file(&manifest, "top.v");
    check(
        top,
        &[
            "input wire __tapa_control_worker_0__reset_n",
            ".ap_rst_n(__tapa_control__worker_0__reset_n)",
            ".ap_rst_n(__tapa_control__daemon_0__reset_n)",
            "__tapa_control_worker_0_reset (",
        ],
        &[".ap_rst_n(__tapa_control_worker_0__reset_n)"],
    );
    lint_distributed_top(&state, top);
}

/// Start each malformed placement from the same valid HLS interfaces.
#[track_caller]
fn reject_plan(valid: &TopologyWithRtl, expected: &str, change: impl FnOnce(&mut FloorplanResult)) {
    let mut state = valid.clone();
    change(state.floorplan.as_mut().unwrap());
    reject_preserving_modules(state, &[expected]);
}

#[test]
fn test_generate_rtl_rejects_malformed_control_without_mutation() {
    // Empty original uppers have no planned control vertex. An original
    // invocation of an empty upper still owns a scope, even with no leaves.
    for has_scope in [false, true] {
        let source = design(
            "top",
            "xilinx-hls",
            [
                task("top", "upper", |top| {
                    if has_scope {
                        top["tasks"] = json!({"empty": [{"args": {}}]});
                    }
                }),
                plain("empty", "upper"),
            ],
        );
        let mut state = prepare(source, &[&module_src("top", &[HANDSHAKE])]);
        state.flat_projection =
            Some(tapa_ir::transforms::flatten_with_origins(&state.design).unwrap());
        state.floorplan = Some(common::empty_floorplan((2, 1)));
        if has_scope {
            reject_preserving_modules(state, &["missing global controller placement"]);
        } else {
            let manifest = generate_rtl(&mut state)
                .expect("empty source top has no distributed controller to place");
            assert!(manifest.files().contains_key("rtl/top_fsm.v"));
        }
    }

    // Matching RTL widths cannot turn a stream declaration into a scalar.
    let valid = distributed_control_state();
    let mut stream = valid.clone();
    stream.design.tasks.get_mut("worker").unwrap().ports[0].cat = tapa_ir::ArgCategory::Istream;
    let mismatch = "a scalar argument cannot bind the `istream` port `worker.count`";
    reject_preserving_modules(stream.clone(), &[mismatch]);
    stream.floorplan = None;
    reject_preserving_modules(stream, &[mismatch]);

    let mut missing = valid.clone();
    // Preparing a custom RTL shell before this failure must leave no header behind.
    missing.design.tasks.get_mut("worker").unwrap().synth = tapa_ir::SynthTarget::Ignore;
    missing.module_map.remove("worker");
    missing.floorplan.as_mut().unwrap().routes.remove(1);
    reject_preserving_modules(missing, &["missing its Reset route"]);

    reject_plan(&valid, "more than one Launch route", |plan| {
        plan.routes.push(plan.routes[0].clone());
    });
    reject_plan(&valid, "inconsistent direction", |plan| {
        plan.routes[0].route.reverse();
    });
    // Equal latencies and endpoints do not imply equal register placement.
    reject_plan(
        &valid,
        "Launch and Reset routes must be identical",
        |plan| {
            plan.routes[1].reg_regions[0] = (1, 0);
        },
    );
    reject_plan(&valid, "unexpected control_s_axi_U placement", |plan| {
        plan.regions
            .insert("control_s_axi_U".into(), tapa_ir::Coor::slot(0, 0));
    });

    let mut missing_s_axi = valid;
    missing_s_axi.module_map.insert(
        "top".to_string(),
        parse_module(&module_src(
            "top",
            &[
                HANDSHAKE,
                "input wire s_axi_control_AWVALID",
                "input wire [16:0] n",
            ],
        ))
        .into(),
    );
    reject_preserving_modules(missing_s_axi, &["missing placement 'control_s_axi_U'"]);
}

#[test]
fn test_generate_rtl_rejects_control_scalar_width_mismatch_without_mutation() {
    for msb in ["15", "COUNT_WIDTH - 1"] {
        let mut state = distributed_control_state();
        let rtl = format!(
            "module worker #(parameter COUNT_WIDTH = 16) (\n\
             input wire ap_clk, input wire ap_rst_n, input wire ap_start,\n\
             output wire ap_done, output wire ap_idle, output wire ap_ready,\n\
             input wire [{msb}:0] count\n\
             );\nendmodule"
        );
        state
            .module_map
            .insert("worker".to_string(), parse_module(&rtl).into());
        reject_preserving_modules(
            state,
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
    let mut plan = common::control_floorplan(
        [(1, 0), (0, 0)],
        PipelineScheme::Single,
        &[(instance, true)],
    );
    plan.routes.splice(0..0, routes);
    plan
}

#[test]
fn test_generate_rtl_control_launch_packs_direct_mmap_offset() {
    let mut state = direct_axi_state(None);
    state.floorplan = Some(memory_floorplan("reader#0", direct_axi_routes()));

    let manifest = generate_manifest(&mut state);
    let top = rtl_file(&manifest, "top.v");
    check(top, &[".WIDTH(66)", "assign __tapa_control_reader_0__field0 = mem_offset;", "assign __tapa_control_reader_0__launch_input = {__tapa_control_reader_0__field0, __tapa_control_release, __tapa_control_start}", "assign reader_0__data_offset = __tapa_control_reader_0__launch_output[65:2]", ".FLUSH_CYCLES(8)"], &[]);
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

fn direct_axi_state(routes: Option<Vec<PipelineRoute>>) -> TopologyWithRtl {
    direct_axi_state_with(routes, 32, &reader_module(32))
}

/// HLS may give `reader` a bus wider than the elements of its mmap.
fn direct_axi_state_with(
    routes: Option<Vec<PipelineRoute>>,
    element_width: u32,
    reader_src: &str,
) -> TopologyWithRtl {
    use std::collections::BTreeMap;

    let port = |name| typed_mmap_port(name, "int*", element_width);
    let [mut top, reader] = memory_tasks("reader", port("mem"), port("data"), 1);
    top.1["tasks"]["reader"][0]["name"] = "reader#0".into();
    let graph = design("top", "xilinx-hls", [top, reader]);
    let mut state = prepare(
        graph,
        &[
            &module_src("top", &[HANDSHAKE, "input wire [63:0] mem_offset"]),
            reader_src,
        ],
    );
    state.floorplan = routes.map(|routes| FloorplanResult {
        regions: BTreeMap::from([(direct_axi_endpoint().instance, tapa_ir::Coor::slot(0, 0))]),
        routes,
        ..common::empty_floorplan((2, 1))
    });
    state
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
            check(top, &[&format!("{assign} {value};")], &[]);
        }
    }
}

#[test]
fn test_generate_rtl_floorplanned_direct_axi_pipelines_all_five_channels() {
    let mut state = direct_axi_state(Some(direct_axi_routes()));
    let manifest = generate_manifest(&mut state);
    let top_v = rtl_file(&manifest, "top.v");

    check_axi_pipelines(top_v, "mem", &["ar", "r", "aw", "w", "b"]);
    for body_level in 0..5 {
        check(top_v, &[format!(".BODY_LEVEL({body_level})").as_str()], &[]);
    }
    check(top_v, &[".m_axi_data_ARADDR(__tapa_axi_mem_child_ARADDR)", ".if_full_n(__tapa_axi_mem_child_ARREADY)", ".if_write(__tapa_axi_mem_child_ARVALID)", ".if_empty_n(m_axi_mem_ARVALID)", ".if_read(m_axi_mem_ARREADY)", ".if_full_n(m_axi_mem_RREADY)", ".if_write(m_axi_mem_RVALID)", ".if_empty_n(__tapa_axi_mem_child_RVALID)", ".if_read(__tapa_axi_mem_child_RREADY)", ".if_din({__tapa_axi_mem_child_ARADDR, __tapa_axi_mem_child_ARBURST, __tapa_axi_mem_child_ARID, __tapa_axi_mem_child_ARLEN, __tapa_axi_mem_child_ARSIZE})", "output wire [2:0] m_axi_mem_ARID"], &[]);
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
        reader.replace("[127:0] m_axi_data_RDATA", "[2*64-1:0] m_axi_data_RDATA"),
        reader,
    ] {
        let mut state = direct_axi_state_with(None, 96, &child);
        let manifest = generate_manifest(&mut state);
        let top_v = rtl_file(&manifest, "top.v");
        check(
            top_v,
            &[
                "input wire [127:0] m_axi_mem_RDATA",
                "output wire [127:0] m_axi_mem_WDATA",
                "output wire [15:0] m_axi_mem_WSTRB",
            ],
            &["[95:0]"],
        );
    }

    // A single physical bus cannot carry two conflicting known widths.
    for floorplan in [None, Some(Vec::new())] {
        let child =
            reader_module(128).replace("[127:0] m_axi_data_WDATA", "[63:0] m_axi_data_WDATA");
        let state = direct_axi_state_with(floorplan, 96, &child);
        reject_preserving_modules(
            state,
            &[
                "conflicting data widths",
                "m_axi_data_WDATA",
                "64 bits",
                "128",
            ],
        );
    }
}

/// An existing upper HLS pin may only provide the generated interface
/// when its direction and resolved physical width match the leaf bus.
#[test]
fn generated_axi_rejects_conflicting_upper_ports() {
    for declaration in ["input [127:0]", "output [63:0]", "output [4294967295:0]"] {
        let child = reader_module(128);
        let mut state = direct_axi_state_with(None, 96, &child);
        add_top_pin(&mut state, &format!("{declaration} m_axi_mem_WDATA"));
        reject_preserving_modules(
            state,
            &["module `top`", "output wire [127:0] m_axi_mem_WDATA"],
        );
    }
}

#[test]
fn test_generate_rtl_co_located_direct_axi_preserves_original_wiring() {
    let mut without_floorplan = direct_axi_state(None);
    let without_manifest = generate_manifest(&mut without_floorplan);
    let mut co_located = direct_axi_state(Some(Vec::new()));
    let co_located_manifest = generate_manifest(&mut co_located);

    assert_eq!(
        rtl_file(&without_manifest, "top.v"),
        rtl_file(&co_located_manifest, "top.v"),
        "a co-located endpoint must preserve the direct RTL byte-for-byte"
    );
}

#[test]
fn test_generate_rtl_rejects_incomplete_or_inconsistent_direct_axi_routes() {
    let valid = direct_axi_state(Some(direct_axi_routes()));
    reject_plan(&valid, "partial AXI route set", |plan| {
        plan.routes.pop();
    });
    reject_plan(&valid, "more than one ReadAddress route", |plan| {
        plan.routes.push(plan.routes[0].clone());
    });
    reject_plan(&valid, "unknown direct M-AXI endpoint", |plan| {
        let RoutedChannel::Axi { endpoint, .. } = &mut plan.routes[0].channel else {
            panic!("expected an AXI channel");
        };
        endpoint.top_port = "other".into();
    });
    reject_plan(
        &valid,
        "Body region `SLOT_X1Y1` is not on its route",
        |plan| {
            plan.routes[0].reg_regions.push((1, 1));
        },
    );
    reject_plan(&valid, "route must start at child slot", |plan| {
        plan.routes[0].route.reverse();
    });
}

#[test]
fn test_generate_rtl_does_not_reemit_lower_modules() {
    let prog = child_design(json!([{"args": {}}]));
    let manifest = run_manifest(
        prog,
        &[
            &stub("top"),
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
        Channel {
            fifo: "small_fifo",
            output: "small",
            input: "small_in",
            element: ("uint8_t", 8),
            pin_msb: 8,
        },
        Channel {
            fifo: "wide_fifo",
            output: "wide",
            input: "wide_in",
            element: ("uint32_t", 32),
            pin_msb: 32,
        },
    ];
    let manifest = generate_manifest(&mut fifo_state(2, "_s", &channels));
    let top_v = rtl_file(&manifest, "top.v");
    check(
        top_v,
        &[
            "small_fifo_fifo",
            ".DATA_WIDTH(9)",
            "wire [8:0] small_fifo_dout;",
            "wire [8:0] small_fifo_din;",
            "wide_fifo_fifo",
            ".DATA_WIDTH(33)",
            "wire [32:0] wide_fifo_dout;",
            "wire [32:0] wide_fifo_din;",
        ],
        &[],
    );
}

// Multi-thread mmap: two children sharing an mmap arg

#[test]
fn test_generate_rtl_multithread_mmap() {
    let top = memory_parent("top", mmap_port("mem"), &[("worker", "data"); 2]);
    let worker = mmap_leaf("worker", "data");
    let prog = design("top", "xilinx-hls", [top, worker]);

    let manifest = run_manifest(prog, &[&stub("top"), &stub("worker")]);

    let top_v = rtl_file(&manifest, "top.v");

    check(
        top_v,
        &[
            "axi_crossbar #(",
            ".S_COUNT(2)",
            ".M_COUNT(1)",
            ".s_axi_araddr({m_axi_mem_s1_ARADDR, m_axi_mem_s0_ARADDR})",
        ],
        &[],
    );
    assert!(manifest
        .support_asset_files()
        .any(|(path, _)| path == "rtl/axi_crossbar.v"));
    assert!(!manifest
        .design_files()
        .any(|(path, _)| path == "rtl/axi_crossbar_2x1.v"));
}

#[test]
fn crossbar_slaves_keep_public_memories_and_pins_separate() {
    let top = task("top", "upper", |t| {
        t["ports"] = json!([
            mmap_port("mem"), mmap_port("mem_s0"), mmap_port("mem_s0_tapa"),
            {"cat": "scalar", "name": "m_axi_mem_s1_ARADDR", "type": "uint64_t", "width": 64}
        ]);
        let calls = ["mem", "mem", "mem_s0", "mem_s0_tapa"];
        t["tasks"]["reader"] = json!(calls.map(|arg| json!({"args": {"data": mmap_arg(arg)}})));
    });
    let prog = design("top", "xilinx-hls", [top, mmap_leaf("reader", "data")]);
    let header = module_src(
        "top",
        &[
            HANDSHAKE,
            "input wire [63:0] mem_offset, mem_s0_offset, mem_s0_tapa_offset, m_axi_mem_s1_ARADDR",
        ],
    );
    let mut state = prepare(prog, &[&header, &reader_module(32)]);
    let manifest = generate_manifest(&mut state);
    let top = rtl_file(&manifest, "top.v");
    // The child signatures alone imply the same public masters.
    state.design.tasks.get_mut("top").unwrap().ports.clear();
    let sparse = generate_manifest(&mut state);
    assert_eq!(top, rtl_file(&sparse, "top.v"));
    check(
        top,
        &[
            ".s_axi_araddr({m_axi_mem_s1_tapa_ARADDR, m_axi_mem_s0_tapa_tapa_ARADDR})",
            "output wire [63:0] m_axi_mem_s0_ARADDR",
            "output wire [63:0] m_axi_mem_s0_tapa_ARADDR",
            "input wire [63:0] m_axi_mem_s1_ARADDR",
        ],
        &[],
    );
    // Request and response must reach the same reader in both directions.
    let buses = ["mem_s0_tapa_tapa", "mem_s1_tapa", "mem_s0", "mem_s0_tapa"];
    for (i, bus) in buses.into_iter().enumerate() {
        let (_, body) = top.split_once(&format!("reader reader_{i} (")).unwrap();
        let (pins, _) = body.split_once(");").unwrap();
        for pin in ["ARADDR", "ARREADY", "RDATA", "RREADY"] {
            check(
                pins,
                &[&format!(".m_axi_data_{pin}(m_axi_{bus}_{pin})")],
                &[],
            );
        }
    }
}

#[test]
fn test_generate_rtl_nested_shared_mmap_threads() {
    // `mid` internally shares its mmap between two leaves; `top`
    // shares `mem` between `mid` and a plain leaf. The top-level
    // crossbar must provision the aggregated per-slave thread
    // counts (leaf: 1, mid: 2), not a flat 1.
    let prog = nested_shared_mmap(mmap_port("mem"), "d");
    let manifest = run_manifest(prog, &[&stub("top"), &stub("mid"), &stub("leaf")]);

    // mid's own crossbar arbitrates two leaves, 1 thread each.
    let mid_v = rtl_file(&manifest, "mid.v");
    check(mid_v, &[".S_THREADS({32'd1, 32'd1})"], &[]);

    // top's crossbar: slave 0 = leaf (1 thread), slave 1 = mid
    // (2 aggregated threads). Task iteration is alphabetical.
    let top_v = rtl_file(&manifest, "top.v");
    check(top_v, &[".S_THREADS({32'd2, 32'd1})"], &[]);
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
    let prog = design("top", "xilinx-hls", [top, mid, mmap_leaf("leaf", "d")]);
    let manifest = run_manifest(prog, &[&stub("top"), &stub("mid"), &stub("leaf")]);
    let top = rtl_file(&manifest, "top.v");
    let mid = rtl_file(&manifest, "mid.v");
    for (i, (a, m)) in [("a_0", "m_0"), ("a_1", "m_1"), ("a_0_tapa", "m_1_tapa")]
        .into_iter()
        .enumerate()
    {
        check(
            top,
            &[
                &format!(".m_axi_{m}_ARADDR(m_axi_{a}_ARADDR)"),
                &format!(".{m}_offset(mid_0__{m}_offset)"),
                &format!(".mid_0__{m}_offset_in({a}_offset)"),
            ],
            &["m[", "a["],
        );
        check(
            mid,
            &[
                &format!(".m_axi_d_ARADDR(m_axi_{m}_ARADDR)"),
                &format!(".d_offset(leaf_{i}__d_offset)"),
                &format!(".leaf_{i}__d_offset_in({m}_offset)"),
            ],
            &["m["],
        );
    }
    check(
        rtl_file(&manifest, "top_fsm.v"),
        &[
            "mid_0__m_0_offset_in",
            "mid_0__m_1_offset",
            "mid_0__m_1_tapa_offset",
        ],
        &["m["],
    );
}

fn hmap_workers(channels: u32, workers: usize) -> tapa_ir::Design {
    let tasks = memory_tasks(
        "worker",
        hmap_port("mem", channels),
        mmap_port("data"),
        workers,
    );
    design("top", "xilinx-hls", tasks)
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
    let prog = design("top", "xilinx-hls", [top, mid, leaf]);

    // HLS widened the reader to sixteen floats per beat. Both
    // crossbars must still split the host buffer every 1024 floats.
    let reader = compact_axi_module("leaf", "data", 512, "data_offset");
    let manifest = run_manifest(prog, &[&stub("top"), &stub("mid"), &reader]);

    check(
        rtl_file(&manifest, "top.v"),
        &[
            ".DATA_WIDTH(512)",
            ".M_BASE_ADDR({64'd4096, 64'd0})",
            ".S_COUNT(3)",
            ".M_COUNT(2)",
            ".S_THREADS({32'd2, 32'd2, 32'd1})",
            ".m_axi_data_ARADDR(m_axi_h_s0_ARADDR)",
            ".m_axi_g_0_ARADDR(m_axi_h_s1_ARADDR)",
            ".m_axi_g_1_ARADDR(m_axi_h_s2_ARADDR)",
            ".g_0_offset(mid_0__g_0_offset)",
            ".g_1_offset(mid_0__g_1_offset)",
            ".mid_0__g_0_offset_in(64'd0)",
            ".mid_0__g_1_offset_in(64'd4096)",
        ],
        &["m_axi_g_ARADDR"],
    );
    check(
        rtl_file(&manifest, "mid.v"),
        &[
            ".S_COUNT(2)",
            ".M_COUNT(2)",
            "assign m_axi_g_1_ARADDR = (g_1_offset + m_axi_g_1_ARADDR_raw[11:0]);",
        ],
        &[],
    );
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
    let mut prog = design("top", "xilinx-hls", [top, outer, mid, leaf]);
    prog.schema_version = tapa_ir::graph::SCHEMA_VERSION;
    prog.validate().unwrap();
    let mut state = prepare(
        prog,
        &[&stub("top"), &stub("outer"), &stub("mid"), &stub("leaf")],
    );
    state.flat_projection = Some(tapa_ir::transforms::flatten_with_origins(&state.design).unwrap());
    state.data_design().validate().unwrap();

    check(
        rtl_file(&generate_manifest(&mut state), "top.v"),
        &[
            "outer_0_top__s_0_offset <= 64'd0;",
            "outer_0_top__s_1_offset <= 64'd4096;",
            "outer_0_top__unused_1_offset <= 64'd4096;",
            "outer_0_top__plain_offset <= 64'd0;",
            "mid_0_outer_0_top__g_0_offset <= outer_0_top__s_0_offset;",
            "mid_0_outer_0_top__g_1_offset <= outer_0_top__s_1_offset;",
            "assign __tapa_control_leaf_0__field0 = 64'd0;",
        ],
        &["mid_0_outer_0_top__g_offset"],
    );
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
        let bind = mmap_arg("mem");
        let top = task("top", "upper", |t| {
            t["ports"] = json!([mem]);
            t["tasks"] = json!({"copy": [{"args": {"src": bind, "dst": bind}}]});
        });
        let copy = task("copy", "lower", |t| {
            t["ports"] = json!([port("src"), port("dst")]);
        });
        let prog = design("top", "xilinx-hls", [top, copy]);

        let manifest = run_manifest(prog, &[&stub("top"), &stub("copy")]);

        let crossbar = format!(".M_COUNT({})", chan_count.unwrap_or(1));
        check(
            rtl_file(&manifest, "top.v"),
            &[
                ".S_COUNT(2)",
                &crossbar,
                ".m_axi_dst_ARADDR(m_axi_mem_s0_ARADDR)",
                ".m_axi_src_ARADDR(m_axi_mem_s1_ARADDR)",
                ".m_axi_dst_RREADY(m_axi_mem_s0_RREADY)",
                ".m_axi_src_RREADY(m_axi_mem_s1_RREADY)",
            ],
            &[],
        );
    }
}

/// The address participates in the same case-insensitive namespace as
/// surrounding scalars, both at the top and in an upper child.
#[test]
fn upper_memory_inputs_follow_the_projected_hls_signature() {
    let ports = json!([
        int_scalar("MEM_OFFSET"),
        mmap_port("mem"),
        int_scalar("Mem_Offset")
    ]);
    let shell = |name, child: &str| {
        task(name, "upper", |t| {
            t["ports"] = ports.clone();
            t["tasks"] = json!({(child):[{"args":{
                "mem":mmap_arg("mem"), "MEM_OFFSET":{"cat":"scalar","arg":"MEM_OFFSET"},
                "Mem_Offset":{"cat":"scalar","arg":"Mem_Offset"}
            }}]});
        })
    };
    let leaf = task("leaf", "lower", |t| t["ports"] = ports.clone());
    let prog = design(
        "top",
        "xilinx-hls",
        [shell("top", "mid"), shell("mid", "leaf"), leaf],
    );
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
    let manifest = run_manifest(prog, &[&stub("leaf"), &rtl("top"), &rtl("mid")]);
    check(
        rtl_file(&manifest, "top.v"),
        &[
            ".mem_offset_r(mid_0__mem_offset)",
            ".mid_0__mem_offset_in(mem_offset_r)",
            ".Mem_Offset_r_r(mid_0__Mem_Offset)",
            ".mid_0__Mem_Offset_in(Mem_Offset_r_r)",
        ],
        &[],
    );
    check(
        rtl_file(&manifest, "mid.v"),
        &[".leaf_0__mem_offset_in(mem_offset_r)"],
        &[],
    );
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
    let prog = design("top", "xilinx-hls", [mid, top]);

    let manifest = run_manifest(prog, &[&stub("top"), &axi_id_module("mid", "data", 2)]);

    let top_v = rtl_file(&manifest, "top.v");
    check(
        top_v,
        &[
            "output wire [1:0] m_axi_elems_ARID",
            ".m_axi_data_ARID(m_axi_elems_ARID)",
        ],
        &[],
    );
}

/// A one-bit client and a two-bit client share a crossbar. Only the
/// narrow client's outgoing IDs need zero extension.
#[track_caller]
fn check_crossbar_ids(top: &str, child: &str, narrow: &str, wide: &str) {
    for id in ["ARID", "AWID", "BID", "RID"] {
        let signal = format!("{narrow}_{id}");
        check(
            top,
            &[
                &format!("wire [1:0] {signal};"),
                &format!(".{child}_{id}({signal}[0:0])"),
                &format!(".m_axi_data_{id}({wide}_{id})"),
            ],
            &[&format!(".{child}_{id}({signal})")],
        );
    }
    for id in ["ARID", "AWID"] {
        check(
            top,
            &[&format!("assign {narrow}_{id}[1:1] = 1'd0;")],
            &[&format!("assign {wide}_{id}[1:1]")],
        );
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
    let prog = design("top", "xilinx-hls", [leaf, mid, top]);

    let manifest = run_manifest(
        prog,
        &[
            &stub("top"),
            &axi_id_module("leaf", "mmap", 1),
            &axi_id_module("mid", "data", 2),
        ],
    );

    let top_v = rtl_file(&manifest, "top.v");
    check_crossbar_ids(top_v, "m_axi_mmap", "m_axi_elems_s0", "m_axi_elems_s1");
}

/// An `async_mmap` bridge on a crossbar slave whose ID wires are wider than
/// its own takes their low bits, as a narrow direct child does, so only the
/// crossbar's padding drives the upper ones.
#[test]
fn test_generate_rtl_parent_crossbar_slices_async_mmap_bridge_ids() {
    let [mut top, copy] = async_copy_tasks("mem", "mem", 1);
    top.1["tasks"]["mid"] = json!([{"args": {"data": mmap_arg("mem")}}]);
    let data = typed_mmap_port("data", "Elem*", 512);
    let mid = memory_parent("mid", data, &[]);
    let prog = design("top", "xilinx-hls", [top, copy, mid]);

    let manifest = run_manifest(
        prog,
        &[
            &module_src("top", &[HANDSHAKE]),
            ASYNC_COPY_MODULE_SRC,
            &axi_id_module("mid", "data", 2),
        ],
    );

    let top_v = rtl_file(&manifest, "top.v");
    check_crossbar_ids(top_v, "m_axi", "m_axi_mem_s0", "m_axi_mem_s1");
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
            &stub("Store"),
            &stub("VecTop"),
            &axi_id_module("Awide", "data", 2),
            &axi_id_module("Leaf", "mmap", 1),
        ],
    );

    let top_v = rtl_file(&manifest, "VecTop.v");
    check_crossbar_ids(top_v, "m_axi_mmap", "m_axi_elems_s1", "m_axi_elems_s0");
}

#[test]
fn test_generate_rtl_hmap_uses_parent_channels() {
    let prog = hmap_workers(2, 2);
    let manifest = run_manifest(
        prog,
        &[
            &stub("worker"),
            &module_src(
                "top",
                &[
                    "input wire [63:0] mem_0_offset",
                    "input wire [63:0] mem_1_offset",
                    "input wire [63:0] m_axi_mem_0_ARADDR_raw, m_axi_mem_0_ARADDR_raw_tapa",
                ],
            ),
        ],
    );

    let top_v = rtl_file(&manifest, "top.v");
    check(
        top_v,
        &[
            "m_axi_mem_0_ARADDR",
            "m_axi_mem_1_ARADDR",
            ".m_axi_data_ARADDR(m_axi_mem_s0_ARADDR)",
            ".m_axi_data_ARADDR(m_axi_mem_s1_ARADDR)",
            "axi_crossbar__mem",
            "input wire [63:0] m_axi_mem_0_ARADDR_raw,",
            ".m_axi_araddr({m_axi_mem_1_ARADDR_raw, m_axi_mem_0_ARADDR_raw_tapa_tapa})",
            "assign m_axi_mem_0_ARADDR = (mem_0_offset + m_axi_mem_0_ARADDR_raw_tapa_tapa[11:0])",
            "assign m_axi_mem_1_ARADDR = (mem_1_offset + m_axi_mem_1_ARADDR_raw[11:0])",
            ".worker_0__data_offset_in(64'd0)",
            ".worker_1__data_offset_in(64'd0)",
        ],
        &[],
    );
}

/// The child scalar and the first slave's data pin would both be
/// `m_axi_mem__s0_WDATA`. The original shell has no AXI declarations.
#[test]
fn generated_master_prefix_keeps_child_scalars_off_the_bus() {
    let [mut top, mut worker] = memory_tasks("worker", hmap_port("mem_", 1), mmap_port("data"), 1);
    worker.1["ports"] = json!([mmap_port("data"), int_scalar("s0_WDATA")]);
    let call = &mut top.1["tasks"]["worker"][0];
    call["name"] = "m_axi_mem".into();
    call["args"]["s0_WDATA"] = json!({"cat": "scalar", "arg": "32'd7"});
    let graph = design("top", "xilinx-hls", [top, worker]);
    let manifest = run_manifest(graph, &[&stub("top"), &stub("worker")]);
    check(
        rtl_file(&manifest, "top.v"),
        &[
            ".s_axi_wdata(m_axi_mem__s0_WDATA)",
            ".s0_WDATA(__tapa_child_",
        ],
        &[".s0_WDATA(m_axi_mem__s0_WDATA)"],
    );
}

#[test]
fn test_generate_rtl_single_channel_hmap_keeps_indexed_channel() {
    let prog = hmap_workers(1, 1);
    let manifest = run_manifest(
        prog,
        &[
            &stub("worker"),
            &module_src("top", &["input wire [63:0] mem_0_offset"]),
        ],
    );

    let top_v = rtl_file(&manifest, "top.v");
    check(
        top_v,
        &[
            "m_axi_mem_0_ARADDR",
            "m_axi_mem_0_ARADDR_raw",
            "assign m_axi_mem_0_ARADDR = (mem_0_offset + m_axi_mem_0_ARADDR_raw[11:0])",
            ".worker_0__data_offset_in(64'd0)",
        ],
        &["output wire [63:0] m_axi_mem_ARADDR"],
    );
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
        let graph = design("top", "xilinx-hls", tasks);
        reject_preserving_modules(
            prepare(graph, &[&stub("top"), &stub("worker")]),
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

/// A 512-bit memory read by one or more async copies.
fn async_copy_tasks(memory: &str, port: &str, copies: usize) -> [(String, Value); 2] {
    let mut child = typed_mmap_port(port, "Elem*", 512);
    child["cat"] = "async_mmap".into();
    memory_tasks("copy", typed_mmap_port(memory, "Elem*", 512), child, copies)
}

fn async_mmap_state(floorplanned: bool, port: &str, child: &str) -> TopologyWithRtl {
    use tapa_ir::{async_mmap_bridge_instance_name, Coor};

    let prog = design("top", "xilinx-hls", async_copy_tasks("chan[0]", port, 1));
    let mut state = prepare(prog, &[&module_src("top", &[HANDSHAKE]), child]);

    if floorplanned {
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
        state.floorplan = Some(plan);
    }
    state
}

#[test]
fn an_async_binding_inheriting_a_plain_mmap_width_still_needs_one_beat() {
    let mut state = async_mmap_state(false, "mem", ASYNC_COPY_MODULE_SRC);
    state.design.tasks.get_mut("copy").unwrap().ports.clear();
    state.design.tasks.get_mut("top").unwrap().ports[0].width = 2048;
    let err = state.aggregate_mmap_connections("top").unwrap_err();
    assert!(err.to_string().contains("one AXI beat"), "{err}");
}

#[test]
fn indexed_async_child_uses_the_rtl_name_for_both_sides_of_the_bridge() {
    let child = ASYNC_COPY_MODULE_SRC.replace("mem_", "mem_0_");
    for planned in [false, true] {
        let mut state = async_mmap_state(planned, "mem[0]", &child);
        check(
            rtl_file(&generate_manifest(&mut state), "top.v"),
            &[
                "async_mmap #(",
                ".mem_0_read_addr_s_din(",
                ".mem_0_read_addr_offset(copy_0__mem_0_offset)",
            ],
            &["mem[0]"],
        );
    }
}

/// The reader and its parent expose the same HLS pin groups.
fn reader_manifest(
    ports: Value,
    args: &Value,
    fifos: Value,
    pins: &str,
) -> tapa_codegen::ArtifactManifest {
    let tasks = forwarding_tasks("reader", ports, args, fifos);
    let source = |name: &str| format!("module {name}({pins}); endmodule");
    run_manifest(
        design("top", "xilinx-hls", tasks),
        &[&source("top"), &source("reader")],
    )
}

/// HLS collapses one-element arrays. All three streams still own
/// distinct data, handshake and peek groups at both levels.
#[test]
fn indexed_and_single_streams_with_the_same_stem_bind_separately() {
    for (count, array, peek, single) in
        [(1, "q_s", "q_peek", "q_0"), (2, "q_0", "q_peek_0", "q_0_s")]
    {
        let ports = json!([
            {"cat":"istream","name":"q_0","type":"int","width":32},
            {"cat":"istreams","name":"q","type":"int","width":32,"chan_count":count},
            {"cat":"istream","name":"q_0_s","type":"int","width":32}
        ]);
        let mut args = json!({});
        let mut fifos = json!({});
        for name in ["q[0]", "q_0", "q_0_s"] {
            args[name] = json!({"arg":name,"cat":"istream"});
            fifos[name] = json!({"consumed_by":["reader",0]});
        }
        let groups = [
            (array, peek, array),
            ("q_0_s", "q_0_peek", single),
            ("q_0_s_s", "q_0_s_peek", "q_0_s_s"),
        ];
        let pins = groups
            .into_iter()
            .flat_map(|(p, q, _)| [p, q])
            .map(|pin| format!("input [32:0] {pin}_dout, input {pin}_empty_n, output {pin}_read"))
            .collect::<Vec<_>>()
            .join(", ");
        let files = reader_manifest(ports, &args, fifos, &pins);
        let rtl = rtl_file(&files, "top.v");
        for (primary, peek, wire) in groups {
            check(
                rtl,
                &[
                    &format!(".{primary}_read({wire}_read)"),
                    &format!(".{primary}_empty_n({wire}_empty_n)"),
                    &format!(".{peek}_dout({wire}_dout)"),
                ],
                &[],
            );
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
        let ports = order.map(
            |name| json!({"cat":"istreams","name":name,"type":"int","width":32,"chan_count":2}),
        );
        let files = reader_manifest(json!(ports), &args, json!({}), &pins);
        check(
            rtl_file(&files, "top.v"),
            &[
                &format!("input wire [32:0] {primary}_dout"),
                &format!(".{primary}_read({primary}_read)"),
                &format!(".{peek}_dout(q_0_dout)"),
            ],
            &[&format!("input wire [32:0] {peek}_dout")],
        );
    }
}

/// HLS keeps a colliding FIFO pin and renames the scalar. A collision
/// with the peek base can also rename all three pins of that FIFO.
#[test]
fn stream_and_scalar_aliases_bind_once_to_their_own_pins() {
    let mut ports = vec![json!({"cat":"istream", "name":"items", "type":"int", "width":32})];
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
    let manifest = reader_manifest(Value::Array(ports), &args, json!({}), pins);
    let rtl = rtl_file(&manifest, "top.v");
    check(
        rtl,
        &[
            ".ap_start(reader_0__ap_start__)",
            r".\ap_start_r_r (reader_0__ap_start)",
            ".ap_start_r(reader_0__ap_start_r)",
            ".ap_start_(reader_0__ap_start_)",
            ".ap_done_r(reader_0__ap_done)",
            ".AP_DONE_r31(reader_0__AP_DONE)",
            ".AP_DONE_r_r(reader_0__AP_DONE_r)",
            ".ap_done_r_r_r(reader_0__ap_done_r)",
            ".logic_r(reader_0__logic)",
            ".LOGIC_r_r(reader_0__LOGIC)",
            r".reader_0__ap_start_in(\ap_start_r_r )",
            ".s_axi_control_AWVALID(reader_0__s_axi_control_AWVALID)",
            ".items_s_dout(items_s_dout)",
            ".items_s_empty_n(items_s_empty_n)",
            r".\items_peek7_dout (items_s_dout)",
            ".items_peek7_empty_n(items_s_empty_n)",
            ".items_V_dout(reader_0__items_V_dout)",
            ".items_s_empty_n_r_r(reader_0__items_s_empty_n)",
            ".items_s_empty_n_r(reader_0__items_s_empty_n_r)",
            ".items_peek_r(reader_0__items_peek)",
            ".reader_0__items_s_empty_n_in(items_s_empty_n_r_r)",
            ".reader_0__items_peek_in(items_peek_r)",
        ],
        &[
            "control_s_axi_U",
            r"input wire [32:0] \items_peek7_dout",
            "input wire items_peek7_empty_n",
            "output wire items_peek7_read",
        ],
    );
}

/// Vitis HLS 2025.2 keeps these scalars on a FIFO leaf. On a direct
/// interface, `mem_r` becomes `mem_r_r` and the base address becomes `mem_r1`.
#[test]
fn scalar_pins_cannot_select_or_drive_a_memory_interface() {
    use serde_json::from_value;

    let direct = compact_axi_module("copy", "mem", 512, "mem_r1");
    for (fifo, rtl, offset, scalar) in [
        (true, ASYNC_COPY_MODULE_SRC, "mem_read_addr_offset", "mem_r"),
        (false, direct.as_str(), "mem_r1", "mem_r_r"),
    ] {
        let inputs = format!(
            "input wire [31:0] mem_offset, {scalar}, mem_read_addr_tag_din, input wire ap_clk"
        );
        let rtl = rtl.replace("input wire ap_clk", &inputs);
        let mut state = async_mmap_state(fifo, "mem", &rtl);
        for name in ["mem_offset", "mem_r", "mem_read_addr_tag_din"] {
            let copy = state.design.tasks.get_mut("copy").unwrap();
            copy.ports.push(from_value(int_scalar(name)).unwrap());
            let top = state.design.tasks.get_mut("top").unwrap();
            let args = &mut top.tasks.get_mut("copy").unwrap()[0].args;
            let arg = json!({"cat": "scalar", "arg": {"width": 32, "value": 7}});
            args.insert(name.into(), from_value(arg).unwrap());
        }
        let bus = state.direct_mmap_interfaces("top").unwrap();
        assert_eq!(bus[0].bridge_instance.is_some(), fifo);
        let manifest = generate_manifest(&mut state);
        let top = rtl_file(&manifest, "top.v");
        assert_eq!(top.matches(".mem_read_addr_tag_din(").count(), 1, "{top}");
        assert!(top.contains(".mem_offset(copy_0__mem_offset)"), "{top}");
        assert!(top.contains(&format!(".{scalar}(copy_0__mem_r)")), "{top}");
        assert!(
            top.contains(&format!(".{offset}(copy_0__mem_offset_)")),
            "{top}"
        );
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
        let graph = design("top", "xilinx-hls", [top.clone(), copy.clone()]);
        let mut state = prepare(graph, &[&stub("top")]);
        check(
            rtl_file(&generate_manifest(&mut state), "top.v"),
            &[
                ".mem_read_addr_offset(copy_0__mem_offset)",
                ".mem_read_addr_aux_offset(copy_0__mem_read_addr_aux_offset)",
            ],
            &[".mem_read_addr_aux_offset(copy_0__mem_offset)"],
        );
    }
}

/// In Vitis HLS 2025.2 each memory claims a master and then an address.
/// The last scalar's simple _r alias belongs to that address.
#[test]
fn direct_memory_and_scalar_aliases_follow_signature_order() {
    let child = task("reader", "lower", |t| {
        t["ports"] = json!([
            int_scalar("mem"),
            int_scalar("mem_r"),
            mmap_port("MEM"),
            int_scalar("MEM_r_r")
        ]);
    });
    let top = task("top", "upper", |t| {
        let n = json!({"cat":"scalar", "arg":{"width":32,"value":7}});
        t["ports"] = json!([mmap_port("data")]);
        t["tasks"] = json!({"reader":[{"args":{
            "mem":n, "mem_r":n, "MEM":mmap_arg("data"), "MEM_r_r":n
        }}]});
    });
    let rtl = compact_axi_module(
        "reader",
        "MEM_r_r",
        32,
        "MEM_r_r_r, input wire [31:0] mem, mem_r, MEM_r_r_r_r",
    );
    let mut state = prepare(
        design("top", "xilinx-hls", [top, child]),
        &[&stub("top"), &rtl],
    );
    let bus = state.direct_mmap_interfaces("top").unwrap();
    assert_eq!(bus[0].id_width, 3);
    let manifest = generate_manifest(&mut state);
    let top = rtl_file(&manifest, "top.v");
    check(
        top,
        &[
            ".m_axi_MEM_r_r_ARID(m_axi_data_ARID)",
            ".MEM_r_r_r(reader_0__MEM_offset)",
            ".MEM_r_r_r_r(reader_0__MEM_r_r)",
        ],
        &[],
    );
}

#[test]
fn direct_async_mmap_has_one_bus_driver_even_with_a_residual_fifo_pin() {
    let source = compact_axi_module(
        "copy",
        "mem",
        512,
        "mem_offset, output wire mem_read_addr_s_write",
    );
    let mut state = async_mmap_state(false, "mem", &source);

    check(
        rtl_file(&generate_manifest(&mut state), "top.v"),
        &[".m_axi_mem_ARADDR(m_axi_chan_0_ARADDR)"],
        &["async_mmap #(", ".m_axi_ARADDR(m_axi_chan_0_ARADDR)"],
    );
}

#[test]
fn test_generate_rtl_instantiates_async_mmap_bridge() {
    // An unrelated output can precede the disabled write FIFO in the HLS
    // header. It must neither enable AXI writes nor get wired twice.
    let stream = "mem_write_data_s";
    let aux = "mem_write_data_aux";
    let rtl = ASYNC_COPY_MODULE_SRC.replace("input wire ap_clk", &format!(
        "output wire [32:0] {stream}_s_din, input wire {stream}_s_full_n, output wire {stream}_s_write,
         output wire [63:0] {aux}_read_addr_s_din, input wire {aux}_read_addr_s_full_n, output wire {aux}_read_addr_s_write,
         input wire ap_clk"
    ));
    let mut state = async_mmap_state(false, "mem", &rtl);
    for name in ["top", "copy"] {
        let task = state.design.tasks.get_mut(name).unwrap();
        let mut memory = task.ports[0].clone();
        memory.name = aux.into();
        task.ports.push(memory);
        task.ports.push(
            serde_json::from_value(json!({
                "name":stream,"cat":"ostream","width":32,"type":"int"
            }))
            .unwrap(),
        );
    }
    let top = state.design.tasks.get_mut("top").unwrap();
    let args = &mut top.tasks.get_mut("copy").unwrap()[0].args;
    args.insert(
        stream.into(),
        tapa_ir::Arg::named(stream, tapa_ir::ArgCategory::Ostream),
    );
    args.insert(
        aux.into(),
        tapa_ir::Arg::named(aux, tapa_ir::ArgCategory::AsyncMmap),
    );
    let bus = state.direct_mmap_interfaces("top").unwrap();
    assert_eq!(bus.len(), 2);
    assert!(bus.iter().all(|b| b.channel_widths.write_data == 0));
    let manifest = generate_manifest(&mut state);

    let top_v = rtl_file(&manifest, "top.v");
    assert_eq!(top_v.matches(".mem_write_data_s_s_write(").count(), 1);
    assert_eq!(
        top_v
            .matches(".mem_write_data_aux_read_addr_s_write(")
            .count(),
        1
    );
    check(
        top_v,
        &[
            "async_mmap #(",
            "chan_0__m_axi",
            ".rst(ap_rst)",
            ".EnableWriteChannel(0)",
            "wire [63:0] chan_0_read_addr__din;",
            ".m_axi_ARADDR(m_axi_chan_0_ARADDR)",
            ".read_data_dout(chan_0_read_data__dout)",
            ".mem_read_addr_s_din(chan_0_read_addr__din)",
            ".mem_read_data_s_dout({1'b0, chan_0_read_data__dout})",
        ],
        &[".m_axi_mem_ARADDR"],
    );
}

/// A memory named `out_ring` and a ring on `out` share a default FIFO
/// prefix. A scalar can also claim one of their 64-bit request wires.
#[test]
fn bridge_fifos_keep_scalar_child_and_ring_requests_separate() {
    let output = stream_output("o_s", 32, WritePin::Wire);
    let leaf =
        ASYNC_COPY_MODULE_SRC.replace("input wire ap_clk", &format!("{output}, input wire ap_clk"));
    for pin in ["count", "out_ring_read_addr__din"] {
        let [mut top, mut copy] = async_copy_tasks("out_ring", "mem", 1);
        top.1["ports"] = json!([
            top.1["ports"][0],
            {"cat": "scalar", "name": pin, "type": "uint64_t", "width": 64},
            {"cat": "ostream", "name": "out", "type": "int", "width": 32, "ring": 4}
        ]);
        top.1["fifos"]["out"] = json!({"produced_by": ["copy", 0]});
        top.1["tasks"]["copy"][0]["args"]["o"] = json!({"arg": "out", "cat": "ostream"});
        copy.1["ports"].as_array_mut().unwrap().push(json!({
            "cat": "ostream", "name": "o", "type": "int", "width": 32, "frame": 4
        }));
        let source = module_src("top", &[HANDSHAKE, &format!("input wire [63:0] {pin}")]);
        let graph = design("top", "xilinx-vitis", [top, copy]);
        let manifest = run_manifest(graph, &[&source, &leaf]);
        let rtl = rtl_file(&manifest, "top.v");
        let address = |port: &str| rtl.rsplit_once(port).unwrap().1.split_once(')').unwrap().0;
        let read = address(".mem_read_addr_s_din(");
        let write = address(".write_addr_din(");
        assert_ne!(read, pin);
        assert_eq!(rtl.matches(&format!(".write_addr_din({write})")).count(), 2);
        check(
            rtl,
            &[
                &format!("input wire [63:0] {pin}"),
                &format!("wire [63:0] {read};"),
                &format!("wire [95:0] {write};"),
                &format!(".read_addr_din({read})"),
                ") out_ring__m_axi (",
                ") out_ring_mmap (",
            ],
            &[&format!(".read_addr_din({pin})")],
        );
    }
}

#[test]
fn test_generate_rtl_gives_each_task_sharing_a_memory_its_own_async_mmap_bridge() {
    let prog = design("top", "xilinx-hls", async_copy_tasks("mem", "mem", 2));
    let manifest = run_manifest(
        prog,
        &[&module_src("top", &[HANDSHAKE]), ASYNC_COPY_MODULE_SRC],
    );

    let top_v = rtl_file(&manifest, "top.v");
    assert_eq!(top_v.matches("async_mmap #(").count(), 2, "{top_v}");
    for bridge in ["mem_s0__m_axi", "mem_s1__m_axi"] {
        assert_eq!(top_v.matches(&format!(" {bridge} (")).count(), 1, "{top_v}");
    }
}

#[test]
fn crossbar_slaves_keep_explicit_names_for_async_children() {
    let [mut top, copy] = async_copy_tasks("mem", "mem", 2);
    top.1["tasks"]["copy"][0]["name"] = "mem_s0__m_axi".into();
    top.1["tasks"]["copy"][1]["name"] = "m_axi_mem_s1_ARADDR".into();
    let prog = design("top", "xilinx-hls", [top, copy]);
    let manifest = run_manifest(prog, &[&stub("top"), ASYNC_COPY_MODULE_SRC]);
    check(
        rtl_file(&manifest, "top.v"),
        &[
            "copy mem_s0__m_axi (",
            "copy m_axi_mem_s1_ARADDR (",
            ") mem_s0__m_axi_tapa (",
            ") mem_s1_tapa__m_axi (",
            ".s_axi_araddr({m_axi_mem_s1_tapa_ARADDR, m_axi_mem_s0_ARADDR})",
        ],
        &[],
    );
}

#[test]
fn test_generate_rtl_pipelines_only_enabled_async_mmap_channels() {
    let mut state = async_mmap_state(true, "mem", ASYNC_COPY_MODULE_SRC);
    let manifest = generate_manifest(&mut state);

    let top_v = rtl_file(&manifest, "top.v");
    check_axi_pipelines(top_v, "chan_0", &["ar", "r"]);
    check(
        top_v,
        &[
            "async_mmap #(",
            "chan_0__m_axi",
            ".rst(!__tapa_control_copy_0__reset_n)",
            ".ap_rst_n(__tapa_control_copy_0__reset_n)",
            ".m_axi_ARADDR(__tapa_axi_chan_0_child_ARADDR)",
            ".m_axi_AWADDR(m_axi_chan_0_AWADDR)",
            ".m_axi_ARLOCK()",
            ".m_axi_AWLOCK()",
        ],
        &[
            ".rst(ap_rst)",
            "__tapa_axi_chan_0_child__m_axi",
            "__tapa_axi_chan_0_child_ARLOCK",
            "__tapa_axi_chan_0_child_AWLOCK",
        ],
    );

    // Rebinding private nets must reach both ends of the bridge and leave
    // the hierarchy names used by XDC intact.
    let source = module_src("top", &[HANDSHAKE]).replace(
        "endmodule",
        "wire __tapa_axi_chan_0_child_ARADDR; parameter __tapa_control_fabric_reset_n=1; endmodule",
    );
    state
        .module_map
        .insert("top".into(), parse_module(&source).into());
    let rebound = generate_manifest(&mut state);
    let top = rtl_file(&rebound, "top.v");
    check_axi_pipelines(top, "chan_0", &["ar", "r"]);
    check(
        top,
        &[
            "wire __tapa_axi_chan_0_child_ARADDR;",
            ".m_axi_ARADDR(__tapa_axi__chan_0_child_ARADDR)",
            ".if_din({__tapa_axi__chan_0_child_ARADDR,",
            "__tapa_axi_chan_0_ar (",
            ".rst(!__tapa_control__copy_0__reset_n)",
            ".ap_rst_n(__tapa_control__copy_0__reset_n)",
            ".fabric_reset_n(__tapa_control__fabric_reset_n)",
            "assign ap_rst = !__tapa_control__fabric_reset_n",
        ],
        &[],
    );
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
    let ports =
        |memory| {
            let mut ports = vec![mmap_port(memory)];
            ports.extend(names.map(
                |name| json!({"cat": "scalar", "name": name, "type": "uint64_t", "width": 64}),
            ));
            Value::Array(ports)
        };
    let top = task("top", "upper", |t| {
        t["ports"] = ports("mem");
        let mut args = json!({"data": mmap_arg("mem")});
        for name in names {
            args[name] = json!({"arg": name, "cat": "scalar"});
        }
        t["tasks"]["worker"] = json!([{"args": args}]);
    });
    let worker = task("worker", "lower", |t| t["ports"] = ports("data"));
    let prog = design("top", "xilinx-hls", [top, worker]);

    let manifest = run_manifest(
        prog,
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

    let top_v = rtl_file(&manifest, "top.v");
    check(
        top_v,
        &[
            "top_control_s_axi",
            "control_s_axi_U",
            ".mem_offset(mem_offset)",
            ".n(n)",
            ".N_r_r1(N_r_r1)",
            ".N_r_r_r(N_r_r_r)",
            ".worker_0__N_in(N_r_r1)",
            ".worker_0__N_r_r_in(N_r_r_r)",
            ".N_r_r71(worker_0__N)",
            ".N_r_r_r(worker_0__N_r_r)",
        ],
        &[
            "assign ap_done = ap_start",
            "assign ap_ready = ap_start",
            "ap_CS_fsm",
        ],
    );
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
    top.ports.push(scalar("m_axi_mem_1_AWADDR_raw"));
    top.ports.push(scalar("m_axi_mem_s0_WDATA"));
    let manifest = run_manifest(
        prog,
        &[
            &stub("worker"),
            &s_axi_top(
                "wire [31:0] MEM_1_OFFSET, mem_0_offset, s_axi_control_AWVALID_r, interrupt_r;
                 wire [63:0] mem_0_offset_tapa, mem_1_offset_r;",
            ),
        ],
    );

    let top_v = rtl_file(&manifest, "top.v");
    check(
        top_v,
        &[
            ".s_axi_control_AWVALID_r(s_axi_control_AWVALID_r)",
            ".interrupt_r(interrupt_r)",
            ".mem_0_offset(mem_0_offset)",
            ".mem_0_offset_tapa(mem_0_offset_tapa)",
            ".MEM_1_OFFSET(MEM_1_OFFSET)",
            ".mem_1_offset_r(mem_1_offset)",
            "assign m_axi_mem_0_ARADDR = (mem_0_offset_tapa + ",
            ".m_axi_mem_s0_WDATA(m_axi_mem_s0_WDATA)",
            ".s_axi_wdata(m_axi_mem_s0_tapa_WDATA)",
            ".m_axi_mem_1_AWADDR_raw(m_axi_mem_1_AWADDR_raw)",
            "assign m_axi_mem_1_AWADDR = (mem_1_offset + m_axi_mem_1_AWADDR_raw_tapa[11:0])",
        ],
        &[".mem_offset(mem_offset)"],
    );
}
