//! Stage HLS fixtures and inspect the same immutable render as the CLI.

use tapa_codegen::rtl_state::TopologyWithRtl;
use tapa_codegen::{render_rtl, ArtifactManifest};
use tapa_ir::{Design, FloorplanResult, SynthTarget};

use super::{module_src, parse_module, rtl::RtlAssertions};

/// Generate a fixture directly, or use [`with_stubs`] to adjust it first.
pub fn run_manifest(design: Design, modules: &[&str]) -> ArtifactManifest {
    generate_manifest(&with_stubs(design, modules))
}

/// Supply clock/reset-only headers for the remaining HLS tasks.
pub fn with_stubs(design: Design, modules: &[&str]) -> TopologyWithRtl {
    let mut state = prepare(design, modules);
    for (name, task) in &state.design.tasks {
        if task.synth == SynthTarget::Hls && !state.module_map.contains_key(name) {
            let stub = parse_module(&module_src(name, &[]));
            state.module_map.insert(name.clone(), stub.into());
        }
    }
    state
}

/// Attach only the supplied sources, including for partial-header tests.
pub fn prepare(design: Design, modules: &[&str]) -> TopologyWithRtl {
    let mut state = TopologyWithRtl::from(design);
    for source in modules {
        state.attach_module(parse_module(source)).unwrap();
    }
    state
}

pub fn flattened(mut state: TopologyWithRtl) -> TopologyWithRtl {
    state.flat_projection = Some(tapa_ir::transforms::flatten_with_origins(&state.design).unwrap());
    state
}

/// Render a prepared fixture without placement.
pub fn generate_manifest(state: &TopologyWithRtl) -> ArtifactManifest {
    render_rtl(state, None).expect("render_rtl should succeed for this fixture")
}

/// Check the source and reason given for a rejected graph.
#[track_caller]
pub fn reject(state: &TopologyWithRtl, plan: Option<&FloorplanResult>, expected: &[&str]) {
    render_rtl(state, plan)
        .unwrap_err()
        .to_string()
        .assert_contains(expected);
}

/// Read `rtl/<name>`, listing the design files in the failure message.
pub fn rtl_file<'m>(manifest: &'m ArtifactManifest, name: &str) -> &'m str {
    let path = format!("rtl/{name}");
    manifest.get(&path).unwrap_or_else(|| {
        panic!(
            "missing generated file {path}, got design files: {:?}",
            manifest
                .design_files()
                .map(|(path, _)| path)
                .collect::<Vec<_>>()
        )
    })
}
