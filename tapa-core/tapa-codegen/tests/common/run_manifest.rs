//! Stage HLS fixtures and inspect the same immutable render as the CLI.

use tapa_codegen::rtl_state::TopologyWithRtl;
use tapa_codegen::{render_rtl, ArtifactManifest};
use tapa_ir::Design;

use super::parse_module;

/// Generate a fixture directly, or use [`prepare`] to adjust it first.
pub fn run_manifest(design: Design, modules: &[&str]) -> ArtifactManifest {
    generate_manifest(&prepare(design, modules))
}

/// Stage clock/reset-only interfaces and explicit HLS sources together.
pub fn prepare(design: Design, modules: &[&str]) -> TopologyWithRtl {
    let mut state = TopologyWithRtl::from(design);
    for source in modules {
        let module = parse_module(source);
        state.attach_module(&module.name.clone(), module).unwrap();
    }
    state
}

/// Render a prepared fixture with its optional placement.
pub fn generate_manifest(state: &TopologyWithRtl) -> ArtifactManifest {
    render_rtl(state, None).expect("render_rtl should succeed for this fixture")
}

/// Check the source and reason given for a rejected graph.
#[track_caller]
pub fn reject(state: &TopologyWithRtl, expected: &[&str]) {
    let diagnostic = render_rtl(state, None).unwrap_err().to_string();
    for fragment in expected {
        assert!(
            diagnostic.contains(fragment),
            "expected '{fragment}' (floorplanned={}), got {diagnostic}",
            state.floorplan.is_some()
        );
    }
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
