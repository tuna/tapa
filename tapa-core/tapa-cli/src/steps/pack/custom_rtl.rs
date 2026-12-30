//! Inspect custom RTL against the original port shells before copying
//! replacements into `rtl/`. Port mismatches only warn. Helpers can include
//! non-Verilog files such as Tcl scripts.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use tapa_rtl::module::identifier;
use tapa_rtl::port::{Direction, Width};
use tapa_rtl::VerilogModule;

use crate::error::{CliError, Result};
use crate::steps::synth::rtl_codegen::{template_ports, Templates};

/// The last staged copy per destination and its original source path.
pub(super) struct Replacements<'a> {
    rtl_dir: &'a Path,
    files: BTreeMap<PathBuf, (PathBuf, tempfile::TempPath)>,
}

impl<'a> Replacements<'a> {
    pub(super) fn stage(
        work_dir: &Path,
        rtl_dir: &'a Path,
        design: &tapa_ir::Design,
        paths: Option<&[PathBuf]>,
    ) -> Result<Self> {
        let templates = paths.map(|_| template_ports(design)).unwrap_or_default();
        let generated = work_dir.join("template");
        // Read all sources before replacing a destination. A later input
        // may be the original RTL file itself or one of its aliases.
        let mut staged = BTreeMap::new();
        for src in expand_custom_rtl_paths(paths.unwrap_or_default())? {
            let file_name = src.file_name().ok_or_else(|| {
                CliError::InvalidArg(format!(
                    "--custom-rtl path `{}` has no file name",
                    src.display()
                ))
            })?;
            let dest = rtl_dir.join(file_name);
            let temp = tempfile::NamedTempFile::new_in(rtl_dir)?.into_temp_path();
            tapa_xilinx::copy_file(&src, &temp)?;
            check_custom_rtl_format(&src, &temp, &generated, &templates);
            let (source, target) = (src.display(), dest.display());
            if staged.contains_key(&dest) || dest.try_exists()? {
                log::info!("custom-rtl: using {source} for {target}");
            } else {
                log::info!("custom-rtl: added {target} from {source}");
            }
            staged.insert(dest, (src, temp));
        }
        let selected = Self {
            rtl_dir,
            files: staged,
        };
        warn_unimplemented_templates(&templates, &generated, &selected);
        Ok(selected)
    }

    pub(super) fn source<'s>(&'s self, destination: &'s Path) -> (&'s Path, &'s Path) {
        self.files
            .get(destination)
            .map_or((destination, destination), |(name, file)| (name, file))
    }

    pub(super) fn control_paths(&self, top: &str) -> Result<BTreeSet<PathBuf>> {
        let mut paths = BTreeSet::from([self.rtl_dir.join(format!("{top}_control_s_axi.v"))]);
        for file in fs_err::read_dir(self.rtl_dir)? {
            let path = file?.path();
            if tapa_protocol::control_file(&path).is_some() && path.is_file() {
                paths.insert(path);
            }
        }
        paths.extend(
            self.files
                .keys()
                .filter(|p| tapa_protocol::control_file(p).is_some())
                .cloned(),
        );
        Ok(paths)
    }

    /// Expose the selected files under their final names for the tool
    /// and keep them there only if it publishes the package.
    pub(super) fn pack<T>(self, write: impl FnOnce() -> Result<T>) -> Result<T> {
        if self.files.is_empty() {
            return write();
        }
        // Custom Tcl can refer to the real RTL path. Retain each original
        // outside that tree until the package is complete.
        let root = fs_err::canonicalize(self.rtl_dir)?;
        let backup = tempfile::tempdir_in(root.parent().unwrap_or(&root))?;
        let mut applied = Vec::new();
        let result = (|| {
            for (dest, (_, temp)) in self.files {
                let copy = backup.path().join(dest.file_name().expect("custom file"));
                let original = match std::fs::hard_link(&dest, &copy) {
                    Ok(()) => Some(copy),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                    Err(error) => {
                        return Err(CliError::Codegen(format!(
                            "cannot preserve RTL `{}` before replacement: {error}",
                            dest.display()
                        )))
                    }
                };
                temp.persist(&dest).map_err(|e| e.error)?;
                applied.push((dest, original));
            }
            write()
        })();
        if let Err(failure) = &result {
            // A script may already have deleted a newly created file.
            // Try every restoration even when one path cannot be restored.
            let mut failed = None;
            for (dest, original) in applied {
                let restored = match original {
                    Some(path) => fs_err::rename(path, dest),
                    None => tapa_xilinx::tools::remove_stale_output(dest),
                };
                if let Err(error) = restored {
                    failed = Some(error);
                }
            }
            if let Some(error) = failed {
                return Err(CliError::Codegen(format!(
                    "{failure}; cannot restore RTL: {error}; saved originals in `{}`",
                    backup.keep().display()
                )));
            }
        }
        result
    }
}

/// Shells elaborate but do no computation. Check the selected bytes
/// even when no overlay was supplied.
fn warn_unimplemented_templates(
    templates: &Templates<'_>,
    generated: &Path,
    staged: &Replacements<'_>,
) {
    let unimplemented: Vec<_> = templates
        .keys()
        .filter_map(|module| {
            let file = format!("{module}.v");
            let template = fs_err::read(generated.join(&file));
            let packaged = fs_err::read(staged.source(&staged.rtl_dir.join(file)).1);
            (template.ok()? == packaged.ok()?).then_some(*module)
        })
        .collect();
    if unimplemented.is_empty() {
        return;
    }
    let (noun, verb) = if unimplemented.len() == 1 {
        ("task", "declares")
    } else {
        ("tasks", "declare")
    };
    log::warn!(
        "packaging an empty port shell: {noun} {} {verb} `tapa::target(\"ignore\")` but no \
         --custom-rtl replacement was supplied, so the packaged design will not compute anything",
        unimplemented.join(", "),
    );
}

/// Preserve CLI and directory walk order so later replacements win.
fn expand_custom_rtl_paths(paths: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for path in paths {
        let name = path.display();
        let metadata = path.metadata().map_err(|_| {
            CliError::InvalidArg(format!("--custom-rtl path `{name}` does not exist"))
        })?;
        if metadata.is_file() {
            files.push(path.clone());
        } else if metadata.is_dir() {
            let start = files.len();
            for file in crate::util::regular_files(path, |_| true) {
                files.push(file?);
            }
            if files.len() == start {
                return Err(CliError::InvalidArg(format!(
                    "no RTL files found in `{name}`"
                )));
            }
        } else {
            return Err(CliError::InvalidArg(format!(
                "--custom-rtl path `{name}` is neither a regular file nor a directory"
            )));
        }
    }
    Ok(files)
}

fn module_port_shape(module: &VerilogModule) -> BTreeMap<&str, (Direction, Option<&Width>)> {
    module
        .ports
        .iter()
        .map(|p| (identifier(&p.name), (p.direction, p.width.as_ref())))
        .collect()
}

/// Check named template replacements. Helpers are allowed and every
/// diagnostic here is advisory.
fn check_custom_rtl_format(
    path: &Path,
    staged: &Path,
    generated: &Path,
    templates: &Templates<'_>,
) {
    let file = path.display();
    if path.extension().is_none_or(|ext| ext != "v") {
        return log::warn!("custom-rtl: skip format check for non-verilog file {file}");
    }
    let Ok(src) = fs_err::read_to_string(staged) else {
        return log::warn!("custom-rtl: skipping format check for unreadable verilog {file}");
    };
    let top = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or_default();
    let Ok(module) = VerilogModule::parse_top(&src, top) else {
        return log::warn!("custom-rtl: skipping format check for unparsable verilog {file}");
    };
    let name = identifier(&module.name);
    if !templates.contains_key(name) {
        return;
    }
    let template = generated.join(format!("{name}.v"));
    let Ok(src) = fs_err::read_to_string(&template) else {
        return log::warn!(
            "custom-rtl: cannot check {file} because placeholder {} is missing",
            template.display(),
        );
    };
    let Ok(placeholder) = VerilogModule::parse(&src) else {
        return log::warn!(
            "custom-rtl: cannot parse generated placeholder {}",
            template.display(),
        );
    };
    let expected = module_port_shape(&placeholder);
    let got = module_port_shape(&module);
    if expected != got {
        log::warn!(
            "custom-rtl: {file} does not match template {} ports. \
             Expected: {expected:?} Got: {got:?}",
            module.name,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, body: &str) {
        if let Some(parent) = path.parent() {
            fs_err::create_dir_all(parent).expect("mkdir");
        }
        fs_err::write(path, body).expect("write");
    }

    #[test]
    fn overlays_copy_files_and_nested_helpers_with_or_without_templates() {
        for target in [tapa_ir::SynthTarget::Hls, tapa_ir::SynthTarget::Ignore] {
            let dir = tempfile::tempdir().unwrap();
            let work = dir.path();
            let rtl = work.join("rtl");
            fs_err::create_dir(&rtl).unwrap();
            let mut design = crate::testutil::synthed_vadd_state().graph;
            design.tasks.get_mut("A").unwrap().synth = target;
            let helper = work.join("Helper.v");
            let sub = work.join("sub");
            write(&helper, "module Helper(); endmodule\n");
            write(&sub.join("nested/Other.v"), "module Other(); endmodule\n");

            let paths = [helper, sub];
            let replacements = Replacements::stage(work, &rtl, &design, Some(&paths)).unwrap();
            // Only the staged inputs may be published after projection.
            write(&paths[0], "module LateEdit(); endmodule\n");
            let dest = rtl.join("Helper.v");
            let (path, input) = replacements.source(&dest);
            assert_eq!(path, paths[0]);
            assert_eq!(
                fs_err::read_to_string(input).unwrap(),
                "module Helper(); endmodule\n"
            );
            replacements.pack(|| Ok(())).unwrap();
            for name in ["Helper", "Other"] {
                let body = fs_err::read_to_string(rtl.join(format!("{name}.v"))).unwrap();
                assert_eq!(body, format!("module {name}(); endmodule\n"), "{target:?}");
            }
        }
    }

    #[test]
    fn rejects_missing_path() {
        let err =
            expand_custom_rtl_paths(&[PathBuf::from("/nope")]).expect_err("missing path must fail");
        assert!(matches!(err, CliError::InvalidArg(ref m) if m.contains("does not exist")));
    }

    #[test]
    fn copy_overlay_reports_pre_copy_destination_state() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.v");
        let dest = dir.path().join("dest.v");
        let body = b"assign result = input_data;\n".repeat(4096);
        fs_err::write(&src, &body).unwrap();
        assert!(!tapa_xilinx::copy_file(&src, &dest).unwrap());
        assert_eq!(fs_err::read(&dest).unwrap(), body);

        write(&src, "second");
        assert!(tapa_xilinx::copy_file(&src, &dest).unwrap());
        assert_eq!(fs_err::read_to_string(&dest).unwrap(), "second");
    }

    #[cfg(unix)]
    #[test]
    fn pack_custom_rtl_preserves_in_place_overlay() {
        let dir = tempfile::tempdir().expect("tempdir");
        let rtl_dir = dir.path().join("rtl");
        let src = rtl_dir.join("Foo.v");
        let body = "module Foo(input wire clk); endmodule\n";
        write(&src, body);

        let hard_link = dir.path().join("hard").join("Foo.v");
        let symbolic_link = dir.path().join("symbolic").join("Foo.v");
        fs_err::create_dir_all(hard_link.parent().expect("parent")).expect("mkdir hard");
        fs_err::create_dir_all(symbolic_link.parent().expect("parent")).expect("mkdir symbolic");
        fs_err::hard_link(&src, &hard_link).expect("hard link");
        std::os::unix::fs::symlink(&src, &symbolic_link).expect("symbolic link");

        // Staging the whole tree must protect aliases just like a single overlay.
        tapa_xilinx::copy_tree(
            &crate::util::utf8(dir.path().join("hard")),
            &crate::util::utf8(&rtl_dir),
        )
        .unwrap();
        assert_eq!(fs_err::read_to_string(&src).unwrap(), body);
        let design = crate::testutil::synthed_vadd_state().graph;
        for path in [&src, &hard_link, &symbolic_link, &rtl_dir] {
            Replacements::stage(
                dir.path(),
                &rtl_dir,
                &design,
                Some(std::slice::from_ref(path)),
            )
            .unwrap()
            .pack(|| Ok(()))
            .expect("apply in-place overlay");
            assert_eq!(
                fs_err::read_to_string(&src).expect("read custom RTL"),
                body,
                "overlay {} must preserve the existing file",
                path.display(),
            );
        }
    }

    #[test]
    fn port_shape_matches_ansi_and_nonansi_declarations() {
        let ansi = VerilogModule::parse(
            "module Foo(input wire clk, input wire [31:0] data, output wire done); endmodule\n",
        )
        .expect("parse ANSI module");
        let nonansi = VerilogModule::parse(
            "module Foo(clk, data, done); input clk; input [31:0] data; output done; endmodule\n",
        )
        .expect("parse non-ANSI module");
        assert_eq!(module_port_shape(&ansi), module_port_shape(&nonansi));

        let wrong_width = VerilogModule::parse(
            "module Foo(input wire clk, input wire [15:0] data, output wire done); endmodule\n",
        )
        .expect("parse mismatched module");
        assert_ne!(module_port_shape(&ansi), module_port_shape(&wrong_width));
    }
}
