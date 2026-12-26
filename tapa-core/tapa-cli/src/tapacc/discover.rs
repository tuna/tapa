//! Resource discovery for sibling TAPA tools and headers.
//!
//! The installed package places the CLI at `usr/bin/tapa` and shared
//! resources under the same install prefix. Bazel runfiles and source-tree
//! layouts are handled by walking parent directories and trying each resource
//! suffix below.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;

use regex::Regex;

use crate::error::{CliError, Result};

/// A fixed resource's suffixes in priority order. Each suffix searches
/// every root before falling back to the next suffix.
#[derive(Clone, Copy)]
pub(crate) struct Resource(&'static [&'static str]);

impl Resource {
    pub(crate) const FPGA_RUNTIME_INCLUDE: Self = Self(&["fpga-runtime", "usr/include"]);
    pub(crate) const FPGA_RUNTIME_LIB: Self =
        Self(&["fpga-runtime/cargo", "fpga-runtime", "usr/lib"]);
    pub(crate) const TAPA_EXTRA_RUNTIME_INCLUDE: Self = Self(&[
        "tapa-system-include/tapa-extra-runtime-include",
        "tapa-lib/extra-runtime-include",
        "usr/include",
    ]);
    pub(crate) const TAPA_INCLUDE: Self = Self(&["tapa-lib", "usr/include"]);
    pub(crate) const TAPA_LIB: Self = Self(&["tapa-lib", "usr/lib"]);
    pub(crate) const TAPA_SYSTEM_INCLUDE: Self = Self(&[
        "tapa-system-include/tapa-system-include",
        "usr/share/tapa/system-include",
    ]);
    const TAPACC_BINARY: Self = Self(&["tapacc/tapacc", "usr/bin/tapacc"]);

    fn candidates(self, anchor: &Path) -> impl Iterator<Item = PathBuf> + '_ {
        self.0
            .iter()
            .flat_map(move |suffix| search_roots(anchor).map(move |root| root.join(suffix)))
    }

    fn find_from(self, anchor: &Path) -> Option<PathBuf> {
        self.candidates(anchor).find(|path| path.exists())
    }
}

/// Resolve the resource-search anchor. The Bazel wrapper exports
/// `TAPA_CLI_SEARCH_ANCHOR` so searches start at the wrapped binary's runfiles
/// location; tests use the same override to isolate resource trees.
pub(super) fn search_anchor() -> PathBuf {
    static OVERRIDE: LazyLock<Option<PathBuf>> =
        LazyLock::new(|| std::env::var_os("TAPA_CLI_SEARCH_ANCHOR").map(PathBuf::from));
    OVERRIDE.clone().unwrap_or_else(|| {
        std::env::current_exe()
            .or_else(|_| std::env::current_dir())
            .unwrap_or_else(|_| PathBuf::from("."))
    })
}

/// Header and library directories are optional.
pub(crate) fn find_resource(resource: Resource) -> Option<PathBuf> {
    resource.find_from(&search_anchor())
}

/// An installed executable looks in its prefix first. Otherwise the
/// closest ancestor wins within each resource suffix.
fn search_roots(anchor: &Path) -> impl Iterator<Item = &Path> {
    let prefix = anchor
        .parent()
        .filter(|dir| dir.ends_with("usr/bin"))
        .and_then(|bin| bin.parent()?.parent());
    prefix
        .into_iter()
        .chain(anchor.ancestors().filter(move |&dir| Some(dir) != prefix))
}

/// Resolve `tapacc` and verify that it prints a parseable `--version`.
pub(crate) fn find_tapacc() -> Result<PathBuf> {
    let path = tapacc_from(&search_anchor())?;
    verify_clang_version(&path)?;
    Ok(path.canonicalize().unwrap_or(path))
}

// Only the required compiler reports the complete search. Format its
// candidates on failure without repeating any filesystem probes.
fn tapacc_from(anchor: &Path) -> Result<PathBuf> {
    let binary = Resource::TAPACC_BINARY;
    binary
        .find_from(anchor)
        .ok_or_else(|| CliError::TapaccNotFound {
            name: "tapacc-binary".into(),
            searched: binary
                .candidates(anchor)
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join(", "),
        })
}

/// Require the literal `"version "` followed by at least one numeric
/// segment in `--version` output.
static CLANG_VERSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"version (\d+)(\.\d+)*").expect("regex compile"));

fn verify_clang_version(path: &Path) -> Result<()> {
    let invalid = |reason| CliError::TapaccNotExecutable {
        path: path.to_path_buf(),
        reason,
    };
    let output = Command::new(path)
        .arg("--version")
        .output()
        .map_err(|e| invalid(e.to_string()))?;
    if !output.status.success() {
        return Err(invalid(format!("`--version` exited {}", output.status)));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    if !CLANG_VERSION.is_match(&stdout) {
        return Err(invalid(format!(
            "`--version` output does not match `{}`: {stdout}",
            CLANG_VERSION.as_str()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn resource_lookup_prefers_the_checkout_and_supports_install_prefixes() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("nested");
        let deep = nested.join("deep");
        let bin = dir.path().join("usr/bin");
        let include = dir.path().join("usr/share/tapa/system-include");
        let source = dir.path().join("tapacc/tapacc");
        for path in [&deep, &bin, &include, source.parent().unwrap()] {
            fs::create_dir_all(path).unwrap();
        }

        let installed = bin.join("tapacc");
        fs::write(&installed, b"#!/bin/sh\nexit 0").unwrap();
        let anchor = bin.join("tapa");
        assert_eq!(tapacc_from(&anchor).unwrap(), installed);
        assert_eq!(
            Resource::TAPA_SYSTEM_INCLUDE.find_from(&anchor),
            Some(include)
        );
        assert_eq!(tapacc_from(&nested).unwrap(), installed);

        fs::write(&source, b"#!/bin/sh\nexit 0").unwrap();
        assert_eq!(tapacc_from(&deep).unwrap(), source);
    }

    #[test]
    fn missing_resource_carries_searched_paths() {
        let dir = tempfile::tempdir().unwrap();
        let err = tapacc_from(dir.path()).unwrap_err();
        if let CliError::TapaccNotFound { name, searched } = &err {
            assert_eq!(name, "tapacc-binary");
            assert!(
                searched.contains("tapacc"),
                "searched paths must mention the suffix; got `{searched}`",
            );
        } else {
            panic!("expected TapaccNotFound, got {err:?}");
        }
    }

    #[test]
    fn clang_version_requires_a_numeric_segment() {
        assert!(CLANG_VERSION.is_match("clang version 18.1.0\n"));
        assert!(CLANG_VERSION.is_match("Apple clang version 16.0.0 (clang-1600.0.26.6)"));
        for text in ["", "hello world", "version foo", "version v18"] {
            assert!(!CLANG_VERSION.is_match(text), "{text:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn non_executable_binary_yields_typed_error() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("tapacc/tapacc");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        // Write a non-executable file (mode 0644).
        std::fs::write(&target, b"not a real binary").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
        let err = verify_clang_version(&target).unwrap_err();
        assert!(matches!(err, CliError::TapaccNotExecutable { .. }));
    }
}
