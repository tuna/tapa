use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use frt_cosim::metadata::{self, ArgKind, Mode, StreamDir, StreamProtocol};
use tapa_ir::port::{ArgCategory, Port};
use tapa_ir::{SynthTarget, Target, Task, TaskGraph, TaskLevel};

const KERNEL_XML: &str = r#"<?xml version="1.0"?>
<root>
  <kernel name="vadd">
    <args>
      <arg name="a" addressQualifier="1" id="0" port="m_axi_a" dataWidth="512" addrWidth="64"/>
      <arg name="n" addressQualifier="0" id="1" width="32"/>
      <arg name="s" addressQualifier="4" id="2" port="s_axis_s" dataWidth="32" depth="16"/>
    </args>
  </kernel>
</root>"#;

fn write_archive(path: &Path, entries: &[(&str, &str)]) {
    use std::io::Write as _;

    let mut archive = zip::ZipWriter::new(std::fs::File::create(path).expect("create archive"));
    let options = zip::write::SimpleFileOptions::default();
    for &(name, contents) in entries {
        archive.start_file(name, options).expect("start entry");
        archive.write_all(contents.as_bytes()).expect("write entry");
    }
    archive.finish().expect("finish archive");
}

#[test]
fn parse_vitis_kernel_xml() {
    let spec = metadata::xo::parse_kernel_xml(KERNEL_XML).expect("parse");
    assert_eq!(spec.top_name, "vadd");
    assert_eq!(spec.mode, Mode::Vitis);
    assert_eq!(spec.args.len(), 3);
    assert!(matches!(spec.args[0].kind, ArgKind::Mmap { .. }));
    assert!(matches!(spec.args[1].kind, ArgKind::Scalar { .. }));
    assert!(matches!(
        spec.args[2].kind,
        ArgKind::Stream {
            protocol: StreamProtocol::Axis,
            ..
        }
    ));
}

/// Stream queues modulo their indices by the depth, so a depth of zero
/// (or one that silently fell back from garbage) is a guaranteed panic
/// later; the parser must reject it up front.
#[test]
fn unusable_stream_depth_is_a_parse_error() {
    for depth in ["0", "bogus"] {
        let xml = format!(
            r#"<?xml version="1.0"?>
<root>
  <kernel name="vadd">
    <args>
      <arg name="s" addressQualifier="4" id="0" port="s_axis_s" dataWidth="32" depth="{depth}"/>
    </args>
  </kernel>
</root>"#
        );
        let result = metadata::xo::parse_kernel_xml(&xml);
        assert!(result.is_err(), "depth={depth:?} must be rejected");
    }
}

/// A task graph shaped like the one `tapa pack` puts in the archive's
/// `tapa.json`: `cat`-tagged ports on the top task, with plural categories
/// fanning out per channel.
fn task_graph(ports: Vec<Port>) -> TaskGraph {
    let mut tasks = BTreeMap::new();
    tasks.insert(
        "vadd".to_owned(),
        Task {
            level: TaskLevel::Lower,
            srcs: vec!["vadd.cpp".to_owned()],
            include_dirs: Vec::new(),
            defines: Vec::new(),
            pl_kernel_defines: Vec::new(),
            readable_name: "vadd".to_owned(),
            aie_entry: None,
            aie_location: Vec::new(),
            aie_stack_bytes: None,
            synth: SynthTarget::Hls,
            ports,
            tasks: BTreeMap::new(),
            fifos: BTreeMap::new(),
            clock_period: None,
            self_area: None,
            total_area: None,
        },
    );
    TaskGraph {
        schema_version: tapa_ir::graph::SCHEMA_VERSION,
        top: "vadd".to_owned(),
        target: Target::XilinxHls,
        cflags: vec![],
        tasks,
    }
}

fn port(name: &str, cat: ArgCategory, width: u32, chan_count: Option<u32>) -> Port {
    Port {
        cat,
        name: name.to_owned(),
        ctype: "int".to_owned(),
        width,
        chan_count,
        chan_size: None,
        frame: None,
        aie_plio: None,
        stream_depth: matches!(
            cat,
            ArgCategory::Istream
                | ArgCategory::Ostream
                | ArgCategory::Istreams
                | ArgCategory::Ostreams
        )
        .then_some(16),
        mmap_addr_width: matches!(cat, ArgCategory::Mmap | ArgCategory::AsyncMmap).then_some(64),
        aie_movers: None,
        ring: None,
    }
}

#[test]
fn project_hls_task_graph() {
    let graph = task_graph(vec![
        port("a", ArgCategory::Mmap, 32, None),
        port("s", ArgCategory::Istream, 32, None),
        port("out", ArgCategory::Ostreams, 32, Some(2)),
    ]);
    let spec = metadata::zip_pkg::spec_from_task_graph(&graph).expect("project");
    assert_eq!(spec.top_name, "vadd");
    assert_eq!(spec.mode, Mode::Hls);
    assert_eq!(spec.args[0].name, "a");
    assert_eq!(spec.args[1].name, "s_s");
    assert_eq!(spec.args[2].name, "out_0");
    assert_eq!(spec.args[3].name, "out_1");
    assert!(matches!(
        &spec.args[1].kind,
        ArgKind::Stream {
            dir: StreamDir::In,
            protocol: StreamProtocol::ApFifo,
            ..
        }
    ));
}

/// HLS 2025.2 renames a leaf pointer and its bus together. In an upper
/// task the same argument instead contributes a scalar address alongside
/// a fixed AXI master. Both packages use the same host buffer.
#[test]
fn hls_memory_signals_follow_the_top_task_level() {
    use frt_cosim::tb::verilator::VerilatorTbGenerator;

    let mut graph = task_graph(vec![
        port("mem", ArgCategory::Scalar, 32, None),
        port("mem_offset", ArgCategory::Scalar, 32, None),
        port("MEM", ArgCategory::Mmap, 32, None),
    ]);
    let bases = HashMap::from([("MEM".to_owned(), 0x1234)]);
    for (level, bus, pins, address) in [
        (TaskLevel::Lower, "m_axi_MEM_r", "MEM_r_r", "MEM_r_r"),
        // Both direct spellings on a renamed master still use fixture order.
        (
            TaskLevel::Lower,
            "m_axi_MEM_r",
            "MEM_r_r, MEM_r_offset",
            "MEM_r_offset",
        ),
        (
            TaskLevel::Upper,
            "m_axi_MEM",
            "MEM_offset_r",
            "MEM_offset_r",
        ),
    ] {
        graph.tasks.get_mut("vadd").unwrap().level = level;
        let mut spec = metadata::zip_pkg::spec_from_task_graph(&graph).unwrap();
        let rtl = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(rtl.path(), format!(
            "module vadd(); output [63:0] {bus}_ARADDR; input [31:0] mem, mem_offset; input [63:0] {pins}; endmodule"
        )).unwrap();
        spec.verilog_files.push(rtl.path().to_owned());
        let tb = VerilatorTbGenerator::new(&spec, &bases, &HashMap::new())
            .render_tb()
            .unwrap();
        assert!(tb.contains(&format!("dut->{bus}_ARADDR")));
        assert!(tb.contains(&format!("dut->{address} = 0x0000000000001234ULL;")));
        assert!(tb.contains(r#"mem_MEM.attach("MEM")"#));
    }
}

/// Argument ids are the kernel ABI the simulator binds against: they must be
/// a dense sequence in port declaration order, with plural categories
/// consuming one id per channel.
#[test]
fn arg_ids_are_dense_and_in_declaration_order() {
    let graph = task_graph(vec![
        port("a", ArgCategory::Mmap, 32, None),
        port("s", ArgCategory::Istream, 32, None),
        port("out", ArgCategory::Ostreams, 32, Some(2)),
        port("n", ArgCategory::Scalar, 32, None),
    ]);
    let spec = metadata::zip_pkg::spec_from_task_graph(&graph).expect("project");
    let ids: Vec<u32> = spec.args.iter().map(|a| a.id).collect();
    assert_eq!(ids, vec![0, 1, 2, 3, 4], "ids must be dense and ordered");
    assert_eq!(spec.args[4].name, "n", "the scalar keeps its own name");
}

/// Every packed port must carry the cosim metadata that determines its
/// kernel argument shape. Silently substituting defaults would bind an old
/// archive against an interface its metadata does not describe.
#[test]
fn missing_cosim_port_metadata_is_an_archive_error() {
    for (mut port, field) in [
        (port("a", ArgCategory::Mmap, 512, None), "mmap_addr_width"),
        (port("s", ArgCategory::Istream, 32, None), "stream_depth"),
    ] {
        port.stream_depth = None;
        port.mmap_addr_width = None;
        let graph = task_graph(vec![port]);
        let err = metadata::zip_pkg::spec_from_task_graph(&graph)
            .expect_err("unstamped archive must be rejected");
        assert!(err.to_string().contains(field), "got {err}");
        assert!(
            err.to_string()
                .contains("archive predates cosim port metadata; re-run `tapa pack`"),
            "got {err}"
        );
    }
}

/// A fan-out (`hmap` / plural streams) carries the port's stamped metadata
/// to every channel it spawns.
#[test]
fn stamped_metadata_propagates_across_fanout() {
    let mut hmap = port("mat_a", ArgCategory::Mmap, 512, Some(2));
    hmap.mmap_addr_width = Some(48);
    let mut streams = port("q", ArgCategory::Ostreams, 32, Some(2));
    streams.stream_depth = Some(4);
    let graph = task_graph(vec![
        hmap,
        port("vec_x", ArgCategory::Mmap, 512, None),
        streams,
        port("plain", ArgCategory::Istream, 32, None),
    ]);
    let spec = metadata::zip_pkg::spec_from_task_graph(&graph).expect("project");
    let kinds: Vec<&ArgKind> = spec.args.iter().map(|a| &a.kind).collect();
    assert_eq!(
        kinds,
        vec![
            &ArgKind::Mmap {
                data_width: 512,
                addr_width: 48,
            },
            &ArgKind::Mmap {
                data_width: 512,
                addr_width: 48,
            },
            &ArgKind::Mmap {
                data_width: 512,
                addr_width: 64,
            },
            &ArgKind::Stream {
                width: 32,
                depth: 4,
                dir: StreamDir::Out,
                protocol: StreamProtocol::ApFifo,
            },
            &ArgKind::Stream {
                width: 32,
                depth: 4,
                dir: StreamDir::Out,
                protocol: StreamProtocol::ApFifo,
            },
            &ArgKind::Stream {
                width: 32,
                depth: 16,
                dir: StreamDir::In,
                protocol: StreamProtocol::ApFifo,
            },
        ],
        "every fan-out channel inherits its port's stamped value",
    );
}

/// The stamped values travel through the archive schema, not just hand-built
/// `Port`s: a `tapa.json` fragment carrying the fields projects them.
#[test]
fn stamped_metadata_survives_the_archive_json_round_trip() {
    let json = r#"{
        "top": "K", "target": "xilinx-hls",
        "tasks": {"K": {"level": "lower", "srcs": ["K.cpp"], "include_dirs": [], "defines": [], "synth": "hls",
            "readable_name": "K",
            "ports": [
                {"cat": "mmap", "name": "a", "type": "int*", "width": 512,
                 "mmap_addr_width": 64},
                {"cat": "istream", "name": "s", "type": "int", "width": 32,
                 "stream_depth": 16}
            ]}}
    }"#;
    let graph: TaskGraph = serde_json::from_str(json).expect("parse task graph");
    let spec = metadata::zip_pkg::spec_from_task_graph(&graph).expect("project");
    assert_eq!(
        spec.args[0].kind,
        ArgKind::Mmap {
            data_width: 512,
            addr_width: 64,
        },
    );
    assert_eq!(
        spec.args[1].kind,
        ArgKind::Stream {
            width: 32,
            depth: 16,
            dir: StreamDir::In,
            protocol: StreamProtocol::ApFifo,
        },
    );
}

/// `async_mmap` binds exactly like `mmap`.
#[test]
fn async_mmap_binds_as_an_mmap() {
    let graph = task_graph(vec![port("a", ArgCategory::AsyncMmap, 32, None)]);
    let spec = metadata::zip_pkg::spec_from_task_graph(&graph).expect("async_mmap projects");
    assert!(matches!(spec.args[0].kind, ArgKind::Mmap { .. }));
}

/// An `hmap<T, N, S>` is a single host buffer that the host splits into `N`
/// kernel `m_axi` arguments (`{name}_{i}`), matching the `kernel.xml` ports
/// `tapa pack` projects and the crossbar masters `tapa-codegen` emits. The
/// frontend sets `chan_count` for `hmap` and nothing else, so it -- not the
/// category, which normalizes to `mmap` on the wire -- is what marks the
/// fan-out. Binding one argument would bind the wrong ports and silently
/// shift every later argument's id.
#[test]
fn hmap_port_fans_out_one_arg_per_channel() {
    let graph = task_graph(vec![
        port("mat_a", ArgCategory::Mmap, 512, Some(2)),
        port("vec_x", ArgCategory::Mmap, 512, None),
        port("n", ArgCategory::Scalar, 32, None),
    ]);
    let spec = metadata::zip_pkg::spec_from_task_graph(&graph).expect("project");
    let names: Vec<&str> = spec.args.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(
        names,
        vec!["mat_a_0", "mat_a_1", "vec_x", "n"],
        "each hmap channel binds its own m_axi arg; a plain mmap keeps its name",
    );
    let ids: Vec<u32> = spec.args.iter().map(|a| a.id).collect();
    assert_eq!(ids, vec![0, 1, 2, 3], "ids stay dense across the fan-out");
    for arg in &spec.args[..2] {
        assert_eq!(
            arg.kind,
            ArgKind::Mmap {
                data_width: 512,
                addr_width: 64,
            },
            "every channel carries the port's own width",
        );
    }
}

/// `chan_count = Some(1)` is still an hmap -- it gets the crossbar in
/// `tapa-codegen` and an indexed `kernel.xml` port -- so it binds `mat_a_0`,
/// not `mat_a`.
#[test]
fn single_channel_hmap_still_binds_an_indexed_arg() {
    let graph = task_graph(vec![port("mat_a", ArgCategory::Mmap, 512, Some(1))]);
    let spec = metadata::zip_pkg::spec_from_task_graph(&graph).expect("project");
    assert_eq!(spec.args.len(), 1);
    assert_eq!(spec.args[0].name, "mat_a_0");
}

/// The category is normalized to `"mmap"` when the archive is written --
/// hmap-ness travels via `chan_count`/`chan_size`, not the wire category --
/// so the fan-out has to survive a real archive-JSON round trip through the
/// schema, not just a hand-built `Port`.
#[test]
fn hmap_fans_out_when_read_from_archive_json() {
    let json = r#"{
        "top": "Gemv", "target": "xilinx-hls",
        "tasks": {"Gemv": {"level": "lower", "srcs": ["Gemv.cpp"], "include_dirs": [], "defines": [], "synth": "hls",
            "readable_name": "Gemv",
            "ports": [
                {"cat": "mmap", "name": "mat_a", "type": "int*", "width": 512,
                 "chan_count": 2, "chan_size": 131072, "mmap_addr_width": 64},
                {"cat": "mmap", "name": "vec_x", "type": "int*", "width": 512,
                 "mmap_addr_width": 64}
            ]}}
    }"#;
    let graph: TaskGraph = serde_json::from_str(json).expect("parse task graph");
    let spec = metadata::zip_pkg::spec_from_task_graph(&graph).expect("project");
    let names: Vec<&str> = spec.args.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, vec!["mat_a_0", "mat_a_1", "vec_x"]);
}

/// The literal `"hmap"` category is a frontend concept only: it never reaches
/// the archive schema, and `tapa-ir` must keep rejecting it loudly rather
/// than silently binding it as a plain mmap.
#[test]
fn hmap_category_is_rejected_by_the_schema() {
    let json = r#"{
        "top": "Gemv", "target": "xilinx-hls",
        "tasks": {"Gemv": {"level": "lower", "srcs": ["Gemv.cpp"], "include_dirs": [], "defines": [], "synth": "hls",
            "readable_name": "Gemv",
            "ports": [
                {"cat": "hmap", "name": "mat_a", "type": "int*", "width": 512,
                 "chan_count": 2, "chan_size": 131072}
            ]}}
    }"#;
    let err = serde_json::from_str::<TaskGraph>(json)
        .expect_err("the hmap wire category must be rejected");
    assert!(
        err.to_string().contains("unknown port category `hmap`"),
        "error must name the rejected category; got {err}",
    );
}

/// `tapa-codegen` rejects a zero-channel hmap; fanning out to nothing here
/// would drop the port and shift every later id, which is the exact failure
/// the fan-out exists to prevent.
#[test]
fn zero_channel_hmap_is_rejected() {
    let graph = task_graph(vec![port("mat_a", ArgCategory::Mmap, 512, Some(0))]);
    let err = metadata::zip_pkg::spec_from_task_graph(&graph)
        .expect_err("a zero-channel hmap must be rejected");
    assert!(
        err.to_string().contains("mat_a"),
        "error must name the offending argument; got {err}",
    );
}

/// A top-level `mmaps<T, N>` is expanded by the frontend into N ports named
/// `chan[0]`, `chan[1]`, ... -- but the generated RTL, the `kernel.xml` args
/// and the `_offset` registers all spell them `chan_0`. These names are what
/// the testbench binds  by (`register_offset`, `detect_axi_port_width`,
/// the shm buffer), so a bracketed name matches nothing. Exercised by
/// `tests/apps/bandwidth`.
#[test]
fn expanded_mmaps_channels_use_rtl_names() {
    let graph = task_graph(vec![
        port("chan[0]", ArgCategory::Mmap, 512, None),
        port("chan[1]", ArgCategory::Mmap, 512, None),
        port("n", ArgCategory::Scalar, 64, None),
    ]);
    let spec = metadata::zip_pkg::spec_from_task_graph(&graph).expect("project");
    let names: Vec<&str> = spec.args.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(
        names,
        vec!["chan_0", "chan_1", "n"],
        "mmaps channels bind by their RTL names, not the schema's brackets",
    );
}

/// The bracket collapsing applies to every category that can carry an
/// expanded name, not just mmaps -- a stream array's channel suffix is
/// appended to the *sanitized* base.
#[test]
fn expanded_stream_channels_use_rtl_names() {
    let graph = task_graph(vec![
        port("s[0]", ArgCategory::Istream, 32, None),
        port("q[1]", ArgCategory::Ostreams, 32, Some(2)),
    ]);
    let spec = metadata::zip_pkg::spec_from_task_graph(&graph).expect("project");
    let names: Vec<&str> = spec.args.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, vec!["s_0_s", "q_1_0", "q_1_1"]);
}

#[test]
fn stream_arrays_keep_queue_names_and_bind_distinct_peek_groups() {
    use frt_cosim::tb::xsim::{XsimOptions, XsimTbGenerator};
    use std::fmt::Write;
    use SynthTarget::{Hls, Ignore};
    for (target, order, [first, second, peek]) in [
        (Ignore, ["q", "q_peek"], ["q_0_s", "q_peek_0_s", "q_peek_0"]),
        (Hls, ["q", "q_peek"], ["q_0", "q_peek_0_r", "q_peek_0"]),
        (Hls, ["q_peek", "q"], ["q_0", "q_peek_0", "q_peek_0_r"]),
    ] {
        let mut graph = task_graph(vec![
            port(order[0], ArgCategory::Istreams, 32, Some(2)),
            port(order[1], ArgCategory::Istreams, 32, Some(2)),
            port("row", ArgCategory::Istreams, 32, Some(1)),
            port("row_0", ArgCategory::Istream, 32, None),
            port("tail", ArgCategory::Ostreams, 32, Some(1)),
        ]);
        graph.tasks.get_mut("vadd").unwrap().synth = target;
        let mut spec = metadata::zip_pkg::spec_from_task_graph(&graph).unwrap();
        assert_eq!(
            spec.args[0].port.as_deref(),
            (target == Ignore).then_some(first)
        );
        let rtl = tempfile::NamedTempFile::new().unwrap();
        let mut src = String::from(
            "module vadd(); output [32:0] tail_s_din; output tail_s_write; input tail_s_full_n;\n",
        );
        let channels = [first, second, peek]
            .into_iter()
            .flat_map(|base| [base.to_owned(), base.replace("_0", "_1")]);
        for pin in channels.chain(["row_s", "row_peek", "row_0_s", "row_0_peek"].map(str::to_owned))
        {
            writeln!(
                src,
                "input [32:0] {pin}_dout; input {pin}_empty_n; output {pin}_read;"
            )
            .unwrap();
        }
        src.push_str("endmodule");
        std::fs::write(rtl.path(), src).unwrap();
        spec.verilog_files.push(rtl.path().to_owned());
        let tb = XsimTbGenerator::new(
            &spec,
            Path::new("unused"),
            &HashMap::new(),
            &HashMap::new(),
            "xc7a100tcsg324-1",
            XsimOptions::default(),
        )
        .render_tb()
        .unwrap();
        assert!(tb.contains(&format!(".{first}_read(stream_read_q_0)")));
        assert!(tb.contains(&format!(".{peek}_empty_n(stream_in_have_q_0)")));
        assert!(tb.contains(&format!(".{second}_empty_n(stream_in_have_q_peek_0)")));
        assert_eq!(tb.matches(".q_peek_0_dout(").count(), 1);
        assert!(tb.contains(".row_peek_empty_n(stream_in_have_row_0)"));
        assert!(tb.contains(".row_0_peek_empty_n(stream_in_have_row_0_s)"));
        assert!(tb.contains(".tail_s_write(stream_out_write_tail_0)"));
    }
}

#[test]
fn missing_top_task_is_rejected() {
    let mut graph = task_graph(vec![]);
    graph.top = "nonexistent".to_owned();
    let err =
        metadata::zip_pkg::spec_from_task_graph(&graph).expect_err("missing top must be rejected");
    assert!(
        err.to_string().contains("nonexistent"),
        "error must name the missing top task; got {err}",
    );
}

#[test]
fn slash_zip_dispatches_to_the_xo_loader_by_content() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("vadd.zip");
    let mut state = tapa_ir::WorkState::new(task_graph(vec![]));
    state.flow.part_num = Some("xcv80-lsva4737-2MHP-e-S".to_owned());
    let state_json = serde_json::to_string(&state).expect("state JSON");
    write_archive(
        &path,
        &[
            ("kernel.xml", KERNEL_XML),
            ("tapa.json", &state_json),
            ("impl/ip/hdl/vadd.v", "module vadd; endmodule\n"),
            ("impl/ip/kernel.xml", "<kernel name=\"inner\"/>"),
            ("impl/ip/tapa.json", "{}"),
        ],
    );

    let (spec, extracted) = metadata::load_spec(&path).expect("load SLASH package");
    assert_eq!(spec.mode, Mode::Vitis);
    assert_eq!(spec.top_name, "vadd");
    assert_eq!(spec.args.len(), 3);
    assert_eq!(spec.part_num.as_deref(), Some("xcv80-lsva4737-2MHP-e-S"));
    assert_eq!(spec.verilog_files.len(), 1);
    assert!(spec.verilog_files[0].starts_with(extracted.path()));
}

#[test]
fn only_root_kernel_xml_selects_the_xo_loader() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("vadd.zip");
    let mut state = tapa_ir::WorkState::new(task_graph(vec![]));
    state.flow.part_num = Some("part".to_owned());
    let state_json = serde_json::to_string(&state).expect("state JSON");
    write_archive(
        &path,
        &[
            ("mykernel.xml", KERNEL_XML),
            ("rtl/vendor/kernel.xml", KERNEL_XML),
            ("tapa.json", &state_json),
            ("rtl/vendor/tapa.json", "{}"),
        ],
    );

    let (spec, _) = metadata::load_spec(&path).expect("load HLS package");
    assert_eq!(spec.mode, Mode::Hls);

    // Vivado can nest the kernel metadata inside its XO.
    let xo = path.with_extension("xo");
    write_archive(
        &xo,
        &[("ip/kernel.xml", KERNEL_XML), ("ip/tapa.json", &state_json)],
    );
    let (spec, _) = metadata::load_spec(&xo).expect("load nested XO metadata");
    assert_eq!(spec.mode, Mode::Vitis);
    assert_eq!(spec.top_name, "vadd");
    assert_eq!(spec.part_num, state.flow.part_num);
}

#[test]
fn similarly_named_tapa_json_is_not_accepted_as_state() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("vadd.zip");
    let state = tapa_ir::WorkState::new(task_graph(vec![]));
    let state_json = serde_json::to_string(&state).expect("state JSON");
    write_archive(&path, &[("nottapa.json", &state_json)]);

    let error = metadata::load_spec(&path).expect_err("package has no tapa.json");
    assert!(
        error.to_string().contains("no tapa.json"),
        "unexpected error: {error}"
    );
}

/// A helper can have the same argument names as the top. XML without
/// offsets would silently program the wrong registers if that helper won.
#[test]
fn control_registers_follow_the_simulated_module() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vadd.xo");
    let load = |top: &str, other: &str| {
        write_archive(
            &path,
            &[
                ("kernel.xml", KERNEL_XML),
                ("top.v", top),
                (
                    "s_axi_control.v",
                    "module Actual;\nlocalparam ADDR_N_0 = 8'h10;\nendmodule",
                ),
                (
                    other,
                    "module Helper;\nlocalparam ADDR_N_0 = 8'h20;\nendmodule",
                ),
            ],
        );
        metadata::load_spec(&path).map(|(spec, _)| spec.scalar_register_map["n"])
    };
    let top = "module Child; Helper h(); endmodule
             module vadd; /* Helper h(); */ Actual #(.W(8)) u(); endmodule";
    assert_eq!(load(top, "vadd_control_s_axi.v").unwrap(), 0x10);
    assert_eq!(load("", "vadd_control_s_axi.v").unwrap(), 0x20);
    let error = load("", "child_control_s_axi.v").unwrap_err();
    assert!(error
        .to_string()
        .contains("ambiguous control register maps"));
}

/// HLS emits distinct registers even when folding case would bind two
/// scalars to one address. A stream reserves its name without occupying
/// a register, so the memory address must also skip its spelling.
#[test]
fn renamed_control_registers_bind_before_checking_xml_offsets() {
    use frt_cosim::tb::verilator::VerilatorTbGenerator;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("Top.xo");
    let load = |offset: &str, extra: &str| {
        let xml = format!(
            r#"<root><kernel name="Top"><args>
  <arg name="a" addressQualifier="0" id="0" width="32"/>
  <arg name="mem_offset_tapa" addressQualifier="4" id="1" port="s_axis_s" dataWidth="32" depth="16"/>
  <arg name="A" addressQualifier="0" id="2" width="32" {offset}/>
  <arg name="A_r" addressQualifier="0" id="3" width="32"/>
  <arg name="mem" addressQualifier="1" id="4" port="m_axi_mem" dataWidth="32" offset="0x28"/>
  <arg name="mem_offset" addressQualifier="0" id="5" width="32" offset="0x34"/>
</args></kernel></root>"#
        );
        let slave = format!(
            "localparam
            ADDR_A_DATA_0     = 6'h10,
            ADDR_A_R1_DATA_0  = 6'h18,
            ADDR_A_R_R_DATA_0 = 6'h20,
            ADDR_MEM_OFFSET_TAPA_TAPA_DATA_0 = 6'h28,
            ADDR_MEM_OFFSET_DATA_0 = 6'h34;
            {extra}"
        );
        write_archive(
            &path,
            &[("kernel.xml", &xml), ("Top_control_s_axi.v", &slave)],
        );
        metadata::load_spec(&path)
    };
    let (spec, _files) = load("", "").unwrap();
    let values = HashMap::from([(0, vec![1]), (2, vec![2]), (3, vec![3]), (5, vec![5])]);
    let addresses = HashMap::from([("mem".into(), 0x1234)]);
    let tb = VerilatorTbGenerator::new(&spec, &addresses, &values)
        .render_tb()
        .unwrap();
    assert!(tb.contains("ctrl_write(0x10, 0x00000001);"));
    assert!(tb.contains("ctrl_write(0x18, 0x00000002);"));
    assert!(tb.contains("ctrl_write(0x20, 0x00000003);"));
    assert!(tb.contains("ctrl_write(0x28, 0x00001234);"));
    assert!(tb.contains("ctrl_write(0x34, 0x00000005);"));

    // An extra register precludes inferring names in order. The stale
    // first comment must not override the decoded low-word address.
    let extra = "localparam ADDR_AUX_DATA_0 = 6'h3c;
        // 0x20 : Data signal of a_r1
        // 0x18 : Data signal of A_r1
        // 0x20 : Data signal of A_r_r";
    load(r#"offset="0x18""#, extra).unwrap();
    let err = load(r#"offset="0x10""#, extra).unwrap_err();
    assert!(err.to_string().contains("slave decodes it at 0x18"));
}

/// XRT writes an argument at its `kernel.xml` offset and the testbench where
/// the control slave decodes it, so a package whose two disagree must not
/// pass cosimulation. The slave is HLS's for an mmap, a `tapa::u<80>` (three
/// data words) and an `int`; the bad `kernel.xml` gives the `tapa::u<80>`
/// four words, as TAPA once did, which puts the `int` one word too far.
/// The mmap's address and scalar have separate registers even when their
/// kernel argument names coincide, as for an array lane and a scalar.
#[test]
fn kernel_xml_offsets_must_match_the_control_slave() {
    const SLAVE: &str = "localparam\n    ADDR_A_OFFSET_DATA_0 = 6'h10,\n    \
                         ADDR_A_DATA_0 = 6'h1c,\n    ADDR_B_DATA_0 = 6'h2c;\n";
    let dir = tempfile::tempdir().expect("tempdir");
    let package = |b_offset: &str| {
        let path = dir.path().join(format!("Top-{b_offset}.xo"));
        let xml = format!(
            r#"<?xml version="1.0"?>
<root>
  <kernel name="Top">
    <args>
      <arg name="a" addressQualifier="1" id="0" port="m_axi_a" size="0x8" offset="0x10" hostSize="0x8" type="uint64_t*"/>
      <arg name="a" addressQualifier="0" id="1" port="s_axi_control" size="0xc" offset="0x1c" hostSize="0x10" type="tapa::u&lt;80&gt;"/>
      <arg name="b" addressQualifier="0" id="2" port="s_axi_control" size="0x4" offset="{b_offset}" hostSize="0x4" type="int"/>
    </args>
  </kernel>
</root>"#
        );
        write_archive(
            &path,
            &[
                ("kernel.xml", &xml),
                ("ip/hdl/verilog/Top_control_s_axi.v", SLAVE),
            ],
        );
        path
    };

    metadata::load_spec(&package("0x2c")).expect("offsets agree");
    let error = metadata::load_spec(&package("0x30"))
        .expect_err("a kernel.xml offset the slave does not decode must be rejected");
    let message = error.to_string();
    for part in ["\"b\"", "0x30", "0x2c"] {
        assert!(message.contains(part), "{part} missing from: {message}");
    }
}
