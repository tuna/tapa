//! `.xo` packaging: kernel.xml + Vivado `package_xo`.
//!
//! The kernel ABI provides the XML, bus associations and SLASH registers.
//! [`run_vivado`] runs the packaging script. [`pack_xo`] normalizes the
//! archive with the same pass exposed by [`redact_xo`].

use crate::{publish_zip, ToolValue};
use askama::Template;
use camino::{Utf8Path, Utf8PathBuf};
use typed_builder::TypedBuilder;

use crate::error::{Result, XilinxError};
use crate::platform::device::DeviceInfo;
use crate::platform::kernel_xml::{
    project_kernel_xml, AxiParameters, BusIfaces, KernelXmlArgs, SlashAbi,
};
use crate::runtime::process::{ToolInvocation, ToolRunner};
use crate::tools::vivado::run_vivado;

mod redact;
pub use redact::redact_xo;

/// Inputs to Vivado packaging, shared by Vitis XO and SLASH IP builds.
#[derive(Debug, Clone, TypedBuilder)]
pub struct PackageXoInputs {
    /// Directory of Verilog/SystemVerilog sources glob'd by the TCL.
    pub hdl_dir: Utf8PathBuf,
    pub device_info: DeviceInfo,
    /// Vivado and kernel.xml use the same top name and port declarations.
    pub kernel_xml: KernelXmlArgs,
    /// The low-level builder leaves bus attributes unchanged unless requested.
    #[builder(default = AxiParameters::ByArgument(Default::default()))]
    pub m_axi_params: AxiParameters,
    /// Extra HLS report files to append under the packaged `.xo`'s
    /// `report/` tree before redaction. Each entry is `(source_path,
    /// archive_name)` — the archive name is taken verbatim, so the
    /// caller is responsible for namespacing per-task reports (e.g.
    /// `report/<task>/<file>`). Per-task paths let downstream
    /// inspection tooling disambiguate same-basename
    /// reports across tasks (`csynth.rpt`, `csynth.xml`, …). Empty →
    /// skip the bundle step.
    #[builder(default)]
    pub report_paths: Vec<(Utf8PathBuf, String)>,
}

#[derive(Template)]
#[template(path = "package_xo.tcl.j2", escape = "none")]
struct PackageScript<'a> {
    inputs: &'a PackageXoInputs,
    bus_ifaces: BusIfaces<'a>,
    registers: Option<SlashAbi<'a>>,
}

/// Package the kernel, bundle its reports, and redact the fresh XO before
/// publishing it at `path`. The returned path is absolute.
pub fn pack_xo(
    runner: &dyn ToolRunner,
    inputs: &PackageXoInputs,
    path: &Utf8Path,
) -> Result<Utf8PathBuf> {
    build_xo(runner, inputs, path, true)
}

/// Produce the raw Vivado XO to test the standalone redaction pass.
#[doc(hidden)]
pub fn pack_xo_without_redaction(
    runner: &dyn ToolRunner,
    inputs: &PackageXoInputs,
    path: &Utf8Path,
) -> Result<Utf8PathBuf> {
    build_xo(runner, inputs, path, false)
}

/// A private IP-XACT tree and metadata from one Vivado invocation.
/// Consume the tree before dropping the package and its working directory.
#[derive(Debug)]
pub struct PackagedIp {
    pub work_dir: tempfile::TempDir,
    pub kernel_xml: String,
    pub hls_data: String,
}

impl PackagedIp {
    pub fn path(&self) -> std::path::PathBuf {
        self.work_dir.path().join("tmp_ip_dir")
    }
}

/// Save the SLASH IP directly with `ipx::save_core`.
pub fn pack_ip(runner: &dyn ToolRunner, inputs: &PackageXoInputs) -> Result<PackagedIp> {
    let (package, tcl) = prepare(inputs, true)?;
    run_package(runner, inputs, &package, &tcl, None)?;
    let component = package.path().join("component.xml");
    if !component.symlink_metadata().is_ok_and(|m| m.is_file()) {
        return Err(XilinxError::XoRedaction(format!(
            "pack_ip: Vivado returned success but {} is missing or is not a regular file",
            component.display()
        )));
    }
    Ok(package)
}

fn build_xo(
    runner: &dyn ToolRunner,
    inputs: &PackageXoInputs,
    path: &Utf8Path,
    redact: bool,
) -> Result<Utf8PathBuf> {
    let (package, tcl) = prepare(inputs, false)?;
    let output = super::artifact_path(path)?;
    publish_zip(path.as_ref(), XilinxError::XoRedaction, |staged, dest| {
        super::vitis::check_xo_sidecars(path, dest)?;
        let staged = Utf8Path::from_path(staged).ok_or_else(|| {
            XilinxError::XoRedaction(format!("non-UTF-8 staging path for {output}"))
        })?;
        run_package(runner, inputs, &package, &tcl, Some(staged))?;
        if !staged.symlink_metadata().is_ok_and(|m| m.is_file()) {
            return Err(XilinxError::XoRedaction(format!(
                "pack_xo: Vivado returned success but {output} is missing"
            )));
        }
        if redact {
            redact::rewrite_xo(staged, &output, &inputs.report_paths)?;
        }
        Ok(())
    })?;
    Ok(output)
}

fn prepare(inputs: &PackageXoInputs, slash: bool) -> Result<(PackagedIp, String)> {
    if !inputs.hdl_dir.is_dir() {
        return Err(XilinxError::KernelXml(format!(
            "pack_xo hdl_dir does not exist: {}",
            inputs.hdl_dir.as_str()
        )));
    }
    let work_dir = tempfile::tempdir()?;
    let abi = project_kernel_xml(&inputs.kernel_xml)?;
    let kernel_xml = abi.xml()?;
    std::fs::write(work_dir.path().join("kernel.xml"), &kernel_xml)?;
    let bus_ifaces = abi.bus_ifaces(&inputs.m_axi_params)?;
    let registers = slash.then(|| abi.slash_abi()).transpose()?;
    let hls_data = registers
        .as_ref()
        .map(SlashAbi::hls_data)
        .transpose()?
        .unwrap_or_default();
    let tcl = PackageScript {
        inputs,
        bus_ifaces,
        registers,
    }
    .render()
    .map_err(|e| XilinxError::Template(e.to_string()))?;
    Ok((
        PackagedIp {
            work_dir,
            kernel_xml,
            hls_data,
        },
        tcl,
    ))
}

fn run_package(
    runner: &dyn ToolRunner,
    inputs: &PackageXoInputs,
    package: &PackagedIp,
    tcl: &str,
    xo: Option<&Utf8Path>,
) -> Result<()> {
    let work = crate::util::utf8(package.work_dir.path());
    let xml = work.join("kernel.xml");
    // SLASH saves the IP under the working directory. Its Tcl never
    // reads the XO argument, so download the workspace itself.
    let target = xo.unwrap_or(&work);
    let inv = ToolInvocation {
        args: [&work, &inputs.hdl_dir, target, &xml]
            .map(ToolValue::path)
            .into(),
        cwd: Some(work.clone()),
        uploads: vec![inputs.hdl_dir.clone(), work.clone(), xml],
        downloads: vec![target.to_owned()],
        ..ToolInvocation::new("vivado")
    };
    run_vivado(runner, tcl, inv)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{kernel, port};
    use crate::platform::kernel_xml::{emit_kernel_xml, KernelXmlPort, PortCategory};
    use crate::runtime::process::{MockToolRunner, ToolOutput};

    pub(super) const DATED_XO: &[(&str, &str)] = &[
        (
            "ip/meta.xml",
            "<xilinx:coreCreationDateTime>2024-05-17T09:15:30Z</xilinx:coreCreationDateTime>",
        ),
        ("stub.txt", "ok"),
    ];

    pub(super) fn assert_redacted(path: &Utf8Path) {
        let mut zip = zip::ZipArchive::new(std::fs::File::open(path).unwrap()).unwrap();
        let xml = std::io::read_to_string(zip.by_name("ip/meta.xml").unwrap()).unwrap();
        assert!(xml.contains("1980-01-01T00:00:00Z"));
        assert_eq!(
            std::io::read_to_string(zip.by_name("stub.txt").unwrap()).unwrap(),
            "ok"
        );
    }

    fn minimal_inputs(hdl_dir: Utf8PathBuf) -> PackageXoInputs {
        PackageXoInputs::builder()
            .hdl_dir(hdl_dir)
            .device_info(DeviceInfo {
                part_num: "xcu250-figd2104-2L-e".into(),
                clock_period: tapa_ir::ClockPeriod::from_picoseconds(3330),
            })
            .kernel_xml(kernel(
                "k",
                [port("gmem0", PortCategory::MAxi, 512, "ap_uint<512>")],
            ))
            .build()
    }

    /// Vivado runs in a different directory. Resolve relative outputs
    /// against the caller's cwd before passing them to Tcl.
    #[test]
    fn relative_xo_output_is_absolutized_for_tclargs() {
        const CHILD_ENV: &str = "TAPA_TEST_RELATIVE_XO_OUTPUT_CHILD";
        if let Some(dir) = std::env::var_os(CHILD_ENV) {
            assert_eq!(
                std::env::current_dir().unwrap(),
                std::fs::canonicalize(dir).unwrap()
            );
            #[cfg(unix)]
            {
                std::fs::write("previous.xo", "old").unwrap();
                std::os::unix::fs::symlink("previous.xo", "out.xo").unwrap();
            }
            check_xo(Utf8Path::new("out.xo"));
            return;
        }

        // Give only this test a writable cwd. Check the artifact so a stale
        // --exact filter cannot silently run zero tests.
        let dir = tempfile::tempdir().unwrap();
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tools::package_xo::tests::relative_xo_output_is_absolutized_for_tclargs",
            ])
            .current_dir(dir.path())
            .env(CHILD_ENV, dir.path())
            .output()
            .expect("run isolated cwd test");
        assert!(
            child.status.success() && dir.path().join("out.xo").is_file(),
            "{child:?}"
        );
    }

    #[test]
    fn missing_hdl_dir_is_rejected() {
        let runner = MockToolRunner::new();
        let inputs = minimal_inputs("/nonexistent/tapa-pack-xo-hdl".into());
        let err = pack_xo(&runner, &inputs, Utf8Path::new("/tmp/k.xo")).unwrap_err();
        assert!(matches!(err, XilinxError::KernelXml(_)));
    }

    #[test]
    fn pack_xo_drives_vivado_and_redacts() {
        let tmp = tempfile::tempdir().unwrap();
        check_xo(&crate::util::utf8(tmp.path()).join("k.xo"));
    }

    fn check_xo(requested: &Utf8Path) {
        let expected = crate::util::utf8(std::env::current_dir().unwrap()).join(requested);
        let dir = expected.parent().unwrap();
        let hdl_dir = dir.join("hdl");
        std::fs::create_dir(&hdl_dir).unwrap();
        std::fs::write(hdl_dir.join("top.v"), b"// stub RTL\n").unwrap();
        let staged = dir.join("staged.xo");
        crate::util::write_xo(&staged, DATED_XO);
        let runner = MockToolRunner::new();
        runner.push_ok("vivado", ToolOutput::default());
        runner.attach_output(std::fs::read(staged).unwrap());
        let out = pack_xo(&runner, &minimal_inputs(hdl_dir), requested).unwrap();
        assert_eq!(out, expected);
        assert!(out.is_absolute() && out.is_file());

        let call = &runner.calls()[0];
        assert_eq!(call.program, "vivado");
        let [stage] = call.downloads.as_slice() else {
            panic!("expected only the staged XO to be downloaded");
        };
        assert_eq!(stage.file_name(), out.file_name());
        assert_ne!(stage, &out);
        assert!(stage.is_absolute() && !stage.exists());
        let args = call.local_args();
        let target = args.iter().position(|a| a == "-tclargs").unwrap() + 3;
        assert_eq!(args[target], stage.as_str());
        assert_eq!(call.args[target], ToolValue::path(stage));
        assert_redacted(&out);
    }

    #[test]
    fn xo_reruns_require_a_fresh_complete_archive() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = crate::util::utf8(tmp.path());
        let inputs = minimal_inputs(dir.clone());
        let output = &dir.join("kernel.xo");
        crate::util::write_xo(output, &[("previous.txt", "ok")]);
        let previous = std::fs::read(output).unwrap();
        let runner = MockToolRunner::new();
        runner.push_ok("vivado", ToolOutput::default());
        let missing = pack_xo(&runner, &inputs, output).unwrap_err().to_string();
        assert!(missing.contains("is missing") && missing.contains(output.as_str()));
        runner.push_ok("vivado", ToolOutput::default());
        runner.attach_output(b"truncated archive");
        let corrupt = pack_xo(&runner, &inputs, output).unwrap_err().to_string();
        assert!(corrupt.contains("zip archive") && corrupt.contains(output.as_str()));
        assert_eq!(std::fs::read(output).unwrap(), previous);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);

        #[cfg(unix)]
        {
            let alias = dir.join("alias.xo");
            std::os::unix::fs::symlink(output, alias.with_extension("aie.cfg")).unwrap();
            std::os::unix::fs::symlink("alias.aie.cfg", &alias).unwrap();
            let err = pack_xo(&runner, &inputs, &alias).unwrap_err();
            assert!(err.to_string().contains("alias.aie.cfg"));
            assert_eq!(std::fs::read(&alias).unwrap(), previous);
        }
    }

    #[test]
    fn format_package_xo_tcl_substitutes_placeholders() {
        let mut inputs = minimal_inputs(".".into());
        inputs.kernel_xml.top_name = "my_kernel".into();
        let abi = project_kernel_xml(&inputs.kernel_xml).unwrap();
        let tcl = PackageScript {
            inputs: &inputs,
            bus_ifaces: abi.bus_ifaces(&inputs.m_axi_params).unwrap(),
            registers: None,
        }
        .render()
        .unwrap();
        assert!(tcl.contains("-kernel_name my_kernel"));
        assert!(tcl.contains("set_property top my_kernel"));
        assert!(tcl.contains("-part xcu250-figd2104-2L-e"));
        assert!(tcl.contains("-busif m_axi_gmem0 -clock ap_clk"));
        assert!(!tcl.contains("add_bus_parameter"));
        // The order of these lists feeds both the IP manifest and XO content ID.
        let sorted = "[lsort [glob -nocomplain -directory $hdl_dir";
        assert!(tcl.contains(&format!("add_files {sorted} * ")));
        let (_, nested) = tcl.split_once(&format!("{sorted} *.tcl]]")).unwrap();
        assert!(nested.contains(&format!("{sorted} */*.tcl]]")));
        // Nothing left unsubstituted.
        assert!(!tcl.contains("{top_name}"));
        assert!(!tcl.contains("{bus_ifaces}"));
        assert!(!tcl.contains("{part_num}"));
    }

    #[test]
    fn shared_memory_ports_keep_argument_offsets_and_merge_parameters() {
        let mut kernel = minimal_inputs(".".into()).kernel_xml;
        kernel.ports[0].port = "bank[2]".into();
        kernel
            .ports
            .push(port("a", PortCategory::IStream, 32, "int"));
        kernel.ports.push(KernelXmlPort {
            name: "other".into(),
            ..kernel.ports[0].clone()
        });
        let abi = project_kernel_xml(&kernel).unwrap();
        let defaults = abi.bus_ifaces(&AxiParameters::Tapa).unwrap().to_string();
        assert_eq!(defaults.matches("ipx::add_bus_parameter").count(), 2);
        for key in ["HAS_BURST", "SUPPORTS_NARROW_BURST"] {
            assert!(defaults.contains(&format!(
                "value 0 [ipx::add_bus_parameter {key} [ipx::get_bus_interfaces m_axi_bank_2]]"
            )));
        }
        let params = |offset: &str, burst: &str| {
            let first = vec![("OFFSET".into(), "SLAVE".into())];
            let second = vec![
                ("OFFSET".into(), offset.into()),
                ("HAS_BURST".into(), "0".into()),
                ("HAS_BURST".into(), burst.into()),
            ];
            AxiParameters::ByArgument([("gmem0".into(), first), ("other".into(), second)].into())
        };
        let tcl = abi.bus_ifaces(&params("SLAVE", "0")).unwrap().to_string();
        assert!(tcl.contains("-busif a -clock ap_clk"));
        assert_eq!(tcl.matches("-busif m_axi_bank_2 -clock ap_clk").count(), 1);
        assert_eq!(tcl.matches("value SLAVE [ipx::add_bus_parameter OFFSET [ipx::get_bus_interfaces m_axi_bank_2]]").count(), 1);
        assert!(tcl.contains("value 0 [ipx::add_bus_parameter HAS_BURST"));
        let xml = abi.xml().unwrap();
        assert_eq!(xml.matches("<port name=\"m_axi_bank_2\"").count(), 1);
        for (id, offset) in [(0, "0x10"), (2, "0x1c")] {
            assert!(xml.contains(&format!(
                "id=\"{id}\" port=\"m_axi_bank_2\" size=\"0x8\" offset=\"{offset}\""
            )));
        }
        for (blocks, name) in [
            (params("DIRECT", "0"), "OFFSET"),
            (params("SLAVE", "1"), "HAS_BURST"),
        ] {
            let conflict = abi.bus_ifaces(&blocks).unwrap_err().to_string();
            assert!(conflict.contains("m_axi_bank_2") && conflict.contains(name));
        }
        kernel.ports[2].width = 64;
        assert!(emit_kernel_xml(&kernel)
            .unwrap_err()
            .to_string()
            .contains("conflicting data widths"));
        kernel.ports[2].port = "bank_2".into();
        assert!(emit_kernel_xml(&kernel)
            .unwrap_err()
            .to_string()
            .contains("both compile to"));
    }

    #[test]
    fn slash_pack_owns_the_saved_ip_without_packaging_an_xo() {
        struct SaveCoreRunner(fn(&Utf8Path));
        impl ToolRunner for SaveCoreRunner {
            fn run(&self, inv: &ToolInvocation) -> Result<ToolOutput> {
                let args = inv.local_args();
                let source = args
                    .windows(2)
                    .find(|args| args[0] == "-source")
                    .map(|args| &args[1])
                    .expect("Vivado Tcl source");
                let tcl = std::fs::read_to_string(source).expect("read Tcl");
                assert!(tcl.contains("ipx::save_core"));
                assert!(tcl.contains("ipx::add_register"));
                assert!(tcl.contains("lassign $tapa_register_entry"));
                assert!(tcl.contains("{gmem0_0 16}"));
                assert!(tcl.contains("{gmem0_1 20}"));
                assert!(!tcl.contains("package_xo"));
                let ip = inv.cwd.as_ref().expect("scratch cwd").join("tmp_ip_dir");
                std::fs::create_dir_all(ip.join("hdl")).expect("IP hdl");
                (self.0)(&ip.join("component.xml"));
                std::fs::write(ip.join("hdl/k.v"), "module k; endmodule").expect("HDL");
                Ok(ToolOutput::default())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let hdl = Utf8PathBuf::from_path_buf(dir.path().join("hdl")).unwrap();
        std::fs::create_dir(&hdl).unwrap();
        let inputs = minimal_inputs(hdl);
        let missing = MockToolRunner::new();
        missing.push_ok("vivado", ToolOutput::default());
        let error = pack_ip(&missing, &inputs).unwrap_err();
        assert!(error.to_string().contains("component.xml"));
        assert!(!missing.calls()[0].cwd.as_ref().unwrap().exists());

        #[cfg(unix)]
        {
            // A symlink resolves here but the archive walk includes only regular files.
            let linked = SaveCoreRunner(|path| {
                std::os::unix::fs::symlink("../kernel.xml", path).unwrap();
            });
            let error = pack_ip(&linked, &inputs).unwrap_err();
            assert!(error.to_string().contains("component.xml"));
        }
        let runner = SaveCoreRunner(|path| std::fs::write(path, "<component/>").unwrap());
        let packaged = pack_ip(&runner, &inputs).expect("package IP");

        let output = packaged.path();
        assert_eq!(
            packaged.kernel_xml,
            emit_kernel_xml(&inputs.kernel_xml).unwrap()
        );
        assert_eq!(
            packaged.hls_data,
            crate::emit_slash_hls_data(&inputs.kernel_xml).unwrap()
        );
        assert!(output.join("component.xml").is_file());
        assert_eq!(
            std::fs::read_to_string(output.join("hdl/k.v")).unwrap(),
            "module k; endmodule"
        );
        drop(packaged);
        assert!(!output.parent().unwrap().exists());
    }
}
