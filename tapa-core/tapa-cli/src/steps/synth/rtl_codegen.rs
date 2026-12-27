//! Drive `tapa_codegen::render_rtl` against the HLS-produced Verilog
//! and persist the resulting RTL tree under `<work_dir>/rtl/`, plus
//! custom-RTL port shells under `<work_dir>/template/`.

use std::borrow::Borrow;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use tapa_codegen::render_rtl;
use tapa_codegen::rtl_state::TopologyWithRtl;
use tapa_ir::transforms::FlatProjection;
use tapa_ir::{task::TaskLevel, Design, FloorplanResult, SynthTarget};
use tapa_rtl::VerilogModule;

use super::hls_run::{self, list_hdl_files, task_hls_dir, HDL_DIR};
use crate::error::{CliError, Result};

use camino::Utf8PathBuf;

pub type TaskHdlInputs = BTreeMap<String, Vec<Utf8PathBuf>>;

/// Parse and attach every HLS task's exact top module without writing outputs.
///
/// Floorplanning needs the RTL interface shapes before it solves placement,
/// while code generation needs the same parsed modules afterwards. Keeping
/// preparation separate lets both phases share one authoritative parse.
pub fn prepare_rtl_state<D: Borrow<Design>>(
    design: D,
    hdl_inputs: &TaskHdlInputs,
    projection: Option<FlatProjection>,
) -> Result<TopologyWithRtl<D>> {
    let mut state = TopologyWithRtl::from(design);
    state.flat_projection = projection;
    let design = state.design.borrow();

    for (task_name, task) in &design.tasks {
        if task.synth != SynthTarget::Hls {
            continue;
        }
        let files = hdl_inputs.get(task_name).ok_or_else(|| {
            CliError::Codegen(format!(
                "missing HLS Verilog inputs for task `{task_name}`; run `synth` first",
            ))
        })?;
        let module_path = pick_top_verilog(files, task_name).ok_or_else(|| {
            CliError::Codegen(format!(
                "HLS Verilog inputs for task `{task_name}` do not contain the expected \
                 top module file `{task_name}.v`; run `synth` again",
            ))
        })?;
        let source = fs::read_to_string(module_path)?;
        let mut parsed = VerilogModule::parse(&source).map_err(|e| {
            CliError::Codegen(format!(
                "cannot parse HLS Verilog `{}` for task `{task_name}`: {e}",
                module_path.as_str(),
            ))
        })?;
        if parsed.name != *task_name {
            return Err(CliError::Codegen(format!(
                "HLS top file `{}` declares module `{}` instead of the expected `{task_name}`",
                module_path, parsed.name,
            )));
        }
        if task_name != &design.top || design.target == tapa_ir::Target::XilinxHls {
            if let Err(error) = attach_bindings(module_path, task, &mut parsed) {
                log::warn!("cannot use optional interface report for `{task_name}`, resolving by declaration: {error}");
            }
        }
        // Each key comes directly from the design's unique task definitions.
        state.module_map.insert(task_name.clone(), parsed.into());
    }

    Ok(state)
}

// Older HLS versions and saved fixtures can lack the aggregate report.
// Use a binding only when the matching module declares the full interface.
fn attach_bindings(
    path: &camino::Utf8Path,
    task: &tapa_ir::Task,
    module: &mut VerilogModule,
) -> Result<()> {
    let Some(root) = path.parent().and_then(camino::Utf8Path::parent) else {
        return Ok(());
    };
    let xml = root.join(hls_run::REPORT_DIR).join("csynth.xml");
    if !task
        .ports
        .iter()
        .any(|port| port.cat.is_stream() || port.cat == tapa_ir::ArgCategory::AsyncMmap)
        || !xml.try_exists()?
    {
        return Ok(());
    }
    let pins: std::collections::HashMap<_, _> = module
        .ports
        .iter()
        .map(|pin| (tapa_rtl::module::identifier(&pin.name), pin.direction))
        .collect();
    let (fifos, leaf) = tapa_xilinx::tools::hls::report::port_bindings(
        &fs::read(xml)?,
        &module.name,
        task,
        |pin, dir| pins.get(pin) == Some(&dir.into()),
    )?;
    module.fifos = fifos.into();
    module.leaf_ports = leaf.map(Into::into);
    Ok(())
}

/// Stage both generated trees before invalidating a previous publication.
/// Some inputs can come from the current RTL directory.
pub struct StagedRtl<'a> {
    work_dir: &'a Path,
    staged: tempfile::TempDir,
}

impl StagedRtl<'_> {
    pub fn publish(self) -> Result<()> {
        publish_rtl_tree(self.work_dir, Some(self.staged.path()))
    }
}

/// A full build without a PL kernel publishes neither generated tree.
pub(super) fn publish_rtl_tree(work_dir: &Path, staged: Option<&Path>) -> Result<()> {
    for directory in ["rtl", "template"] {
        let destination = work_dir.join(directory);
        if destination.try_exists()? {
            fs::remove_dir_all(&destination)?;
        }
        if let Some(source) = staged.map(|root| root.join(directory)) {
            if source.try_exists()? {
                fs::rename(source, destination)?;
            }
        }
    }
    Ok(())
}

/// Generate and check the complete RTL manifest without replacing any outputs.
pub fn stage_rtl_tree<'a>(
    work_dir: &'a Path,
    state: &TopologyWithRtl<impl Borrow<Design>>,
    hdl_inputs: &TaskHdlInputs,
    candidate: Option<&FloorplanResult>,
) -> Result<StagedRtl<'a>> {
    fs::create_dir_all(work_dir)?;
    let staged = tempfile::tempdir_in(work_dir)?;
    let rtl_dir = staged.path().join("rtl");
    fs::create_dir_all(&rtl_dir)?;

    let design = state.design.borrow();
    let manifest = render_rtl(state, candidate).map_err(|error| {
        CliError::Codegen(format!(
            "tapa-codegen `generate` failed for task `{}`: {error}",
            design.top
        ))
    })?;

    crate::util::write_sources(staged.path(), &manifest.files())?;
    drop(manifest);
    if let Some(top) = state
        .module_map
        .get(&design.top)
        .filter(|top| !top.fifos.is_empty())
    {
        let task = &design.tasks[&design.top];
        let bindings: BTreeMap<_, _> = task
            .ports
            .iter()
            .filter(|p| p.cat.is_stream())
            .flat_map(|port| {
                port.stream_names()
                    .zip(port.kernel_arg_names(tapa_ir::Target::XilinxHls))
            })
            .filter_map(|(lane, arg)| Some((arg, top.fifos.get(lane.as_ref())?)))
            .collect();
        let file = format!("{}.{}", design.top, tapa_ir::port::FIFO_BINDINGS_EXTENSION);
        fs::write(rtl_dir.join(file), serde_json::to_vec(&bindings)?)?;
    }
    // A helper shared by several tasks must have identical contents.
    // Only an instrumented upper task can differ from its input module.
    let mut buf = PathBuf::new();
    for (task_name, files) in hdl_inputs {
        let header = state.module_map.get(task_name);
        let upper = state
            .data_design()
            .tasks
            .get(task_name)
            .is_some_and(|task| task.synth == SynthTarget::Hls && task.level == TaskLevel::Upper);
        for src in files {
            let Some(name) = src.file_name() else {
                continue;
            };
            let parsed = header.filter(|_| name.strip_suffix(".v") == Some(task_name));
            let dest = crate::util::source_path(&rtl_dir, name, &mut buf);
            let bytes = if dest.try_exists()? {
                let bytes = fs::read(src)?;
                if !(upper && parsed.is_some()) && bytes != fs::read(dest)? {
                    return Err(CliError::Codegen(format!(
                        "conflicting HDL files for `rtl/{name}`: `{src}` differs from the staged file"
                    )));
                }
                bytes
            } else {
                tapa_xilinx::copy_file(src, dest)?;
                if parsed.is_none() {
                    continue;
                }
                fs::read(dest)?
            };
            if parsed.is_some_and(|module| bytes != module.source().as_bytes()) {
                return Err(CliError::Codegen(format!(
                    "HLS module `{src}` changed after its RTL interface was parsed"
                )));
            }
        }
    }
    Ok(StagedRtl { work_dir, staged })
}

/// Return the same topology used to emit the published RTL.
pub(super) fn generate_rtl_tree(
    work_dir: &Path,
    design: Design,
    hdl_inputs: &TaskHdlInputs,
    projection: Option<FlatProjection>,
) -> Result<TopologyWithRtl> {
    let state = prepare_rtl_state(design, hdl_inputs, projection)?;
    stage_rtl_tree(work_dir, &state, hdl_inputs, None)?.publish()?;
    Ok(state)
}

/// Reconstruct [`TaskHdlInputs`] from the on-disk HLS output, for a re-run of
/// codegen (e.g. the floorplan step) that no longer has the live HLS results.
///
/// Every HLS task — the top and every leaf, since synth runs HLS for all
/// non-`Ignore` tasks — has its Verilog and generator sidecars under
/// `<work_dir>/hls/<task>/verilog`.
pub fn collect_hdl_inputs(work_dir: &Path, design: &Design) -> Result<TaskHdlInputs> {
    let mut inputs = TaskHdlInputs::new();
    for (task_name, task) in &design.tasks {
        if task.synth != SynthTarget::Hls {
            continue;
        }
        let dir = task_hls_dir(work_dir, task_name).join(HDL_DIR);
        let files = list_hdl_files(&dir)?;
        if pick_top_verilog(&files, task_name).is_none() {
            return Err(CliError::MissingState {
                name: format!("HLS top module `{task_name}.v` (run `synth` again)"),
                path: dir.join(format!("{task_name}.v")).into_std_path_buf(),
            });
        }
        inputs.insert(task_name.clone(), files);
    }
    Ok(inputs)
}

/// Write the typed port list of each `synth == ignore` task to
/// `<work_dir>/templates_info.json`. `--custom-rtl` at pack time keys
/// off the task names; the values are the same `tapa_ir::Port` schema
/// the rest of the pipeline speaks.
pub(super) fn write_templates_info(work_dir: &Path, pl: Option<&Design>) -> Result<()> {
    let templates: BTreeMap<_, _> = pl
        .into_iter()
        .flat_map(|design| &design.tasks)
        .filter(|(_, t)| t.synth == SynthTarget::Ignore)
        .map(|(name, t)| (name, &t.ports))
        .collect();
    let bytes = serde_json::to_vec(&templates)?;
    crate::state::json::write_bytes_atomic(work_dir, "templates_info.json", &bytes)?;
    Ok(())
}

fn pick_top_verilog<'a>(files: &'a [Utf8PathBuf], task_name: &str) -> Option<&'a Utf8PathBuf> {
    let expected = format!("{task_name}.v");
    files
        .iter()
        .find(|path| path.file_name() == Some(expected.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    use tapa_ir::{ArgCategory, SynthTarget, Task};

    use crate::steps::synth::fixtures;
    use crate::testutil::{port, task};

    fn write_stub_module(dir: &Path, task_name: &str) -> Utf8PathBuf {
        let path = dir.join(format!("{task_name}.v"));
        fs::write(&path, fixtures::stub_module(task_name)).expect("write HLS module");
        Utf8PathBuf::from_path_buf(path).expect("UTF-8 path")
    }

    fn write_stub_inputs(dir: &Path, task_names: &[&str]) -> TaskHdlInputs {
        task_names
            .iter()
            .map(|task_name| {
                (
                    (*task_name).to_string(),
                    vec![write_stub_module(dir, task_name)],
                )
            })
            .collect()
    }

    #[test]
    fn templates_info_empty_for_vadd() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_templates_info(dir.path(), Some(&fixtures::vadd_design())).expect("write");
        let raw = fs::read_to_string(dir.path().join("templates_info.json")).expect("read");
        assert_eq!(raw, "{}");
    }

    #[test]
    fn generate_rtl_tree_copies_verilog_support_assets() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut hdl_inputs = write_stub_inputs(dir.path(), &["Add", "VecAdd"]);
        generate_rtl_tree(dir.path(), fixtures::vadd_design(), &hdl_inputs, None)
            .expect("generate");

        let rtl_dir = dir.path().join("rtl");
        let fifo = fs::read_to_string(rtl_dir.join("fifo.v")).expect("fifo.v");
        assert!(fifo.contains("module fifo"), "got:\n{fifo}");
        assert!(rtl_dir.join("fifo_srl.v").is_file());
        assert!(rtl_dir.join("fifo_bram.v").is_file());
        assert!(rtl_dir.join("fifo_fwd.v").is_file());
        assert!(rtl_dir.join("axis_adapter.v").is_file());
        let hs_pipeline =
            fs::read_to_string(rtl_dir.join("tapa_hs_pipeline.v")).expect("pipeline asset");
        assert!(hs_pipeline.contains("module tapa_hs_pipeline"));

        hdl_inputs
            .get_mut("Add")
            .unwrap()
            .push(write_stub_module(dir.path(), "fifo"));
        let Err(err) = generate_rtl_tree(dir.path(), fixtures::vadd_design(), &hdl_inputs, None)
        else {
            panic!("conflicting HDL files must fail generation");
        };
        assert!(err.to_string().contains("rtl/fifo.v"), "{err}");
        assert_eq!(fs::read_to_string(rtl_dir.join("fifo.v")).unwrap(), fifo);
    }

    #[test]
    fn reconstructed_hdl_inputs_copy_generator_sidecars() {
        let dir = tempfile::tempdir().expect("tempdir");
        let work_dir = dir.path().join("work");
        for task_name in ["Add", "VecAdd"] {
            let hdl_dir = work_dir.join("hls").join(task_name).join("verilog");
            fs::create_dir_all(&hdl_dir).expect("create HLS output directory");
            write_stub_module(&hdl_dir, task_name);
        }
        let generator = work_dir.join("hls/Add/verilog/Add_sort_ip.tcl");
        fs::write(&generator, "create_ip -module_name Add_sort_ip\n")
            .expect("write generator sidecar");
        let shared = work_dir.join("hls/VecAdd/verilog/Add_sort_ip.tcl");
        fs::copy(&generator, &shared).unwrap();

        let inputs =
            collect_hdl_inputs(&work_dir, &fixtures::vadd_design()).expect("collect HLS outputs");
        assert!(
            inputs["Add"].iter().any(|path| path == &generator),
            "reconstructed inputs must retain non-Verilog generator assets"
        );

        let candidate_dir = dir.path().join("candidate");
        fs::create_dir(&candidate_dir).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&work_dir, candidate_dir.join("rtl")).unwrap();
        generate_rtl_tree(&candidate_dir, fixtures::vadd_design(), &inputs, None)
            .expect("emit candidate RTL");
        assert!(generator.is_file());
        assert!(!work_dir.join("Add_sort_ip.tcl").exists());
        assert_eq!(
            fs::read_to_string(candidate_dir.join("rtl/Add_sort_ip.tcl"))
                .expect("read copied generator sidecar"),
            "create_ip -module_name Add_sort_ip\n"
        );
        // A helper with a shared basename must agree across HLS runs.
        fs::write(&shared, "create_ip -module_name Other\n").unwrap();
        let Err(err) = generate_rtl_tree(&candidate_dir, fixtures::vadd_design(), &inputs, None)
        else {
            panic!("conflicting HDL files must fail generation");
        };
        assert!(err.to_string().contains("rtl/Add_sort_ip.tcl"), "{err}");

        // Rerunning after HLS drops an IP must also drop its packaged sidecar.
        fs::remove_file(&generator).unwrap();
        fs::remove_file(&shared).unwrap();
        let inputs = collect_hdl_inputs(&work_dir, &fixtures::vadd_design()).unwrap();
        fs::create_dir_all(candidate_dir.join("template")).unwrap();
        fs::write(candidate_dir.join("template/Removed.v"), "old shell").unwrap();
        generate_rtl_tree(&candidate_dir, fixtures::vadd_design(), &inputs, None).unwrap();
        assert!(!candidate_dir.join("rtl/Add_sort_ip.tcl").exists());
        assert!(!candidate_dir.join("template/Removed.v").exists());
        assert!(candidate_dir.join("rtl/Add.v").is_file());
    }

    fn ignored_task(name: &str) -> Task {
        Task {
            srcs: Vec::new(),
            ports: vec![port("n", ArgCategory::Scalar, "uint64_t", 64)],
            synth: SynthTarget::Ignore,
            ..task(name)
        }
    }

    #[test]
    fn generate_rtl_tree_writes_ignored_task_template_and_placeholder() {
        let mut design = fixtures::vadd_design();
        design
            .tasks
            .insert("Add_Upper".into(), ignored_task("Add_Upper"));
        let top = design.tasks.get_mut("VecAdd").expect("top task");
        let mut calls = fixtures::instances(1);
        calls[0]
            .args
            .insert("n".into(), tapa_ir::Arg::named("1", ArgCategory::Scalar));
        top.tasks = BTreeMap::from([("Add_Upper".into(), calls)]);
        let dir = tempfile::tempdir().expect("tempdir");
        let hdl_inputs = write_stub_inputs(dir.path(), &["Add", "VecAdd"]);

        generate_rtl_tree(dir.path(), design, &hdl_inputs, None).expect("generate");
        let template_path = dir.path().join("template/Add_Upper.v");
        let placeholder_path = dir.path().join("rtl/Add_Upper.v");
        let template = fs::read_to_string(&template_path).expect("author template");
        let placeholder = fs::read_to_string(&placeholder_path).expect("package placeholder");
        let top = fs::read_to_string(dir.path().join("rtl/VecAdd.v")).expect("generated top");

        assert!(template.contains("module Add_Upper"), "got:\n{template}");
        assert!(template.contains("input wire [63:0] n"), "got:\n{template}");
        assert_eq!(placeholder, template);
        assert!(
            top.contains("Add_Upper Add_Upper_0"),
            "top should instantiate the ignored task:\n{top}",
        );
        assert!(
            !dir.path().join("rtl/Add_Upper_template.v").exists(),
            "the authoring copy belongs under work/template, not rtl/",
        );
    }

    fn invalid_input(file: &str, module: &str) -> CliError {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(file);
        fs::write(&path, format!("module {module}; endmodule\n")).unwrap();
        let mut inputs = write_stub_inputs(dir.path(), &["VecAdd"]);
        inputs.insert(
            "Add".into(),
            vec![Utf8PathBuf::from_path_buf(path).unwrap()],
        );
        let Err(error) = prepare_rtl_state(fixtures::vadd_design(), &inputs, None) else {
            panic!("{file} declaring {module} cannot stand in for the Add task");
        };
        error
    }

    #[test]
    fn prepare_requires_each_hls_tasks_exact_top_module() {
        let error = invalid_input("Add.sv", "Add");
        assert!(
            error.to_string().contains("Add.v"),
            "the diagnostic must name the expected top module: {error}",
        );
    }

    #[test]
    fn prepare_rejects_wrong_module_name_in_exact_top_file() {
        let error = invalid_input("Add.v", "Add_helper");
        assert!(
            error.to_string().contains("Add_helper")
                && error.to_string().contains("expected `Add`"),
            "the diagnostic must identify both module names: {error}",
        );
    }

    #[test]
    fn prepared_state_is_reused_for_emission() {
        let dir = tempfile::tempdir().expect("tempdir");
        let inputs = write_stub_inputs(dir.path(), &["Add", "VecAdd"]);
        let state = prepare_rtl_state(fixtures::vadd_design(), &inputs, None).expect("prepare");
        assert_eq!(state.module_map.len(), 2, "both HLS modules are attached");

        stage_rtl_tree(dir.path(), &state, &inputs, None)
            .expect("stage")
            .publish()
            .expect("emit");
        assert!(dir.path().join("rtl/VecAdd.v").is_file());
        assert!(dir.path().join("rtl/VecAdd_fsm.v").is_file());

        // An implementation sweep can reuse the parsed headers after HLS
        // files have changed. Never publish a different leaf or upper body.
        for task in ["Add", "VecAdd"] {
            let path = &inputs[task][0];
            let original = fs::read(path).unwrap();
            fs::write(path, format!("module {task}(input other); endmodule")).unwrap();
            let Err(error) = stage_rtl_tree(dir.path(), &state, &inputs, None) else {
                panic!("accepted a changed {task} after preparation");
            };
            assert!(error.to_string().contains(&format!("{task}.v")), "{error}");
            fs::write(path, original).unwrap();
        }
    }

    #[test]
    fn templates_info_emits_typed_ports_for_ignore_tasks() {
        let mut design = fixtures::vadd_design();
        design.tasks.insert("Stub".into(), ignored_task("Stub"));
        let dir = tempfile::tempdir().expect("tempdir");
        write_templates_info(dir.path(), Some(&design)).expect("write");
        let raw = fs::read_to_string(dir.path().join("templates_info.json")).expect("read");
        let parsed: serde_json::Value = serde_json::from_str(&raw).expect("parse");
        assert_eq!(parsed["Stub"][0]["cat"], "scalar");
        assert_eq!(parsed["Stub"][0]["name"], "n");
        assert_eq!(parsed["Stub"][0]["type"], "uint64_t");
        assert_eq!(parsed["Stub"][0]["width"], 64);
    }
}
