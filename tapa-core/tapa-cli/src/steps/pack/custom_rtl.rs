//! `--custom-rtl` overlay: copy user-provided RTL files into
//! `<work_dir>/rtl` after validating their port signatures against the
//! generated placeholder module.
//!
//! 1. Expand each CLI path: files are accepted verbatim, directories
//!    are globbed recursively.
//! 2. For each `.v` file whose module name appears in
//!    `templates_info.json`, compare the parsed port set with the generated
//!    `<work_dir>/template/<module>.v` placeholder. Mismatches log a warning;
//!    unknown modules are accepted as helpers.
//! 3. Copy every collected file into `<work_dir>/rtl` (overwriting
//!    generated templates when names collide). A source that is already
//!    the destination file is left untouched.
//!
//! Port mismatches only warn, and non-Verilog files are accepted so
//! users can drop `.tcl` helpers alongside `.v` overrides.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use tapa_rtl::port::{Direction, Width};
use tapa_rtl::VerilogModule;

use crate::error::{CliError, Result};

/// Validate the persisted port lists, but compare RTL against the actual
/// generated headers, including handshake and protocol ports.
type Templates = BTreeMap<String, Vec<tapa_ir::Port>>;

/// Check the entire overlay before copying the first file. Keep a later
/// file's comparison independent of any earlier replacement.
pub(super) fn apply_pack_overlays(
    work_dir: &Path,
    rtl_dir: &Path,
    paths: &[PathBuf],
) -> Result<()> {
    let info = work_dir.join("templates_info.json");
    let templates = if info.exists() {
        serde_json::from_str(&fs_err::read_to_string(info)?)?
    } else {
        Templates::new()
    };
    let generated = work_dir.join("template");
    let files = expand_custom_rtl_paths(paths)?;
    if !files.is_empty() && !rtl_dir.is_dir() {
        return Err(CliError::InvalidArg(format!(
            "--custom-rtl requires the RTL directory `{}` to exist",
            rtl_dir.display()
        )));
    }
    for path in &files {
        check_custom_rtl_format(path, &generated, &templates);
    }
    for src in files {
        let file_name = src.file_name().ok_or_else(|| {
            CliError::InvalidArg(format!(
                "--custom-rtl path `{}` has no file name",
                src.display()
            ))
        })?;
        let dest = rtl_dir.join(file_name);
        if copy_overlay(&src, &dest)? {
            log::info!("custom-rtl: using {} for {}", src.display(), dest.display());
        } else {
            log::info!(
                "custom-rtl: added {} from {}",
                dest.display(),
                src.display()
            );
        }
    }
    warn_unimplemented_templates(&templates, &generated, rtl_dir);
    Ok(())
}

/// Shells elaborate but do no computation. Warn about byte-identical
/// copies left in the final tree, even when no overlay was supplied.
fn warn_unimplemented_templates(templates: &Templates, generated: &Path, rtl_dir: &Path) {
    let unimplemented: Vec<_> = templates
        .keys()
        .filter_map(|module| {
            let file = format!("{module}.v");
            let template = fs_err::read(generated.join(&file));
            let packaged = fs_err::read(rtl_dir.join(file));
            (template.ok()? == packaged.ok()?).then_some(module.as_str())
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

/// Overlay `src` onto `dest`. Returns `true` if `dest` already existed
/// and `false` if it was newly added. Identical source and destination
/// files are left untouched, including symbolic and hard-link aliases.
fn copy_overlay(src: &Path, dest: &Path) -> Result<bool> {
    let replaced = dest.try_exists()?;
    #[cfg(unix)]
    if replaced {
        use std::os::unix::fs::MetadataExt as _;

        // Canonical paths miss hard links. Metadata follows symbolic links
        // without requiring read permission on a write-only destination.
        let source = fs_err::metadata(src)?;
        let destination = fs_err::metadata(dest)?;
        if (source.dev(), source.ino()) == (destination.dev(), destination.ino()) {
            return Ok(true);
        }
    }
    fs_err::copy(src, dest)?;
    Ok(replaced)
}

fn module_port_shape(module: &VerilogModule) -> BTreeMap<&str, (Direction, Option<&Width>)> {
    module
        .ports
        .iter()
        .map(|port| (port.name.as_str(), (port.direction, port.width.as_ref())))
        .collect()
}

/// Check named template replacements. Helpers are allowed and every
/// diagnostic here is advisory.
fn check_custom_rtl_format(path: &Path, generated: &Path, templates: &Templates) {
    let file = path.display();
    if path.extension().is_none_or(|ext| ext != "v") {
        return log::warn!("custom-rtl: skip format check for non-verilog file {file}");
    }
    let Ok(src) = fs_err::read_to_string(path) else {
        return log::warn!("custom-rtl: skipping format check for unreadable verilog {file}");
    };
    let top = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or_default();
    let Ok(module) = VerilogModule::parse_top(&src, top) else {
        return log::warn!("custom-rtl: skipping format check for unparsable verilog {file}");
    };
    if !templates.contains_key(&module.name) {
        return;
    }
    let template = generated.join(format!("{}.v", module.name));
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
    fn expands_files_and_dirs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("a.v");
        write(&file, "module a(); endmodule\n");
        let sub = dir.path().join("sub");
        fs_err::create_dir_all(&sub).expect("mkdir");
        let nested = sub.join("b.v");
        write(&nested, "module b(); endmodule\n");

        let expanded = expand_custom_rtl_paths(&[file.clone(), sub]).expect("expand");
        assert!(expanded.contains(&file));
        assert!(expanded.contains(&nested));
    }

    #[test]
    fn rejects_missing_path() {
        let err =
            expand_custom_rtl_paths(&[PathBuf::from("/nope")]).expect_err("missing path must fail");
        assert!(matches!(err, CliError::InvalidArg(ref m) if m.contains("does not exist")));
    }

    #[test]
    fn copy_overlay_reports_pre_copy_destination_state() {
        let dir = tempfile::tempdir().expect("tempdir");
        let src = dir.path().join("src.v");
        let dest = dir.path().join("dest.v");
        write(&src, "first");

        assert!(
            !copy_overlay(&src, &dest).unwrap(),
            "first copy must be an add"
        );
        assert_eq!(fs_err::read_to_string(&dest).unwrap(), "first");

        write(&src, "second");
        assert!(
            copy_overlay(&src, &dest).unwrap(),
            "second copy must be a replace"
        );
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

        for path in [&src, &hard_link, &symbolic_link, &rtl_dir] {
            apply_pack_overlays(dir.path(), &rtl_dir, std::slice::from_ref(path))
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

    #[test]
    fn pack_custom_rtl_unknown_module_name_is_copied_through() {
        let dir = tempfile::tempdir().expect("tempdir");
        let rtl_dir = dir.path().join("rtl");
        fs_err::create_dir_all(&rtl_dir).expect("mkdir rtl");

        let src = dir.path().join("Helper.v");
        write(&src, "module Helper(); endmodule\n");

        write(&dir.path().join("templates_info.json"), r#"{"Foo":[]}"#);
        apply_pack_overlays(dir.path(), &rtl_dir, &[src])
            .expect("unknown helper module must be copied through, not rejected");
        assert!(
            rtl_dir.join("Helper.v").is_file(),
            "helper .v file must end up in the rtl dir",
        );
    }

    #[test]
    fn empty_templates_info_accepts_any_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let rtl_dir = dir.path().join("rtl");
        fs_err::create_dir_all(&rtl_dir).expect("mkdir rtl");
        let src = dir.path().join("Anything.v");
        write(&src, "module Anything(); endmodule\n");
        write(&dir.path().join("templates_info.json"), "{}");
        apply_pack_overlays(dir.path(), &rtl_dir, &[src]).expect("no templates → no check");
    }
}
