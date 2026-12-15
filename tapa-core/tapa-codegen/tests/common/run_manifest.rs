//! The shared `generate_rtl` driver for the crate's behavior tests: stage
//! a fixture design exactly like the CLI synth flow does
//! (`TopologyWithRtl::new`, attach each task's parsed HLS module), run the
//! full pipeline, and return the complete `ArtifactManifest` — the codegen
//! charter's output type (`docs/src/developer/architecture.md`).
//!
//! Tests inspect `rtl/<name>.v` and `template/<name>.v` on the returned
//! manifest. Fixture states that need adjustment before generation run
//! through [`generate_manifest`] directly.

use tapa_codegen::rtl_state::TopologyWithRtl;
use tapa_codegen::{generate_rtl, ArtifactManifest};
use tapa_ir::Design;

use super::parse_module;

/// Generate a fixture directly, or use [`prepare`] to adjust it first.
pub fn run_manifest(design: Design, modules: &[&str]) -> ArtifactManifest {
    generate_manifest(&mut prepare(design, modules))
}

/// Stage clock/reset-only interfaces and explicit HLS sources together.
pub fn prepare(design: Design, modules: &[&str]) -> TopologyWithRtl {
    let mut state = TopologyWithRtl::new(design);
    for source in modules {
        let module = parse_module(source);
        state.attach_module(&module.name.clone(), module).unwrap();
    }
    state
}

/// Run `generate_rtl` on a pre-configured state (floorplan attached,
/// module map adjusted, …) and return its complete [`ArtifactManifest`].
pub fn generate_manifest(state: &mut TopologyWithRtl) -> ArtifactManifest {
    generate_rtl(state).expect("generate_rtl should succeed for this fixture")
}

/// A rejected graph must leave the original HLS interfaces intact.
#[track_caller]
pub fn reject_preserving_modules(mut state: TopologyWithRtl, expected: &[&str]) {
    let before = state.module_map.clone();
    let diagnostic = generate_rtl(&mut state).unwrap_err().to_string();
    for fragment in expected {
        assert!(
            diagnostic.contains(fragment),
            "expected '{fragment}' (floorplanned={}), got {diagnostic}",
            state.floorplan.is_some()
        );
    }
    assert_eq!(
        state.module_map, before,
        "rejected generation changed the HLS interfaces"
    );
}

/// Read `rtl/<name>`, listing the design files in the failure message.
pub fn rtl_file<'m>(manifest: &'m ArtifactManifest, name: &str) -> &'m String {
    let path = format!("rtl/{name}");
    manifest.files().get(&path).unwrap_or_else(|| {
        panic!(
            "missing generated file {path}, got design files: {:?}",
            manifest
                .design_files()
                .map(|(path, _)| path)
                .collect::<Vec<_>>()
        )
    })
}
