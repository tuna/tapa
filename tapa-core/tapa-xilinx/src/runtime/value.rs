//! Command and environment values with explicit relocatable local paths.

use std::borrow::Cow;
use std::sync::Arc;

use camino::{Utf8Path, Utf8PathBuf};

/// A tool value whose local paths can be relocated without changing literals.
/// Clones share the flat, immutable fragments, including the flags passed to
/// each HLS translation unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolValue(Arc<[Part]>);

#[derive(Debug, Clone, PartialEq, Eq)]
enum Part {
    Literal(String),
    Path(Utf8PathBuf),
}

impl ToolValue {
    pub fn path(path: impl Into<Utf8PathBuf>) -> Self {
        Self(Arc::new([Part::Path(path.into())]))
    }

    pub fn prefixed_path(prefix: impl Into<String>, path: impl Into<Utf8PathBuf>) -> Self {
        Self(Arc::new([
            Part::Literal(prefix.into()),
            Part::Path(path.into()),
        ]))
    }

    /// Join values verbatim, for tool formats such as Vitis's CFLAGS string.
    pub fn join(values: impl IntoIterator<Item = Self>, separator: &str) -> Self {
        let mut parts = Vec::new();
        for (index, value) in values.into_iter().enumerate() {
            if index != 0 {
                parts.push(Part::Literal(separator.to_string()));
            }
            parts.extend_from_slice(&value.0);
        }
        Self(parts.into())
    }

    /// Local paths in argument order, excluding literal fragments.
    pub(crate) fn paths(&self) -> impl Iterator<Item = &Utf8PathBuf> {
        self.0.iter().filter_map(|part| match part {
            Part::Path(path) => Some(path),
            Part::Literal(_) => None,
        })
    }

    pub(crate) fn render(&self, resolve: impl Fn(&Utf8Path) -> String) -> String {
        self.0
            .iter()
            .map(|part| match part {
                Part::Literal(value) => Cow::Borrowed(value.as_str()),
                Part::Path(path) => Cow::Owned(resolve(path)),
            })
            .collect()
    }

    /// The value as a local tool sees it. A relative path names a file
    /// relative to this process's cwd, exactly as the remote runner relocates
    /// it, never relative to the cwd the tool is started in.
    pub(crate) fn render_local(&self) -> String {
        self.render(|path| crate::util::absolutize(path).into_string())
    }
}

impl From<String> for ToolValue {
    fn from(value: String) -> Self {
        Self(Arc::new([Part::Literal(value)]))
    }
}

impl From<&str> for ToolValue {
    fn from(value: &str) -> Self {
        value.to_string().into()
    }
}

impl std::fmt::Display for ToolValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for part in self.0.iter() {
            match part {
                Part::Literal(value) => f.write_str(value)?,
                Part::Path(path) => f.write_str(path.as_str())?,
            }
        }
        Ok(())
    }
}
