//! `.xo` packaging: kernel.xml + Vivado `package_xo`.
//!
//! The kernel ABI provides the XML, bus associations and SLASH registers.
//! `run_vivado` runs the packaging script and [`redact`] normalizes the archive.

use crate::ToolValue;
use camino::Utf8PathBuf;
use typed_builder::TypedBuilder;
use zip::write::SimpleFileOptions;

use crate::error::{Result, XilinxError};
use crate::platform::device::DeviceInfo;
use crate::platform::kernel_xml::{project_kernel_xml, KernelXmlArgs};
use crate::runtime::process::ToolRunner;
use crate::tools::vivado::{run_vivado, VivadoJob};

mod redact;
pub use redact::redact_xo;

/// Inputs to `.xo` packaging; the TCL template is rendered from these.
#[derive(Debug, Clone, TypedBuilder)]
pub struct PackageXoInputs {
    pub top_name: String,
    /// Directory of Verilog/SystemVerilog sources glob'd by the TCL.
    pub hdl_dir: Utf8PathBuf,
    pub device_info: DeviceInfo,
    pub kernel_xml: KernelXmlArgs,
    pub kernel_out_path: Utf8PathBuf,
    /// Optional bus parameters keyed by the M-AXI argument name, without a
    /// prefix. Arguments sharing a physical interface contribute parameters
    /// once. Conflicting values for the same parameter are rejected.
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

fn format_package_xo_tcl(
    top_name: &str,
    bus_ifaces: &str,
    registers: &str,
    part_num: &str,
    package_xo: bool,
) -> Result<String> {
    #[derive(askama::Template)]
    #[template(path = "package_xo.tcl.j2", escape = "none")]
    struct Template<'a> {
        top_name: &'a str,
        bus_ifaces: &'a str,
        registers: &'a str,
        package_xo: &'a str,
        part_arg: &'a str,
    }
    let part_arg = if part_num.is_empty() {
        String::new()
    } else {
        format!(" -part {part_num}")
    };
    let package_xo_command = package_xo.then(|| {
        format!(
            "package_xo -force -xo_path \"$xo_file\" -kernel_name {top_name} \\\n        -ip_directory ${{tmp_ip_dir}} -kernel_xml $kernel_xml_path"
        )
    });
    askama::Template::render(&Template {
        top_name,
        bus_ifaces,
        registers,
        package_xo: package_xo_command.as_deref().unwrap_or(""),
        part_arg: &part_arg,
    })
    .map_err(|e| XilinxError::Template(e.to_string()))
}

/// Build the `.xo` for the given inputs using the provided runner.
///
/// 1. Allocate a staging tempdir and emit `kernel.xml` into it.
/// 2. Render the packaging TCL with the kernel's `bus_ifaces` and
///    `-part` argument, and invoke Vivado via
///    [`run_vivado`].
/// 3. Require that Vivado has produced the `.xo` at `kernel_out_path`.
/// 4. Run [`redact::redact_xo`] on the output so two invocations on the same
///    inputs are byte-equal.
///
/// `tclargs` to Vivado: `$tmpdir $hdl_dir $xo_file $kernel_xml_path`.
pub fn pack_xo(runner: &dyn ToolRunner, inputs: &PackageXoInputs) -> Result<Utf8PathBuf> {
    let out = pack_xo_without_redaction(runner, inputs)?;
    // Bundle the HLS report files (report.{json,yaml} +
    // `report/*_csynth.xml`) into the packaged `.xo` before the
    // reproducibility redaction pass; downstream inspection tooling
    // reads these archived reports.
    if !inputs.report_paths.is_empty() {
        bundle_report_paths_into_xo(&out, &inputs.report_paths)?;
    }
    redact::redact_xo(&out)?;
    Ok(out)
}

/// Append each report into the `.xo` under its caller-provided archive
/// name. Any
/// existing archive entry with the same name is overwritten so callers
/// can use task-relative names (e.g. `report/<task>/csynth.xml`)
/// without colliding with the basename layout the raw `.xo` already
/// carries.
fn bundle_report_paths_into_xo(
    xo: &camino::Utf8Path,
    report_paths: &[(Utf8PathBuf, String)],
) -> Result<()> {
    use std::io::{Read, Write};
    let raw = std::fs::read(xo)?;
    let mut z_in = zip::ZipArchive::new(std::io::Cursor::new(raw)).map_err(|e| {
        XilinxError::XoRedaction(format!("cannot open `{xo}` as a zip archive: {e}"))
    })?;
    let tmp = tempfile::NamedTempFile::new_in(
        xo.parent()
            .unwrap_or_else(|| camino::Utf8Path::new("."))
            .as_std_path(),
    )?;
    let written: std::collections::HashSet<&str> =
        report_paths.iter().map(|(_, name)| name.as_str()).collect();
    {
        let mut z_out = zip::ZipWriter::new(tmp.reopen()?);
        let dir_opts = SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .unix_permissions(0o755);
        for i in 0..z_in.len() {
            let mut entry = z_in.by_index(i).map_err(|e| {
                XilinxError::XoRedaction(format!("cannot read entry {i} of `{xo}`: {e}"))
            })?;
            let name = entry
                .name()
                .map_err(|e| {
                    XilinxError::XoRedaction(format!(
                        "cannot read the name of entry {i} in `{xo}`: {e}"
                    ))
                })?
                .into_owned();
            if written.contains(name.as_str()) {
                continue;
            }
            if name.ends_with('/') {
                z_out.add_directory(&name, dir_opts).map_err(|e| {
                    XilinxError::XoRedaction(format!("cannot copy directory entry `{name}`: {e}"))
                })?;
                continue;
            }
            let file_opts = SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated)
                .unix_permissions(entry.unix_mode().unwrap_or(0o644) & 0o777);
            z_out.start_file(&name, file_opts).map_err(|e| {
                XilinxError::XoRedaction(format!(
                    "cannot start entry `{name}` in the bundled .xo: {e}"
                ))
            })?;
            let mut buf = Vec::new();
            entry.read_to_end(&mut buf)?;
            z_out.write_all(&buf)?;
        }
        for (rpt, name) in report_paths {
            if !rpt.is_file() {
                continue;
            }
            z_out
                .start_file(
                    name.clone(),
                    SimpleFileOptions::default()
                        .compression_method(zip::CompressionMethod::Deflated)
                        .unix_permissions(0o644),
                )
                .map_err(|e| {
                    XilinxError::XoRedaction(format!(
                        "cannot add report `{name}` to the bundled .xo: {e}"
                    ))
                })?;
            z_out.write_all(&std::fs::read(rpt)?)?;
        }
        z_out.finish().map_err(|e| {
            XilinxError::XoRedaction(format!("cannot finish writing the bundled .xo: {e}"))
        })?;
    }
    tmp.persist(xo).map_err(|e| {
        XilinxError::XoRedaction(format!(
            "cannot replace `{xo}` with the bundled archive: {e}"
        ))
    })?;
    // `NamedTempFile` creates at 0600 and `persist` keeps that mode, so the
    // packaged `.xo` would end up private to the building user while the
    // `.zip` from the `xilinx-hls` target — written through `File::create` —
    // is world-readable. Build outputs are shared (CI artifacts, group build
    // directories), so make the two agree.
    set_artifact_mode(xo)?;
    Ok(())
}

/// Give a produced artifact the permissions `File::create` would have under
/// the conventional `umask 022`. No-op off Unix.
#[cfg(unix)]
fn set_artifact_mode(path: &camino::Utf8Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644))?;
    Ok(())
}

#[cfg(not(unix))]
fn set_artifact_mode(_path: &camino::Utf8Path) -> Result<()> {
    Ok(())
}

struct PreparedVivadoPackage {
    // Own the scratch directory until the caller has consumed the XO or IP.
    tmp: tempfile::TempDir,
    kernel_out_path: Utf8PathBuf,
}

fn run_vivado_packaging(
    runner: &dyn ToolRunner,
    inputs: &PackageXoInputs,
    slash_ip_only: bool,
) -> Result<PreparedVivadoPackage> {
    if !inputs.hdl_dir.is_dir() {
        return Err(XilinxError::KernelXml(format!(
            "pack_xo hdl_dir does not exist: {}",
            inputs.hdl_dir.as_str()
        )));
    }
    // The Vivado job runs with `cwd = tmp.path()`, so a relative
    // `--output` would end up inside the temp dir and vanish after
    // run_vivado returns (and the downstream `is_file` / redaction
    // check would miss it or pick up a stale file from the caller's
    // cwd). Absolutize before wiring the TCL args and the download
    // list so remote + local paths agree on one absolute target.
    let kernel_out_path = crate::util::absolutize(&inputs.kernel_out_path);
    let tmp = tempfile::tempdir()?;
    let kernel_xml_path = crate::util::utf8(tmp.path().join("kernel.xml"));
    let abi = project_kernel_xml(&inputs.kernel_xml)?;
    std::fs::write(&kernel_xml_path, abi.xml()?)?;
    let bus_ifaces = abi.bus_ifaces(&inputs.m_axi_params)?;
    let registers = if slash_ip_only {
        abi.slash_registers()?
    } else {
        String::new()
    };
    let tcl = format_package_xo_tcl(
        &inputs.top_name,
        &bus_ifaces,
        &registers,
        &inputs.device_info.part_num,
        !slash_ip_only,
    )?;

    if let Some(parent) = kernel_out_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp_path = crate::util::utf8(tmp.path());

    let mut job = VivadoJob::new(tcl);
    job.tclargs = vec![
        ToolValue::path(&tmp_path),
        ToolValue::path(&inputs.hdl_dir),
        ToolValue::path(&kernel_out_path),
        ToolValue::path(&kernel_xml_path),
    ];
    job.work_dir = Some(tmp_path.clone());
    job.uploads = vec![inputs.hdl_dir.clone(), tmp_path.clone(), kernel_xml_path];
    job.downloads = if slash_ip_only {
        vec![tmp_path]
    } else if let Some(parent) = kernel_out_path.parent() {
        vec![parent.to_path_buf()]
    } else {
        Vec::new()
    };

    let _out = run_vivado(runner, &job)?;
    Ok(PreparedVivadoPackage {
        tmp,
        kernel_out_path,
    })
}

/// Package an IP-XACT directory through `ipx::save_core`, without `package_xo`.
/// SLASH uses this directory directly; Vitis continues through [`pack_xo`].
pub fn pack_ip(
    runner: &dyn ToolRunner,
    inputs: &PackageXoInputs,
    ip_dir: &camino::Utf8Path,
) -> Result<Utf8PathBuf> {
    let prepared = run_vivado_packaging(runner, inputs, true)?;
    let source = prepared.tmp.path().join("tmp_ip_dir");
    if !source.join("component.xml").is_file() {
        return Err(XilinxError::XoRedaction(format!(
            "pack_ip: Vivado returned success but {} is missing",
            source.join("component.xml").display()
        )));
    }
    let output = crate::util::absolutize(ip_dir);
    if output.exists() {
        return Err(XilinxError::XoRedaction(format!(
            "pack_ip output directory already exists: {output}"
        )));
    }
    crate::util::copy_tree(&crate::util::utf8(&source), &output)?;
    Ok(output)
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
    let prepared = run_vivado_packaging(runner, inputs, false)?;
    let kernel_out_path = prepared.kernel_out_path;
    if !kernel_out_path.is_file() {
        return Err(XilinxError::XoRedaction(format!(
            "pack_xo: Vivado returned success but {} is missing",
            kernel_out_path.as_str()
        )));
    }
    Ok(kernel_out_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::kernel_xml::{emit_kernel_xml, KernelXmlPort, PortCategory};
    use crate::runtime::process::{MockToolRunner, ToolInvocation, ToolOutput};
    use std::io::Read;

    fn minimal_inputs(hdl_dir: Utf8PathBuf, kernel_out_path: Utf8PathBuf) -> PackageXoInputs {
        PackageXoInputs::builder()
            .top_name("k".into())
            .hdl_dir(hdl_dir)
            .device_info(DeviceInfo {
                part_num: "xcu250-figd2104-2L-e".into(),
                clock_period: "3.33".into(),
            })
            .kernel_xml(KernelXmlArgs {
                top_name: "k".into(),
                ports: vec![KernelXmlPort {
                    name: "gmem0".into(),
                    category: PortCategory::MAxi,
                    width: 512,
                    port: String::new(),
                    ctype: "ap_uint<512>".into(),
                }],
            })
            .kernel_out_path(kernel_out_path)
            .build()
    }

    /// A relative `--output` path is absolutized before reaching
    /// Vivado; otherwise the TCL writes the `.xo`
    /// into the per-invocation temp `cwd` while the post-run
    /// existence check looks in the caller's cwd.
    #[test]
    fn relative_xo_output_is_absolutized_for_tclargs() {
        use crate::runtime::process::ToolOutput;

        const CHILD_ENV: &str = "TAPA_TEST_RELATIVE_XO_OUTPUT_CHILD";
        if std::env::var_os(CHILD_ENV).is_none() {
            // Changing cwd affects every test thread and any child it spawns.
            // Keep the temporary cwd in a process that runs only this test.
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tools::package_xo::tests::relative_xo_output_is_absolutized_for_tclargs",
                    "--nocapture",
                ])
                .env(CHILD_ENV, "1")
                .output()
                .expect("run isolated cwd test");
            let stdout = String::from_utf8_lossy(&child.stdout);
            let stderr = String::from_utf8_lossy(&child.stderr);
            assert!(
                child.status.success() && stdout.contains("running 1 test"),
                "isolated cwd test failed ({}):\nstdout: {}\nstderr: {}",
                child.status,
                stdout.chars().take(4096).collect::<String>(),
                stderr.chars().take(4096).collect::<String>(),
            );
            return;
        }

        let tmp = tempfile::tempdir().unwrap();
        let hdl_dir = Utf8PathBuf::from_path_buf(tmp.path().join("hdl")).unwrap();
        std::fs::create_dir_all(&hdl_dir).unwrap();
        std::fs::write(hdl_dir.join("top.v"), b"// stub\n").unwrap();
        // Scope current-dir into the tmp so a relative output still
        // lands in a writable place.
        let orig_cwd = std::env::current_dir().unwrap();
        std::env::set_current_dir(tmp.path()).unwrap();
        // Stage a minimal .xo the mock runner will "produce".
        let staged = Utf8PathBuf::from_path_buf(tmp.path().join("__staged.xo")).unwrap();
        crate::util::write_xo(&staged, &[("stub.txt", "ok")]);
        let staged_bytes = std::fs::read(&staged).unwrap();

        let runner = MockToolRunner::new();
        runner.push_ok("vivado", ToolOutput::default());
        let expected_abs =
            Utf8PathBuf::from_path_buf(tmp.path().canonicalize().unwrap().join("out.xo")).unwrap();
        runner.attach_download(&expected_abs, staged_bytes);

        let inputs = minimal_inputs(hdl_dir, Utf8PathBuf::from("out.xo"));
        let out = pack_xo(&runner, &inputs).unwrap();

        std::env::set_current_dir(orig_cwd).unwrap();
        assert!(
            out.is_absolute(),
            "pack_xo must return an absolute path; got `{}`",
            out.as_str(),
        );
        // The Vivado invocation must have received the absolute form.
        let call = &runner.calls()[0];
        let args = call.local_args();
        let arg = args
            .iter()
            .find(|a| a.ends_with("out.xo"))
            .expect("tclargs must mention out.xo");
        assert!(
            camino::Utf8Path::new(arg).is_absolute(),
            "tclargs .xo path must be absolute; got `{arg}`",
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
        let hdl_dir = Utf8PathBuf::from_path_buf(tmp.path().join("hdl")).unwrap();
        std::fs::create_dir_all(&hdl_dir).unwrap();
        std::fs::write(hdl_dir.join("top.v"), b"// stub RTL\n").unwrap();
        let xo_path = Utf8PathBuf::from_path_buf(tmp.path().join("k.xo")).unwrap();

        // Stage the synthetic .xo we expect Vivado to produce (pre-redaction).
        let staged = Utf8PathBuf::from_path_buf(tmp.path().join("staged.xo")).unwrap();
        crate::util::write_xo(
            &staged,
            &[(
                "ip/meta.xml",
                "<xilinx:coreCreationDateTime>2024-05-17T09:15:30Z</xilinx:coreCreationDateTime>",
            )],
        );
        let staged_bytes = std::fs::read(&staged).unwrap();

        let runner = MockToolRunner::new();
        runner.push_ok("vivado", ToolOutput::default());
        runner.attach_download(xo_path.clone(), staged_bytes);

        let inputs = minimal_inputs(hdl_dir, xo_path.clone());
        let out = pack_xo(&runner, &inputs).unwrap();
        assert_eq!(out, xo_path);

        // Vivado invocation recorded with -tclargs and the xo path.
        let call = &runner.calls()[0];
        assert_eq!(call.program, "vivado");
        assert!(call.local_args().iter().any(|a| a == "-tclargs"));
        assert!(call.local_args().iter().any(|a| a == xo_path.as_str()));
        let mut z =
            zip::ZipArchive::new(std::io::Cursor::new(std::fs::read(&xo_path).unwrap())).unwrap();
        let mut body = String::new();
        z.by_name("ip/meta.xml")
            .unwrap()
            .read_to_string(&mut body)
            .unwrap();
        assert!(body.contains("1980-01-01T00:00:00Z"));
    }

    #[test]
    fn format_package_xo_tcl_substitutes_placeholders() {
        let tcl = format_package_xo_tcl(
            "my_kernel",
            "\n# ifaces\n",
            "",
            "xcu250-figd2104-2L-e",
            true,
        )
        .unwrap();
        assert!(tcl.contains("set_property top my_kernel"));
        assert!(tcl.contains("-part xcu250-figd2104-2L-e"));
        assert!(tcl.contains("# ifaces"));
        // Nothing left unsubstituted.
        assert!(!tcl.contains("{top_name}"));
        assert!(!tcl.contains("{bus_ifaces}"));
        assert!(!tcl.contains("{part_num}"));
    }

    #[test]
    fn shared_memory_ports_keep_argument_offsets_and_merge_parameters() {
        let mut kernel = minimal_inputs(".".into(), "k.xo".into()).kernel_xml;
        kernel.ports[0].port = "bank[2]".into();
        kernel.ports.push(KernelXmlPort {
            name: "a".into(),
            category: PortCategory::IStream,
            width: 32,
            port: String::new(),
            ctype: "int".into(),
        });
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
        let tcl = abi.bus_ifaces(&params("SLAVE")).unwrap();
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
        struct SaveCoreRunner;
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
                std::fs::write(ip.join("component.xml"), "<component/>").expect("component");
                std::fs::write(ip.join("hdl/k.v"), "module k; endmodule").expect("HDL");
                Ok(ToolOutput::default())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let hdl = Utf8PathBuf::from_path_buf(dir.path().join("hdl")).unwrap();
        std::fs::create_dir(&hdl).unwrap();
        let inputs = minimal_inputs(hdl, Utf8PathBuf::from("unused.xo"));
        let output = Utf8PathBuf::from_path_buf(dir.path().join("impl/ip")).unwrap();
        std::fs::create_dir_all(output.parent().unwrap()).unwrap();

        let packaged = pack_ip(&SaveCoreRunner, &inputs, &output).expect("package IP");

        assert_eq!(packaged, output);
        assert!(output.join("component.xml").is_file());
        assert_eq!(
            std::fs::read_to_string(output.join("hdl/k.v")).unwrap(),
            "module k; endmodule"
        );
        assert!(!dir.path().join("unused.xo").exists());
    }
}
