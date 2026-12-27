//! `.xo` packaging: kernel.xml + Vivado `package_xo`.
//!
//! The kernel ABI provides the XML, bus associations and SLASH registers.
//! [`run_vivado`] runs the packaging script. [`pack_xo`] normalizes the
//! archive with the same pass exposed by [`redact_xo`].

use crate::ToolValue;
use askama::Template;
use camino::{Utf8Path, Utf8PathBuf};
use typed_builder::TypedBuilder;

use crate::error::{Result, XilinxError};
use crate::platform::device::DeviceInfo;
use crate::platform::kernel_xml::{project_kernel_xml, BusIfaces, KernelXmlArgs, SlashAbi};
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
    /// The output file for [`pack_xo`] or the output directory for [`pack_ip`].
    pub kernel_out_path: Utf8PathBuf,
    /// Optional bus parameters keyed by the M-AXI argument name, without a
    /// prefix. Merge all blocks for each physical interface in argument
    /// order. Conflicting values for the same parameter are rejected.
    #[builder(default)]
    pub m_axi_params: Vec<(String, Vec<(String, String)>)>,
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

/// Build the `.xo` for the given inputs using the provided runner.
///
/// 1. Allocate a staging tempdir and emit `kernel.xml` into it.
/// 2. Render the packaging TCL with the kernel's `bus_ifaces` and
///    `-part` argument, and invoke Vivado via
///    [`run_vivado`].
/// 3. Require a fresh `.xo` in a private staging directory.
/// 4. Bundle reports and redact the archive before replacing `kernel_out_path`.
///
/// `tclargs` to Vivado: `$tmpdir $hdl_dir $xo_file $kernel_xml_path`.
pub fn pack_xo(runner: &dyn ToolRunner, inputs: &PackageXoInputs) -> Result<Utf8PathBuf> {
    Ok(run_vivado_packaging(runner, inputs, Product::Xo { redact: true })?.path)
}

#[derive(Clone, Copy)]
enum Product {
    Ip,
    Xo { redact: bool },
}

/// A packaged IP and the metadata produced for the same Vivado invocation.
#[derive(Debug)]
pub struct PackagedIp {
    pub path: Utf8PathBuf,
    pub kernel_xml: String,
    pub hls_data: String,
}

fn run_vivado_packaging(
    runner: &dyn ToolRunner,
    inputs: &PackageXoInputs,
    product: Product,
) -> Result<PackagedIp> {
    if !inputs.hdl_dir.is_dir() {
        return Err(XilinxError::KernelXml(format!(
            "pack_xo hdl_dir does not exist: {}",
            inputs.hdl_dir.as_str()
        )));
    }
    let output = crate::util::absolutize(&inputs.kernel_out_path);
    let tmp = tempfile::tempdir()?;
    let kernel_xml_path = crate::util::utf8(tmp.path().join("kernel.xml"));
    let abi = project_kernel_xml(&inputs.kernel_xml)?;
    let kernel_xml = abi.xml()?;
    std::fs::write(&kernel_xml_path, &kernel_xml)?;
    let bus_ifaces = abi.bus_ifaces(&inputs.m_axi_params)?;
    let (hls_data, registers) = match product {
        Product::Xo { .. } => (String::new(), None),
        Product::Ip => {
            let slash = abi.slash_abi()?;
            (slash.hls_data()?, Some(slash))
        }
    };
    let tcl = PackageScript {
        inputs,
        bus_ifaces,
        registers,
    }
    .render()
    .map_err(|e| XilinxError::Template(e.to_string()))?;
    drop(abi);

    let run = |target: &Utf8Path| {
        let tmp_path = crate::util::utf8(tmp.path());
        let inv = ToolInvocation {
            args: [&tmp_path, &inputs.hdl_dir, target, &kernel_xml_path]
                .map(ToolValue::path)
                .into(),
            cwd: Some(tmp_path.clone()),
            uploads: vec![inputs.hdl_dir.clone(), tmp_path.clone(), kernel_xml_path],
            downloads: vec![match product {
                Product::Ip => tmp_path,
                Product::Xo { .. } => target.to_owned(),
            }],
            ..ToolInvocation::new("vivado")
        };
        run_vivado(runner, &tcl, inv)
    };
    if let Product::Xo { redact } = product {
        crate::publish_zip(
            inputs.kernel_out_path.as_std_path(),
            XilinxError::XoRedaction,
            |staged, _| {
                let staged = Utf8Path::from_path(staged).ok_or_else(|| {
                    XilinxError::XoRedaction(format!("non-UTF-8 staging path for {output}"))
                })?;
                run(staged)?;
                if !staged.symlink_metadata().is_ok_and(|m| m.is_file()) {
                    return Err(XilinxError::XoRedaction(format!(
                        "pack_xo: Vivado returned success but {output} is missing"
                    )));
                }
                if redact {
                    redact::rewrite_xo(staged, &output, &inputs.report_paths)?;
                }
                Ok(())
            },
        )?;
    } else {
        let parent = output.parent().ok_or_else(|| {
            XilinxError::XoRedaction(format!("package output has no parent: {output}"))
        })?;
        std::fs::create_dir_all(parent)?;
        run(&output)?;
        let source = tmp.path().join("tmp_ip_dir");
        let component = source.join("component.xml");
        if !component.symlink_metadata().is_ok_and(|m| m.is_file()) {
            return Err(XilinxError::XoRedaction(format!(
                "pack_ip: Vivado returned success but {} is missing or is not a regular file",
                component.display()
            )));
        }
        if output.exists() {
            return Err(XilinxError::XoRedaction(format!(
                "pack_ip output directory already exists: {output}"
            )));
        }
        // A failed copy must not leave a partially packaged IP directory.
        let stage = tempfile::tempdir_in(parent)?;
        crate::util::copy_tree(&crate::util::utf8(source), &crate::util::utf8(stage.path()))?;
        fs_err::rename(stage.path(), &output)?;
    }
    Ok(PackagedIp {
        path: output,
        kernel_xml,
        hls_data,
    })
}

/// Package an IP-XACT directory through `ipx::save_core`, without `package_xo`.
/// SLASH uses this directory directly. Vitis continues through [`pack_xo`].
pub fn pack_ip(runner: &dyn ToolRunner, inputs: &PackageXoInputs) -> Result<PackagedIp> {
    run_vivado_packaging(runner, inputs, Product::Ip)
}

/// Same as [`pack_xo`] but returns the raw Vivado-produced `.xo`
/// without running the reproducibility redaction pass. Primarily
/// useful for tests that need a pre-redaction artifact to exercise
/// [`redact::redact_xo`] directly.
#[doc(hidden)] // public only for integration tests
pub fn pack_xo_without_redaction(
    runner: &dyn ToolRunner,
    inputs: &PackageXoInputs,
) -> Result<Utf8PathBuf> {
    Ok(run_vivado_packaging(runner, inputs, Product::Xo { redact: false })?.path)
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

    fn minimal_inputs(hdl_dir: Utf8PathBuf, kernel_out_path: Utf8PathBuf) -> PackageXoInputs {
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
            .kernel_out_path(kernel_out_path)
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
            check_xo("out.xo".into());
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
        let inputs = minimal_inputs(
            Utf8PathBuf::from("/nonexistent/tapa-pack-xo-hdl"),
            Utf8PathBuf::from("/tmp/k.xo"),
        );
        let err = pack_xo(&runner, &inputs).unwrap_err();
        assert!(matches!(err, XilinxError::KernelXml(_)));
    }

    #[test]
    fn pack_xo_drives_vivado_and_redacts() {
        let tmp = tempfile::tempdir().unwrap();
        check_xo(crate::util::utf8(tmp.path()).join("k.xo"));
    }

    fn check_xo(requested: Utf8PathBuf) {
        let expected = crate::util::utf8(std::env::current_dir().unwrap()).join(&requested);
        let dir = expected.parent().unwrap();
        let hdl_dir = dir.join("hdl");
        std::fs::create_dir(&hdl_dir).unwrap();
        std::fs::write(hdl_dir.join("top.v"), b"// stub RTL\n").unwrap();
        let staged = dir.join("staged.xo");
        crate::util::write_xo(&staged, DATED_XO);
        let runner = MockToolRunner::new();
        runner.push_ok("vivado", ToolOutput::default());
        runner.attach_output(std::fs::read(staged).unwrap());
        let out = pack_xo(&runner, &minimal_inputs(hdl_dir, requested)).unwrap();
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
        let inputs = minimal_inputs(dir.clone(), dir.join("kernel.xo"));
        let output = &inputs.kernel_out_path;
        crate::util::write_xo(output, &[("previous.txt", "ok")]);
        let previous = std::fs::read(output).unwrap();
        let runner = MockToolRunner::new();
        runner.push_ok("vivado", ToolOutput::default());
        let missing = pack_xo(&runner, &inputs).unwrap_err().to_string();
        assert!(missing.contains("is missing") && missing.contains(output.as_str()));
        runner.push_ok("vivado", ToolOutput::default());
        runner.attach_output(b"truncated archive");
        let corrupt = pack_xo(&runner, &inputs).unwrap_err().to_string();
        assert!(corrupt.contains("zip archive") && corrupt.contains(output.as_str()));
        assert_eq!(std::fs::read(output).unwrap(), previous);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
    }

    #[test]
    fn format_package_xo_tcl_substitutes_placeholders() {
        let mut inputs = minimal_inputs(".".into(), "k.xo".into());
        inputs.kernel_xml.top_name = "my_kernel".into();
        let abi = project_kernel_xml(&inputs.kernel_xml).unwrap();
        let tcl = PackageScript {
            inputs: &inputs,
            bus_ifaces: abi.bus_ifaces(&[]).unwrap(),
            registers: None,
        }
        .render()
        .unwrap();
        assert!(tcl.contains("-kernel_name my_kernel"));
        assert!(tcl.contains("set_property top my_kernel"));
        assert!(tcl.contains("-part xcu250-figd2104-2L-e"));
        assert!(tcl.contains("-busif m_axi_gmem0 -clock ap_clk"));
        // Nothing left unsubstituted.
        assert!(!tcl.contains("{top_name}"));
        assert!(!tcl.contains("{bus_ifaces}"));
        assert!(!tcl.contains("{part_num}"));
    }

    #[test]
    fn shared_memory_ports_keep_argument_offsets_and_merge_parameters() {
        let mut kernel = minimal_inputs(".".into(), "k.xo".into()).kernel_xml;
        kernel.ports[0].port = "bank[2]".into();
        kernel
            .ports
            .push(port("a", PortCategory::IStream, 32, "int"));
        kernel.ports.push(KernelXmlPort {
            name: "other".into(),
            ..kernel.ports[0].clone()
        });
        let abi = project_kernel_xml(&kernel).unwrap();
        let params = |value: &str| {
            vec![
                ("gmem0".into(), vec![("OFFSET".into(), "SLAVE".into())]),
                (
                    "other".into(),
                    vec![
                        ("OFFSET".into(), value.into()),
                        ("HAS_BURST".into(), "0".into()),
                    ],
                ),
            ]
        };
        let tcl = abi.bus_ifaces(&params("SLAVE")).unwrap().to_string();
        assert!(tcl.contains("-busif s_axi_control -clock ap_clk"));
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
        let conflict = abi.bus_ifaces(&params("DIRECT")).unwrap_err().to_string();
        assert!(conflict.contains("m_axi_bank_2") && conflict.contains("OFFSET"));
        let mut repeated = params("SLAVE");
        repeated.push(("other".into(), vec![("HAS_BURST".into(), "1".into())]));
        let conflict = abi.bus_ifaces(&repeated).unwrap_err().to_string();
        assert!(conflict.contains("m_axi_bank_2") && conflict.contains("HAS_BURST"));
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
    fn slash_pack_saves_and_copies_ip_without_packaging_an_xo() {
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
        let output = Utf8PathBuf::from_path_buf(dir.path().join("impl/ip")).unwrap();
        let inputs = minimal_inputs(hdl, output.clone());
        let missing = MockToolRunner::new();
        missing.push_ok("vivado", ToolOutput::default());
        let error = pack_ip(&missing, &inputs).unwrap_err();
        assert!(error.to_string().contains("component.xml"));
        assert!(!output.exists());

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

        assert_eq!(packaged.path, output);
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
        assert!(std::fs::read_dir(output.parent().unwrap())
            .unwrap()
            .all(|entry| entry.unwrap().path() == output.as_std_path()));
    }
}
