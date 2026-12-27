//! Command and environment values with explicit relocatable local paths.

use std::borrow::Cow;
use std::sync::Arc;

use camino::{Utf8Path, Utf8PathBuf};

/// A tool value whose local paths can be relocated without changing literals.
/// Clones share the flat, immutable fragments, including the flags passed to
/// each HLS translation unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolValue(Arc<[Part]>);

#[derive(Debug, PartialEq, Eq)]
enum Part {
    Literal(String),
    Path(Utf8PathBuf),
}

impl ToolValue {
    /// Vitis reads one Tcl string. Keep every literal byte and mark just
    /// the include path in each fused or split `-I` / `-isystem` argument.
    pub fn kernel_flags(cflags: &[String]) -> Self {
        let mut parts = Vec::new();
        let mut literal = String::new();
        let mut split = false;
        for (index, text) in cflags.iter().enumerate() {
            if index != 0 {
                literal.push(' ');
            }
            if let Some(path) = Self::kernel_include(text, &mut split) {
                literal.push_str(&text[..path.start]);
                parts.push(Part::Literal(std::mem::take(&mut literal)));
                parts.push(Part::Path(text[path.clone()].into()));
                literal.push_str(&text[path.end..]);
            } else {
                literal.push_str(text);
            }
        }
        if !literal.is_empty() {
            parts.push(Part::Literal(literal));
        }
        Self(parts.into())
    }

    /// Byte range of the include path, preserving any surrounding whitespace.
    pub(crate) fn kernel_include(text: &str, split: &mut bool) -> Option<std::ops::Range<usize>> {
        let text = text.trim_end();
        let flag = text.trim_start();
        let path = if std::mem::take(split) {
            flag
        } else {
            flag.strip_prefix("-I")
                .or_else(|| flag.strip_prefix("-isystem"))
                .inspect(|v| *split = v.is_empty())?
                .trim_start()
        };
        (!path.is_empty()).then_some(text.len() - path.len()..text.len())
    }

    pub fn path(path: impl Into<Utf8PathBuf>) -> Self {
        Self(Arc::new([Part::Path(path.into())]))
    }

    pub fn prefixed_path(prefix: impl Into<String>, path: impl Into<Utf8PathBuf>) -> Self {
        Self(Arc::new([
            Part::Literal(prefix.into()),
            Part::Path(path.into()),
        ]))
    }

    /// Relocate the directory as a unit. The member can be a symlink to a
    /// file outside that directory, beside unrelated hardware archives.
    pub(crate) fn prefixed_member(prefix: &str, dir: Utf8PathBuf, file: &Utf8Path) -> Self {
        let name = file.file_name().expect("directory member");
        Self(Arc::new([
            Part::Literal(prefix.into()),
            Part::Path(dir),
            Part::Literal(format!("/{name}")),
        ]))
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
