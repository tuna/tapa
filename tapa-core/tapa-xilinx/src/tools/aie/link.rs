//! The `v++` link of a design whose top runs on the AI Engine, with no PL
//! kernel: `--link` on `libadf.a` alone, then `--package` for SD boot with
//! the AI Engine cores left for the host to start, then TAPA's argument list
//! added to the xclbin as `USER_METADATA`, where the runtime reads it. The
//! `.xsa` stays beside the xclbin: packaging an SD image reads it.

use camino::{Utf8Path, Utf8PathBuf};
use typed_builder::TypedBuilder;

use crate::error::{Result, XilinxError};
use crate::runtime::process::{ToolInvocation, ToolRunner};
use crate::tools::{
    remove_stale_output, run_checked, validate_input, vitis, LinkFiles, LinkOutput,
};
use crate::ToolValue;

#[derive(Debug, Clone, TypedBuilder)]
pub struct AieLinkJob {
    pub platform: String,
    /// Hardware emulation (`hw_emu`) instead of hardware.
    pub emulation: bool,
    /// Vivado synthesizes the platform IP even when there is no PL kernel.
    #[builder(default = vitis::DEFAULT_VIVADO_THREADS)]
    pub vivado_threads: u32,
    pub libadf: Utf8PathBuf,
    /// The JSON the runtime reads from the xclbin.
    pub arguments: Utf8PathBuf,
    /// The tool working directory, which keeps the intermediate files.
    pub work_dir: Utf8PathBuf,
    pub output_xclbin: Utf8PathBuf,
    #[builder(default = "v++".to_string())]
    pub vpp: String,
}

/// The `.xsa` a link leaves beside `xclbin`.
#[must_use]
pub fn xsa(xclbin: &Utf8Path) -> Utf8PathBuf {
    xclbin.with_extension("xsa")
}

const PACKAGED_XCLBIN: &str = "packaged.xclbin";

fn products(files: &mut LinkFiles, output: &Utf8Path) -> Result<Utf8PathBuf> {
    if let Some(parent) = output.parent() {
        fs_err::create_dir_all(parent)?;
    }
    let xsa = xsa(output);
    files.output(output)?;
    files.output(&xsa)?;
    Ok(xsa)
}

/// Choose a work directory before extracting a graph and argument list.
/// Neither extraction nor the subsequent link may replace the source ZIP.
/// Preserve existing PL inputs even though this link ignores their settings.
pub fn archive_work_dir<'a>(
    archive: &std::path::Path,
    inputs: impl IntoIterator<Item = &'a std::path::Path>,
    work: &Utf8Path,
    output: &Utf8Path,
    [graph, arguments]: [&str; 2],
) -> Result<Utf8PathBuf> {
    let mut files = LinkFiles::new(XilinxError::VitisLink);
    files.protect(archive)?;
    for input in inputs {
        // Unused PL options do not require a file. Preserve the links
        // leading to one even when the last link has no target.
        if input.exists() && !input.is_dir() {
            files.protect(input)?;
        } else {
            files.protect_links(input)?;
        }
    }
    fs_err::create_dir_all(work)?;
    let (dir, staging) = files.scratch(work, &[graph, arguments, PACKAGED_XCLBIN])?;
    products(&mut files, &crate::tools::link_destination(output)?)?;
    Ok(staging.map_or(dir, |stage| crate::util::utf8(stage.keep())))
}

/// The embedded host starts the graph after writing its runtime parameters.
/// The caller can package a boot image later with the matching XSA and host.
pub(in crate::tools) fn sd_package(inv: ToolInvocation, work: &Utf8Path) -> ToolInvocation {
    inv.option("--package.boot_mode", "sd")
        .arg("--package.defer_aie_run")
        .arg("--package.no_image")
        .option("--package.out_dir", ToolValue::path(work.join("package")))
}

/// Links, packages and annotates the graph, returning the xclbin.
pub fn link(runner: &dyn ToolRunner, job: &AieLinkJob) -> Result<LinkOutput> {
    vitis::validate_vpp(&job.vpp, job.vivado_threads)?;
    // The tools run in the work directory, where a relative path would land.
    let work = crate::util::absolutize(&job.work_dir);
    let output = crate::tools::link_destination(&job.output_xclbin)?;
    let mut files = LinkFiles::new(XilinxError::VitisLink);
    let libadf = files.input(&job.libadf, "AI Engine graph")?;
    let arguments = files.input(&job.arguments, "argument list")?;
    let platform = crate::platform::device::vpp_platform(&job.platform)?;
    fs_err::create_dir_all(&work)?;
    let xsa = products(&mut files, &output)?;
    let (package_dir, _staging) = files.scratch(&work, &[PACKAGED_XCLBIN])?;
    let packaged = package_dir.join(PACKAGED_XCLBIN);
    for stale in [&output, &xsa, &packaged] {
        remove_stale_output(stale)?;
    }
    let vpp = |step| {
        vitis::vpp(&job.vpp, step, job.emulation)
            .option("--platform", platform.clone())
            .arg("--save-temps")
    };
    let link = vitis::vivado_args(vpp("--link"), job.emulation, job.vivado_threads)
        .option("--temp_dir", ToolValue::path(work.join("link.tmp")))
        .output_option("--output", ToolValue::path(&xsa))
        .input_arg(ToolValue::path(&libadf));
    let package = sd_package(vpp("--package"), &work)
        .option("--temp_dir", ToolValue::path(work.join("package.tmp")))
        .output_option("--output", ToolValue::path(&packaged))
        .input_arg(ToolValue::path(&xsa))
        .input_arg(ToolValue::path(libadf));
    let annotate = ToolInvocation::new("xclbinutil")
        .arg("--input")
        .input_arg(ToolValue::path(&packaged))
        .arg("--add-section")
        .input_arg(ToolValue::prefixed_path("USER_METADATA:RAW:", arguments))
        .output_option("--output", ToolValue::path(&output))
        .arg("--force");
    let (mut stdout, mut stderr) = (String::new(), String::new());
    for (inv, product, label) in [
        (link, &xsa, "linked XSA"),
        (package, &packaged, "packaged xclbin"),
        (annotate, &output, "xclbin"),
    ] {
        let out = run_checked(runner, &inv.with_cwd_and_home(&work))?;
        validate_input(product, label, XilinxError::VitisLink)?;
        stdout.push_str(&out.stdout);
        stderr.push_str(&out.stderr);
    }
    Ok(LinkOutput {
        bitstream: output,
        requested_mhz: 0,
        recorded_mhz: 0.0,
        timing: None,
        stdout,
        stderr,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MockToolRunner, ToolOutput};

    fn job(dir: &tempfile::TempDir) -> AieLinkJob {
        let root = crate::util::utf8(dir.path());
        fs_err::write(root.join("libadf.a"), "graph").expect("graph");
        fs_err::write(root.join("arguments.json"), "[]").expect("arguments");
        AieLinkJob::builder()
            .platform("xilinx_vck190_base_202520_1".into())
            .emulation(false)
            .vivado_threads(1)
            .libadf(root.join("libadf.a"))
            .arguments(root.join("arguments.json"))
            .work_dir(root.join("work"))
            .output_xclbin(root.join("kernel.xclbin"))
            .build()
    }

    #[test]
    fn link_uses_absolute_paths_and_selects_vivado_options_by_target() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut job = job(&dir);
        job.output_xclbin = "aie-link-test.xclbin".into();
        let platform = crate::util::utf8(dir.path().join("my.board"));
        fs_err::create_dir(&platform).unwrap();
        let descriptor = platform.join("design.xpfm");
        fs_err::write(&descriptor, "").unwrap();
        job.platform = platform.into_string();
        for emulation in [false, true] {
            job.emulation = emulation;
            let runner = MockToolRunner::new();
            runner.push_failure("v++", 1, "stop after the first step");
            link(&runner, &job).expect_err("the link step fails");
            let args = runner.calls()[0].local_args();
            assert!(args
                .windows(2)
                .any(|w| w == ["--platform", descriptor.as_str()]));
            let output = args.iter().skip_while(|arg| *arg != "--output").nth(1);
            let output = output.expect("--output");
            assert!(Utf8Path::new(output).is_absolute(), "{output}");
            let jobs = args
                .iter()
                .skip_while(|arg| *arg != "--vivado.synth.jobs")
                .nth(1);
            assert_eq!(jobs.map(String::as_str), (!emulation).then_some("1"));
            assert_eq!(
                args.iter()
                    .any(|arg| arg.ends_with("xelab.more_options={--cc clang}")),
                emulation
            );
        }
    }

    fn tools(missing: Option<usize>) -> MockToolRunner {
        let runner = MockToolRunner::new();
        for (step, tool) in ["v++", "v++", "xclbinutil"].into_iter().enumerate() {
            runner.push_ok(tool, ToolOutput::default());
            if missing != Some(step) {
                runner.attach_output(tool.as_bytes());
            }
        }
        runner
    }

    #[test]
    fn missing_products_stop_the_link_even_on_retries() {
        let dir = tempfile::tempdir().unwrap();
        let mut job = job(&dir);
        job.output_xclbin = job.work_dir.join("sub/../packaged.xclbin");
        for missing in 0..3 {
            link(&tools(None), &job).expect("the final path may use the scratch name");
            let runner = tools(Some(missing));
            link(&runner, &job).expect_err("every stage must produce its output");
            assert_eq!(runner.calls().len(), missing + 1);
            assert!(!job.output_xclbin.exists());
        }
    }

    #[test]
    fn scratch_names_and_conflicting_outputs_preserve_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let mut job = job(&dir);
        job.work_dir = crate::util::utf8(dir.path());
        job.arguments = job.work_dir.join("packaged.xclbin");
        fs_err::write(&job.arguments, "metadata").unwrap();
        link(&tools(None), &job).unwrap();
        assert_eq!(fs_err::read_to_string(&job.arguments).unwrap(), "metadata");
        job.output_xclbin = job.libadf.clone();
        let runner = tools(None);
        link(&runner, &job).expect_err("the output would remove the graph");
        assert!(runner.calls().is_empty());
        assert_eq!(fs_err::read_to_string(&job.libadf).unwrap(), "graph");
    }

    #[cfg(unix)]
    #[test]
    fn output_symlinks_are_replaced_only_if_the_input_does_not_use_them() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let mut job = job(&dir);
        let alias = dir.path().join("alias");
        symlink(dir.path(), &job.output_xclbin).unwrap();
        symlink(&job.output_xclbin, &alias).unwrap();
        let graph = job.libadf.clone();
        job.libadf = crate::util::utf8(alias.join("libadf.a"));
        let runner = tools(None);
        link(&runner, &job).expect_err("would break the path to the graph");
        assert!(runner.calls().is_empty());
        assert_eq!(fs_err::read_to_string(&job.libadf).unwrap(), "graph");

        job.libadf = graph;
        link(&runner, &job).expect("an unrelated symlink may be unlinked");
        fs_err::remove_file(&job.output_xclbin).unwrap();
        let unrelated = dir.path().join("unrelated");
        symlink(&unrelated, &job.output_xclbin).unwrap();
        link(&tools(None), &job).unwrap();
        assert!(!unrelated.exists());

        fs_err::remove_file(&job.output_xclbin).unwrap();
        fs_err::write(&unrelated, "previous").unwrap();
        symlink(&unrelated, &job.output_xclbin).unwrap();
        job.output_xclbin = crate::relative::from_cwd(&job.output_xclbin);
        link(&tools(None), &job).unwrap();
        assert_eq!(fs_err::read_to_string(unrelated).unwrap(), "previous");
        assert_eq!(
            fs_err::read_to_string(job.output_xclbin).unwrap(),
            "xclbinutil"
        );
    }
}
