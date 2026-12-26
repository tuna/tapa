//! Compare each `testdata/golden/<case>` design's generated RTL and custom
//! templates with its `expected/` tree. The shared `_assets` case covers
//! embedded support files once. HLS inputs live under `inputs/` and the
//! optional `floorplan.json` applies to the flattened graph.
//!
//! To regenerate, run this test with `TAPA_BLESS_GOLDEN=1` and review every
//! change against the intended RTL. Only trailing whitespace is normalized.

use std::collections::BTreeMap;
use std::env;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use tapa_codegen::rtl_state::TopologyWithRtl;
use tapa_codegen::{generate_rtl, ArtifactManifest};

struct GoldenCase {
    name: String,
    dir: PathBuf,
}

impl GoldenCase {
    fn new(dir: PathBuf) -> Self {
        let name = dir
            .file_name()
            .expect("case dir name")
            .to_string_lossy()
            .into_owned();
        Self { name, dir }
    }

    fn generate(&self) -> ArtifactManifest {
        let name = &self.name;
        let read = |file: &str| {
            fs::read_to_string(self.dir.join(file))
                .unwrap_or_else(|e| panic!("[{name}] cannot read {file}: {e}"))
        };
        let design = tapa_ir::Design::from_json(&read("design.json"))
            .unwrap_or_else(|e| panic!("[{name}] design.json does not parse: {e}"));
        let mut state = if self.dir.join("floorplan.json").is_file() {
            let flat = tapa_ir::flatten(&design)
                .unwrap_or_else(|e| panic!("[{name}] flatten failed: {e}"));
            let mut state = TopologyWithRtl::new(flat);
            state.floorplan = Some(
                serde_json::from_str(&read("floorplan.json"))
                    .unwrap_or_else(|e| panic!("[{name}] floorplan.json does not parse: {e}")),
            );
            state
        } else {
            TopologyWithRtl::new(design)
        };
        let tasks: Vec<_> = state
            .design
            .tasks
            .iter()
            .filter(|(_, task)| task.synth == tapa_ir::SynthTarget::Hls)
            .map(|(name, _)| name.clone())
            .collect();
        for task in tasks {
            let path = self.dir.join("inputs").join(format!("{task}.v"));
            assert!(
                path.is_file(),
                "[{name}] missing HLS input fixture {} for HLS task `{task}`",
                path.display()
            );
            let source = fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("[{name}] cannot read {}: {e}", path.display()));
            let module = tapa_rtl::VerilogModule::parse(&source)
                .unwrap_or_else(|e| panic!("[{name}] cannot parse {}: {e}", path.display()));
            assert_eq!(
                module.name,
                task,
                "[{name}] {} declares module `{}` instead of `{task}`",
                path.display(),
                module.name
            );
            state
                .attach_module(&task, module)
                .unwrap_or_else(|e| panic!("[{name}] cannot attach {task}: {e}"));
        }
        generate_rtl(&mut state).unwrap_or_else(|e| panic!("[{name}] generate_rtl failed: {e}"))
    }

    fn read_blessed(&self, expected: &Path) -> BTreeMap<String, String> {
        let name = &self.name;
        let mut blessed = BTreeMap::new();
        let mut stack = vec![expected.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir)
                .unwrap_or_else(|e| panic!("[{name}] cannot list {}: {e}", dir.display()))
            {
                let path = entry.expect("expected entry").path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    let relative = path
                        .strip_prefix(expected)
                        .expect("entry lives under expected/")
                        .to_string_lossy()
                        .replace('\\', "/");
                    let content = fs::read_to_string(&path)
                        .unwrap_or_else(|e| panic!("[{name}] cannot read {}: {e}", path.display()));
                    blessed.insert(relative, content);
                }
            }
        }
        blessed
    }

    /// Report missing and extra files, then the first differing line per file.
    fn compare<'a>(
        &self,
        expected: &Path,
        files: impl Iterator<Item = (&'a String, &'a String)>,
    ) -> String {
        if !expected.is_dir() {
            return format!(
                "[{}] missing blessed tree {}; bless it with TAPA_BLESS_GOLDEN=1",
                self.name,
                expected.display()
            );
        }
        let mut blessed = self.read_blessed(expected);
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
        &self,
        files: impl Iterator<Item = (&'a String, &'a String)>,
        bless: bool,
        failures: &mut String,
    ) {
        let expected = self.dir.join("expected");
        let name = &self.name;
        if !bless {
            let report = self.compare(&expected, files);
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
        if name == "_assets" {
            println!("blessed [_assets]: {count} files");
        } else {
            println!("blessed [{name}]: {count} files ({bytes} bytes normalized)");
        }
    }
}

/// Trim trailing whitespace on each line and ignore extra trailing blank lines.
fn lines(content: &str) -> impl Iterator<Item = &str> {
    content.trim_end().split('\n').map(str::trim_end)
}

#[test]
fn golden_rtl_matches_blessed() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../testdata/golden");
    let mut cases: Vec<_> = fs::read_dir(&root)
        .unwrap_or_else(|e| panic!("cannot list golden root {}: {e}", root.display()))
        .map(|entry| entry.expect("golden root entry").path())
        .filter(|path| path.join("design.json").is_file())
        .map(GoldenCase::new)
        .collect();
    cases.sort_by(|a, b| a.name.cmp(&b.name));
    assert!(
        !cases.is_empty(),
        "no golden cases found under {}",
        root.display()
    );
    let assets = root.join("_assets");
    let bless = env::var("TAPA_BLESS_GOLDEN").is_ok_and(|value| value == "1");

    // Finish generation for every case before replacing any blessed tree.
    let manifests: Vec<_> = cases.iter().map(GoldenCase::generate).collect();
    let mut failures = String::new();
    for (case, manifest) in cases.iter().zip(&manifests) {
        case.check(manifest.design_files(), bless, &mut failures);
    }
    if assets.is_dir() {
        GoldenCase::new(assets).check(manifests[0].support_asset_files(), bless, &mut failures);
    }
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
