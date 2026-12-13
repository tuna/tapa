//! Tests for the `generate_rtl` orchestration in `lib.rs`.

mod common;

use common::run_manifest::{generate_manifest, rtl_file, run_manifest};
use common::{
    attach_basic_modules, design, handshake_module_src, narrow_axi_id_module_src, parse_module,
    plain, stream_consumer_module_src, stream_producer_module_src, task, wide_axi_id_module_src,
};
use tapa_codegen::generate_rtl;
use tapa_codegen::rtl_state::TopologyWithRtl;

/// Assert that `rtl` contains every `contains` needle and none of the
/// `rejects`, printing the RTL once on failure.
fn check(rtl: &str, contains: &[&str], rejects: &[&str]) {
    for needle in contains {
        assert!(rtl.contains(needle), "missing '{needle}':\n{rtl}");
    }
    for needle in rejects {
        assert!(!rtl.contains(needle), "unexpected '{needle}':\n{rtl}");
    }
}

// ------------------------------------------------------------------
// 1. Simple design: one upper task + one lower child
// ------------------------------------------------------------------

#[test]
fn test_generate_rtl_simple_design() {
    let top = task("top", "upper", |t| {
        t["tasks"] = serde_json::json!({"child": [{"args": {}}]});
    });
    let prog = design(
        "top",
        "xilinx-hls",
        &[("top", top), ("child", plain("child", "lower"))],
    );

    let manifest = run_manifest(prog, &["top", "child"], &[]);

    // The manifest should contain the parent .v and an FSM .v
    assert!(
        manifest.files().contains_key("rtl/top.v"),
        "should emit top.v, got keys: {:?}",
        manifest.files().keys().collect::<Vec<_>>()
    );
    assert!(
        manifest.files().contains_key("rtl/top_fsm.v"),
        "should emit top_fsm.v, got keys: {:?}",
        manifest.files().keys().collect::<Vec<_>>()
    );

    // The emitted parent module should contain the child instance
    let parent_v = rtl_file(&manifest, "top.v");
    check(parent_v, &["child child_0"], &[]);

    // The FSM module should contain __tapa_state and pipeline signals
    let fsm_v = rtl_file(&manifest, "top_fsm.v");
    check(
        fsm_v,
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
                task["tasks"][child] = serde_json::json!([{"args": {}}]);
            }
        })
    };
    let graph = design(
        "top",
        "xilinx-hls",
        &[
            ("top", calls("top", &["a_parent", "z_parent"])),
            ("a_parent", calls("a_parent", &["middle"])),
            ("z_parent", calls("z_parent", &["middle"])),
            ("middle", calls("middle", &["leaf"])),
            ("leaf", plain("leaf", "lower")),
        ],
    );
    let mut state = TopologyWithRtl::new(graph);
    attach_basic_modules(
        &mut state,
        &["top", "a_parent", "z_parent", "middle", "leaf"],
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
            task["tasks"] = serde_json::json!({(child): [{"args": {}}]});
        });
        let graph = design(
            "top",
            "xilinx-hls",
            &[("top", top), (child, plain(child, "upper"))],
        );
        let mut state = TopologyWithRtl::new(graph);
        attach_basic_modules(&mut state, &["top", child]);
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
    let top = task("top", "upper", |t| {
        t["tasks"] = serde_json::json!({"child": [{"step": -1, "args": {}}]});
    });
    let prog = design(
        "top",
        "xilinx-hls",
        &[("top", top), ("child", plain("child", "lower"))],
    );

    let manifest = run_manifest(prog, &["top"], &[("child", &handshake_module_src("child"))]);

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
            "output reg child_0__ap_start",
            "input wire child_0__ap_ready",
            "reg child_0__ap_start_pending;",
            "if ((child_0__ap_start && child_0__ap_ready)) begin",
            "if ((__tapa_start_q && (__tapa_state == 2'b00))) begin",
        ],
        &["\nreg child_0__ap_start;"],
    );
}

#[test]
fn test_generate_rtl_fsm_uses_explicit_instance_names() {
    let top = task("top", "upper", |t| {
        t["tasks"] = serde_json::json!({"child": [{"name": "child_7", "step": -1, "args": {}}]});
    });
    let prog = design(
        "top",
        "xilinx-hls",
        &[("top", top), ("child", plain("child", "lower"))],
    );

    let manifest = run_manifest(prog, &["top", "child"], &[]);

    let parent_v = rtl_file(&manifest, "top.v");
    let fsm_v = rtl_file(&manifest, "top_fsm.v");
    check(parent_v, &["child child_7"], &[]);
    check(
        fsm_v,
        &["output reg child_7__ap_start"],
        &["child_0__ap_start"],
    );
}

#[test]
fn test_generate_rtl_sanitizes_explicit_instance_names() {
    let top = task("top", "upper", |t| {
        t["tasks"] = serde_json::json!({"child": [{"name": "Module1Func#1", "args": {}}]});
    });
    let prog = design(
        "top",
        "xilinx-hls",
        &[("top", top), ("child", plain("child", "lower"))],
    );

    let manifest = run_manifest(prog, &["top"], &[("child", &handshake_module_src("child"))]);

    let parent_v = rtl_file(&manifest, "top.v");
    let fsm_v = rtl_file(&manifest, "top_fsm.v");
    check(parent_v, &["child Module1Func_1"], &[]);
    check(fsm_v, &["reg [1:0] Module1Func_1__state;"], &[]);
    check(parent_v, &[], &["Module1Func#1"]);
    check(fsm_v, &[], &["Module1Func#1"]);
}

#[test]
fn test_generate_rtl_rejects_colliding_child_instance_names_before_mutation() {
    for (first, second, identifier) in [
        (Some("worker#1"), Some("worker_1"), "worker_1"),
        (Some("worker"), Some("worker"), "worker"),
        (None, Some("child_0"), "child_0"),
    ] {
        let top = task("top", "upper", |t| {
            t["tasks"] = serde_json::json!({
                "child": [{"name": first, "args": {}}, {"name": second, "args": {}}]
            });
        });
        let mut state = TopologyWithRtl::new(design(
            "top",
            "xilinx-hls",
            &[("top", top), ("child", plain("child", "lower"))],
        ));
        attach_basic_modules(&mut state, &["top", "child"]);
        let before = state.module_map.clone();

        let Err(error) = generate_rtl(&mut state) else {
            panic!("colliding child instances must not share RTL identifiers");
        };
        let diagnostic = error.to_string();
        assert!(
            diagnostic.contains(&format!(
                "task `top`: `{}` and `{}`",
                first.unwrap_or("child_0"),
                second.unwrap_or("child_1")
            )) && diagnostic.contains(&format!("RTL identifier `{identifier}`")),
            "{diagnostic}"
        );
        assert_eq!(
            state.module_map, before,
            "reject the collision before changing the attached interfaces"
        );
    }
}

/// The first scalar's output and second scalar's register both default
/// to `worker___x_reg`. A shared wire would have two drivers.
#[test]
fn overlapping_child_names_keep_separate_scalar_registers() {
    use serde_json::json;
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
    let child = |name, port: &str| {
        task(name, "lower", |task| {
            task["ports"] = json!([{"cat": "scalar", "name": port, "type": "int", "width": 32}]);
        })
    };
    let graph = design(
        "top",
        "xilinx-hls",
        &[
            ("top", top),
            ("first", child("first", "_x_reg")),
            ("second", child("second", "x")),
        ],
    );
    let manifest = run_manifest(graph, &["top"], &[]);
    check(
        rtl_file(&manifest, "top.v"),
        &["first worker (", "second worker_ ("],
        &[],
    );
    let fsm = rtl_file(&manifest, "top_fsm.v");
    assert_eq!(fsm.matches("output wire [31:0]").count(), 2, "{fsm}");
    assert_eq!(fsm.matches("reg [31:0]").count(), 2, "{fsm}");
}

#[test]
fn test_generate_rtl_child_scalar_pipeline_preserves_width() {
    let top = task("top", "upper", |t| {
        t["tasks"] =
            serde_json::json!({"child": [{"args": {"pe_id": {"arg": "1", "cat": "scalar"}}}]});
    });
    let child = task("child", "lower", |t| {
        t["ports"] = serde_json::json!([
            {"cat": "scalar", "name": "pe_id", "type": "uint32_t", "width": 32}
        ]);
    });
    let tasks = [("top", top), ("child", child)];
    for msb in ["31", "PE_ID_WIDTH - 1"] {
        let prog = design("top", "xilinx-hls", &tasks);

        let rtl = format!(
            "module child #(parameter PE_ID_WIDTH = 32) (\n\
             input wire ap_clk, input wire ap_rst_n, input wire [{msb}:0] pe_id\n\
             );\nendmodule"
        );
        let manifest = run_manifest(prog, &["top"], &[("child", &rtl)]);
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
    let top = task("top", "upper", |t| {
        t["tasks"] = serde_json::json!({
            "child": [{"args": {"pe_id": {"arg": {"width": 32, "value": 7}, "cat": "scalar"}}}]
        });
    });
    let child = task("child", "lower", |t| {
        t["ports"] = serde_json::json!([
            {"cat": "scalar", "name": "pe_id", "type": "uint32_t", "width": 32}
        ]);
    });
    let prog = design("top", "xilinx-hls", &[("top", top), ("child", child)]);

    let manifest = run_manifest(
        prog,
        &["top"],
        &[(
            "child",
            "module child(\n\
                 input wire ap_clk,\n\
                 input wire ap_rst_n,\n\
                 input wire [31:0] pe_id\n\
                 );\nendmodule",
        )],
    );

    let top_v = rtl_file(&manifest, "top.v");
    check(top_v, &[".child_0__pe_id_in(32'd7)"], &["pe_id_in(7)"]);
}

#[test]
fn test_generate_rtl_upper_output_regs_become_nets() {
    let top = task("top", "upper", |t| {
        t["ports"] =
            serde_json::json!([{"cat": "ostream", "name": "out_q", "type": "int", "width": 32}]);
        t["tasks"] =
            serde_json::json!({"child": [{"args": {"out_q": {"arg": "out_q", "cat": "ostream"}}}]});
    });
    let child = task("child", "lower", |t| {
        t["ports"] =
            serde_json::json!([{"cat": "ostream", "name": "out_q", "type": "int", "width": 32}]);
    });
    let prog = design("top", "xilinx-hls", &[("top", top), ("child", child)]);

    let manifest = run_manifest(
        prog,
        &[],
        &[
            (
                "top",
                "module top(\n\
                 input wire ap_clk,\n\
                 input wire ap_rst_n,\n\
                 output wire [31:0] out_q_din,\n\
                 input wire out_q_full_n,\n\
                 output reg out_q_write\n\
                 );\nendmodule",
            ),
            (
                "child",
                "module child(\n\
                 input wire ap_clk,\n\
                 input wire ap_rst_n,\n\
                 output wire [31:0] out_q_din,\n\
                 input wire out_q_full_n,\n\
                 output wire out_q_write\n\
                 );\nendmodule",
            ),
        ],
    );

    let top_v = rtl_file(&manifest, "top.v");
    check(
        top_v,
        &["output wire out_q_write"],
        &["output reg out_q_write"],
    );
}

// ------------------------------------------------------------------
// 2. Ignored task: custom RTL port shell
// ------------------------------------------------------------------

#[test]
fn test_generate_rtl_template_task() {
    let shell = task("shell", "lower", |t| {
        t["synth"] = serde_json::json!("ignore");
        t["ports"] =
            serde_json::json!([{"cat": "scalar", "name": "n", "type": "int", "width": 32}]);
    });
    let top = task("top", "upper", |t| {
        t["tasks"] = serde_json::json!({"shell": [{"args": {"n": {"arg": "1", "cat": "scalar"}}}]});
    });
    let prog = design("top", "xilinx-hls", &[("shell", shell), ("top", top)]);

    let manifest = run_manifest(prog, &[], &[("top", &handshake_module_src("top"))]);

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
            t["synth"] = serde_json::json!("ignore");
            t["ports"] = serde_json::json!([
                {"cat": cat, "name": port, "type": "int", "width": 32, "chan_count": 2}
            ]);
        })
    };
    let top = task("top", "upper", |t| {
        t["tasks"] = serde_json::json!({
            "prod": [{"args": {
                "o[0]": {"arg": "q[0]", "cat": "ostream"},
                "o[1]": {"arg": "q[1]", "cat": "ostream"}
            }}],
            "cons": [{"args": {
                "i[0]": {"arg": "q[0]", "cat": "istream"},
                "i[1]": {"arg": "q[1]", "cat": "istream"}
            }}]
        });
        t["fifos"] = serde_json::json!({
            "q[0]": {"depth": 2, "produced_by": ["prod", 0], "consumed_by": ["cons", 0]},
            "q[1]": {"depth": 2, "produced_by": ["prod", 0], "consumed_by": ["cons", 0]}
        });
    });
    let prog = design(
        "top",
        "xilinx-hls",
        &[
            ("top", top),
            ("prod", ignored("prod", "ostreams", "o")),
            ("cons", ignored("cons", "istreams", "i")),
        ],
    );

    let manifest = run_manifest(prog, &[], &[("top", &handshake_module_src("top"))]);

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
            ".o_peek_1('d0)",
        ],
        &[],
    );
}

/// A frame view crosses a mixed stream array independently of the
/// neighboring element stream, even when the output array has one channel.
#[test]
fn frame_views_forward_only_their_own_array_channels() {
    use serde_json::json;
    let top = task("top", "upper", |t| {
        t["tasks"] = json!({
            "source": [{"args": {"out_data": {"arg": "q[0]", "cat": "ostream"}}}],
            "relay": [{"args": {
                "i[0]": {"arg": "q[0]", "cat": "istream"},
                "i[1]": {"arg": "q[1]", "cat": "istream"},
                "o[0]": {"arg": "q[1]", "cat": "ostream"}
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
            {"cat": "ostreams", "name": "o", "type": "int", "width": 32, "chan_count": 1}
        ]);
        t["tasks"] = json!({"leaf": [{"args": {
            "items": {"arg": "i[0]", "cat": "istream"},
            "reader": {"arg": "i[1]", "cat": "iframes"},
            "writer": {"arg": "o[0]", "cat": "oframes"}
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
    let mut prog = design(
        "top",
        "xilinx-hls",
        &[
            ("source", source),
            ("top", top),
            ("relay", relay),
            ("leaf", leaf),
        ],
    );
    prog.schema_version = tapa_ir::graph::SCHEMA_VERSION;
    prog.validate().unwrap();
    let rtl = "module relay(
        input wire [32:0] i_0_dout, i_peek_0_dout, i_1_dout, i_peek_1_dout, o_peek,
        input wire i_0_empty_n, i_peek_0_empty_n, i_1_empty_n, i_peek_1_empty_n, o_s_full_n,
        output wire i_0_read, i_peek_0_read, i_1_read, i_peek_1_read, o_s_write,
        output wire [32:0] o_s_din
    ); endmodule";
    let manifest = run_manifest(prog, &["top"], &[("relay", rtl)]);
    check(
        rtl_file(&manifest, "top.v"),
        &[
            "frame_channel #(",
            ".i_1_buf_q0(q_1_r_buf_q0)",
            ".o_0_buf_d0(q_1_w_buf_d0)",
            ".i_0_dout(q_0_dout)",
        ],
        &["q_0_r_buf_q0", "q_1_din"],
    );
    check(
        rtl_file(&manifest, "relay.v"),
        &[
            ".reader_buf_q0(i_1_buf_q0)",
            ".writer_buf_d0(o_0_buf_d0)",
            ".items_peek_dout(i_peek_0_dout)",
            "input wire [31:0] i_1_buf_q0",
            "output wire [31:0] o_0_buf_d0",
        ],
        &["i_1_dout", "i_peek_1", "o_s_din", "o_peek"],
    );
}

// ------------------------------------------------------------------
// 3. Top task removes peek ports from istream
// ------------------------------------------------------------------

#[test]
fn test_generate_rtl_top_task_removes_peek_ports() {
    let top = task("top", "upper", |t| {
        t["ports"] = serde_json::json!([
            {"cat": "istream", "name": "data_in", "type": "float", "width": 32},
            {"cat": "scalar", "name": "data_in_peek_count", "type": "int", "width": 32},
            {"cat": "scalar", "name": "data_in_V_peek_dout", "type": "int", "width": 32}
        ]);
        t["tasks"] = serde_json::json!({"reader": [{"args": {"input": {"arg": "data_in", "cat": "istream"}}}]});
    });
    let reader = task("reader", "lower", |t| {
        t["synth"] = serde_json::json!("ignore");
        t["ports"] =
            serde_json::json!([{"cat": "istream", "name": "input", "type": "float", "width": 32}]);
    });
    let prog = design("top", "xilinx-hls", &[("top", top), ("reader", reader)]);

    // The top module has istream_peek_* ports that should be removed
    let manifest = run_manifest(
        prog,
        &[],
        &[(
            "top",
            "module top(\n\
                 input wire ap_clk,\n\
                 input wire ap_rst_n,\n\
                 input wire [31:0] data_in_peek_count, data_in_V_peek_dout,\n\
                 input wire [32:0] data_in_dout,\n\
                 input wire data_in_empty_n,\n\
                 output wire data_in_read,\n\
                 input wire [32:0] data_in_peek_dout,\n\
                 input wire data_in_peek_empty_n,\n\
                 output wire data_in_peek_read\n\
                 );\nendmodule",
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
    let top = task("top", "upper", |t| {
        t["ports"] = serde_json::json!([
            {"cat": "istream", "name": "data_stream", "type": "uint64_t", "width": 64}
        ]);
        t["tasks"] = serde_json::json!({"consumer": [{"args": {"data_stream": {"arg": "data_stream", "cat": "istream"}}}]});
        t["fifos"] = serde_json::json!({
            "data_stream": {"consumed_by": ["consumer", 0]}
        });
    });
    let consumer = task("consumer", "lower", |t| {
        t["ports"] = serde_json::json!([
            {"cat": "istream", "name": "data_stream", "type": "uint64_t", "width": 64}
        ]);
    });
    let prog = design("top", "xilinx-hls", &[("top", top), ("consumer", consumer)]);

    let manifest = run_manifest(
        prog,
        &[],
        &[
            (
                "top",
                "module top(\n\
                 input wire ap_clk,\n\
                 input wire ap_rst_n,\n\
                 input wire [64:0] data_stream_s_dout,\n\
                 input wire data_stream_s_empty_n,\n\
                 output wire data_stream_s_read\n\
                 );\nendmodule",
            ),
            (
                "consumer",
                "module consumer(\n\
                 input wire ap_clk,\n\
                 input wire ap_rst_n,\n\
                 input wire [64:0] data_stream_s_dout,\n\
                 input wire data_stream_s_empty_n,\n\
                 output wire data_stream_s_read\n\
                 );\nendmodule",
            ),
        ],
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
            t["ports"] = serde_json::json!([
                {"cat": "ostream", "name": "out", "type": "T", "width": width}
            ]);
        });
        let mut state = TopologyWithRtl::new(design("top", target, &[("top", top)]));
        attach_basic_modules(&mut state, &["top"]);
        let before = state.module_map.clone();
        let error = generate_rtl(&mut state).unwrap_err().to_string();
        assert!(
            error.contains("top.out") && error.contains("exceeds u32"),
            "{error}"
        );
        assert_eq!(state.module_map, before);
    }
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "integration test with many assertions"
)]
fn test_generate_rtl_vitis_top_streams_use_axis_adapters() {
    let top = task("top", "upper", |t| {
        t["ports"] = serde_json::json!([
            {"cat": "istream", "name": "a", "type": "uint48_t", "width": 48},
            {"cat": "ostream", "name": "c", "type": "uint64_t", "width": 64}
        ]);
        t["tasks"] = serde_json::json!({
            "worker": [{"args": {
                "a": {"arg": "a", "cat": "istream"},
                "c": {"arg": "c", "cat": "ostream"}
            }}]
        });
        t["fifos"] = serde_json::json!({
            "a": {"consumed_by": ["worker", 0]},
            "c": {"produced_by": ["worker", 0]}
        });
    });
    let worker = task("worker", "lower", |t| {
        t["ports"] = serde_json::json!([
            {"cat": "istream", "name": "a", "type": "uint48_t", "width": 48},
            {"cat": "ostream", "name": "c", "type": "uint64_t", "width": 64}
        ]);
    });
    let prog = design("top", "xilinx-vitis", &[("top", top), ("worker", worker)]);

    let manifest = run_manifest(
        prog,
        &[],
        &[
            (
                "top",
                "module top(\n\
                 input wire ap_clk,\n\
                 input wire ap_rst_n,\n\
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
            ),
            (
                "worker",
                "module worker(\n\
                 input wire ap_clk,\n\
                 input wire ap_rst_n,\n\
                 input wire [48:0] a_s_dout,\n\
                 input wire a_s_empty_n,\n\
                 output wire a_s_read,\n\
                 output wire [64:0] c_s_din,\n\
                 input wire c_s_full_n,\n\
                 output wire c_s_write\n\
                 );\nendmodule",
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
            ".DATA_WIDTH(64)",
            ".s_stream_din(c_din)",
            ".m_axis_tlast(c_TLAST)",
            "assign c_TKEEP = 8'b11111111;",
            "wire ap_done;",
            "wire ap_idle;",
            "wire ap_ready;",
        ],
        &[],
    );
}

/// A top port the AI Engine PL projection adds has no HLS-made AXIS ports
/// (the top's C++ never named it). For a 512-bit element on a 64-bit PLIO,
/// mark only the final beat and keep all eight bytes of every beat.
#[test]
fn test_generate_rtl_plio_ports_mark_the_last_beat_of_each_element() {
    let top = task("top", "upper", |t| {
        t["ports"] = serde_json::json!([
            {"cat": "ostream", "name": "a_q", "type": "vec16i", "width": 512, "aie_plio": 64},
            {"cat": "istream", "name": "c_q", "type": "float", "width": 32, "aie_plio": 32}
        ]);
        t["tasks"] = serde_json::json!({
            "load": [{"args": {"out": {"arg": "a_q", "cat": "ostream"}}}],
            "store": [{"args": {"in": {"arg": "c_q", "cat": "istream"}}}]
        });
        t["fifos"] = serde_json::json!({
            "a_q": {"produced_by": ["load", 0]},
            "c_q": {"consumed_by": ["store", 0]}
        });
    });
    let load = task("load", "lower", |t| {
        t["ports"] = serde_json::json!([
            {"cat": "ostream", "name": "out", "type": "vec16i", "width": 512}
        ]);
    });
    let store = task("store", "lower", |t| {
        t["ports"] = serde_json::json!([
            {"cat": "istream", "name": "in", "type": "float", "width": 32}
        ]);
    });
    let prog = design(
        "top",
        "xilinx-vitis",
        &[("top", top), ("load", load), ("store", store)],
    );
    let manifest = run_manifest(
        prog,
        &[],
        &[
            (
                "top",
                "module top(\n\
                 input wire ap_clk,\n\
                 input wire ap_rst_n\n\
                 );\n\
                 endmodule",
            ),
            (
                "load",
                "module load(\n\
                 input wire ap_clk,\n\
                 input wire ap_rst_n,\n\
                 output wire [512:0] out_s_din,\n\
                 input wire out_s_full_n,\n\
                 output wire out_s_write\n\
                 );\nendmodule",
            ),
            (
                "store",
                "module store(\n\
                 input wire ap_clk,\n\
                 input wire ap_rst_n,\n\
                 input wire [32:0] in_s_dout,\n\
                 input wire in_s_empty_n,\n\
                 output wire in_s_read\n\
                 );\nendmodule",
            ),
        ],
    );
    let top_v = rtl_file(&manifest, "top.v");
    check(
        top_v,
        &[
            "output wire [63:0] a_q_TDATA",
            "input wire a_q_TREADY",
            "output wire a_q_TLAST",
            "output wire [7:0] a_q_TKEEP",
            "assign a_q_TKEEP = 8'b11111111;",
            "input wire [31:0] c_q_TDATA",
            "output wire c_q_TREADY",
            ".s_stream_din({1'b1, a_q_din[511:0]})",
            ".m_axis_tlast(a_q_TLAST)",
            ".s_axis_tlast(1'b0)",
        ],
        &["assign a_q_TLAST", ".s_axis_tlast(c_q_TLAST)"],
    );
}

// ------------------------------------------------------------------
// 4. Upper task with a FIFO between producer and consumer children
// ------------------------------------------------------------------

fn stream_state(depth: u32) -> TopologyWithRtl {
    let top = task("top", "upper", |t| {
        t["tasks"] = serde_json::json!({
            "producer": [{"args": {"out_data": {"arg": "fifo_0", "cat": "ostream"}}}],
            "consumer": [{"args": {"in_data": {"arg": "fifo_0", "cat": "istream"}}}]
        });
        t["fifos"] = serde_json::json!({
            "fifo_0": {"depth": depth, "produced_by": ["producer", 0], "consumed_by": ["consumer", 0]}
        });
    });
    let producer = task("producer", "lower", |t| {
        t["ports"] = serde_json::json!([{"cat": "ostream", "name": "out_data", "type": "float", "width": 32}]);
    });
    let consumer = task("consumer", "lower", |t| {
        t["ports"] = serde_json::json!([{"cat": "istream", "name": "in_data", "type": "float", "width": 32}]);
    });
    let prog = design(
        "top",
        "xilinx-hls",
        &[("top", top), ("producer", producer), ("consumer", consumer)],
    );

    let mut state = TopologyWithRtl::new(prog);
    attach_basic_modules(&mut state, &["top"]);
    state
        .attach_module(
            "producer",
            parse_module(&stream_producer_module_src("producer")),
        )
        .unwrap();
    state
        .attach_module(
            "consumer",
            parse_module(&stream_consumer_module_src("consumer")),
        )
        .unwrap();

    state
}

/// A custom frame producer can address a wider memory than the default
/// computed from the frame length. Its port sets the local address wire.
#[test]
fn frame_channel_resolves_the_producer_address_parameter() {
    let mut design = stream_state(16).design;
    let port = &mut design.tasks.get_mut("producer").unwrap().ports[0];
    port.cat = tapa_ir::ArgCategory::Oframes;
    port.frame = Some(4);
    let top = design.tasks.get_mut("top").unwrap();
    let producer = &mut top.tasks.get_mut("producer").unwrap()[0];
    producer.args.get_mut("out_data").unwrap().cat = tapa_ir::ArgCategory::Oframes;
    let rtl = "module producer #(parameter ADDR_BITS = 13) (
        output wire [ADDR_BITS-1:0] out_data_buf_address0,
        output wire [31:0] out_data_buf_d0
    ); endmodule";
    let manifest = run_manifest(design, &["top", "consumer"], &[("producer", rtl)]);
    check(
        rtl_file(&manifest, "top.v"),
        &[
            "frame_channel #(",
            ".ADDR_WIDTH(13)",
            "wire [12:0] fifo_0_w_buf_address0;",
        ],
        &[],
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
}

#[test]
fn test_generate_rtl_floorplan_crossing_becomes_head_body_tail_pipeline() {
    let top_v = generate_floorplanned_stream_pipeline(
        tapa_ir::PipelineScheme::Double,
        vec![(0, 0), (0, 1)],
    );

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
    let top_v = generate_floorplanned_stream_pipeline(tapa_ir::PipelineScheme::Single, Vec::new());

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
    let crossing =
        |depth| floorplanned_stream_state(depth, tapa_ir::PipelineScheme::Single, Vec::new());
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
    for (mut invalid, reason) in [
        (crossing(u32::MAX), "Tail depth overflows u32"),
        (duplicate, "more than one route"),
        (stale, "unknown internal FIFO"),
        (outside, "Body region `SLOT_X1Y1` is not on its route"),
        (local, "co-located endpoints"),
    ] {
        let before = invalid.module_map.clone();
        let Err(error) = generate_rtl(&mut invalid) else {
            panic!("expected {reason}")
        };
        let diagnostic = error.to_string();
        assert!(
            diagnostic.contains("fifo_0") && diagnostic.contains(reason),
            "{diagnostic}"
        );
        assert_eq!(invalid.module_map, before);
    }
}

fn generate_floorplanned_stream_pipeline(
    scheme: tapa_ir::PipelineScheme,
    reg_regions: Vec<tapa_ir::floorplan::Slot>,
) -> String {
    let mut state = floorplanned_stream_state(16, scheme, reg_regions);
    generate_manifest(&mut state).files()["rtl/top.v"].clone()
}

fn floorplanned_stream_state(
    depth: u32,
    scheme: tapa_ir::PipelineScheme,
    reg_regions: Vec<tapa_ir::floorplan::Slot>,
) -> TopologyWithRtl {
    use std::collections::BTreeMap;
    use tapa_ir::{FloorplanResult, PipelineRoute, RoutedChannel};

    let mut state = stream_state(depth);
    state.floorplan = Some(FloorplanResult {
        device: "u280".to_string(),
        grid: (2, 3),
        regions: BTreeMap::new(),
        routes: vec![PipelineRoute {
            channel: RoutedChannel::Stream {
                fifo: "fifo_0".to_string(),
            },
            route: vec![(0, 0), (0, 1)],
            scheme,
            reg_regions,
        }],
        slot_usage: BTreeMap::new(),
    });
    state
}

#[allow(
    clippy::too_many_lines,
    reason = "fixture includes the complete placement and typed route contract"
)]
fn distributed_control_state() -> TopologyWithRtl {
    use std::collections::BTreeMap;
    use tapa_ir::{
        global_controller_instance_name, local_controller_instance_name, ControlChannel,
        FloorplanResult, PipelineRoute, PipelineScheme, RoutedChannel,
    };

    let top = task("top", "upper", |task| {
        task["ports"] = serde_json::json!([
            {"cat": "scalar", "name": "n", "type": "uint32_t", "width": 17}
        ]);
        task["tasks"] = serde_json::json!({
            "worker": [{
                "name": "worker#0",
                "args": {"count": {"arg": "n", "cat": "scalar"}}
            }],
            "daemon": [{"name": "daemon#0", "step": -1, "args": {}}]
        });
    });
    let worker = task("worker", "lower", |task| {
        task["ports"] = serde_json::json!([
            {"cat": "scalar", "name": "count", "type": "uint32_t", "width": 17}
        ]);
    });
    let mut state = TopologyWithRtl::new(design(
        "top",
        "xilinx-hls",
        &[
            ("top", top),
            ("worker", worker),
            ("daemon", plain("daemon", "lower")),
        ],
    ));
    state
        .attach_module(
            "top",
            parse_module(
                "module top(\n\
                 input wire ap_clk,\n\
                 input wire ap_rst_n,\n\
                 input wire ap_start,\n\
                 output wire ap_done,\n\
                 output wire ap_idle,\n\
                 output wire ap_ready,\n\
                 input wire [16:0] n\n\
                 );\nendmodule",
            ),
        )
        .unwrap();
    state
        .attach_module(
            "worker",
            parse_module(
                "module worker(\n\
                 input wire ap_clk, input wire ap_rst_n, input wire ap_start,\n\
                 output wire ap_done, output wire ap_idle, output wire ap_ready,\n\
                 input wire [16:0] count\n\
                 );\nendmodule",
            ),
        )
        .unwrap();
    // A detached child is an ordinary `ap_ctrl_hs` module: the controller
    // holds its start until its ready.
    state
        .attach_module("daemon", parse_module(&handshake_module_src("daemon")))
        .unwrap();

    let worker = "worker#0";
    let daemon = "daemon#0";
    let forward = vec![(0, 0), (1, 0)];
    let reverse = vec![(1, 0), (0, 0)];
    state.floorplan = Some(FloorplanResult {
        device: "u280".to_string(),
        grid: (2, 1),
        regions: BTreeMap::from([
            (
                global_controller_instance_name().to_string(),
                tapa_ir::Coor::slot(0, 0),
            ),
            (worker.to_string(), tapa_ir::Coor::slot(1, 0)),
            (
                local_controller_instance_name(worker),
                tapa_ir::Coor::slot(1, 0),
            ),
            (daemon.to_string(), tapa_ir::Coor::slot(0, 0)),
            (
                local_controller_instance_name(daemon),
                tapa_ir::Coor::slot(0, 0),
            ),
        ]),
        routes: vec![
            PipelineRoute {
                channel: RoutedChannel::Control {
                    instance: worker.to_string(),
                    channel: ControlChannel::Launch,
                },
                route: forward.clone(),
                scheme: PipelineScheme::Double,
                reg_regions: vec![(0, 0)],
            },
            PipelineRoute {
                channel: RoutedChannel::Control {
                    instance: worker.to_string(),
                    channel: ControlChannel::Reset,
                },
                route: forward,
                scheme: PipelineScheme::Double,
                reg_regions: vec![(0, 0)],
            },
            PipelineRoute {
                channel: RoutedChannel::Control {
                    instance: worker.to_string(),
                    channel: ControlChannel::Completion,
                },
                route: reverse,
                scheme: PipelineScheme::Double,
                reg_regions: vec![(1, 0), (0, 0)],
            },
        ],
        slot_usage: BTreeMap::new(),
    });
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

#[test]
fn the_routed_reset_is_derived_from_the_instance_name() {
    // A retained input owns the usual worker reset spelling. Both children
    // must keep distinct, private resets and their physical instance names.
    let mut state = distributed_control_state();
    let pins = parse_module("module top(input __tapa_control_worker_0__reset_n); endmodule");
    std::sync::Arc::make_mut(state.module_map.get_mut("top").unwrap())
        .ports
        .extend(pins.ports);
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

#[test]
fn test_generate_rtl_rejects_malformed_control_without_mutation() {
    // Empty original uppers have no planned control vertex. An original
    // invocation of an empty upper still owns a scope, even with no leaves.
    let mut empty_plan = distributed_control_state().floorplan.unwrap();
    empty_plan.regions.clear();
    empty_plan.routes.clear();
    for has_scope in [false, true] {
        let source = design(
            "top",
            "xilinx-hls",
            &[
                (
                    "top",
                    task("top", "upper", |top| {
                        if has_scope {
                            top["tasks"] = serde_json::json!({"empty": [{"args": {}}]});
                        }
                    }),
                ),
                ("empty", plain("empty", "upper")),
            ],
        );
        let mut state = TopologyWithRtl::new(source);
        state.flat_projection =
            Some(tapa_ir::transforms::flatten_with_origins(&state.design).unwrap());
        state.floorplan = Some(empty_plan.clone());
        state
            .attach_module("top", parse_module(&handshake_module_src("top")))
            .unwrap();
        let before = state.module_map.clone();
        if has_scope {
            let error = generate_rtl(&mut state).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("missing global controller placement"),
                "{error}"
            );
            assert_eq!(state.module_map, before);
        } else {
            let manifest = generate_rtl(&mut state)
                .expect("empty source top has no distributed controller to place");
            assert!(manifest.files().contains_key("rtl/top_fsm.v"));
        }
    }
    let mut cases = Vec::new();

    // Matching RTL widths cannot turn a stream declaration into a scalar.
    let mut stream = distributed_control_state();
    stream.design.tasks.get_mut("worker").unwrap().ports[0].cat = tapa_ir::ArgCategory::Istream;
    let mismatch = "a scalar argument cannot bind the `istream` port `worker.count`";
    cases.push((stream.clone(), mismatch));
    stream.floorplan = None;
    cases.push((stream, mismatch));

    let mut missing = distributed_control_state();
    // Preparing a custom RTL shell before this failure must leave no header behind.
    missing.design.tasks.get_mut("worker").unwrap().synth = tapa_ir::SynthTarget::Ignore;
    missing.module_map.remove("worker");
    missing.floorplan.as_mut().unwrap().routes.remove(1);
    cases.push((missing, "missing its Reset route"));

    let mut duplicate = distributed_control_state();
    let route = duplicate.floorplan.as_ref().unwrap().routes[0].clone();
    duplicate.floorplan.as_mut().unwrap().routes.push(route);
    cases.push((duplicate, "more than one Launch route"));

    let mut reversed = distributed_control_state();
    reversed.floorplan.as_mut().unwrap().routes[0]
        .route
        .reverse();
    cases.push((reversed, "inconsistent direction"));

    // Equal latencies and endpoints do not imply equal register placement.
    let mut mismatched = distributed_control_state();
    mismatched.floorplan.as_mut().unwrap().routes[1].reg_regions[0] = (1, 0);
    cases.push((mismatched, "Launch and Reset routes must be identical"));

    let mut unexpected_s_axi = distributed_control_state();
    unexpected_s_axi
        .floorplan
        .as_mut()
        .unwrap()
        .regions
        .insert("control_s_axi_U".to_string(), tapa_ir::Coor::slot(0, 0));
    cases.push((unexpected_s_axi, "unexpected control_s_axi_U placement"));

    let mut missing_s_axi = distributed_control_state();
    missing_s_axi.module_map.insert(
        "top".to_string(),
        parse_module(
            "module top(\n\
             input wire ap_clk, input wire ap_rst_n, input wire ap_start,\n\
             output wire ap_done, output wire ap_idle, output wire ap_ready,\n\
             input wire s_axi_control_AWVALID, input wire [16:0] n\n\
             );\nendmodule",
        )
        .into(),
    );
    cases.push((missing_s_axi, "missing placement 'control_s_axi_U'"));

    for (mut state, expected) in cases {
        let before = state.module_map.clone();
        let error = generate_rtl(&mut state).unwrap_err();
        assert!(
            error.to_string().contains(expected),
            "expected '{expected}', got {error}"
        );
        assert_eq!(state.module_map, before);
    }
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
        let before = state.module_map.clone();
        let error = generate_rtl(&mut state).unwrap_err();
        assert!(
            error.to_string().contains(
                "scalar width mismatch for `worker.count`: topology is 17 bits but RTL is 16 bits"
            ),
            "got {error}"
        );
        assert_eq!(state.module_map, before);
    }
}

#[test]
fn test_generate_rtl_control_launch_packs_direct_mmap_offset() {
    use tapa_ir::{
        global_controller_instance_name, local_controller_instance_name, ControlChannel,
        PipelineRoute, PipelineScheme, RoutedChannel,
    };

    let mut state = direct_axi_state(Some(direct_axi_routes()));
    let floorplan = state.floorplan.as_mut().unwrap();
    floorplan.regions.extend([
        (
            global_controller_instance_name().to_string(),
            tapa_ir::Coor::slot(1, 0),
        ),
        (
            local_controller_instance_name("reader#0"),
            tapa_ir::Coor::slot(0, 0),
        ),
    ]);
    for channel in [ControlChannel::Launch, ControlChannel::Reset] {
        floorplan.routes.push(PipelineRoute {
            channel: RoutedChannel::Control {
                instance: "reader#0".to_string(),
                channel,
            },
            route: vec![(1, 0), (0, 0)],
            scheme: PipelineScheme::Single,
            reg_regions: Vec::new(),
        });
    }
    floorplan.routes.push(PipelineRoute {
        channel: RoutedChannel::Control {
            instance: "reader#0".to_string(),
            channel: ControlChannel::Completion,
        },
        route: vec![(0, 0), (1, 0)],
        scheme: PipelineScheme::Single,
        reg_regions: Vec::new(),
    });

    let manifest = generate_manifest(&mut state);
    let top = rtl_file(&manifest, "top.v");
    check(top, &[".WIDTH(66)", "assign __tapa_control_reader_0__field0 = mem_offset;", "assign __tapa_control_reader_0__launch_input = {__tapa_control_reader_0__field0, __tapa_control_release, __tapa_control_start}", "assign reader_0__data_offset = __tapa_control_reader_0__launch_output[65:2]", ".FLUSH_CYCLES(8)"], &[]);
}

fn direct_axi_endpoint() -> tapa_ir::AxiEndpoint {
    tapa_ir::AxiEndpoint {
        instance: "reader#0".to_string(),
        port: "data".to_string(),
        top_port: "mem".to_string(),
    }
}

fn direct_axi_routes() -> Vec<tapa_ir::PipelineRoute> {
    use tapa_ir::{AxiChannel, MemoryBank, PipelineRoute, PipelineScheme, RoutedChannel};

    let endpoint = direct_axi_endpoint();
    let bank = MemoryBank::Hbm { index: 0 };
    [
        AxiChannel::ReadAddress,
        AxiChannel::ReadData,
        AxiChannel::WriteAddress,
        AxiChannel::WriteData,
        AxiChannel::WriteResponse,
    ]
    .into_iter()
    .enumerate()
    .map(|(index, channel)| {
        let outgoing = matches!(
            channel,
            AxiChannel::ReadAddress | AxiChannel::WriteAddress | AxiChannel::WriteData
        );
        PipelineRoute {
            channel: RoutedChannel::Axi {
                endpoint: endpoint.clone(),
                bank,
                channel,
            },
            route: if outgoing {
                vec![(0, 0), (1, 0)]
            } else {
                vec![(1, 0), (0, 0)]
            },
            scheme: PipelineScheme::Double,
            reg_regions: vec![(0, 0); index],
        }
    })
    .collect()
}

fn compact_m_axi_child_module_src(data_width: u32) -> String {
    use tapa_protocol::{
        axi_subport_from_suffix, axi_subport_width, m_axi_compact_suffixes, m_axi_port_direction,
        PortDir, AXI_ADDR_WIDTH,
    };

    let mut ports = vec![
        "input wire ap_clk".to_string(),
        "input wire ap_rst_n".to_string(),
        "input wire ap_start".to_string(),
        "output wire ap_done".to_string(),
        "output wire ap_idle".to_string(),
        "output wire ap_ready".to_string(),
        "input wire [63:0] data_offset".to_string(),
    ];
    for suffix in m_axi_compact_suffixes() {
        let output = matches!(m_axi_port_direction(suffix), Some(PortDir::Output));
        let direction = if output { "output" } else { "input" };
        let width = axi_subport_width(
            axi_subport_from_suffix(suffix),
            data_width,
            AXI_ADDR_WIDTH,
            3,
        );
        let width = if width == 1 {
            String::new()
        } else {
            format!(" [{}:0]", width - 1)
        };
        ports.push(format!("{direction} wire{width} m_axi_data{suffix}"));
    }
    format!("module reader(\n  {}\n);\nendmodule", ports.join(",\n  "))
}

fn direct_axi_state(routes: Option<Vec<tapa_ir::PipelineRoute>>) -> TopologyWithRtl {
    direct_axi_state_with(routes, 32, 32)
}

/// `top` handing its memory to `reader`, whose elements are `element_width`
/// bits and whose M-AXI bus, as HLS made it, `bus_width`.
fn direct_axi_state_with(
    routes: Option<Vec<tapa_ir::PipelineRoute>>,
    element_width: u32,
    bus_width: u32,
) -> TopologyWithRtl {
    use std::collections::BTreeMap;
    use tapa_ir::FloorplanResult;

    let top = task("top", "upper", |t| {
        t["ports"] = serde_json::json!(
            [{"cat": "mmap", "name": "mem", "type": "int*", "width": element_width}]
        );
        t["tasks"] = serde_json::json!({
            "reader": [{
                "name": "reader#0",
                "args": {"data": {"arg": "mem", "cat": "mmap"}}
            }]
        });
    });
    let reader = task("reader", "lower", |t| {
        t["ports"] = serde_json::json!(
            [{"cat": "mmap", "name": "data", "type": "int*", "width": element_width}]
        );
    });
    let mut state = TopologyWithRtl::new(design(
        "top",
        "xilinx-hls",
        &[("top", top), ("reader", reader)],
    ));
    state
        .attach_module(
            "top",
            parse_module(
                "module top(\n\
                 input wire ap_clk,\n\
                 input wire ap_rst_n,\n\
                 input wire ap_start,\n\
                 output wire ap_done,\n\
                 output wire ap_idle,\n\
                 output wire ap_ready,\n\
                 input wire [63:0] mem_offset\n\
                 );\nendmodule",
            ),
        )
        .unwrap();
    state
        .attach_module(
            "reader",
            parse_module(&compact_m_axi_child_module_src(bus_width)),
        )
        .unwrap();
    state.floorplan = routes.map(|routes| FloorplanResult {
        device: "u280".to_string(),
        grid: (2, 1),
        regions: BTreeMap::from([(direct_axi_endpoint().instance, tapa_ir::Coor::slot(0, 0))]),
        routes,
        slot_usage: BTreeMap::new(),
    });
    state
}

#[test]
fn test_generate_rtl_floorplanned_direct_axi_pipelines_all_five_channels() {
    let mut state = direct_axi_state(Some(direct_axi_routes()));
    let manifest = generate_manifest(&mut state);
    let top_v = rtl_file(&manifest, "top.v");

    assert_eq!(top_v.matches("tapa_hs_pipeline #(").count(), 5, "{top_v}");
    check(
        top_v,
        &[
            "__tapa_axi_mem_ar",
            "__tapa_axi_mem_r",
            "__tapa_axi_mem_aw",
            "__tapa_axi_mem_w",
            "__tapa_axi_mem_b",
        ],
        &[],
    );
    for body_level in 0..5 {
        check(top_v, &[format!(".BODY_LEVEL({body_level})").as_str()], &[]);
    }
    assert_eq!(top_v.matches(".DEPTH(2)").count(), 5, "{top_v}");
    check(top_v, &[".m_axi_data_ARADDR(__tapa_axi_mem_child_ARADDR)", ".if_full_n(__tapa_axi_mem_child_ARREADY)", ".if_write(__tapa_axi_mem_child_ARVALID)", ".if_empty_n(m_axi_mem_ARVALID)", ".if_read(m_axi_mem_ARREADY)", ".if_full_n(m_axi_mem_RREADY)", ".if_write(m_axi_mem_RVALID)", ".if_empty_n(__tapa_axi_mem_child_RVALID)", ".if_read(__tapa_axi_mem_child_RREADY)", ".if_din({__tapa_axi_mem_child_ARADDR, __tapa_axi_mem_child_ARBURST, __tapa_axi_mem_child_ARID, __tapa_axi_mem_child_ARLEN, __tapa_axi_mem_child_ARSIZE})", "output wire [2:0] m_axi_mem_ARID"], &[]);
    check(
        top_v,
        &[
            "assign m_axi_mem_AWLOCK = 1'b0",
            "assign m_axi_mem_AWCACHE = 4'b0011",
            "assign m_axi_mem_AWPROT = 3'b000",
            "assign m_axi_mem_AWQOS = 4'b0000",
            "assign m_axi_mem_ARLOCK = 1'b0",
            "assign m_axi_mem_ARCACHE = 4'b0011",
            "assign m_axi_mem_ARPROT = 3'b000",
            "assign m_axi_mem_ARQOS = 4'b0000",
        ],
        &[],
    );
}

/// HLS gives an mmap of 96-bit elements a 128-bit M-AXI bus, as AXI moves a
/// power of two bytes a beat. The top's port is that bus: one as wide as the
/// element cut off the leaf's upper data bits, and a platform rejects it
/// ("Unsupported AXI-MM data width: 96").
#[test]
fn test_generate_rtl_m_axi_port_takes_the_leafs_bus_width() {
    for msb in ["127", "2*64-1"] {
        let mut state = direct_axi_state_with(None, 96, 128);
        let child = compact_m_axi_child_module_src(128).replace(
            "[127:0] m_axi_data_RDATA",
            &format!("[{msb}:0] m_axi_data_RDATA"),
        );
        state.module_map.remove("reader");
        state.attach_module("reader", parse_module(&child)).unwrap();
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
        let mut state = direct_axi_state_with(floorplan, 96, 128);
        let child = compact_m_axi_child_module_src(128)
            .replace("[127:0] m_axi_data_WDATA", "[63:0] m_axi_data_WDATA");
        state.module_map.remove("reader");
        state.attach_module("reader", parse_module(&child)).unwrap();
        let before = state.module_map.clone();
        let error = generate_rtl(&mut state).expect_err("inconsistent physical widths");
        check(
            &error.to_string(),
            &[
                "conflicting data widths",
                "m_axi_data_WDATA",
                "64 bits",
                "128",
            ],
            &[],
        );
        assert_eq!(state.module_map, before);
    }
}

/// An existing upper HLS pin may only provide the generated interface
/// when its direction and resolved physical width match the leaf bus.
#[test]
fn generated_axi_rejects_conflicting_upper_ports() {
    for declaration in ["input [127:0]", "output [63:0]", "output [4294967295:0]"] {
        let mut state = direct_axi_state_with(None, 96, 128);
        let pin = parse_module(&format!(
            "module top({declaration} m_axi_mem_WDATA); endmodule"
        ));
        std::sync::Arc::make_mut(state.module_map.get_mut("top").unwrap())
            .ports
            .extend(pin.ports);
        let error = generate_rtl(&mut state).expect_err("incompatible top pin");
        check(
            &error.to_string(),
            &["module `top`", "output wire [127:0] m_axi_mem_WDATA"],
            &[],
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
    let mut cases = Vec::new();

    let mut partial = direct_axi_routes();
    partial.pop();
    cases.push((partial, "partial AXI route set"));

    let mut duplicate = direct_axi_routes();
    duplicate.push(duplicate[0].clone());
    cases.push((duplicate, "more than one ReadAddress route"));

    let mut unknown = direct_axi_routes();
    if let tapa_ir::RoutedChannel::Axi { endpoint, .. } = &mut unknown[0].channel {
        endpoint.top_port = "other".to_string();
    }
    cases.push((unknown, "unknown direct M-AXI endpoint"));

    let mut outside = direct_axi_routes();
    outside[0].reg_regions.push((1, 1));
    cases.push((outside, "Body region `SLOT_X1Y1` is not on its route"));

    let mut reversed = direct_axi_routes();
    reversed[0].route.reverse();
    cases.push((reversed, "route must start at child slot"));

    for (routes, expected) in cases {
        let error = generate_rtl(&mut direct_axi_state(Some(routes))).unwrap_err();
        assert!(
            error.to_string().contains(expected),
            "expected '{expected}', got {error}"
        );
    }
}

#[test]
fn test_generate_rtl_does_not_reemit_lower_modules() {
    let top = task("top", "upper", |t| {
        t["tasks"] = serde_json::json!({"child": [{"args": {}}]});
    });
    let prog = design(
        "top",
        "xilinx-hls",
        &[("top", top), ("child", plain("child", "lower"))],
    );

    let manifest = run_manifest(
        prog,
        &["top"],
        &[(
            "child",
            "module child(\n  input wire ap_clk,\n  output wire ap_done\n);\n\
                 reg ap_done;\n\
                 always @(*) begin ap_done = 1'b1; end\n\
                 endmodule",
        )],
    );

    assert!(
        !manifest.files().contains_key("rtl/child.v"),
        "lower HLS modules are copied from the original files; re-emitting \
         them drops legal port-reg redeclarations"
    );
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "integration test with many assertions"
)]
fn test_generate_rtl_fifo_width_uses_bound_producer_port() {
    let top = task("top", "upper", |t| {
        t["tasks"] = serde_json::json!({
            "producer": [{
                "args": {
                    "small": {"arg": "small_fifo", "cat": "ostream"},
                    "wide": {"arg": "wide_fifo", "cat": "ostream"}
                }
            }],
            "consumer": [{
                "args": {
                    "small_in": {"arg": "small_fifo", "cat": "istream"},
                    "wide_in": {"arg": "wide_fifo", "cat": "istream"}
                }
            }]
        });
        t["fifos"] = serde_json::json!({
            "small_fifo": {
                "depth": 2,
                "produced_by": ["producer", 0],
                "consumed_by": ["consumer", 0]
            },
            "wide_fifo": {
                "depth": 2,
                "produced_by": ["producer", 0],
                "consumed_by": ["consumer", 0]
            }
        });
    });
    let producer = task("producer", "lower", |t| {
        t["ports"] = serde_json::json!([
            {"cat": "ostream", "name": "small", "type": "uint8_t", "width": 8},
            {"cat": "ostream", "name": "wide", "type": "uint32_t", "width": 32}
        ]);
    });
    let consumer = task("consumer", "lower", |t| {
        t["ports"] = serde_json::json!([
            {"cat": "istream", "name": "small_in", "type": "uint8_t", "width": 8},
            {"cat": "istream", "name": "wide_in", "type": "uint32_t", "width": 32}
        ]);
    });
    let prog = design(
        "top",
        "xilinx-hls",
        &[("top", top), ("producer", producer), ("consumer", consumer)],
    );

    let manifest = run_manifest(
        prog,
        &["top"],
        &[
            (
                "producer",
                "module producer(\n\
                 input wire ap_clk,\n\
                 input wire ap_rst_n,\n\
                 output wire [8:0] small_s_din,\n\
                 output wire small_s_write,\n\
                 input wire small_s_full_n,\n\
                 output wire [32:0] wide_s_din,\n\
                 output wire wide_s_write,\n\
                 input wire wide_s_full_n\n\
                 );\nendmodule",
            ),
            (
                "consumer",
                "module consumer(\n\
                 input wire ap_clk,\n\
                 input wire ap_rst_n,\n\
                 input wire [8:0] small_in_s_dout,\n\
                 input wire small_in_s_empty_n,\n\
                 output wire small_in_s_read,\n\
                 input wire [32:0] wide_in_s_dout,\n\
                 input wire wide_in_s_empty_n,\n\
                 output wire wide_in_s_read\n\
                 );\nendmodule",
            ),
        ],
    );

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

// ------------------------------------------------------------------
// 5. Multi-thread mmap: two children sharing an mmap arg
// ------------------------------------------------------------------

#[test]
fn test_generate_rtl_multithread_mmap() {
    let top = task("top", "upper", |t| {
        t["ports"] =
            serde_json::json!([{"cat": "mmap", "name": "mem", "type": "float*", "width": 32}]);
        t["tasks"] = serde_json::json!({
            "worker": [
                {"args": {"data": {"arg": "mem", "cat": "mmap"}}},
                {"args": {"data": {"arg": "mem", "cat": "mmap"}}}
            ]
        });
    });
    let worker = task("worker", "lower", |t| {
        t["ports"] =
            serde_json::json!([{"cat": "mmap", "name": "data", "type": "float*", "width": 32}]);
    });
    let prog = design("top", "xilinx-hls", &[("top", top), ("worker", worker)]);

    let manifest = run_manifest(prog, &["top", "worker"], &[]);

    let top_v = rtl_file(&manifest, "top.v");

    // Crossbar instance should appear (2 threads sharing 'mem')
    check(top_v, &["axi_crossbar"], &[]);

    // Downstream wires m_axi_mem_s0_* and m_axi_mem_s1_* should be declared
    check(top_v, &["m_axi_mem_s0_", "m_axi_mem_s1_"], &[]);

    // Crossbar auxiliary RTL file should be generated
    assert!(
        manifest
            .design_files()
            .any(|(path, _)| path.contains("axi_crossbar")),
        "should emit crossbar RTL file, got keys: {:?}",
        manifest
            .design_files()
            .map(|(path, _)| path)
            .collect::<Vec<_>>()
    );
}

#[test]
fn test_generate_rtl_nested_shared_mmap_threads() {
    // `mid` internally shares its mmap between two leaves; `top`
    // shares `mem` between `mid` and a plain leaf. The top-level
    // crossbar must provision the aggregated per-slave thread
    // counts (leaf: 1, mid: 2), not a flat 1.
    let top = task("top", "upper", |t| {
        t["ports"] =
            serde_json::json!([{"cat": "mmap", "name": "mem", "type": "float*", "width": 32}]);
        t["tasks"] = serde_json::json!({
            "leaf": [{"args": {"d": {"arg": "mem", "cat": "mmap"}}}],
            "mid": [{"args": {"data": {"arg": "mem", "cat": "mmap"}}}]
        });
    });
    let mid = task("mid", "upper", |t| {
        t["ports"] =
            serde_json::json!([{"cat": "mmap", "name": "data", "type": "float*", "width": 32}]);
        t["tasks"] = serde_json::json!({
            "leaf": [
                {"args": {"d": {"arg": "data", "cat": "mmap"}}},
                {"args": {"d": {"arg": "data", "cat": "mmap"}}}
            ]
        });
    });
    let leaf = task("leaf", "lower", |t| {
        t["ports"] =
            serde_json::json!([{"cat": "mmap", "name": "d", "type": "float*", "width": 32}]);
    });
    let prog = design(
        "top",
        "xilinx-hls",
        &[("top", top), ("mid", mid), ("leaf", leaf)],
    );

    let manifest = run_manifest(prog, &["top", "mid", "leaf"], &[]);

    // mid's own crossbar arbitrates two leaves, 1 thread each.
    let mid_v = rtl_file(&manifest, "mid.v");
    check(mid_v, &["S00_THREADS(32'd1)", "S01_THREADS(32'd1)"], &[]);

    // top's crossbar: slave 0 = leaf (1 thread), slave 1 = mid
    // (2 aggregated threads). Task iteration is alphabetical.
    let top_v = rtl_file(&manifest, "top.v");
    check(top_v, &["S00_THREADS(32'd1)", "S01_THREADS(32'd2)"], &[]);
}

/// An upper task hands its `mmaps` whole to another, whose regions (`m[0]`)
/// bind the top's (`a[0]`) port by port, under Verilog's spelling `m_0`.
#[test]
fn test_generate_rtl_upper_child_takes_whole_mmaps() {
    let mem = |name: &str| serde_json::json!({"cat": "mmap", "name": name, "type": "float*", "width": 32});
    let region = |arg: &str| serde_json::json!({"arg": arg, "cat": "mmap"});
    let top = task("top", "upper", |t| {
        t["ports"] = serde_json::json!([mem("a[0]"), mem("a[1]")]);
        t["tasks"] = serde_json::json!({
            "mid": [{"args": {"m[0]": region("a[0]"), "m[1]": region("a[1]")}}]
        });
    });
    let mid = task("mid", "upper", |t| {
        t["ports"] = serde_json::json!([mem("m[0]"), mem("m[1]")]);
        t["tasks"] = serde_json::json!({
            "leaf": [{"args": {"d": region("m[0]")}}, {"args": {"d": region("m[1]")}}]
        });
    });
    let leaf = task("leaf", "lower", |t| {
        t["ports"] = serde_json::json!([mem("d")]);
    });
    let prog = design(
        "top",
        "xilinx-hls",
        &[("top", top), ("mid", mid), ("leaf", leaf)],
    );

    let manifest = run_manifest(prog, &["top", "mid", "leaf"], &[]);

    for (file, contains) in [
        (
            "top.v",
            &[
                ".m_axi_m_0_ARADDR(m_axi_a_0_ARADDR)",
                ".m_axi_m_1_ARADDR(m_axi_a_1_ARADDR)",
                ".m_0_offset(mid_0__m_0_offset)",
                ".m_1_offset(mid_0__m_1_offset)",
            ],
        ),
        (
            "mid.v",
            &[
                ".m_axi_d_ARADDR(m_axi_m_0_ARADDR)",
                ".m_axi_d_ARADDR(m_axi_m_1_ARADDR)",
                ".d_offset(leaf_0__d_offset)",
                ".d_offset(leaf_1__d_offset)",
            ],
        ),
    ] {
        check(
            rtl_file(&manifest, file),
            contains,
            &["m[0]", "m[1]", "a[0]"],
        );
    }
    check(
        rtl_file(&manifest, "top_fsm.v"),
        &["mid_0__m_0_offset_in", "mid_0__m_1_offset"],
        &["m[0]"],
    );
}

fn hmap_port(name: &str) -> serde_json::Value {
    serde_json::json!({"cat": "mmap", "name": name, "type": "float*", "width": 32,
                       "chan_count": 2, "chan_size": 1024})
}

fn mmap_arg(name: &str) -> serde_json::Value {
    serde_json::json!({"arg": name, "cat": "mmap"})
}

/// An upper task takes its parent's hmap whole, through one M-AXI port a
/// channel: each is a slave of the parent's crossbar, based where its
/// channel starts in the hmap the parent's tasks address from 0, beside a
/// task of the parent's taking the hmap whole as one memory.
#[test]
fn test_generate_rtl_upper_child_takes_whole_hmap() {
    let top = task("top", "upper", |t| {
        t["ports"] = serde_json::json!([hmap_port("h")]);
        t["tasks"] = serde_json::json!({
            "leaf": [{"args": {"data": mmap_arg("h")}}],
            "mid": [{"args": {"g": mmap_arg("h")}}]
        });
    });
    let mid = task("mid", "upper", |t| {
        t["ports"] = serde_json::json!([hmap_port("g")]);
        t["tasks"] = serde_json::json!({
            "leaf": [{"args": {"data": mmap_arg("g")}}, {"args": {"data": mmap_arg("g")}}]
        });
    });
    let leaf = task("leaf", "lower", |t| {
        t["ports"] =
            serde_json::json!([{"cat": "mmap", "name": "data", "type": "float*", "width": 32}]);
    });
    let prog = design(
        "top",
        "xilinx-hls",
        &[("top", top), ("mid", mid), ("leaf", leaf)],
    );

    // HLS widened the reader to sixteen floats per beat. Both
    // crossbars must still split the host buffer every 1024 floats.
    let reader = compact_m_axi_child_module_src(512).replace("reader", "leaf");
    let manifest = run_manifest(prog, &["top", "mid"], &[("leaf", &reader)]);

    check(
        rtl_file(&manifest, "top.v"),
        &[
            ".DATA_WIDTH(512)",
            ".M01_BASE_ADDR(64'd4096)",
            "axi_crossbar_3x2",
            "S00_THREADS(32'd1)",
            "S01_THREADS(32'd2)",
            "S02_THREADS(32'd2)",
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
            "axi_crossbar_2x2",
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
        t["ports"] = serde_json::json!([hmap_port("h"), hmap_port("spare")]);
        t["tasks"] = serde_json::json!({
            "outer": [{"args": {"s": mmap_arg("h"), "unused": mmap_arg("spare")}}]
        });
    });
    let outer = task("outer", "upper", |t| {
        t["ports"] = serde_json::json!([hmap_port("s"), hmap_port("unused")]);
        t["tasks"] = serde_json::json!({"mid": [{"args": {"g": mmap_arg("s")}}]});
    });
    let mid = task("mid", "upper", |t| {
        t["ports"] = serde_json::json!([hmap_port("g")]);
        t["tasks"] = serde_json::json!({"leaf": [{"args": {"d": mmap_arg("g")}}]});
    });
    let leaf = task("leaf", "lower", |t| {
        t["ports"] =
            serde_json::json!([{"cat": "mmap", "name": "d", "type": "float*", "width": 32}]);
    });
    let mut prog = design(
        "top",
        "xilinx-hls",
        &[("top", top), ("outer", outer), ("mid", mid), ("leaf", leaf)],
    );
    prog.schema_version = tapa_ir::graph::SCHEMA_VERSION;
    prog.validate().unwrap();
    let mut state = TopologyWithRtl::new(prog);
    state.flat_projection = Some(tapa_ir::transforms::flatten_with_origins(&state.design).unwrap());
    state.data_design().validate().unwrap();
    attach_basic_modules(&mut state, &["top", "outer", "mid", "leaf"]);

    check(
        rtl_file(&generate_manifest(&mut state), "top.v"),
        &[
            "outer_0_top__s_0_offset <= 64'd0;",
            "outer_0_top__s_1_offset <= 64'd4096;",
            "outer_0_top__unused_1_offset <= 64'd4096;",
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
        let mut mem =
            serde_json::json!({"cat": "mmap", "name": "mem", "type": "int*", "width": 32});
        if let Some(count) = chan_count {
            mem["chan_count"] = count.into();
            mem["chan_size"] = 1024.into();
        }
        let bind = serde_json::json!({"arg": "mem", "cat": "mmap"});
        let top = task("top", "upper", |t| {
            t["ports"] = serde_json::json!([mem]);
            t["tasks"] = serde_json::json!({"copy": [{"args": {"src": bind, "dst": bind}}]});
        });
        let copy = task("copy", "lower", |t| {
            let port = |name: &str| serde_json::json!({"cat": "mmap", "name": name, "type": "int*", "width": 32});
            t["ports"] = serde_json::json!([port("src"), port("dst")]);
        });
        let prog = design("top", "xilinx-hls", &[("top", top), ("copy", copy)]);

        let manifest = run_manifest(prog, &["top", "copy"], &[]);

        let crossbar = format!("axi_crossbar_2x{}", chan_count.unwrap_or(1));
        check(
            rtl_file(&manifest, "top.v"),
            &[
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

#[test]
fn test_generate_rtl_single_child_mmap_preserves_child_id_width() {
    let mid = task("mid", "upper", |t| {
        t["ports"] =
            serde_json::json!([{"cat": "mmap", "name": "data", "type": "float*", "width": 32}]);
    });
    let top = task("top", "upper", |t| {
        t["ports"] =
            serde_json::json!([{"cat": "mmap", "name": "elems", "type": "float*", "width": 32}]);
        t["tasks"] =
            serde_json::json!({"mid": [{"args": {"data": {"arg": "elems", "cat": "mmap"}}}]});
    });
    let prog = design("top", "xilinx-hls", &[("mid", mid), ("top", top)]);

    let manifest = run_manifest(prog, &["top"], &[("mid", &wide_axi_id_module_src("mid"))]);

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

#[test]
fn test_generate_rtl_parent_crossbar_zero_extends_narrow_child_ids() {
    let leaf = task("leaf", "lower", |t| {
        t["ports"] =
            serde_json::json!([{"cat": "mmap", "name": "mmap", "type": "float*", "width": 32}]);
    });
    let mid = task("mid", "upper", |t| {
        t["ports"] =
            serde_json::json!([{"cat": "mmap", "name": "data", "type": "float*", "width": 32}]);
    });
    let top = task("top", "upper", |t| {
        t["ports"] =
            serde_json::json!([{"cat": "mmap", "name": "elems", "type": "float*", "width": 32}]);
        t["tasks"] = serde_json::json!({
            "leaf": [{"args": {"mmap": {"arg": "elems", "cat": "mmap"}}}],
            "mid": [{"args": {"data": {"arg": "elems", "cat": "mmap"}}}]
        });
    });
    let prog = design(
        "top",
        "xilinx-hls",
        &[("leaf", leaf), ("mid", mid), ("top", top)],
    );

    let manifest = run_manifest(
        prog,
        &["top"],
        &[
            ("leaf", &narrow_axi_id_module_src("leaf")),
            ("mid", &wide_axi_id_module_src("mid")),
        ],
    );

    let top_v = rtl_file(&manifest, "top.v");
    check(
        top_v,
        &[
            "wire [1:0] m_axi_elems_s0_ARID",
            "assign m_axi_elems_s0_ARID[1:1] = 1'd0",
            "assign m_axi_elems_s0_AWID[1:1] = 1'd0",
            ".m_axi_mmap_ARID(m_axi_elems_s0_ARID[0:0])",
            ".m_axi_mmap_BID(m_axi_elems_s0_BID[0:0])",
        ],
        &[],
    );
}

/// An `async_mmap` bridge on a crossbar slave whose ID wires are wider than
/// its own takes their low bits, as a narrow direct child does, so only the
/// crossbar's padding drives the upper ones.
#[test]
fn test_generate_rtl_parent_crossbar_slices_async_mmap_bridge_ids() {
    let top = task("top", "upper", |t| {
        t["ports"] =
            serde_json::json!([{"cat": "mmap", "name": "mem", "type": "Elem*", "width": 512}]);
        t["tasks"] = serde_json::json!({
            "copy": [{"args": {"mem": {"arg": "mem", "cat": "async_mmap"}}}],
            "mid": [{"args": {"data": {"arg": "mem", "cat": "mmap"}}}]
        });
    });
    let copy = task("copy", "lower", |t| {
        t["ports"] = serde_json::json!([
            {"cat": "async_mmap", "name": "mem", "type": "Elem*", "width": 512}
        ]);
    });
    let mid = task("mid", "upper", |t| {
        t["ports"] =
            serde_json::json!([{"cat": "mmap", "name": "data", "type": "Elem*", "width": 512}]);
    });
    let prog = design(
        "top",
        "xilinx-hls",
        &[("top", top), ("copy", copy), ("mid", mid)],
    );

    let manifest = run_manifest(
        prog,
        &[],
        &[
            ("top", &handshake_module_src("top")),
            ("copy", ASYNC_COPY_MODULE_SRC),
            ("mid", &wide_axi_id_module_src("mid")),
        ],
    );

    check(
        rtl_file(&manifest, "top.v"),
        &[
            "wire [1:0] m_axi_mem_s0_ARID;",
            ".m_axi_ARID(m_axi_mem_s0_ARID[0:0])",
            ".m_axi_AWID(m_axi_mem_s0_AWID[0:0])",
            ".m_axi_BID(m_axi_mem_s0_BID[0:0])",
            ".m_axi_RID(m_axi_mem_s0_RID[0:0])",
            "assign m_axi_mem_s0_ARID[1:1] = 1'd0;",
        ],
        &[".m_axi_ARID(m_axi_mem_s0_ARID)"],
    );
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "integration test with many assertions"
)]
fn test_generate_rtl_parent_crossbar_slices_generated_narrow_upper_child_ids() {
    let awide = task("Awide", "lower", |t| {
        t["ports"] =
            serde_json::json!([{"cat": "mmap", "name": "data", "type": "float*", "width": 32}]);
    });
    let leaf = task("Leaf", "lower", |t| {
        t["ports"] =
            serde_json::json!([{"cat": "mmap", "name": "mmap", "type": "float*", "width": 32}]);
    });
    let store = task("Store", "upper", |t| {
        t["ports"] =
            serde_json::json!([{"cat": "mmap", "name": "mmap", "type": "float*", "width": 32}]);
        t["tasks"] =
            serde_json::json!({"Leaf": [{"args": {"mmap": {"arg": "mmap", "cat": "mmap"}}}]});
    });
    let vec_top = task("VecTop", "upper", |t| {
        t["ports"] =
            serde_json::json!([{"cat": "mmap", "name": "elems", "type": "float*", "width": 32}]);
        t["tasks"] = serde_json::json!({
            "Awide": [{"args": {"data": {"arg": "elems", "cat": "mmap"}}}],
            "Store": [{"args": {"mmap": {"arg": "elems", "cat": "mmap"}}}]
        });
    });
    let prog = design(
        "VecTop",
        "xilinx-hls",
        &[
            ("Awide", awide),
            ("Leaf", leaf),
            ("Store", store),
            ("VecTop", vec_top),
        ],
    );

    let manifest = run_manifest(
        prog,
        &["Store", "VecTop"],
        &[
            ("Awide", &wide_axi_id_module_src("Awide")),
            ("Leaf", &narrow_axi_id_module_src("Leaf")),
        ],
    );

    let top_v = rtl_file(&manifest, "VecTop.v");
    check(
        top_v,
        &[
            "wire [1:0] m_axi_elems_s1_ARID",
            ".m_axi_data_ARID(m_axi_elems_s0_ARID)",
            "assign m_axi_elems_s1_ARID[1:1] = 1'd0",
            ".m_axi_mmap_ARID(m_axi_elems_s1_ARID[0:0])",
            ".m_axi_mmap_BID(m_axi_elems_s1_BID[0:0])",
        ],
        &["assign m_axi_elems_s0_ARID[1:1]"],
    );
}

#[test]
fn test_generate_rtl_hmap_uses_parent_channels() {
    let top = task("top", "upper", |t| {
        t["ports"] = serde_json::json!([
            {
                "cat": "mmap",
                "name": "mem",
                "type": "float*",
                "width": 32,
                "chan_count": 2,
                "chan_size": 1024
            }
        ]);
        t["tasks"] = serde_json::json!({
            "worker": [
                {"args": {"data": {"arg": "mem", "cat": "mmap"}}},
                {"args": {"data": {"arg": "mem", "cat": "mmap"}}}
            ]
        });
    });
    let worker = task("worker", "lower", |t| {
        t["ports"] =
            serde_json::json!([{"cat": "mmap", "name": "data", "type": "float*", "width": 32}]);
    });
    let prog = design("top", "xilinx-hls", &[("top", top), ("worker", worker)]);

    let manifest = run_manifest(
        prog,
        &["worker"],
        &[
            (
                "top",
                "module top(input wire ap_clk, input wire ap_rst_n, input wire [63:0] mem_0_offset, input wire [63:0] mem_1_offset); endmodule",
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
            "m_axi_mem_0_ARADDR_raw",
            "assign m_axi_mem_1_ARADDR = (mem_1_offset + m_axi_mem_1_ARADDR_raw[11:0])",
            ".worker_0__data_offset_in(64'd0)",
            ".worker_1__data_offset_in(64'd0)",
        ],
        &[],
    );
}

#[test]
fn test_generate_rtl_single_channel_hmap_keeps_indexed_channel() {
    let top = task("top", "upper", |t| {
        t["ports"] = serde_json::json!([
            {
                "cat": "mmap",
                "name": "mem",
                "type": "float*",
                "width": 32,
                "chan_count": 1,
                "chan_size": 1024
            }
        ]);
        t["tasks"] =
            serde_json::json!({"worker": [{"args": {"data": {"arg": "mem", "cat": "mmap"}}}]});
    });
    let worker = task("worker", "lower", |t| {
        t["ports"] =
            serde_json::json!([{"cat": "mmap", "name": "data", "type": "float*", "width": 32}]);
    });
    let prog = design("top", "xilinx-hls", &[("top", top), ("worker", worker)]);

    let manifest = run_manifest(
        prog,
        &["worker"],
        &[
            (
                "top",
                "module top(input wire ap_clk, input wire ap_rst_n, input wire [63:0] mem_0_offset); endmodule",
            ),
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
    for (chan_size, bytes) in [(1, 1), (2048, 2048)] {
        let top = task("top", "upper", |t| {
            t["ports"] = serde_json::json!([
                {
                    "cat": "mmap",
                    "name": "mem",
                    "type": "char*",
                    "width": 8,
                    "chan_count": 2,
                    "chan_size": chan_size
                }
            ]);
            t["tasks"] =
                serde_json::json!({"worker": [{"args": {"data": {"arg": "mem", "cat": "mmap"}}}]});
        });
        let worker = task("worker", "lower", |t| {
            t["ports"] =
                serde_json::json!([{"cat": "mmap", "name": "data", "type": "char*", "width": 8}]);
        });
        let mut state = TopologyWithRtl::new(design(
            "top",
            "xilinx-hls",
            &[("top", top), ("worker", worker)],
        ));
        attach_basic_modules(&mut state, &["top", "worker"]);

        let Err(error) = generate_rtl(&mut state) else {
            panic!("a {bytes}-byte hmap channel must be rejected");
        };
        let diagnostic = error.to_string();
        assert!(
            diagnostic.contains(&format!("`mem` has {bytes}-byte channels"))
                && diagnostic.contains("4096"),
            "{diagnostic}"
        );
    }
}

#[test]
fn test_generate_rtl_sanitizes_indexed_mmap_names() {
    let top = task("top", "upper", |t| {
        t["ports"] =
            serde_json::json!([{"cat": "mmap", "name": "chan[0]", "type": "float*", "width": 32}]);
        t["tasks"] =
            serde_json::json!({"worker": [{"args": {"mem": {"arg": "chan[0]", "cat": "mmap"}}}]});
    });
    let worker = task("worker", "lower", |t| {
        t["ports"] =
            serde_json::json!([{"cat": "mmap", "name": "mem", "type": "float*", "width": 32}]);
    });
    let prog = design("top", "xilinx-hls", &[("top", top), ("worker", worker)]);

    let manifest = run_manifest(prog, &["top", "worker"], &[]);

    let top_v = rtl_file(&manifest, "top.v");
    check(
        top_v,
        &[
            "m_axi_chan_0_ARADDR",
            ".worker_0__mem_offset_in(chan_0_offset)",
        ],
        &["chan[0]"],
    );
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

#[allow(
    clippy::too_many_lines,
    reason = "fixture covers bridge wiring plus the complete typed floorplan contract"
)]
fn async_mmap_state(floorplanned: bool, port: &str) -> TopologyWithRtl {
    use std::collections::BTreeMap;
    use tapa_ir::{
        async_mmap_bridge_instance_name, global_controller_instance_name,
        local_controller_instance_name, AxiChannel, AxiEndpoint, ControlChannel, FloorplanResult,
        MemoryBank, PipelineRoute, PipelineScheme, RoutedChannel,
    };

    let top = task("top", "upper", |t| {
        t["ports"] =
            serde_json::json!([{"cat": "mmap", "name": "chan[0]", "type": "Elem*", "width": 512}]);
        t["tasks"] = serde_json::json!({"copy": [{"args": {(port): {"arg": "chan[0]", "cat": "async_mmap"}}}]});
    });
    let copy = task("copy", "lower", |t| {
        t["ports"] = serde_json::json!([
            {"cat": "async_mmap", "name": port, "type": "Elem*", "width": 512}
        ]);
    });
    let prog = design("top", "xilinx-hls", &[("top", top), ("copy", copy)]);

    let mut state = TopologyWithRtl::new(prog);
    state
        .attach_module("top", parse_module(&handshake_module_src("top")))
        .unwrap();
    let rtl_port = tapa_ir::port::sanitize_array_name(port);
    let child = ASYNC_COPY_MODULE_SRC.replace("mem_", &format!("{rtl_port}_"));
    state.attach_module("copy", parse_module(&child)).unwrap();

    if floorplanned {
        let endpoint = AxiEndpoint {
            instance: "copy_0".to_string(),
            port: port.to_owned(),
            top_port: "chan[0]".to_string(),
        };
        let bank = MemoryBank::Hbm { index: 0 };
        let mut routes = [AxiChannel::ReadAddress, AxiChannel::ReadData]
            .into_iter()
            .map(|channel| {
                let outgoing = channel == AxiChannel::ReadAddress;
                PipelineRoute {
                    channel: RoutedChannel::Axi {
                        endpoint: endpoint.clone(),
                        bank,
                        channel,
                    },
                    route: if outgoing {
                        vec![(0, 0), (1, 0)]
                    } else {
                        vec![(1, 0), (0, 0)]
                    },
                    scheme: PipelineScheme::Single,
                    reg_regions: Vec::new(),
                }
            })
            .collect::<Vec<_>>();
        for channel in [ControlChannel::Launch, ControlChannel::Reset] {
            routes.push(PipelineRoute {
                channel: RoutedChannel::Control {
                    instance: endpoint.instance.clone(),
                    channel,
                },
                route: vec![(1, 0), (0, 0)],
                scheme: PipelineScheme::Single,
                reg_regions: Vec::new(),
            });
        }
        routes.push(PipelineRoute {
            channel: RoutedChannel::Control {
                instance: endpoint.instance.clone(),
                channel: ControlChannel::Completion,
            },
            route: vec![(0, 0), (1, 0)],
            scheme: PipelineScheme::Single,
            reg_regions: Vec::new(),
        });
        state.floorplan = Some(FloorplanResult {
            device: "u280".to_string(),
            grid: (2, 1),
            regions: BTreeMap::from([
                (endpoint.instance.clone(), tapa_ir::Coor::slot(0, 0)),
                (
                    async_mmap_bridge_instance_name("chan[0]"),
                    tapa_ir::Coor::slot(0, 0),
                ),
                (
                    global_controller_instance_name().to_string(),
                    tapa_ir::Coor::slot(1, 0),
                ),
                (
                    local_controller_instance_name(&endpoint.instance),
                    tapa_ir::Coor::slot(0, 0),
                ),
            ]),
            routes,
            slot_usage: BTreeMap::new(),
        });
    }
    state
}

#[test]
fn indexed_async_child_uses_the_rtl_name_for_both_sides_of_the_bridge() {
    for planned in [false, true] {
        let mut state = async_mmap_state(planned, "mem[0]");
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

fn direct_copy_module_src(offset: &str) -> String {
    compact_m_axi_child_module_src(512)
        .replace("module reader", "module copy")
        .replace("m_axi_data", "m_axi_mem")
        .replace("data_offset", offset)
}

/// Vitis HLS 2025.2 gives the second owner of `q_peek_0` the `_r` suffix.
/// The top keeps the primary group and feeds the child's peek from q[0].
#[test]
fn overlapping_stream_arrays_use_declaration_order_for_peek() {
    use serde_json::json;
    let child = "module reader(
        input [32:0] q_0_dout, q_peek_0_dout, q_peek_0_r_dout,
        input q_0_empty_n, q_peek_0_empty_n, q_peek_0_r_empty_n,
        output q_0_read, q_peek_0_read, q_peek_0_r_read
    ); endmodule";
    for (order, primary, peek, alias) in [
        (["q", "q_peek"], "q_peek_0_r", "q_peek_0", "q_peek_0_r"),
        (["q_peek", "q"], "q_peek_0", "q_peek_0_r", "q_peek_0_r"),
        (["q", "q_peek"], "q_peek_0", "q_0_peek", "q_0_peek"),
    ] {
        let child = child.replace("q_peek_0_r_", &format!("{alias}_"));
        let parent = child.replace("reader", "top");
        let ports = order.map(
            |name| json!({"cat":"istreams","name":name,"type":"int","width":32,"chan_count":2}),
        );
        let top = task("top", "upper", |t| {
            t["ports"] = json!(ports);
            t["tasks"] = json!({"reader":[{"args":{
                "q[0]":{"arg":"q[0]","cat":"istream"},
                "q_peek[0]":{"arg":"q_peek[0]","cat":"istream"}
            }}]});
        });
        let reader = task("reader", "lower", |t| t["ports"] = json!(ports));
        let graph = design("top", "xilinx-hls", &[("top", top), ("reader", reader)]);
        let files = run_manifest(graph, &[], &[("top", &parent), ("reader", &child)]);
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
    use serde_json::json;

    let mut ports = vec![json!({"cat":"istream", "name":"items", "type":"int", "width":32})];
    let mut args = json!({"items":{"cat":"istream","arg":"items"}});
    for name in [
        "items_V_dout",
        "items_s_empty_n",
        "items_s_empty_n_r",
        "items_peek",
    ] {
        ports.push(json!({"cat":"scalar","name":name,"type":"int","width":32}));
        args[name] = json!({"cat":"scalar","arg":name});
    }
    let top = task("top", "upper", |t| {
        t["ports"] = json!(ports);
        t["tasks"] = json!({"reader":[{"args":args}]});
    });
    let reader = task("reader", "lower", |t| t["ports"] = json!(ports));
    let graph = design("top", "xilinx-hls", &[("top", top), ("reader", reader)]);
    let reader = "module reader(
        input [32:0] items_s_dout, items_peek7_dout,
        input items_s_empty_n, items_peek7_empty_n,
        output items_s_read, items_peek7_read,
        input [31:0] items_V_dout, items_s_empty_n_r_r, items_s_empty_n_r, items_peek_r
    ); endmodule";
    let top = reader.replace("module reader", "module top");
    let manifest = run_manifest(graph, &[], &[("top", &top), ("reader", reader)]);
    let rtl = rtl_file(&manifest, "top.v");
    check(
        rtl,
        &[
            ".items_s_dout(items_s_dout)",
            ".items_s_empty_n(items_s_empty_n)",
            ".items_peek7_dout(items_s_dout)",
            ".items_peek7_empty_n(items_s_empty_n)",
            ".items_V_dout(reader_0__items_V_dout)",
            ".items_s_empty_n_r_r(reader_0__items_s_empty_n)",
            ".items_s_empty_n_r(reader_0__items_s_empty_n_r)",
            ".items_peek_r(reader_0__items_peek)",
            ".reader_0__items_s_empty_n_in(items_s_empty_n_r_r)",
            ".reader_0__items_peek_in(items_peek_r)",
        ],
        &[
            "input wire [32:0] items_peek7_dout",
            "input wire items_peek7_empty_n",
            "output wire items_peek7_read",
        ],
    );
}

/// Vitis HLS 2025.2 keeps these scalars on a FIFO leaf. On a direct
/// interface, `mem_r` becomes `mem_r_r` and the base address becomes `mem_r1`.
#[test]
fn scalar_pins_cannot_select_or_drive_a_memory_interface() {
    use serde_json::{from_value, json};

    let direct = direct_copy_module_src("mem_r1");
    for (fifo, rtl, offset, scalar) in [
        (true, ASYNC_COPY_MODULE_SRC, "mem_read_addr_offset", "mem_r"),
        (false, direct.as_str(), "mem_r1", "mem_r_r"),
    ] {
        let mut state = async_mmap_state(fifo, "mem");
        for name in ["mem_offset", "mem_r", "mem_read_addr_tag_din"] {
            let copy = state.design.tasks.get_mut("copy").unwrap();
            let port = json!({"cat": "scalar", "name": name, "type": "int", "width": 32});
            copy.ports.push(from_value(port).unwrap());
            let top = state.design.tasks.get_mut("top").unwrap();
            let args = &mut top.tasks.get_mut("copy").unwrap()[0].args;
            let arg = json!({"cat": "scalar", "arg": {"width": 32, "value": 7}});
            args.insert(name.into(), from_value(arg).unwrap());
        }
        let inputs = format!(
            "input wire [31:0] mem_offset, {scalar}, mem_read_addr_tag_din, input wire ap_clk"
        );
        let rtl = rtl.replace("input wire ap_clk", &inputs);
        state
            .module_map
            .insert("copy".into(), parse_module(&rtl).into());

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
fn direct_async_mmap_has_one_bus_driver_even_with_a_residual_fifo_pin() {
    let mut state = async_mmap_state(false, "mem");
    let source = direct_copy_module_src("mem_offset, output wire mem_read_addr_s_write");
    state.module_map.remove("copy");
    state.attach_module("copy", parse_module(&source)).unwrap();

    check(
        rtl_file(&generate_manifest(&mut state), "top.v"),
        &[".m_axi_mem_ARADDR(m_axi_chan_0_ARADDR)"],
        &["async_mmap #(", ".m_axi_ARADDR(m_axi_chan_0_ARADDR)"],
    );
}

#[test]
fn test_generate_rtl_instantiates_async_mmap_bridge() {
    let mut state = async_mmap_state(false, "mem");
    // An unrelated output can precede the disabled write FIFO in the HLS
    // header. It must neither enable AXI writes nor get wired twice.
    let stream = "mem_write_data_s";
    let aux = "mem_write_data_aux";
    for name in ["top", "copy"] {
        let task = state.design.tasks.get_mut(name).unwrap();
        let mut memory = task.ports[0].clone();
        memory.name = aux.into();
        task.ports.push(memory);
        task.ports.push(
            serde_json::from_value(serde_json::json!({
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
    let rtl = ASYNC_COPY_MODULE_SRC.replace("input wire ap_clk", &format!(
        "output wire [32:0] {stream}_s_din, input wire {stream}_s_full_n, output wire {stream}_s_write,
         output wire [63:0] {aux}_read_addr_s_din, input wire {aux}_read_addr_s_full_n, output wire {aux}_read_addr_s_write,
         input wire ap_clk"
    ));
    state
        .module_map
        .insert("copy".into(), parse_module(&rtl).into());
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

#[test]
fn test_generate_rtl_gives_each_task_sharing_a_memory_its_own_async_mmap_bridge() {
    let top = task("top", "upper", |t| {
        t["ports"] =
            serde_json::json!([{"cat": "mmap", "name": "mem", "type": "Elem*", "width": 512}]);
        let arg = serde_json::json!({"args": {"mem": {"arg": "mem", "cat": "async_mmap"}}});
        t["tasks"] = serde_json::json!({"copy": [arg.clone(), arg]});
    });
    let copy = task("copy", "lower", |t| {
        t["ports"] = serde_json::json!([
            {"cat": "async_mmap", "name": "mem", "type": "Elem*", "width": 512}
        ]);
    });
    let prog = design("top", "xilinx-hls", &[("top", top), ("copy", copy)]);
    let manifest = run_manifest(
        prog,
        &[],
        &[
            ("top", &handshake_module_src("top")),
            ("copy", ASYNC_COPY_MODULE_SRC),
        ],
    );

    let top_v = rtl_file(&manifest, "top.v");
    assert_eq!(top_v.matches("async_mmap #(").count(), 2, "{top_v}");
    for bridge in ["mem_s0__m_axi", "mem_s1__m_axi"] {
        assert_eq!(top_v.matches(&format!(" {bridge} (")).count(), 1, "{top_v}");
    }
}

#[test]
fn test_generate_rtl_pipelines_only_enabled_async_mmap_channels() {
    let mut state = async_mmap_state(true, "mem");
    let manifest = generate_manifest(&mut state);

    let top_v = rtl_file(&manifest, "top.v");
    assert_eq!(top_v.matches("tapa_hs_pipeline #(").count(), 2, "{top_v}");
    check(
        top_v,
        &["__tapa_axi_chan_0_ar", "__tapa_axi_chan_0_r"],
        &[
            "__tapa_axi_chan_0_aw",
            "__tapa_axi_chan_0_w",
            "__tapa_axi_chan_0_b",
        ],
    );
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
    check(
        top_v,
        &[
            "assign m_axi_chan_0_ARLOCK = 1'b0",
            "assign m_axi_chan_0_ARCACHE = 4'b0011",
            "assign m_axi_chan_0_ARPROT = 3'b000",
            "assign m_axi_chan_0_ARQOS = 4'b0000",
            "assign m_axi_chan_0_AWCACHE = 4'b0011",
        ],
        &[],
    );
    // One driver for each optional address output, routed channel or not.
    for channel in ["AR", "AW"] {
        for signal in ["LOCK", "CACHE", "PROT", "QOS"] {
            let assign = format!("assign m_axi_chan_0_{channel}{signal} =");
            assert_eq!(top_v.matches(&assign).count(), 1, "{assign}\n{top_v}");
        }
    }

    // Rebinding private nets must reach both ends of the bridge and leave
    // the hierarchy names used by XDC intact.
    let source = handshake_module_src("top").replace(
        "endmodule",
        "wire __tapa_axi_chan_0_child_ARADDR; parameter __tapa_control_fabric_reset_n=1; endmodule",
    );
    state
        .module_map
        .insert("top".into(), parse_module(&source).into());
    check(
        rtl_file(&generate_manifest(&mut state), "top.v"),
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

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "integration test with many assertions"
)]
fn test_generate_rtl_top_instantiates_control_s_axi() {
    let top = task("top", "upper", |t| {
        t["ports"] = serde_json::json!([
            {"cat": "mmap", "name": "mem", "type": "float*", "width": 32},
            {"cat": "scalar", "name": "n", "type": "uint64_t", "width": 64}
        ]);
        t["tasks"] = serde_json::json!({
            "worker": [{
                "args": {"data": {"arg": "mem", "cat": "mmap"}, "n": {"arg": "n", "cat": "scalar"}}
            }]
        });
    });
    let worker = task("worker", "lower", |t| {
        t["ports"] = serde_json::json!([
            {"cat": "mmap", "name": "data", "type": "float*", "width": 32},
            {"cat": "scalar", "name": "n", "type": "uint64_t", "width": 64}
        ]);
    });
    let prog = design("top", "xilinx-hls", &[("top", top), ("worker", worker)]);

    let manifest = run_manifest(
        prog,
        &[],
        &[
            (
                "top",
                "module top #(\n\
                   parameter C_S_AXI_CONTROL_ADDR_WIDTH = 6,\n\
                   parameter C_S_AXI_CONTROL_DATA_WIDTH = 32\n\
                 ) (\n\
                   input wire ap_clk,\n\
                   input wire ap_rst_n,\n\
                   input wire s_axi_control_AWVALID,\n\
                   output wire s_axi_control_AWREADY,\n\
                   input wire [C_S_AXI_CONTROL_ADDR_WIDTH-1:0] s_axi_control_AWADDR,\n\
                   input wire s_axi_control_WVALID,\n\
                   output wire s_axi_control_WREADY,\n\
                   input wire [C_S_AXI_CONTROL_DATA_WIDTH-1:0] s_axi_control_WDATA,\n\
                   input wire [3:0] s_axi_control_WSTRB,\n\
                   input wire s_axi_control_ARVALID,\n\
                   output wire s_axi_control_ARREADY,\n\
                   input wire [C_S_AXI_CONTROL_ADDR_WIDTH-1:0] s_axi_control_ARADDR,\n\
                   output wire s_axi_control_RVALID,\n\
                   input wire s_axi_control_RREADY,\n\
                   output wire [C_S_AXI_CONTROL_DATA_WIDTH-1:0] s_axi_control_RDATA,\n\
                   output wire [1:0] s_axi_control_RRESP,\n\
                   output wire s_axi_control_BVALID,\n\
                   input wire s_axi_control_BREADY,\n\
                   output wire [1:0] s_axi_control_BRESP,\n\
                   output wire interrupt\n\
                 );\n\
                 wire ap_start;\n\
                 wire ap_done;\n\
                 wire ap_idle;\n\
                 wire ap_ready;\n\
                 wire [63:0] mem_offset;\n\
                 wire [63:0] n;\n\
                 reg [1:0] ap_CS_fsm;\n\
                 always @(posedge ap_clk) begin\n\
                   if (ap_CS_fsm == 2'd0) begin\n\
                   end else begin\n\
                   end\n\
                 end\n\
                 assign ap_done = ap_start;\n\
                 assign ap_ready = ap_start;\n\
                 assign ap_idle = 1'b1;\n\
                 endmodule",
            ),
            (
                "worker",
                "module worker(\n\
                   input wire ap_clk,\n\
                   input wire ap_rst_n,\n\
                   input wire ap_start,\n\
                   output wire ap_done,\n\
                   output wire ap_idle,\n\
                   output wire ap_ready,\n\
                   input wire [63:0] data_offset,\n\
                   input wire [63:0] n\n\
                 );\n\
                 endmodule",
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
    let top = task("top", "upper", |t| {
        t["ports"] = serde_json::json!([
            {
                "cat": "mmap",
                "name": "mem",
                "type": "float*",
                "width": 32,
                "chan_count": 2,
                "chan_size": 1024
            }
        ]);
        t["tasks"] =
            serde_json::json!({"worker": [{"args": {"data": {"arg": "mem", "cat": "mmap"}}}]});
    });
    let worker = task("worker", "lower", |t| {
        t["ports"] =
            serde_json::json!([{"cat": "mmap", "name": "data", "type": "float*", "width": 32}]);
    });
    let prog = design("top", "xilinx-hls", &[("top", top), ("worker", worker)]);

    let manifest = run_manifest(
        prog,
        &["worker"],
        &[(
            "top",
            "module top #(\n\
                   parameter C_S_AXI_CONTROL_ADDR_WIDTH = 6,\n\
                   parameter C_S_AXI_CONTROL_DATA_WIDTH = 32\n\
                 ) (\n\
                   input wire ap_clk,\n\
                   input wire ap_rst_n,\n\
                   input wire s_axi_control_AWVALID,\n\
                   output wire s_axi_control_AWREADY,\n\
                   input wire [C_S_AXI_CONTROL_ADDR_WIDTH-1:0] s_axi_control_AWADDR,\n\
                   input wire s_axi_control_WVALID,\n\
                   output wire s_axi_control_WREADY,\n\
                   input wire [C_S_AXI_CONTROL_DATA_WIDTH-1:0] s_axi_control_WDATA,\n\
                   input wire [3:0] s_axi_control_WSTRB,\n\
                   input wire s_axi_control_ARVALID,\n\
                   output wire s_axi_control_ARREADY,\n\
                   input wire [C_S_AXI_CONTROL_ADDR_WIDTH-1:0] s_axi_control_ARADDR,\n\
                   output wire s_axi_control_RVALID,\n\
                   input wire s_axi_control_RREADY,\n\
                   output wire [C_S_AXI_CONTROL_DATA_WIDTH-1:0] s_axi_control_RDATA,\n\
                   output wire [1:0] s_axi_control_RRESP,\n\
                   output wire s_axi_control_BVALID,\n\
                   input wire s_axi_control_BREADY,\n\
                   output wire [1:0] s_axi_control_BRESP,\n\
                   output wire interrupt\n\
                 );\n\
                 wire ap_start;\n\
                 wire ap_done;\n\
                 wire ap_idle;\n\
                 wire ap_ready;\n\
                 wire [63:0] mem_0_offset;\n\
                 wire [63:0] mem_1_offset;\n\
                 endmodule",
        )],
    );

    let top_v = rtl_file(&manifest, "top.v");
    check(
        top_v,
        &[".mem_0_offset(mem_0_offset)", ".mem_1_offset(mem_1_offset)"],
        &[".mem_offset(mem_offset)"],
    );
}
