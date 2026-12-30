use super::{simulator, SimRunner, Simulation};
use crate::context::CosimContext;
use crate::error::{CosimError, Result};
use crate::metadata::KernelSpec;
use crate::tb::verilator;
use askama::Template;
use indexmap::IndexSet;
use regex_lite::Regex;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;
use tapa_protocol::verilog::declaration_words;
use which::which;

const IP_LIBRARY: &str = "ip";

/// Create the file and its parent directories if needed. The open file
/// holds the exclusive `flock` through build and launch.
#[cfg(unix)]
fn lock_verilator_build() -> Result<std::fs::File> {
    let lock_path = std::env::var_os(frt_shm::env::FRT_VERILATOR_BUILD_LOCK)
        .filter(|path| !path.is_empty())
        .map_or_else(
            || std::env::temp_dir().join("frt-verilator-build.lock"),
            PathBuf::from,
        );
    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(lock_path)?;
    file.lock()?;
    Ok(file)
}

pub struct VerilatorRunner {
    pub dpi_lib: PathBuf,
}

fn resolve_verilator_bin(
    verilator_bin: Option<PathBuf>,
    runfiles_root: Option<PathBuf>,
) -> Result<PathBuf> {
    let Some(bin) = verilator_bin else {
        return which("verilator").map_err(|_e| CosimError::ToolNotFound("verilator".into()));
    };
    if bin.is_absolute() {
        return Ok(bin);
    }
    if let Some(path) = runfiles_root
        .map(|root| root.join(&bin))
        .filter(|p| p.exists())
    {
        return Ok(path);
    }
    let path = std::env::current_dir()?.join(&bin);
    Ok(if path.exists() { path } else { bin })
}

fn verilator_root_env(verilator_bin: &Path) -> Option<PathBuf> {
    std::env::var_os("VERILATOR_ROOT")
        .map(PathBuf::from)
        .or_else(|| verilator_root_from_layout(verilator_bin))
}

/// The root implied by the binary's install layout: the candidate holding
/// `include/verilated.h`, the layout Verilator expects under `VERILATOR_ROOT`.
fn verilator_root_from_layout(verilator_bin: &Path) -> Option<PathBuf> {
    let dir = verilator_bin.parent()?;
    let installed = |root: &Path| root.join("include/verilated.h").exists();
    if let Some(root) = dir.parent().filter(|root| installed(root)) {
        return Some(root.to_owned());
    }
    let name = verilator_bin
        .file_name()
        .unwrap_or_default()
        .to_string_lossy();
    let root = dir.join(format!("{name}.runfiles/verilator+"));
    installed(&root).then_some(root)
}

// Use a stream instead of copy_file_range, which can expose zeroed RTL
// on ZFS. A private copy also isolates inputs from IP replacement.
fn copy_file(source: &Path, dir: &Path) -> Result<()> {
    let Some(name) = source.file_name() else {
        return Ok(());
    };
    let info = std::fs::metadata(source)?;
    if !info.is_file() {
        return Err(CosimError::Metadata(format!(
            "expected a regular file at {}",
            source.display()
        )));
    }
    let mut input = std::fs::File::open(source)?;
    let mut copy = tempfile::NamedTempFile::new_in(dir)?;
    std::io::copy(&mut input as &mut dyn std::io::Read, &mut copy)?;
    copy.as_file().set_permissions(info.permissions())?;
    copy.persist(dir.join(name)).map_err(std::io::Error::from)?;
    Ok(())
}

// Replace inspection and build files without writing through old links.
fn publish(staging: &Path, dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let links = tempfile::tempdir_in(dir)?;
    for entry in std::fs::read_dir(staging)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            continue;
        }
        let link = links.path().join(entry.file_name());
        if std::fs::hard_link(entry.path(), &link).is_ok() {
            std::fs::rename(link, dir.join(entry.file_name()))?;
        } else {
            copy_file(&entry.path(), dir)?;
        }
    }
    Ok(())
}

fn write_testbench(work: &Path, dir: &Path, tb: verilator::Testbench) -> Result<String> {
    // Keep the wrapper separate from any packaged tb.sv.
    let driver = work.join("driver");
    std::fs::create_dir_all(&driver)?;
    std::fs::write(driver.join("tb.cpp"), tb.driver)?;
    std::fs::write(driver.join("tb.sv"), tb.wrapper)?;
    publish(&driver, dir)?;
    Ok(tb.top)
}

fn stage(spec: &KernelSpec, tb_dir: &Path) -> Result<(tempfile::TempDir, IndexSet<PathBuf>)> {
    std::fs::create_dir_all(tb_dir)?;
    let tb_dir = std::fs::canonicalize(tb_dir)?;
    let staging = tempfile::tempdir_in(&tb_dir)?;
    let rtl = tb_dir.join("rtl");
    std::fs::create_dir_all(&rtl)?;
    let root = spec.top_file().and_then(Path::parent);
    let mut aliases = HashMap::new();
    let mut files = IndexSet::new();
    for source in spec.verilog_files.iter().chain(&spec.tcl_files) {
        let Some(name) = source.file_name() else {
            continue;
        };
        let header = root
            .filter(|_| crate::has_ext(source, &["vh", "svh"]))
            .and_then(|root| source.strip_prefix(root).ok())
            .filter(|p| *p != name && crate::metadata::is_contained(p));
        // Keep user directories out of the model and build search paths.
        let path = if let Some(header) = header {
            let slot = aliases.entry(name).or_insert(Some(source));
            if *slot != Some(source) {
                *slot = None;
            }
            let path = Path::new("include").join(header);
            for tree in [staging.path(), &rtl] {
                let mut target = tree.to_owned();
                for part in path.parent().unwrap() {
                    target.push(part);
                    // Nonrecursive creation must fail on existing directory links.
                    if !target.symlink_metadata().is_ok_and(|m| m.is_dir()) {
                        std::fs::DirBuilder::new().create(&target)?;
                    }
                }
                copy_file(source, &target)?;
            }
            path
        } else {
            copy_file(source, staging.path())?;
            Path::new(".").join(name)
        };
        if crate::has_ext(source, &["v", "sv", "vh"]) {
            files.insert(path);
        }
    }
    // A bare include may still refer to a unique nested header.
    for (name, source) in aliases {
        if let Some(file) = source.filter(|_| !staging.path().join(name).is_file()) {
            copy_file(file, staging.path())?;
        }
    }
    prepare_ip_library(staging.path(), spec, &rtl)?;
    publish(staging.path(), &rtl)?;
    files.retain(|name| staging.path().join(name).is_file());
    Ok((staging, files))
}

impl SimRunner for VerilatorRunner {
    fn prepare(&self, spec: &KernelSpec, ctx: &CosimContext, tb_dir: &Path) -> Result<()> {
        let (staging, _) = stage(spec, tb_dir)?;
        write_testbench(staging.path(), tb_dir, verilator::render_tb(spec, ctx)?).map(drop)
    }

    fn spawn(&self, spec: &KernelSpec, ctx: &CosimContext, tb_dir: &Path) -> Result<Simulation> {
        let (staging, files) = stage(spec, tb_dir)?;
        let work = staging.path();
        let runfiles_root = std::env::var_os("RUNFILES_DIR")
            .or_else(|| std::env::var_os("TEST_SRCDIR"))
            .map(PathBuf::from);
        let verilator_bin = resolve_verilator_bin(
            std::env::var_os("VERILATOR_BIN").map(PathBuf::from),
            runfiles_root,
        )?;
        #[cfg(unix)]
        let _build_lock = lock_verilator_build()?;

        let verilate = |top: &str| {
            let mut verilate = Command::new(&verilator_bin);
            verilate.args([
                "-Iinclude",
                "-y",
                IP_LIBRARY,
                "--cc",
                "--top-module",
                top,
                "--no-timing",
                // HLS-generated sequential-init loops can explode during Verilation.
                // Disabling automatic procedural unrolling keeps compile memory bounded
                // without changing RTL semantics.
                "--unroll-count",
                "0",
                "-Wno-fatal",
                "-Wno-PINMISSING",
                "-Wno-WIDTH",
                "-Wno-UNUSEDSIGNAL",
                "-Wno-UNDRIVEN",
                "-Wno-UNOPTFLAT",
                "-Wno-STMTDLY",
                "-Wno-CASEINCOMPLETE",
                "-Wno-SYMRSVDWORD",
                "-Wno-COMBDLY",
                "-Wno-TIMESCALEMOD",
                "-Wno-MULTIDRIVEN",
            ]);
            if let Some(root) = verilator_root_env(&verilator_bin) {
                verilate.env("VERILATOR_ROOT", root);
            }
            verilate.args(&files);
            verilate
        };
        // Only the top-level header reliably reports port directions. Elaborate
        // the bare DUT before connecting it to the shared SystemVerilog model.
        let model = format!("V{}", spec.top_name);
        let pins = tempfile::tempdir_in(work)?;
        run_status(
            verilate(&spec.top_name).arg("--Mdir").arg(pins.path()),
            work,
        )?;
        let header = std::fs::read_to_string(pins.path().join(format!("{model}.h")))?;
        drop(pins);
        let wrapper = write_testbench(work, tb_dir, verilator::bind_header(spec, ctx, &header)?)?;

        // Keep Verilator's implicit search path and make dependencies private.
        // Keep tb.cpp one level above obj_dir before and after publication.
        let output = Path::new("driver/obj_dir");
        let mut build = verilate(&wrapper);
        build
            .args(["--prefix", &model, "--Mdir"])
            .arg(output)
            .args(["driver/tb.sv", "--exe", "tb.cpp", "-LDFLAGS"])
            // Keep the path out of Make syntax. The recipe shell expands it once.
            .arg(r#""$$TAPA_DPI_LIBRARY""#);
        run_status(&mut build, work)?;
        let output = work.join(output);
        let mut make = Command::new("make");
        make.env("TAPA_DPI_LIBRARY", &self.dpi_lib);
        make.args(["-j", &num_cpus_str(), "-f", &format!("{model}.mk"), &model]);
        run_status(&mut make, &output)?;

        let top = output.join(model);
        if !top.is_file() {
            return Err(CosimError::ToolNotFound(
                "Verilator binary in obj_dir".into(),
            ));
        }
        publish(&output, &tb_dir.join("obj_dir"))?;
        // HLS loads a ROM's contents with `$readmemh("./<rom>.dat")`, relative
        // to the simulation's working directory; xsim's project copies the
        // `.dat` files, here they stay beside the RTL they belong to.
        Simulation::spawn(simulator(&top, work), ctx, staging)
    }
}

/// Run a Verilator build step in `tb_dir` and require exit success.
///
/// `VERILATOR_BIN` is stripped from the child: Verilator's own Perl
/// frontend consumes that variable to pick its backend binary, so
/// leaving it pointed at a wrapper makes the wrapper re-exec itself
/// forever (a fork bomb). Compiled binaries ignore it, and a wrapper
/// self-selects its backend correctly without it.
fn run_status(cmd: &mut Command, tb_dir: &Path) -> Result<()> {
    let status = cmd
        .env_remove("VERILATOR_BIN")
        .current_dir(tb_dir)
        .status()?;
    if !status.success() {
        return Err(CosimError::SimFailed(status));
    }
    Ok(())
}

fn num_cpus_str() -> String {
    std::thread::available_parallelism().map_or_else(|_| "4".into(), |n| n.to_string())
}

fn protected(source: &Path) -> bool {
    crate::read_rtl(source).is_ok_and(|src| {
        let mut tokens = declaration_words(&src).peekable();
        while let Some(word) = tokens.next() {
            if word == "`pragma" && tokens.peek() == Some(&"protect") {
                return true;
            }
        }
        false
    })
}

/// Let Verilator resolve missing modules from the IP library after reading
/// the supplied RTL. An unused Tcl file must not make elaboration fail.
fn prepare_ip_library(rtl_dir: &Path, spec: &KernelSpec, inspection: &Path) -> Result<()> {
    let library = rtl_dir.join(IP_LIBRARY);
    std::fs::create_dir_all(&library)?;
    let extensions = spec
        .verilog_files
        .iter()
        .filter(|p| crate::has_ext(p, &["v", "sv"]))
        .filter_map(|p| p.extension())
        .collect::<HashSet<_>>();
    for (name, script) in spec
        .tcl_files
        .iter()
        .filter(|p| crate::has_ext(p, &["tcl"]))
        .filter_map(|p| Some((p.file_stem()?.to_str()?, p.file_name()?)))
    {
        if !name.ends_with("_ip") || !tapa_ir::port::is_ascii_identifier(name) {
            continue;
        }
        let path = rtl_dir.join(name);
        let tcl = std::fs::read_to_string(rtl_dir.join(script)).unwrap_or_default();
        let model = match parse_xilinx_ip(name, &tcl) {
            Ok(Some(model)) => model.render().map_err(CosimError::metadata)?,
            Ok(None) => continue,
            Err(e) => {
                eprintln!("frt-cosim: skipping IP model for '{name}': {e}");
                continue;
            }
        };
        for ext in &extensions {
            let source = path.with_extension(ext);
            if protected(&source) {
                std::fs::remove_file(source)?;
            }
        }
        // -y also searches explicit paths and includes. Use the bare
        // library name if a .sv is supplied so it keeps precedence.
        let mut file = library.join(name);
        let mut output = inspection.to_owned();
        if path.with_extension("sv").is_file() {
            output.push(IP_LIBRARY);
        } else {
            file.set_extension("sv");
        }
        std::fs::write(&file, model)?;
        std::fs::create_dir_all(&output)?;
        copy_file(&file, &output)?;
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FpOp {
    Add,
    Subtract,
    AddSubtract,
    Multiply,
    UnfusedMultiplyAdd,
    FromI32,
    FromI64,
}

impl FpOp {
    // One operand list drives the RTL pins, valid condition and DPI call.
    fn signature(self, width: usize) -> (&'static str, usize, &'static [&'static str]) {
        match self {
            Self::Add | Self::AddSubtract => ("add", width, &["a", "b"]),
            Self::Subtract => ("sub", width, &["a", "b"]),
            Self::Multiply => ("mul", width, &["a", "b"]),
            Self::UnfusedMultiplyAdd => ("unfused_madd", width, &["a", "b", "c"]),
            Self::FromI32 => ("from_i32", 32, &["a"]),
            Self::FromI64 => ("from_i64", 64, &["a"]),
        }
    }
}

enum IpKind {
    FloatingPoint(FpOp),
    UnsignedDivider { quotient: usize, divisor: usize },
}

#[derive(Template)]
#[template(path = "xilinx_ip.sv.j2", escape = "none")]
struct XilinxIp<'a> {
    module: &'a str,
    kind: IpKind,
    width: usize,
    latency: usize,
}

fn parse_xilinx_ip<'a>(module: &'a str, tcl: &str) -> Result<Option<XilinxIp<'a>>> {
    static CONFIG: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"CONFIG\.([A-Za-z0-9_]+)\s+([^\s\\]+)").unwrap());
    let config: HashMap<_, _> = CONFIG
        .captures_iter(tcl)
        .map(|caps| {
            let value = caps[2].trim_start_matches('{').trim_end_matches([']', '}']);
            (caps[1].to_ascii_lowercase(), value.to_ascii_lowercase())
        })
        .collect();
    let get = |name: &str| config.get(name).map_or("", String::as_str);

    if tcl.contains("create_ip -name floating_point") {
        let width = if get("a_precision_type") == "double" {
            64
        } else {
            32
        };
        let kind = get("operation_type");
        let op = if kind == "fixed_to_float" {
            // Only the integer-to-single configuration with a fixed,
            // clock-enabled pipeline has this interface and timing.
            let supported = [
                ("a_precision_type", "custom"),
                ("c_a_fraction_width", "0"),
                ("result_precision_type", "single"),
                ("flow_control", "nonblocking"),
                ("c_rate", "1"),
                ("has_aclken", "true"),
                ("has_aresetn", "false"),
                ("has_a_tlast", "false"),
                ("has_a_tuser", "false"),
                ("has_result_tready", "false"),
                ("maximum_latency", "false"),
            ]
            .iter()
            .all(|&(key, value)| get(key) == value);
            match (supported, get("c_a_exponent_width")) {
                (true, "32") => Some(FpOp::FromI32),
                (true, "64") => Some(FpOp::FromI64),
                _ => None,
            }
        } else if kind.contains("multiply_add") {
            (width == 32 && kind.contains("unfused")).then_some(FpOp::UnfusedMultiplyAdd)
        } else if kind.contains("multiply") {
            Some(FpOp::Multiply)
        } else if kind.contains("add") || kind.contains("subtract") {
            // An HLS adder can select subtraction at run time via its operation port.
            Some(match get("add_sub_value") {
                "subtract" | "sub" => FpOp::Subtract,
                "both" => FpOp::AddSubtract,
                _ => FpOp::Add,
            })
        } else {
            None
        };
        if let Some(op) = op {
            let s = config
                .get("c_latency")
                .ok_or_else(|| CosimError::Metadata("FP IP TCL missing CONFIG.c_latency".into()))?;
            let latency = s.parse().map_err(|e| {
                CosimError::Metadata(format!(
                    "invalid c_latency `{s}` in the floating-point IP Tcl: {e}"
                ))
            })?;
            return Ok(Some(XilinxIp {
                module,
                kind: IpKind::FloatingPoint(op),
                width,
                latency,
            }));
        }
    }

    if !tcl.contains("create_ip -name div_gen") || get("operand_sign") != "unsigned" {
        return Ok(None);
    }
    let number = |name: &str| -> Result<usize> {
        config
            .get(name)
            .ok_or_else(|| CosimError::Metadata(format!("divider IP TCL missing CONFIG.{name}")))?
            .parse()
            .map_err(|e| {
                CosimError::Metadata(format!("invalid CONFIG.{name} in divider IP TCL: {e}"))
            })
    };
    let quotient = number("dividend_and_quotient_width")?;
    let divisor = number("divisor_width")?;
    let latency = number("latency")?;
    if quotient == 0 || divisor == 0 || latency == 0 {
        return Err(CosimError::Metadata(
            "divider IP widths and latency must be nonzero".into(),
        ));
    }
    // The HLS wrapper slices the quotient above the divisor's whole-byte lane.
    let width = quotient
        .checked_next_multiple_of(8)
        .zip(divisor.checked_next_multiple_of(8))
        .and_then(|(q, r)| q.checked_add(r))
        .ok_or_else(|| {
            CosimError::Metadata(format!(
                "divider IP output width {quotient} + {divisor} overflows"
            ))
        })?;
    Ok(Some(XilinxIp {
        module,
        kind: IpKind::UnsignedDivider { quotient, divisor },
        width,
        latency,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_verilator_bin_prefers_env_override() {
        let bin = PathBuf::from("/tmp/custom/verilator");
        assert_eq!(
            resolve_verilator_bin(Some(bin.clone()), None).expect("resolve bin"),
            bin
        );
    }

    #[test]
    fn verilator_runfiles_prefer_direct_headers_then_wrapper_headers() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("verilator+");
        let relative = PathBuf::from("verilator+/bin/verilator");
        let bin = tmp.path().join(&relative);
        std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
        std::fs::write(&bin, []).unwrap();
        assert_eq!(
            resolve_verilator_bin(Some(relative), Some(tmp.path().into())).unwrap(),
            bin
        );

        let headers = |dir: &Path| {
            std::fs::create_dir_all(dir.join("include")).unwrap();
            std::fs::write(dir.join("include/verilated.h"), []).unwrap();
        };
        // A system installation with its own share directory supplies its own root.
        headers(&root.join("share/verilator"));
        assert_eq!(verilator_root_from_layout(&bin), None);
        let wrapper = root.join("bin/verilator.runfiles/verilator+");
        headers(&wrapper);
        assert_eq!(verilator_root_from_layout(&bin), Some(wrapper));
        headers(&root);
        assert_eq!(verilator_root_from_layout(&bin), Some(root));
    }

    fn render_ip(module: &str, tcl: &str) -> String {
        parse_xilinx_ip(module, tcl)
            .expect("parse IP Tcl")
            .expect("supported IP")
            .render()
            .unwrap()
    }

    #[test]
    fn parses_xilinx_floating_point_tcl() {
        let tcl = r"
create_ip -name floating_point -version 7.1 -vendor xilinx.com -library ip -module_name Add_fadd_32ns_32ns_32_7_full_dsp_1_ip
set_property -dict [list CONFIG.a_precision_type Single \
                          CONFIG.add_sub_value Add \
                          CONFIG.c_latency 5 \
                          CONFIG.operation_type Add_Subtract] -objects [get_ips Add_fadd_32ns_32ns_32_7_full_dsp_1_ip] -quiet
";
        let model = parse_xilinx_ip("Add_fadd_ip", tcl).unwrap().unwrap();
        assert!(matches!(
            model,
            XilinxIp {
                kind: IpKind::FloatingPoint(FpOp::Add),
                width: 32,
                latency: 5,
                ..
            }
        ));
    }

    #[test]
    fn models_integer_inputs_at_their_own_width_and_pipeline_latency() {
        let tcl = "create_ip -name floating_point
            CONFIG.operation_type Fixed_to_Float CONFIG.a_precision_type Custom
            CONFIG.c_a_exponent_width 64 CONFIG.c_a_fraction_width 0
            CONFIG.result_precision_type Single CONFIG.flow_control NonBlocking
            CONFIG.c_rate 1 CONFIG.has_aclken true CONFIG.has_aresetn false
            CONFIG.has_a_tlast false CONFIG.has_a_tuser false
            CONFIG.has_result_tready false CONFIG.maximum_latency false CONFIG.c_latency 3";
        for bits in [32, 64] {
            let sv = render_ip("Convert_ip", &tcl.replace("64", &bits.to_string()));
            assert!(sv.contains(&format!("wire [{}:0] s_axis_a_tdata", bits - 1)));
            assert!(sv.contains(&format!("fp32_from_i{bits}(s_axis_a_tdata)")));
            assert!(sv.contains("= pipe[2]"));
            assert!(!sv.contains("s_axis_b"));
        }
        for unsupported in [
            tcl.replace("width 0", "width 8"),
            tcl.replace("NonBlocking", "Blocking"),
        ] {
            assert!(parse_xilinx_ip("Convert_ip", &unsupported)
                .unwrap()
                .is_none());
        }
    }

    #[test]
    fn models_an_adder_that_also_subtracts_by_its_operation_port() {
        // HLS shares one Add_Subtract IP between an add and a subtract.
        let tcl = r"
create_ip -name floating_point -version 7.1 -vendor xilinx.com -library ip -module_name RowPass_faddfsub_32ns_32ns_32_7_full_dsp_1_ip
set_property -dict [list CONFIG.a_precision_type Single \
                          CONFIG.operation_type Add_Subtract \
                          CONFIG.c_latency 5 \
                          CONFIG.add_sub_value {Both}] -objects [get_ips RowPass_faddfsub_32ns_32ns_32_7_full_dsp_1_ip] -quiet
";
        let replacement = render_ip("RowPass_faddfsub_32ns_32ns_32_7_full_dsp_1_ip", tcl);
        assert!(replacement.contains("input  wire [7:0] s_axis_operation_tdata"));
        assert!(replacement.contains("import \"DPI-C\" function int unsigned fp32_sub"));
        assert!(replacement.contains(
            "pipe[0] <= (s_axis_operation_tdata[0] ? fp32_sub(s_axis_a_tdata, s_axis_b_tdata) \
             : fp32_add(s_axis_a_tdata, s_axis_b_tdata));"
        ));
    }

    #[test]
    fn parses_braced_unfused_multiply_add_tcl_case_insensitively() {
        let tcl = r"
create_ip -name floating_point -module_name Fmadd_ip
set_property -dict [list CONFIG.Operation_Type {Unfused_Multiply_Add} \
                          CONFIG.A_Precision_Type {Single} \
                          CONFIG.c_latency {2}] [get_ips Fmadd_ip]
";
        let replacement = render_ip("Fmadd_ip", tcl);
        assert!(replacement.contains("valid_pipe[1]"));
        assert!(replacement.contains("s_axis_c_tdata"));
        assert!(replacement.contains("s_axis_c_tvalid"));
        assert!(replacement
            .contains("fp32_unfused_madd(s_axis_a_tdata, s_axis_b_tdata, s_axis_c_tdata)"));
    }

    #[test]
    fn parses_and_generates_unsigned_divider_ip_model() {
        let tcl = r"
create_ip -name div_gen -module_name Divide_ip
set_property -dict [list CONFIG.dividend_and_quotient_width 29 \
                          CONFIG.divisor_width 11 \
                          CONFIG.operand_sign {Unsigned} \
                          CONFIG.latency_configuration {Manual} \
                          CONFIG.ACLKEN {true} \
                          CONFIG.latency {18}] [get_ips Divide_ip]
";
        let model = render_ip("Divide_ip", tcl);
        assert!(model.contains("wire [31:0] quotient"));
        assert!(model.contains("wire [15:0] remainder"));
        assert!(model.contains("s_axis_dividend_tdata[28:0]"));
        assert!(model.contains("s_axis_divisor_tdata[10:0]"));
        assert!(model.contains("localparam DATA_WIDTH = 48;"));
        assert!(model.contains("reg [17:0] valid_pipe"));
        assert!(model.contains("data_pipe[17]"));

        let invalid = tcl.replacen("29", &usize::MAX.to_string(), 1);
        assert!(matches!(parse_xilinx_ip("Divide_ip", &invalid),
            Err(CosimError::Metadata(message)) if message.contains("overflows")));
    }

    #[test]
    fn generates_behavioral_replacement_for_floating_point_ip() {
        let replacement = render_ip(
            "ProcElem_fmul_32ns_32ns_32_4_max_dsp_1_ip",
            "create_ip -name floating_point\nCONFIG.operation_type Multiply CONFIG.c_latency 0",
        );
        assert!(replacement.contains("assign m_axis_result_tdata = fp32_mul("));
        assert!(replacement.contains("module ProcElem_fmul_32ns_32ns_32_4_max_dsp_1_ip"));
        assert!(replacement.contains("import \"DPI-C\" function int unsigned fp32_mul"));
        assert!(replacement.contains("m_axis_result_tvalid"));
    }

    #[test]
    fn generates_behavioral_replacement_files_in_rtl_dir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("work");
        let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
        let mut spec = KernelSpec::new("Add".into(), crate::metadata::Mode::Hls, Vec::new());
        spec.verilog_files
            .push(data.join("Add_fadd_32ns_32ns_32_7_full_dsp_1.v"));
        spec.tcl_files
            .push(data.join("Add_fadd_32ns_32ns_32_7_full_dsp_1_ip.tcl"));
        let runner = VerilatorRunner {
            dpi_lib: PathBuf::new(),
        };
        let run = |spec: &KernelSpec| {
            runner
                .prepare(spec, &CosimContext::default(), &dir)
                .unwrap();
        };

        let name = "Add_fadd_32ns_32ns_32_7_full_dsp_1_ip.sv";
        let path = dir.join("rtl").join(name);
        run(&spec);
        let model = std::fs::read_to_string(&path).unwrap();
        assert!(model.contains("module Add_fadd_32ns_32ns_32_7_full_dsp_1_ip"));
        assert!(model.contains("import \"DPI-C\" function int unsigned fp32_add"));

        // A previous model and a previous ROM are outputs of that run.
        std::fs::write(&path, model.replace("fp32_add", "fp32_mul")).unwrap();
        let rom = dir.join("rtl/stale.dat");
        std::fs::write(&rom, "FF").unwrap();

        // A file named for the IP may itself use the IP. Its comments,
        // strings, comparisons and nonblocking assignments stay intact.
        let module = name.strip_suffix(".sv").unwrap();
        let compact = format!(
            r#"// `pragma protect
module Add(input wire clk, first, a, b, output reg d, q, ready); {module} \unit.0 [0:0] ();
string label = "`pragma protect";
always @(*) begin
    case (1'b1)
        first: d = a;
        a <= b: d = b;
        default: d = a;
    endcase
end
always @(*) ready <= first;
always @(posedge clk) q <= d;
endmodule
"#
        );
        let wrapper = tmp.path().join(name);
        std::fs::write(&wrapper, &compact).unwrap();
        let plain = std::mem::replace(&mut spec.verilog_files[0], wrapper);
        let (work, _) = stage(&spec, &dir).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), compact);
        let active = work.path().to_owned();
        assert_eq!(std::fs::read_to_string(active.join(name)).unwrap(), compact);
        assert!(active.join(IP_LIBRARY).join(module).is_file());
        let fallback = dir.join("rtl/ip").join(module);
        assert_eq!(std::fs::read_to_string(fallback).unwrap(), model);
        assert!(!active.join("stale.dat").exists());
        drop(work);
        assert!(!active.exists());
        assert!(rom.is_file());

        // An earlier simulation can leave an alias of a protected input.
        // Replacing the stub must leave the source intact.
        let original = "`pragma protect\nalways @(*) begin\n    x <= a;\nend\n";
        let stub = tmp.path().join(name).with_extension("sV");
        let script = stub.with_extension("TcL");
        std::fs::copy(&spec.tcl_files[0], &script).unwrap();
        spec.tcl_files[0] = script;
        std::fs::write(&stub, original).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::hard_link(&stub, &path).unwrap();
        spec.verilog_files[0] = plain;
        spec.verilog_files.push(stub.clone());
        run(&spec);
        assert!(!dir.join("rtl").join(name).with_extension("sV").exists());
        assert_eq!(std::fs::read_to_string(stub).unwrap(), original);
        assert_eq!(std::fs::read_to_string(path).unwrap(), model);
    }
}
