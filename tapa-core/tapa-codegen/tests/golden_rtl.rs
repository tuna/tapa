//! Compare the plain and floorplanned RTL for each golden design.
//! Both renders use the same `design.json` and `inputs/`. A `floorplanned/`
//! directory adds a saved plan and a second `expected/` tree. The `_assets`
//! case checks the shared support RTL once.
//!
//! Regenerate with `TAPA_BLESS_GOLDEN=1` and review every change.
//! Only trailing whitespace is normalized.

use std::collections::BTreeMap;
use std::env;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use tapa_codegen::render_rtl;
use tapa_codegen::rtl_state::TopologyWithRtl;
use tapa_ir::{transforms::flatten_with_origins, Design};
use walkdir::WalkDir;

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()))
}

fn prepare<'g>(dir: &Path, design: &'g Design) -> TopologyWithRtl<&'g Design> {
    let name = dir.display();
    let mut state = TopologyWithRtl::from(design);
    for (task, definition) in &design.tasks {
        if definition.synth != tapa_ir::SynthTarget::Hls {
            continue;
        }
        let path = dir.join("inputs").join(format!("{task}.v"));
        let module = tapa_rtl::VerilogModule::parse(&read(&path))
            .unwrap_or_else(|e| panic!("cannot parse {}: {e}", path.display()));
        assert_eq!(&module.name, task, "wrong module in {}", path.display());
        state
            .attach_module(module)
            .unwrap_or_else(|e| panic!("[{name}] cannot attach {task}: {e}"));
    }
    state
}

fn read_blessed(expected: &Path) -> BTreeMap<String, String> {
    WalkDir::new(expected)
        .into_iter()
        .map(|e| e.expect("read golden tree"))
        .filter(|entry| !entry.file_type().is_dir())
        .map(|entry| {
            let path = entry.path();
            let key = path
                .strip_prefix(expected)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            (key, read(path))
        })
        .collect()
}

/// Report missing and extra files, then the first differing line per file.
fn compare<'a>(expected: &Path, files: impl Iterator<Item = (&'a str, &'a str)>) -> String {
    if !expected.is_dir() {
        return format!(
            "missing blessed tree {}, bless it with TAPA_BLESS_GOLDEN=1",
            expected.display()
        );
    }
    let mut blessed = read_blessed(expected);
    let mut differences = String::new();
    for (path, content) in files {
        let Some(expected) = blessed.remove(path) else {
            writeln!(differences, "  newly emitted file (not blessed): {path}").unwrap();
            continue;
        };
        let mut actual = lines(content);
        let mut expected = lines(&expected);
        let mut line = 1_usize;
        loop {
            match (expected.next(), actual.next()) {
                (None, None) => break,
                (a, b) if a == b => line += 1,
                (a, b) => {
                    writeln!(
                        differences,
                        "  {path}: first difference at line {line}\n    expected: {}\n    actual:   {}",
                        a.unwrap_or("<eof>"),
                        b.unwrap_or("<eof>"),
                    ).unwrap();
                    break;
                }
            }
        }
    }
    let mut report = String::new();
    for path in blessed.keys() {
        writeln!(report, "  blessed-only file (no longer emitted): {path}").unwrap();
    }
    report.push_str(&differences);
    report
}

fn check<'a>(
    dir: &Path,
    files: impl Iterator<Item = (&'a str, &'a str)>,
    bless: bool,
    failures: &mut String,
) {
    let expected = dir.join("expected");
    let name = dir.display();
    if !bless {
        let report = compare(&expected, files);
        if !report.is_empty() {
            write!(failures, "case `{name}`:\n{report}").unwrap();
        }
        return;
    }
    if expected.is_dir() {
        fs::remove_dir_all(&expected)
            .unwrap_or_else(|e| panic!("[{name}] cannot clear {}: {e}", expected.display()));
    }
    let mut bytes = 0;
    let mut count = 0_usize;
    for (relative, content) in files {
        let path = expected.join(relative);
        fs::create_dir_all(path.parent().expect("blessed file has a parent"))
            .unwrap_or_else(|e| panic!("[{name}] cannot create {}: {e}", path.display()));
        let mut normalized = String::with_capacity(content.len());
        for line in lines(content) {
            writeln!(normalized, "{line}").unwrap();
        }
        bytes += normalized.len();
        count += 1;
        fs::write(&path, normalized)
            .unwrap_or_else(|e| panic!("[{name}] cannot bless {}: {e}", path.display()));
    }
    println!("blessed [{name}] {count} files ({bytes} bytes normalized)");
}

/// Trim trailing whitespace on each line and ignore extra trailing blank lines.
fn lines(content: &str) -> impl Iterator<Item = &str> {
    content.trim_end().split('\n').map(str::trim_end)
}

#[test]
fn golden_rtl_matches_blessed() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../testdata/golden");
    let assets = root.join("_assets");
    let mut cases = BTreeMap::new();
    for entry in fs::read_dir(&root).expect("read golden root") {
        let dir = entry.expect("golden root entry").path();
        if !dir.is_dir() || dir == assets {
            continue;
        }
        let design = Design::from_json(&read(&dir.join("design.json")))
            .unwrap_or_else(|e| panic!("{}: {e}", dir.display()));
        let mut state = prepare(&dir, &design);
        let unplaced =
            render_rtl(&state, None).unwrap_or_else(|e| panic!("{}: {e}", dir.display()));
        let placed = dir.join("floorplanned");
        cases.insert(dir, unplaced);
        if placed.is_dir() {
            let plan = serde_json::from_str(&read(&placed.join("floorplan.json")))
                .unwrap_or_else(|e| panic!("{}: {e}", placed.display()));
            state.flat_projection = Some(
                flatten_with_origins(&design)
                    .unwrap_or_else(|e| panic!("{}: {e}", placed.display())),
            );
            let manifest = render_rtl(&state, Some(&plan))
                .unwrap_or_else(|e| panic!("{}: {e}", placed.display()));
            cases.insert(placed, manifest);
        }
    }
    assert!(
        !cases.is_empty(),
        "no golden cases found under {}",
        root.display()
    );

    // Finish generation for every case before replacing any blessed tree.
    let bless = env::var("TAPA_BLESS_GOLDEN").is_ok_and(|value| value == "1");
    let mut failures = String::new();
    for (dir, manifest) in &cases {
        check(dir, manifest.design_files(), bless, &mut failures);
    }
    check(
        &assets,
        tapa_codegen::support_assets::files(),
        bless,
        &mut failures,
    );
    if bless {
        println!(
            "TAPA_BLESS_GOLDEN=1: rewrote the blessed trees of {} case(s); \
                  review the diff before committing",
            cases.len()
        );
        return;
    }
    assert!(
        failures.is_empty(),
        "golden RTL drift detected:\n{failures}\n\
         If this change is intentional, re-bless with: TAPA_BLESS_GOLDEN=1 \\\n  \
         cargo test -p tapa-codegen --test golden_rtl"
    );
    println!(
        "golden RTL: {} case(s) match their blessed trees",
        cases.len()
    );
}
