//! Stage the C++ sources that `tapacc` wrote under `rewritten/`.
//!
//! Each task's `srcs` lists the translation units for its HLS job in order.
//! The ownership manifest also includes mirrored headers that can invalidate
//! any HLS or utilization result. Validate the keys once and keep the text
//! for live freshness checks.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use camino::Utf8PathBuf;
use tapa_ir::{Design, Task, TaskLevel};

use crate::error::{CliError, Result};

/// Argument names that Vitis HLS treats as reserved keywords. Using one
/// of these as a port name produces inconsistent AXI/interface naming
/// downstream, so reject up front.
const RESERVED_PORT_NAMES: &[&str] = &[
    "begin", "end", "in", "input", "out", "output", "reg", "wire",
];
pub(super) const TREE_MANIFEST_NAME: &str = ".tapa-tree-manifest";
pub(super) const TREE_MANIFEST_HEADER: &str = "tapa-tree-ownership-v1\n";

/// The tree and dependencies validated before launching any HLS job.
/// The task itself owns the ordered list of translation units.
#[derive(Debug)]
pub struct TaskSources {
    pub(super) tree: Utf8PathBuf,
    manifest: String,
}

impl TaskSources {
    pub fn srcs(&self, task: &Task) -> Vec<Utf8PathBuf> {
        task.srcs.iter().map(|src| self.tree.join(src)).collect()
    }

    /// Preserve the producer's order and include the manifest itself so
    /// file removals also invalidate cached output.
    fn dependencies(&self) -> impl Iterator<Item = &str> {
        self.manifest[TREE_MANIFEST_HEADER.len()..]
            .split_terminator('\n')
            .chain([TREE_MANIFEST_NAME])
    }

    pub fn dependencies_match(&self, check: impl Fn(SystemTime) -> bool) -> bool {
        self.dependencies()
            .all(in_tree(self.tree.as_std_path(), |path| {
                optional_mtime(path).is_some_and(&check)
            }))
    }
}

/// Reuse path storage across the manifest. Both staging and freshness
/// checks inspect the current file, even for a repeated source key.
fn in_tree<'a>(
    tree: &'a Path,
    check: impl Fn(&Path) -> bool + 'a,
) -> impl FnMut(&str) -> bool + 'a {
    let mut path = PathBuf::new();
    move |key| {
        tree.clone_into(&mut path);
        path.push(key);
        check(&path)
    }
}

pub(super) fn optional_mtime(path: impl AsRef<Path>) -> Option<SystemTime> {
    let metadata = fs::metadata(path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    metadata.modified().ok()
}

/// Verify every task's manifest and resolve it against the work dir's
/// `rewritten/` tree, keeping the reserved-port-name rejection.
///
/// Include dirs and guard defines are additionally restricted to
/// `[A-Za-z0-9_/]` and `[A-Za-z0-9_]` respectively. Both land in the
/// HLS TCL's `add_files -cflags` string, which Tcl reads as a
/// double-quoted word — rather than quoting them (which Vitis treats
/// literally and breaks flags), the pipeline asserts the safe charset
/// and rejects anything outside it with a clear error.
pub fn stage_hls_sources(work_dir: &Path, design: &Design) -> Result<TaskSources> {
    check_reserved_port_names(design)?;
    let tree = work_dir.join(crate::tapacc::REWRITTEN_DIR);
    let manifest = tree.join(TREE_MANIFEST_NAME);
    let contents = fs::read_to_string(&manifest).map_err(|error| {
        CliError::Codegen(format!(
            "cannot read rewritten-tree ownership manifest `{}`: {error}; \
             re-run `tapa analyze` to rebuild the rewritten tree",
            manifest.display(),
        ))
    })?;
    let invalid = |reason: String| {
        CliError::Codegen(format!(
            "invalid rewritten-tree ownership manifest `{}`: {reason}; \
             re-run `tapa analyze` to rebuild the rewritten tree",
            manifest.display(),
        ))
    };
    let owned = manifest_keys(&contents).map_err(invalid)?;
    let mut present = in_tree(&tree, Path::is_file);
    for (task_name, task) in &design.tasks {
        if task.srcs.is_empty() {
            return Err(CliError::Codegen(format!(
                "task `{task_name}` has an empty `srcs` manifest; \
                 re-run `tapa analyze` to regenerate it",
            )));
        }
        for dir in &task.include_dirs {
            if dir.starts_with('/') || !dir.bytes().all(|b| b == b'/' || is_identifier_byte(b)) {
                return Err(CliError::Codegen(format!(
                    "task `{task_name}` include dir `{dir}` must be a \
                     tree-relative path over [A-Za-z0-9_/] only; it reaches the \
                     HLS TCL unquoted",
                )));
            }
        }
        for define in &task.defines {
            if define.is_empty() || !define.bytes().all(is_identifier_byte) {
                return Err(CliError::Codegen(format!(
                    "task `{task_name}` define `{define}` must be an identifier \
                     over [A-Za-z0-9_] only; it reaches the HLS TCL unquoted",
                )));
            }
        }
        for src in &task.srcs {
            if !is_tree_relative(src) {
                return Err(CliError::Codegen(format!(
                    "task `{task_name}` src `{src}` must be a path inside \
                     the rewritten tree, not an absolute or parent-escaping one",
                )));
            }
            if !owned.contains(src.as_str()) {
                return Err(CliError::Codegen(format!(
                    "task `{task_name}` src `{src}` is not listed in the \
                     rewritten-tree ownership manifest; re-run `tapa analyze` \
                     to rebuild the rewritten tree",
                )));
            }
            if !present(src) {
                return Err(CliError::Codegen(format!(
                    "task `{task_name}` src `{src}` does not exist under {}; \
                     re-run `tapa analyze` to rebuild the rewritten tree",
                    tree.display(),
                )));
            }
        }
    }
    for key in owned {
        if !present(key) {
            return Err(invalid(format!(
                "owned file `{key}` does not exist under {}",
                tree.display()
            )));
        }
    }
    Ok(TaskSources {
        tree: crate::util::utf8(&tree),
        manifest: contents,
    })
}

fn manifest_keys(contents: &str) -> std::result::Result<BTreeSet<&str>, String> {
    let entries = contents
        .strip_prefix(TREE_MANIFEST_HEADER)
        .ok_or("unrecognized format")?;
    if !contents.ends_with('\n') {
        return Err("the final entry is not newline-terminated".into());
    }
    let mut owned = BTreeSet::new();
    for key in entries.split_terminator('\n') {
        if !is_tree_relative(key) {
            return Err(format!(
                "entry `{key}` is not a relative file key inside the tree"
            ));
        }
        if !owned.insert(key) {
            return Err(format!("duplicate entry `{key}`"));
        }
    }
    Ok(owned)
}

fn is_tree_relative(path: &str) -> bool {
    !path.is_empty()
        && !Path::new(path).is_absolute()
        && !path.split(['/', '\\']).any(|component| component == "..")
}

fn is_identifier_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn check_reserved_port_names(design: &Design) -> Result<()> {
    for (task_name, task) in &design.tasks {
        if task.level != TaskLevel::Upper {
            continue;
        }
        for port in &task.ports {
            if RESERVED_PORT_NAMES.contains(&port.name.as_str()) {
                return Err(CliError::InvalidArg(format!(
                    "task `{task_name}` argument `{}` is a reserved keyword \
                     ({RESERVED_PORT_NAMES:?}); rename it before running synth — \
                     Vitis HLS would otherwise emit inconsistent AXI/interface \
                     naming.",
                    port.name,
                )));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::steps::synth::fixtures::{design, staged, write_manifest, write_sources};
    use crate::testutil::task;
    use tapa_ir::port::ArgCategory;

    #[test]
    fn only_translation_units_compile_but_all_owned_files_affect_freshness() {
        let dir = tempfile::tempdir().expect("tempdir");
        let work = dir.path();
        let tree = work.join(crate::tapacc::REWRITTEN_DIR);
        let design = design([("Add", task("Add"))]);
        let add = &design.tasks["Add"];
        let cpp = [crate::util::utf8(tree.join("Add.cpp"))];
        write_sources(work, &["Add"]);
        assert_eq!(staged(work, &design).srcs(add), cpp);

        fs::write(tree.join("Add.h"), "#define VALUE 1\n").expect("write header");
        write_manifest(work, &["Add.h", "Add.cpp"]);
        let sources = staged(work, &design);
        assert_eq!(sources.srcs(add), cpp);
        assert_eq!(
            sources.dependencies().collect::<Vec<_>>(),
            ["Add.h", "Add.cpp", TREE_MANIFEST_NAME]
        );
    }

    #[test]
    fn staging_checks_translation_units_and_unquoted_tcl_flags() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_sources(dir.path(), &["Add"]);
        fs::write(dir.path().join("evil.cpp"), "x").expect("write decoy");
        let stage = |srcs: &[&str], dirs: &[&str], defines: &[&str]| {
            let strings = |xs: &[&str]| xs.iter().map(|s| (*s).to_owned()).collect();
            let add = Task {
                srcs: strings(srcs),
                include_dirs: strings(dirs),
                defines: strings(defines),
                ..task("Add")
            };
            stage_hls_sources(dir.path(), &design([("Add", add)]))
        };
        let reject = |srcs: &[&str], dirs: &[&str], defines: &[&str], detail: &str| {
            let err = stage(srcs, dirs, defines).expect_err(detail);
            assert!(
                err.to_string().contains(detail),
                "expected {detail:?} in {err}"
            );
        };
        reject(&[], &[], &[], "empty `srcs` manifest");
        for bad in ["../evil.cpp", "/etc/passwd"] {
            reject(&[bad], &[], &[], "inside the rewritten tree");
        }
        let src = &["Add.cpp"];
        for bad in ["../escape", "/abs", "hyphen-dir"] {
            reject(src, &[bad], &[], bad);
        }
        reject(
            src,
            &[""],
            &["TAPA_TASK_DEF_Bad-Key"],
            "TAPA_TASK_DEF_Bad-Key",
        );
        reject(src, &[""], &[""], "must be an identifier");
        stage(src, &["", "_external/ab12cd34"], &["TAPA_TASK_DEF_Add"]).expect("safe manifest");
    }

    #[test]
    fn staging_checks_manifest_syntax_ownership_and_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let work = dir.path();
        let design = design([("Add", task("Add"))]);
        let manifest = work
            .join(crate::tapacc::REWRITTEN_DIR)
            .join(TREE_MANIFEST_NAME);
        let reject = |detail: &str| {
            let err = stage_hls_sources(work, &design).expect_err(detail);
            assert!(
                err.to_string().contains(detail),
                "expected {detail:?} in {err}"
            );
        };

        write_manifest(work, &["Add.cpp"]);
        reject("task `Add` src `Add.cpp` does not exist");
        write_sources(work, &["Add"]);
        fs::remove_file(&manifest).expect("remove manifest");
        reject("ownership manifest");
        for malformed in [
            "not-a-tapa-manifest\n",
            "tapa-tree-ownership-v1\nAdd.cpp",
            "tapa-tree-ownership-v1\n\n",
            "tapa-tree-ownership-v1\nAdd.cpp\nAdd.cpp\n",
        ] {
            fs::write(&manifest, malformed).expect("write malformed manifest");
            reject("invalid rewritten-tree ownership manifest");
        }
        for bad in ["../outside.h", "/outside.h", ""] {
            write_manifest(work, &[bad]);
            reject("relative file key");
        }
        write_manifest(work, &[]);
        reject("not listed");
        write_manifest(work, &["Add.cpp", "missing.h"]);
        reject("owned file `missing.h` does not exist");
    }

    #[test]
    fn rejects_reserved_upper_port_name() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_sources(dir.path(), &["Top"]);
        let mut top = task("Top");
        top.level = TaskLevel::Upper;
        top.ports = vec![crate::testutil::port("in", ArgCategory::Mmap, "int*", 32)];
        let d = design([("Top", top)]);
        let err = stage_hls_sources(dir.path(), &d).expect_err("must reject reserved name");
        assert!(
            matches!(err, crate::error::CliError::InvalidArg(ref m)
                if m.contains("reserved keyword") && m.contains("`in`")),
            "expected reserved-keyword diagnostic: {err:?}"
        );
    }
}
