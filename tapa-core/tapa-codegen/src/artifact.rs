//! The [`ArtifactManifest`]: `generate_rtl`'s complete output type.

use std::collections::{btree_map::Entry, BTreeMap, BTreeSet};

use tapa_ir::{task::TaskLevel, SynthTarget};

use crate::error::CodegenError;
use crate::rtl_state::TopologyWithRtl;
use crate::support_assets::VerilogAssets;

/// The complete file set `generate_rtl` produces, keyed by the relative
/// path the caller writes each file to.
///
/// This is the codegen charter's output type
/// (`docs/src/developer/architecture.md`): generated RTL and FSM files
/// under `rtl/<name>.v`, custom-RTL template shells under
/// `template/<name>.v`, and the embedded Verilog support assets under
/// `rtl/<asset>.v`. Packaging is then a copy operation: iterate
/// [`files`](Self::files) and write each entry.
#[derive(Debug)]
pub struct ArtifactManifest {
    /// Relative path (`rtl/…`, `template/…`) → file content.
    files: BTreeMap<String, String>,
    /// The subset of `files` keys holding the embedded support assets
    /// (case-invariant; everything else is design-specific).
    support_asset_paths: BTreeSet<String>,
}

impl ArtifactManifest {
    pub(crate) fn new() -> Self {
        let mut files = BTreeMap::new();
        for name in VerilogAssets::iter() {
            let asset = VerilogAssets::get(&name).expect("iterated asset exists");
            let text =
                String::from_utf8(asset.data.into_owned()).expect("assets are UTF-8 Verilog");
            files.insert(format!("rtl/{name}"), text);
        }
        Self {
            support_asset_paths: files.keys().cloned().collect(),
            files,
        }
    }

    /// Equal crossbar shapes share a wrapper. Distinct modules cannot
    /// occupy the same file, including one reserved for a support asset.
    pub(crate) fn add_rtl(&mut self, name: &str, rtl: String) -> Result<(), CodegenError> {
        match self.files.entry(format!("rtl/{name}.v")) {
            Entry::Vacant(file) => {
                file.insert(rtl);
            }
            Entry::Occupied(file) if file.get() != &rtl => {
                return Err(CodegenError::ConflictingArtifact(file.key().clone()));
            }
            Entry::Occupied(_) => {}
        }
        Ok(())
    }

    /// The CLI ships lower HLS files verbatim. An ignored task's shell
    /// serves as both the authoring template and its package placeholder.
    pub(crate) fn finish(mut self, state: &TopologyWithRtl) -> Result<Self, CodegenError> {
        for (name, task) in &state.data_design().tasks {
            if task.synth != SynthTarget::Ignore && task.level != TaskLevel::Upper {
                continue;
            }
            let Some(module) = state.module_map.get(name) else {
                continue;
            };
            let rtl = module.emit()?;
            if task.synth == SynthTarget::Ignore {
                self.files.insert(format!("template/{name}.v"), rtl.clone());
            }
            self.add_rtl(name, rtl)?;
        }
        for (name, module) in &state.fsm_modules {
            self.add_rtl(&format!("{name}_fsm"), module.emit()?)?;
        }
        Ok(self)
    }

    /// Every shipped file: relative path → content.
    #[must_use]
    pub fn files(&self) -> &BTreeMap<String, String> {
        &self.files
    }

    /// The embedded support-asset entries, `(relative path, content)`.
    /// Case-invariant; consumers pinning outputs can dedup them across
    /// designs through this slice.
    pub fn support_asset_files(&self) -> impl Iterator<Item = (&String, &String)> {
        self.files
            .iter()
            .filter(|(path, _)| self.support_asset_paths.contains(*path))
    }

    /// The design-specific entries: everything except the support assets.
    pub fn design_files(&self) -> impl Iterator<Item = (&String, &String)> {
        self.files
            .iter()
            .filter(|(path, _)| !self.support_asset_paths.contains(*path))
    }
}
