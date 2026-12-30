//! Command and environment values with explicit relocatable local paths.

use std::ops::Range;

use camino::{Utf8Path, Utf8PathBuf};

/// Command or environment text with relocatable paths in argument order.
/// Equality includes the spelling and byte range of each path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolValue {
    text: String,
    paths: Vec<Range<usize>>,
}

impl ToolValue {
    /// Preserve operand boundaries in the single string Vitis takes for
    /// C++ flags. Only include directories relocate on the build host.
    pub fn kernel_flags(cflags: &[String]) -> Self {
        let mut paths = Vec::new();
        let mut split = None;
        let mut text = String::with_capacity(cflags.iter().map(|f| f.len() + 1).sum());
        for (i, flag) in cflags.iter().enumerate() {
            if i != 0 {
                text.push(' ');
            }
            let start = text.len();
            text.push_str(flag);
            let Some((option, range)) = Self::kernel_operand(flag, &mut split) else {
                continue;
            };
            let end = start + range.end;
            if option != "-D" {
                paths.push(start + range.start..end);
            }
            // Vitis 2025.2 joins any word ending in one of these switches
            // to the next flag. A directory separator (outside the path
            // span) or an empty C++ line comment ends the operand.
            let value = &flag[range];
            if value.ends_with("-I") || value.ends_with("-D") || value.ends_with("-include") {
                text.insert_str(end, if option == "-D" { "//" } else { "/" });
            }
        }
        Self { text, paths }
    }

    pub(crate) fn kernel_operand(
        text: &str,
        split: &mut Option<&'static str>,
    ) -> Option<(&'static str, Range<usize>)> {
        let text = text.trim_end();
        let flag = text.trim_start();
        let (option, value) = if let Some(option) = split.take() {
            (option, flag)
        } else {
            let option = ["-I", "-isystem", "-D"]
                .into_iter()
                .find(|o| flag.starts_with(o))?;
            let value = flag[option.len()..].trim_start();
            *split = value.is_empty().then_some(option);
            (option, value)
        };
        (!value.is_empty()).then_some((option, text.len() - value.len()..text.len()))
    }

    pub fn path(path: impl Into<Utf8PathBuf>) -> Self {
        Self::prefixed_path("", path)
    }

    pub fn prefixed_path(prefix: impl Into<String>, path: impl Into<Utf8PathBuf>) -> Self {
        let prefix = prefix.into();
        let mut text = path.into().into_string();
        text.insert_str(0, &prefix);
        let path = prefix.len()..text.len();
        Self {
            text,
            paths: vec![path],
        }
    }

    /// Relocate the directory as a unit. The member can be a symlink to a
    /// file outside that directory, beside unrelated hardware archives.
    pub(crate) fn prefixed_member(prefix: &str, dir: Utf8PathBuf, file: &Utf8Path) -> Self {
        let mut value = Self::prefixed_path(prefix, dir);
        let name = file.file_name().expect("directory member");
        value.text.push('/');
        value.text.push_str(name);
        value
    }

    /// Local paths in argument order, excluding literal fragments.
    pub(crate) fn paths(&self) -> impl Iterator<Item = &Utf8Path> {
        self.paths
            .iter()
            .map(|span| Utf8Path::new(&self.text[span.clone()]))
    }

    pub(crate) fn render(&self, resolve: impl Fn(&Utf8Path) -> String) -> String {
        let mut text = String::with_capacity(self.text.len());
        let mut start = 0;
        for path in &self.paths {
            text.push_str(&self.text[start..path.start]);
            text.push_str(&resolve(Utf8Path::new(&self.text[path.clone()])));
            start = path.end;
        }
        text.push_str(&self.text[start..]);
        text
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
        Self {
            text: value,
            paths: Vec::new(),
        }
    }
}

impl From<&str> for ToolValue {
    fn from(value: &str) -> Self {
        value.to_string().into()
    }
}

impl std::fmt::Display for ToolValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}
