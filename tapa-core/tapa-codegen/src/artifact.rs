//! Design-specific files and the shared support library.

use std::collections::BTreeMap;

use crate::{error::CodegenError, support_assets::FILES};

/// The complete RTL tree. Each render owns only the generated design.
#[derive(Debug)]
pub struct ArtifactManifest {
    design: BTreeMap<String, String>,
}

impl ArtifactManifest {
    pub(crate) fn new() -> Self {
        Self {
            design: BTreeMap::new(),
        }
    }

    /// Distinct modules cannot occupy the same file, including a support asset.
    pub(crate) fn add_rtl(&mut self, name: &str, rtl: String) -> Result<(), CodegenError> {
        let path = format!("rtl/{name}.v");
        match self.get(&path) {
            Some(previous) if previous != rtl => Err(CodegenError::ConflictingArtifact(path)),
            Some(_) => Ok(()),
            None => {
                self.design.insert(path, rtl);
                Ok(())
            }
        }
    }

    /// The authoring template and its placeholder share the same shell.
    pub(crate) fn add_template(&mut self, name: &str, rtl: String) -> Result<(), CodegenError> {
        self.design
            .insert(format!("template/{name}.v"), rtl.clone());
        self.add_rtl(name, rtl)
    }

    /// Look up a generated file or shared support source by its output path.
    #[must_use]
    pub fn get(&self, path: &str) -> Option<&str> {
        self.design
            .get(path)
            .map(String::as_str)
            .or_else(|| FILES.get(path).copied())
    }

    /// All shipped files in relative path order.
    #[must_use]
    pub fn files(&self) -> BTreeMap<&str, &str> {
        let mut files: BTreeMap<_, _> = crate::support_assets::files().collect();
        files.extend(self.design_files());
        files
    }

    /// Generated RTL, FSMs and custom templates, without the shared support files.
    pub fn design_files(&self) -> impl Iterator<Item = (&str, &str)> {
        self.design
            .iter()
            .map(|(path, text)| (path.as_str(), text.as_str()))
    }
}
