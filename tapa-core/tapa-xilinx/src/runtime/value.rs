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
    Member(Box<DirectoryMember>),
}

/// A relative file symlink can resolve outside the selected directory locally.
/// Uploads follow symlinks and keep the name of the file inside the directory.
#[derive(Debug, PartialEq, Eq)]
struct DirectoryMember {
    file: Utf8PathBuf,
    dir: Utf8PathBuf,
}

impl ToolValue {
    /// Vitis reads one Tcl string. Keep every literal byte and mark just
    /// the include path in each fused or split `-I` / `-isystem` argument.
    pub fn kernel_flags(cflags: &[String]) -> Self {
        let mut split = false;
        let mut parts = Vec::new();
        let mut literal = String::new();
        for (index, text) in cflags.iter().enumerate() {
            if index != 0 {
                literal.push(' ');
            }
            let flag = text.trim();
            let include = if std::mem::take(&mut split) {
                Some(flag)
            } else {
                flag.strip_prefix("-I")
                    .or_else(|| flag.strip_prefix("-isystem"))
                    .inspect(|v| split = v.is_empty())
            };
            if let Some(path) = include.map(str::trim).filter(|s| !s.is_empty()) {
                let end = text.trim_end().len();
                literal.push_str(&text[..end - path.len()]);
                parts.push(Part::Literal(std::mem::take(&mut literal)));
                parts.push(Part::Path(path.into()));
                literal.push_str(&text[end..]);
            } else {
                literal.push_str(text);
            }
        }
        if !literal.is_empty() {
            parts.push(Part::Literal(literal));
        }
        Self(parts.into())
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

    /// Stage the containing directory while preserving the file a local tool sees.
    pub(crate) fn prefixed_member(prefix: &str, dir: Utf8PathBuf, file: &Utf8Path) -> Self {
        Self(Arc::new([
            Part::Literal(prefix.into()),
            Part::Member(Box::new(DirectoryMember {
                file: file.to_owned(),
                dir,
            })),
        ]))
    }

    /// Local paths in argument order, excluding literal fragments.
    pub(crate) fn paths(&self) -> impl Iterator<Item = &Utf8PathBuf> {
        self.0.iter().filter_map(|part| match part {
            Part::Path(path) => Some(path),
            Part::Member(member) => Some(&member.dir),
            Part::Literal(_) => None,
        })
    }

    pub(crate) fn render(&self, resolve: impl Fn(&Utf8Path) -> String) -> String {
        self.render_with(&resolve, |member| {
            let name = member.file.file_name().expect("directory member");
            format!("{}/{name}", resolve(&member.dir))
        })
    }

    fn render_with(
        &self,
        resolve: impl Fn(&Utf8Path) -> String,
        member: impl Fn(&DirectoryMember) -> String,
    ) -> String {
        self.0
            .iter()
            .map(|part| match part {
                Part::Literal(value) => Cow::Borrowed(value.as_str()),
                Part::Path(path) => Cow::Owned(resolve(path)),
                Part::Member(input) => Cow::Owned(member(input)),
            })
            .collect()
    }

    /// The value as a local tool sees it. A relative path names a file
    /// relative to this process's cwd, exactly as the remote runner relocates
    /// it, never relative to the cwd the tool is started in.
    pub(crate) fn render_local(&self) -> String {
        let resolve = |path: &Utf8Path| crate::util::absolutize(path).into_string();
        self.render_with(resolve, |member| resolve(&member.file))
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
                Part::Member(member) => f.write_str(member.file.as_str())?,
            }
        }
        Ok(())
    }
}
