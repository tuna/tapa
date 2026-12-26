//! Typed graph inputs for compiler, planner and cosimulation tests.

use std::collections::BTreeMap;
use tapa_ir::{ArgCategory, Port, SynthTarget, Target, Task, TaskGraph, TaskLevel};

pub fn graph<'a>(
    top: &str,
    target: Target,
    tasks: impl IntoIterator<Item = (&'a str, Task)>,
) -> TaskGraph {
    TaskGraph {
        schema_version: tapa_ir::graph::SCHEMA_VERSION,
        top: top.into(),
        target,
        tasks: tasks
            .into_iter()
            .map(|(name, task)| (name.into(), task))
            .collect(),
        cflags: Vec::new(),
    }
}

/// A lower-level HLS task with only `{name}.cpp` as its source and no
/// ports or children. Call sites override fields with struct-update
/// syntax.
pub fn task(name: &str) -> Task {
    Task {
        level: TaskLevel::Lower,
        srcs: vec![format!("{name}.cpp")],
        include_dirs: Vec::new(),
        defines: Vec::new(),
        pl_kernel_defines: Vec::new(),
        ports: Vec::new(),
        tasks: BTreeMap::new(),
        fifos: BTreeMap::new(),
        readable_name: String::new(),
        aie_entry: None,
        aie_location: Vec::new(),
        aie_stack_bytes: None,
        synth: SynthTarget::Hls,
        self_area: None,
        total_area: None,
        clock_period: None,
    }
}

/// A port without stream, AIE or mmap metadata. Only the identity
/// fields vary across the test fixtures.
pub fn port(name: &str, cat: ArgCategory, ctype: &str, width: u32) -> Port {
    Port {
        cat,
        name: name.to_owned(),
        ctype: ctype.to_owned(),
        width,
        chan_count: None,
        chan_size: None,
        frame: None,
        aie_plio: None,
        stream_depth: None,
        mmap_addr_width: None,
        aie_movers: None,
        ring: None,
    }
}
