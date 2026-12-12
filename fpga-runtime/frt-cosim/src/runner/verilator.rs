use super::{configure_sim_command, environ::xilinx_environ, SimRunner};
use crate::context::CosimContext;
use crate::error::{CosimError, Result};
use crate::metadata::KernelSpec;
use crate::tb::verilator::VerilatorTbGenerator;
use regex_lite::Regex;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;
use which::which;

/// Creates the file (and parent directories) if needed; the returned open
/// `File` holds the exclusive `flock` lock for its lifetime.
#[cfg(unix)]
fn acquire_exclusive_lock(lock_path: &Path) -> Result<std::fs::File> {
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
    if let Some(bin) = verilator_bin {
        if bin.is_absolute() {
            return Ok(bin);
        }
        if let Some(root) = runfiles_root {
            let candidate = root.join(&bin);
            if candidate.exists() {
                return Ok(candidate);
            }
        }
        let candidate = std::env::current_dir()?.join(&bin);
        if candidate.exists() {
            return Ok(candidate);
        }
        return Ok(bin);
    }
    which("verilator").map_err(|_e| CosimError::ToolNotFound("verilator".into()))
}

fn verilator_root_env(verilator_bin: &Path) -> Option<PathBuf> {
    std::env::var_os("VERILATOR_ROOT")
        .map(PathBuf::from)
        .or_else(|| verilator_root_from_layout(verilator_bin))
}

/// The root implied by the binary's install layout: the candidate holding
/// `include/verilated.h`, the layout Verilator expects under `VERILATOR_ROOT`.
fn verilator_root_from_layout(verilator_bin: &Path) -> Option<PathBuf> {
    [
        // Standard layout: bin is at $ROOT/bin/verilator
        verilator_bin
            .parent()
            .and_then(|p| p.parent())
            .map(PathBuf::from),
        // Bazel runfiles: bin.runfiles/verilator+/
        verilator_bin.parent().map(|p| {
            p.join(format!(
                "{}.runfiles/verilator+",
                verilator_bin
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
            ))
        }),
    ]
    .into_iter()
    .flatten()
    .find(|c| c.join("include/verilated.h").exists())
}

impl SimRunner for VerilatorRunner {
    fn prepare(&self, spec: &KernelSpec, ctx: &CosimContext, tb_dir: &Path) -> Result<()> {
        let generator = VerilatorTbGenerator::new(spec, &ctx.base_addresses, &ctx.scalars);
        std::fs::write(tb_dir.join("tb.cpp"), generator.render_tb()?)?;
        let rtl_dir = tb_dir.join("rtl");
        std::fs::create_dir_all(&rtl_dir)?;
        for f in spec.verilog_files.iter().chain(spec.tcl_files.iter()) {
            if let Some(fname) = f.file_name() {
                std::fs::copy(f, rtl_dir.join(fname))?;
            }
        }
        let rtl_sources = read_rtl_sources(&rtl_dir)?;
        generate_xilinx_ip_models(&rtl_dir, &rtl_sources)?;
        fix_combinational_nba(&rtl_sources)?;
        Ok(())
    }

    fn spawn(
        &self,
        spec: &KernelSpec,
        ctx: &CosimContext,
        tb_dir: &Path,
    ) -> Result<std::process::Child> {
        let runfiles_root = std::env::var_os("RUNFILES_DIR")
            .or_else(|| std::env::var_os("TEST_SRCDIR"))
            .map(PathBuf::from);
        let verilator_bin = resolve_verilator_bin(
            std::env::var_os("VERILATOR_BIN").map(PathBuf::from),
            runfiles_root,
        )?;
        let _build_gate = VerilatorBuildGate::acquire()?;

        let top = &spec.top_name;
        let rtl_dir = tb_dir.join("rtl");
        let mut args = vec![
            "--cc".to_owned(),
            "--top-module".to_owned(),
            top.clone(),
            "--no-timing".to_owned(),
            // HLS-generated sequential-init loops can explode during Verilation.
            // Disabling automatic procedural unrolling keeps compile memory bounded
            // without changing RTL semantics.
            "--unroll-count".to_owned(),
            "0".to_owned(),
            "--exe".to_owned(),
            "tb.cpp".to_owned(),
            "-LDFLAGS".to_owned(),
            self.dpi_lib.to_string_lossy().to_string(),
            "-Wno-fatal".to_owned(),
            "-Wno-PINMISSING".to_owned(),
            "-Wno-WIDTH".to_owned(),
            "-Wno-UNUSEDSIGNAL".to_owned(),
            "-Wno-UNDRIVEN".to_owned(),
            "-Wno-UNOPTFLAT".to_owned(),
            "-Wno-STMTDLY".to_owned(),
            "-Wno-CASEINCOMPLETE".to_owned(),
            "-Wno-SYMRSVDWORD".to_owned(),
            "-Wno-COMBDLY".to_owned(),
            "-Wno-TIMESCALEMOD".to_owned(),
            "-Wno-MULTIDRIVEN".to_owned(),
            "-y".to_owned(),
            rtl_dir.to_string_lossy().to_string(),
        ];
        for f in std::fs::read_dir(&rtl_dir)? {
            let path = f?.path();
            if crate::has_ext(&path, &["v", "sv", "vh"], false) {
                args.push(path.to_string_lossy().to_string());
            }
        }
        let mut verilate = Command::new(&verilator_bin);
        verilate.args(&args).envs(
            verilator_root_env(&verilator_bin)
                .into_iter()
                .map(|root| ("VERILATOR_ROOT", root)),
        );
        run_status(&mut verilate, tb_dir)?;

        let header = std::fs::read_to_string(tb_dir.join("obj_dir").join(format!("V{top}.h")))?;
        let generator = VerilatorTbGenerator::new(spec, &ctx.base_addresses, &ctx.scalars);
        if let Some(bound) = generator.bind_header(&header)? {
            std::fs::write(tb_dir.join("tb.cpp"), bound)?;
        }

        let mut make = Command::new("make");
        make.args([
            "-j",
            &num_cpus_str(),
            "-C",
            "obj_dir",
            "-f",
            &format!("V{top}.mk"),
            &format!("V{top}"),
        ]);
        run_status(&mut make, tb_dir)?;

        let top = tb_dir.join("obj_dir").join(format!("V{top}"));
        if !top.is_file() {
            return Err(CosimError::ToolNotFound(
                "Verilator binary in obj_dir".into(),
            ));
        }
        // HLS loads a ROM's contents with `$readmemh("./<rom>.dat")`, relative
        // to the simulation's working directory; xsim's project copies the
        // `.dat` files, here they stay beside the RTL they belong to.
        let mut cmd = Command::new(top);
        cmd.current_dir(&rtl_dir)
            .envs(xilinx_environ())
            .env(frt_shm::env::TAPA_DPI_CONFIG, ctx.dpi_config_json());
        configure_sim_command(&mut cmd);
        let child = cmd.spawn()?;
        Ok(child)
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

struct VerilatorBuildGate {
    #[cfg(unix)]
    _file: std::fs::File,
}

impl VerilatorBuildGate {
    fn acquire() -> Result<Self> {
        #[cfg(unix)]
        {
            let file = acquire_exclusive_lock(&verilator_build_lock_path())?;
            Ok(Self { _file: file })
        }
        #[cfg(not(unix))]
        {
            Ok(Self {})
        }
    }
}

fn verilator_build_lock_path() -> PathBuf {
    std::env::var_os(frt_shm::env::FRT_VERILATOR_BUILD_LOCK)
        .filter(|path| !path.is_empty())
        .map_or_else(
            || std::env::temp_dir().join("frt-verilator-build.lock"),
            PathBuf::from,
        )
}

fn num_cpus_str() -> String {
    std::thread::available_parallelism().map_or_else(|_| "4".into(), |n| n.to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct XilinxFpIpConfig {
    dpi_func: &'static str,
    /// An `Add_Subtract` IP configured for both: the DPI function for a
    /// subtract, chosen by bit 0 of its operation port.
    subtract_func: Option<&'static str>,
    is_double: bool,
    latency: usize,
    operands: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct XilinxDividerIpConfig {
    quotient_width: usize,
    divisor_width: usize,
    latency: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum XilinxIpModel {
    FloatingPoint(XilinxFpIpConfig),
    UnsignedDivider(XilinxDividerIpConfig),
}

/// Read every Verilog source in `rtl_dir` once, up front: the IP-model
/// pass below writes new `.sv` files into the directory, so iterating it
/// lazily would race its own output.
fn read_rtl_sources(rtl_dir: &Path) -> Result<Vec<(PathBuf, String)>> {
    let mut sources = Vec::new();
    for entry in std::fs::read_dir(rtl_dir)? {
        let path = entry?.path();
        if !crate::has_ext(&path, &["v", "sv", "vh"], false) {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        sources.push((path, content));
    }
    Ok(sources)
}

fn generate_xilinx_ip_models(rtl_dir: &Path, sources: &[(PathBuf, String)]) -> Result<()> {
    let mut generated = HashSet::new();
    let ip_re = Regex::new(r"(?m)^\s*(\w+_ip)\s+\w+\s*\(").map_err(|e| {
        CosimError::Metadata(format!("cannot compile the testbench parsing regex: {e}"))
    })?;

    for (_, content) in sources {
        for ip_module in ip_re
            .captures_iter(content)
            .filter_map(|caps| caps.get(1).map(|m| m.as_str().to_owned()))
        {
            if !generated.insert(ip_module.clone()) {
                continue;
            }
            // An existing plain-text module is a real implementation; only
            // an absent or `pragma protect`ed (encrypted) stub gets a
            // generated model.
            let has_plain_text_module = ["v", "sv"].into_iter().any(|ext| {
                std::fs::read_to_string(rtl_dir.join(format!("{ip_module}.{ext}")))
                    .is_ok_and(|text| !text.contains("`pragma protect"))
            });
            if has_plain_text_module {
                continue;
            }
            let ip_sv_path = rtl_dir.join(format!("{ip_module}.sv"));

            if let Some(model) = parse_xilinx_ip_model(&ip_module, rtl_dir)? {
                let replacement = match model {
                    XilinxIpModel::FloatingPoint(config) => {
                        generate_xilinx_fp_ip_replacement(&ip_module, &config)
                    }
                    XilinxIpModel::UnsignedDivider(config) => {
                        generate_xilinx_divider_ip_replacement(&ip_module, &config)
                    }
                };
                std::fs::write(&ip_sv_path, replacement)?;
            }
        }
    }

    Ok(())
}

/// Fix non-blocking assignments (`<=`) inside combinational `always @(*)`
/// blocks. HLS-generated RTL sometimes uses NBA in combinational logic, which
/// Verilator silently converts to blocking `=` with a COMBDLY warning. By
/// patching the source we ensure identical behavior across all simulators and
/// silence the warning.
fn fix_combinational_nba(sources: &[(PathBuf, String)]) -> Result<()> {
    for (path, content) in sources {
        if !content.contains("always @(*)") {
            continue;
        }
        let result = rewrite_combinational_nba(content);
        if result != *content {
            std::fs::write(path, &result)?;
        }
    }
    Ok(())
}

fn rewrite_combinational_nba(content: &str) -> String {
    // Match NBA statements: `identifier <= expr;` but not comparisons like `(a <= b)`
    static NBA_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(\s+\w+)\s*<=\s*(.+;)$").unwrap());
    // Block keywords must match as whole words: identifiers like
    // `wire_begin` and keywords like `endcase`/`endfunction` contain
    // `begin`/`end` as substrings, and counting those corrupts the
    // depth — leaking the rewrite into sequential blocks below.
    static BEGIN_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bbegin\b").unwrap());
    static END_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bend\b").unwrap());

    // A combinational block is either a `begin`/`end` region (tracked by
    // depth) or a single statement (rewrite ends with that statement).
    enum Comb {
        Outside,
        Block(i32),
        Statement,
    }

    let mut result = String::with_capacity(content.len());
    let mut state = Comb::Outside;
    for line in content.lines() {
        // Keywords in `// ...` comments must not count either.
        let code = line.split("//").next().unwrap_or(line);
        let trimmed = code.trim();
        let mut rewrite = false;
        match &mut state {
            Comb::Block(depth) => {
                rewrite = true;
                *depth += BEGIN_RE.find_iter(code).count() as i32;
                *depth -= END_RE.find_iter(code).count() as i32;
                if *depth <= 0 {
                    state = Comb::Outside;
                }
            }
            Comb::Statement => {
                rewrite = true;
                if code.contains(';') {
                    state = Comb::Outside;
                }
            }
            Comb::Outside => {
                if trimmed.starts_with("always") && trimmed.contains("@(*)") {
                    let depth = BEGIN_RE.find_iter(code).count() as i32
                        - END_RE.find_iter(code).count() as i32;
                    if depth > 0 {
                        state = Comb::Block(depth);
                    } else if code.contains(';') {
                        // Single-line form (`always @(*) a <= b;`): rewrite
                        // this line only and stay outside.
                        rewrite = true;
                    } else {
                        // Statement on the following line(s).
                        state = Comb::Statement;
                    }
                }
            }
        }
        // Replace NBA with blocking assignment inside combinational blocks.
        // A single-line `always @(*) a <= b;` needs the intra-line form too.
        let fixed = if rewrite {
            if NBA_RE.is_match(line) {
                NBA_RE.replace(line, "$1 = $2").into_owned()
            } else if trimmed.starts_with("always") {
                // `always @(*) a <= b;` does not match the anchored NBA_RE.
                static INLINE_NBA_RE: LazyLock<Regex> =
                    LazyLock::new(|| Regex::new(r"@\(\*\)\s*(\w+)\s*<=").unwrap());
                INLINE_NBA_RE.replace(line, "@(*) $1 =").into_owned()
            } else {
                line.to_owned()
            }
        } else {
            line.to_owned()
        };
        result.push_str(&fixed);
        result.push('\n');
    }
    result
}

fn parse_xilinx_ip_model(ip_module: &str, rtl_dir: &Path) -> Result<Option<XilinxIpModel>> {
    let tcl_path = rtl_dir.join(format!("{ip_module}.tcl"));
    if let Ok(content) = std::fs::read_to_string(tcl_path) {
        if let Some(config) = parse_xilinx_fp_ip_tcl_text(&content)? {
            return Ok(Some(XilinxIpModel::FloatingPoint(config)));
        }
        if let Some(config) = parse_xilinx_divider_ip_tcl_text(&content)? {
            return Ok(Some(XilinxIpModel::UnsignedDivider(config)));
        }
    }
    warn_if_unmodeled_fp_ip(ip_module);
    Ok(None)
}

fn parse_xilinx_fp_ip_tcl_text(content: &str) -> Result<Option<XilinxFpIpConfig>> {
    if !content.contains("create_ip -name floating_point") {
        return Ok(None);
    }

    let config = parse_xilinx_tcl_config(content)?;

    let precision = config
        .get("a_precision_type")
        .map_or("single", String::as_str);
    let is_double = precision == "double";

    let op = if let Some(operation_type) = config.get("operation_type") {
        if operation_type.contains("multiply_add") {
            operation_type.contains("unfused").then_some(("madd", 3))
        } else if operation_type.contains("multiply") {
            Some(("mul", 2))
        } else if operation_type.contains("add") || operation_type.contains("subtract") {
            // add_sub_value tells an adder from a subtractor, or from a unit
            // that does both, picked per operation (HLS shares one that way).
            match config.get("add_sub_value").map(String::as_str) {
                Some("subtract" | "sub") => Some(("sub", 2)),
                Some("both") => Some(("addsub", 2)),
                _ => Some(("add", 2)),
            }
        } else {
            None
        }
    } else {
        None
    };

    let Some((op, operands)) = op else {
        return Ok(None);
    };

    let (dpi_func, subtract_func) = match (is_double, op) {
        (false, "add") => ("fp32_add", None),
        (false, "sub") => ("fp32_sub", None),
        (false, "addsub") => ("fp32_add", Some("fp32_sub")),
        (false, "mul") => ("fp32_mul", None),
        (false, "madd") => ("fp32_unfused_madd", None),
        (true, "add") => ("fp64_add", None),
        (true, "sub") => ("fp64_sub", None),
        (true, "addsub") => ("fp64_add", Some("fp64_sub")),
        (true, "mul") => ("fp64_mul", None),
        _ => return Ok(None),
    };
    let latency = match config.get("c_latency") {
        Some(s) => s.parse::<usize>().map_err(|e| {
            CosimError::Metadata(format!(
                "invalid c_latency `{s}` in the floating-point IP Tcl: {e}"
            ))
        })?,
        None => {
            return Err(CosimError::Metadata(
                "FP IP TCL missing CONFIG.c_latency".into(),
            ));
        }
    };

    Ok(Some(XilinxFpIpConfig {
        dpi_func,
        subtract_func,
        is_double,
        latency,
        operands,
    }))
}

fn parse_xilinx_divider_ip_tcl_text(content: &str) -> Result<Option<XilinxDividerIpConfig>> {
    if !content.contains("create_ip -name div_gen") {
        return Ok(None);
    }
    let config = parse_xilinx_tcl_config(content)?;
    if config.get("operand_sign").map(String::as_str) != Some("unsigned") {
        return Ok(None);
    }
    let parse_width = |name: &str| -> Result<usize> {
        config
            .get(name)
            .ok_or_else(|| CosimError::Metadata(format!("divider IP TCL missing CONFIG.{name}")))?
            .parse::<usize>()
            .map_err(|e| {
                CosimError::Metadata(format!("invalid CONFIG.{name} in divider IP TCL: {e}"))
            })
    };
    let quotient_width = parse_width("dividend_and_quotient_width")?;
    let divisor_width = parse_width("divisor_width")?;
    let latency = parse_width("latency")?;
    if quotient_width == 0 || divisor_width == 0 || latency == 0 {
        return Err(CosimError::Metadata(
            "divider IP widths and latency must be nonzero".into(),
        ));
    }
    Ok(Some(XilinxDividerIpConfig {
        quotient_width,
        divisor_width,
        latency,
    }))
}

fn parse_xilinx_tcl_config(content: &str) -> Result<HashMap<String, String>> {
    let config_re = Regex::new(r"CONFIG\.([A-Za-z0-9_]+)\s+([^\s\\]+)")
        .map_err(|e| CosimError::Metadata(format!("regex compile failed: {e}")))?;
    Ok(config_re
        .captures_iter(content)
        .map(|caps| {
            let key = caps
                .get(1)
                .map(|m| m.as_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            let value = caps
                .get(2)
                .map(|m| m.as_str())
                .unwrap_or_default()
                .trim_start_matches('{')
                .trim_end_matches('}')
                .trim_end_matches(']')
                .to_ascii_lowercase();
            (key, value)
        })
        .collect())
}

/// Without the IP's TCL there is no latency to model, so a module whose
/// name still looks like a floating-point IP is only worth a warning.
fn warn_if_unmodeled_fp_ip(ip_module: &str) {
    const FP_PATTERNS: &[&str] = &[
        "_fadd_", "_fadds_", "_fsub_", "_fsubs_", "_fmul_", "_fmuls_", "_dadd_", "_dadds_",
        "_dsub_", "_dsubs_", "_dmul_", "_dmuls_",
    ];
    let lower = ip_module.to_ascii_lowercase();
    if FP_PATTERNS.iter().any(|p| lower.contains(p)) {
        eprintln!(
            "frt-cosim: FP IP '{ip_module}' detected by name but no TCL with c_latency found; \
             skipping replacement",
        );
    }
}

fn generate_xilinx_fp_ip_replacement(ip_module: &str, model: &XilinxFpIpConfig) -> String {
    let bit_width = if model.is_double { 64 } else { 32 };
    let ret_type = if bit_width == 64 {
        "longint unsigned"
    } else {
        "int unsigned"
    };
    let latency = model.latency;
    let dpi_func = model.dpi_func;
    let (third_port, dpi_args, dpi_call, valid_expr) = if model.operands == 3 {
        (
            format!(
                "    input  wire        s_axis_c_tvalid,\n    input  wire [{data_hi}:0] s_axis_c_tdata,\n",
                data_hi = bit_width - 1,
            ),
            format!("input {ret_type} a, input {ret_type} b, input {ret_type} c"),
            format!("{dpi_func}(s_axis_a_tdata, s_axis_b_tdata, s_axis_c_tdata)"),
            "s_axis_a_tvalid & s_axis_b_tvalid & s_axis_c_tvalid",
        )
    } else if let Some(subtract) = model.subtract_func {
        (
            "    input  wire        s_axis_operation_tvalid,\n    input  wire [7:0] s_axis_operation_tdata,\n".to_owned(),
            format!("input {ret_type} a, input {ret_type} b"),
            format!(
                "(s_axis_operation_tdata[0] ? {subtract}(s_axis_a_tdata, s_axis_b_tdata) \
                 : {dpi_func}(s_axis_a_tdata, s_axis_b_tdata))"
            ),
            "s_axis_a_tvalid & s_axis_b_tvalid & s_axis_operation_tvalid",
        )
    } else {
        (
            String::new(),
            format!("input {ret_type} a, input {ret_type} b"),
            format!("{dpi_func}(s_axis_a_tdata, s_axis_b_tdata)"),
            "s_axis_a_tvalid & s_axis_b_tvalid",
        )
    };
    let subtract_import = model.subtract_func.map_or_else(String::new, |subtract| {
        format!("import \"DPI-C\" function {ret_type} {subtract}({dpi_args});\n")
    });

    // Only the body differs between a combinational model and a
    // `latency`-deep pipeline; the shell (ports and the DPI import) is shared.
    let body = if latency == 0 {
        format!(
            "assign m_axis_result_tdata = {dpi_call};\n\
             assign m_axis_result_tvalid = {valid_expr};\n"
        )
    } else {
        let depth = latency;
        let depth_hi = depth - 1;
        format!(
            "\
reg [{data_hi}:0] pipe [0:{depth_hi}];
reg [{depth_hi}:0]  valid_pipe;

integer i;

always @(posedge aclk) begin
    if (aclken) begin
        pipe[0] <= {dpi_call};
        valid_pipe[0] <= {valid_expr};
        for (i = 1; i < {depth}; i = i + 1) begin
            pipe[i] <= pipe[i-1];
            valid_pipe[i] <= valid_pipe[i-1];
        end
    end
end

assign m_axis_result_tdata  = pipe[{depth_hi}];
assign m_axis_result_tvalid = valid_pipe[{depth_hi}];
",
            data_hi = bit_width - 1,
        )
    };
    format!(
        r#"`timescale 1ns/1ps

module {ip_module} (
    input  wire        aclk,
    input  wire        aclken,
    input  wire        s_axis_a_tvalid,
    input  wire [{data_hi}:0] s_axis_a_tdata,
    input  wire        s_axis_b_tvalid,
    input  wire [{data_hi}:0] s_axis_b_tdata,
{third_port}
    output wire        m_axis_result_tvalid,
    output wire [{data_hi}:0] m_axis_result_tdata
);

import "DPI-C" function {ret_type} {dpi_func}({dpi_args});
{subtract_import}
{body}
endmodule
"#,
        ip_module = ip_module,
        data_hi = bit_width - 1,
        ret_type = ret_type,
        dpi_func = model.dpi_func,
        third_port = third_port,
        dpi_args = dpi_args,
    )
}

fn generate_xilinx_divider_ip_replacement(
    ip_module: &str,
    model: &XilinxDividerIpConfig,
) -> String {
    let data_width = model.quotient_width + model.divisor_width;
    let depth_hi = model.latency - 1;
    format!(
        "`timescale 1ns/1ps

module {ip_module} (
    input  wire                    aclk,
    input  wire                    aclken,
    input  wire                    s_axis_dividend_tvalid,
    input  wire [{quotient_hi}:0] s_axis_dividend_tdata,
    input  wire                    s_axis_divisor_tvalid,
    input  wire [{divisor_hi}:0] s_axis_divisor_tdata,
    output wire                    m_axis_dout_tvalid,
    output wire [{data_hi}:0]     m_axis_dout_tdata
);

localparam DATA_WIDTH = {data_width};
wire [{quotient_hi}:0] quotient = s_axis_dividend_tdata / s_axis_divisor_tdata;
wire [{divisor_hi}:0] remainder = s_axis_dividend_tdata % s_axis_divisor_tdata;
wire [DATA_WIDTH-1:0] result = {{quotient, remainder}};
reg [DATA_WIDTH-1:0] data_pipe [0:{depth_hi}];
reg [{depth_hi}:0] valid_pipe = '0;
integer i;

always @(posedge aclk) begin
    if (aclken) begin
        data_pipe[0] <= result;
        valid_pipe[0] <= s_axis_dividend_tvalid & s_axis_divisor_tvalid;
        for (i = 1; i < {latency}; i = i + 1) begin
            data_pipe[i] <= data_pipe[i-1];
            valid_pipe[i] <= valid_pipe[i-1];
        end
    end
end

assign m_axis_dout_tdata = data_pipe[{depth_hi}];
assign m_axis_dout_tvalid = valid_pipe[{depth_hi}];

endmodule
",
        ip_module = ip_module,
        quotient_hi = model.quotient_width - 1,
        divisor_hi = model.divisor_width - 1,
        data_hi = data_width - 1,
        data_width = data_width,
        depth_hi = depth_hi,
        latency = model.latency,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nba_rewrite_stays_inside_combinational_block() {
        let src = "\
module m;
always @(*) begin
    a <= b;
end
always @(posedge clk) begin
    q <= d;
end
endmodule
";
        let out = rewrite_combinational_nba(src);
        assert!(out.contains("    a = b;"), "comb NBA rewritten:\n{out}");
        assert!(out.contains("    q <= d;"), "sequential NBA kept:\n{out}");
    }

    /// `begin` inside an identifier must not open a level: the depth
    /// never returning to zero leaks the rewrite into every sequential
    /// block below — silent RTL corruption.
    #[test]
    fn nba_rewrite_ignores_begin_inside_identifiers() {
        let src = "\
module m;
always @(*) begin
    state_begin <= next;
end
always @(posedge clk) begin
    q <= d;
end
endmodule
";
        let out = rewrite_combinational_nba(src);
        assert!(
            out.contains("    state_begin = next;"),
            "comb NBA rewritten:\n{out}"
        );
        assert!(out.contains("    q <= d;"), "sequential NBA kept:\n{out}");
    }

    /// The `end` inside `endcase` must not close the block early:
    /// statements after the case would silently keep their NBAs.
    #[test]
    fn nba_rewrite_survives_endcase() {
        let src = "\
module m;
always @(*) begin
    case (s)
        1'b0: x <= a;
    endcase
    y <= b;
end
endmodule
";
        let out = rewrite_combinational_nba(src);
        assert!(
            out.contains("        1'b0: x <= a;"),
            "case arm intact:\n{out}"
        );
        assert!(
            out.contains("    y = b;"),
            "post-case NBA rewritten:\n{out}"
        );
    }

    /// Keywords in comments must not perturb the depth either way.
    #[test]
    fn nba_rewrite_ignores_keywords_in_comments() {
        let src = "\
module m;
always @(*) begin
    // end of the hot path
    a <= b;
end
always @(posedge clk) begin
    q <= d;
end
endmodule
";
        let out = rewrite_combinational_nba(src);
        assert!(out.contains("    a = b;"), "comb NBA rewritten:\n{out}");
        assert!(out.contains("    q <= d;"), "sequential NBA kept:\n{out}");
    }

    /// A single-line `always @(*) a <= b;` must be rewritten on that line,
    /// and the rewrite must not leak one line past it into sequential logic.
    #[test]
    fn nba_rewrite_single_line_form_does_not_leak() {
        let src = "\
module m;
always @(*) a <= b;
always @(posedge clk) begin
    q <= d;
end
endmodule
";
        let out = rewrite_combinational_nba(src);
        assert!(
            out.contains("always @(*) a = b;"),
            "comb NBA rewritten:\n{out}"
        );
        assert!(out.contains("    q <= d;"), "sequential NBA kept:\n{out}");
    }

    /// The statement-on-next-line form rewrites exactly that statement.
    #[test]
    fn nba_rewrite_next_line_form_stops_after_the_statement() {
        let src = "\
module m;
always @(*)
    a <= b;
always @(posedge clk) begin
    q <= d;
end
endmodule
";
        let out = rewrite_combinational_nba(src);
        assert!(out.contains("    a = b;"), "comb NBA rewritten:\n{out}");
        assert!(out.contains("    q <= d;"), "sequential NBA kept:\n{out}");
    }

    #[test]
    fn resolve_verilator_bin_prefers_env_override() {
        let bin = PathBuf::from("/tmp/custom/verilator");
        assert_eq!(
            resolve_verilator_bin(Some(bin.clone()), None).expect("resolve bin"),
            bin
        );
    }

    #[test]
    fn resolve_verilator_bin_anchors_relative_runfiles_path() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let runfiles_root = tmp.path().join("bandwidth-verilator-zipsim.runfiles");
        let rel_bin = PathBuf::from("verilator+/bin/verilator");
        let abs_bin = runfiles_root.join(&rel_bin);
        std::fs::create_dir_all(abs_bin.parent().expect("bin parent")).expect("mkdir");
        std::fs::write(&abs_bin, []).expect("write bin");

        assert_eq!(
            resolve_verilator_bin(Some(rel_bin), Some(runfiles_root)).expect("resolve bin"),
            abs_bin
        );
    }

    #[test]
    fn verilator_root_from_layout_uses_bin_parent_parent_when_valid() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("verilator+");
        let bin = root.join("bin/verilator");
        // Create the layout Verilator expects: $ROOT/include/verilated.h
        std::fs::create_dir_all(root.join("include")).expect("mkdir include");
        std::fs::write(root.join("include/verilated.h"), []).expect("write verilated.h");
        std::fs::create_dir_all(bin.parent().expect("bin parent")).expect("mkdir bin");
        std::fs::write(&bin, []).expect("write bin");
        assert_eq!(verilator_root_from_layout(&bin).expect("root"), root);
    }

    #[test]
    fn verilator_root_from_layout_skips_system_install() {
        // System installs (Homebrew, apt) have include/verilated.h under
        // share/verilator/, not directly under the prefix. Verilator knows
        // its own root in this case, so we should not override it.
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("homebrew_prefix");
        let bin = root.join("bin/verilator");
        // Homebrew layout: share/verilator/include/verilated.h, NOT include/verilated.h
        std::fs::create_dir_all(root.join("share/verilator/include")).expect("mkdir");
        std::fs::write(root.join("share/verilator/include/verilated.h"), []).expect("write");
        std::fs::create_dir_all(bin.parent().expect("bin parent")).expect("mkdir bin");
        std::fs::write(&bin, []).expect("write bin");
        assert!(verilator_root_from_layout(&bin).is_none());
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
        let model = parse_xilinx_fp_ip_tcl_text(tcl)
            .expect("parse tcl")
            .expect("fp model");
        assert_eq!(model.dpi_func, "fp32_add");
        assert_eq!(model.latency, 5);
        assert_eq!(model.operands, 2);
    }

    #[test]
    fn models_an_adder_that_also_subtracts_by_its_operation_port() {
        // HLS shares one Add_Subtract IP between an add and a subtract.
        let tcl = r"
create_ip -name floating_point -version 7.1 -vendor xilinx.com -library ip -module_name RowPass_faddfsub_32ns_32ns_32_7_full_dsp_1_ip
set_property -dict [list CONFIG.a_precision_type Single \
                          CONFIG.add_sub_value Both \
                          CONFIG.c_latency 5 \
                          CONFIG.operation_type Add_Subtract] -objects [get_ips RowPass_faddfsub_32ns_32ns_32_7_full_dsp_1_ip] -quiet
";
        let model = parse_xilinx_fp_ip_tcl_text(tcl)
            .expect("parse tcl")
            .expect("fp model");
        assert_eq!(
            (model.dpi_func, model.subtract_func),
            ("fp32_add", Some("fp32_sub"))
        );
        let replacement = generate_xilinx_fp_ip_replacement(
            "RowPass_faddfsub_32ns_32ns_32_7_full_dsp_1_ip",
            &model,
        );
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
                          CONFIG.c_latency 2] [get_ips Fmadd_ip]
";
        let model = parse_xilinx_fp_ip_tcl_text(tcl)
            .expect("parse tcl")
            .expect("fma model");
        assert_eq!(model.dpi_func, "fp32_unfused_madd");
        assert_eq!(model.latency, 2);
        assert_eq!(model.operands, 3);
        let replacement = generate_xilinx_fp_ip_replacement("Fmadd_ip", &model);
        assert!(replacement.contains("s_axis_c_tdata"));
        assert!(replacement.contains("s_axis_c_tvalid"));
        assert!(replacement
            .contains("fp32_unfused_madd(s_axis_a_tdata, s_axis_b_tdata, s_axis_c_tdata)"));
    }

    #[test]
    fn parses_and_generates_unsigned_divider_ip_model() {
        let tcl = r"
create_ip -name div_gen -module_name Divide_ip
set_property -dict [list CONFIG.dividend_and_quotient_width 32 \
                          CONFIG.divisor_width 32 \
                          CONFIG.operand_sign {Unsigned} \
                          CONFIG.latency_configuration {Manual} \
                          CONFIG.latency 18 \
                          CONFIG.ACLKEN {true}] [get_ips Divide_ip]
";
        let config = parse_xilinx_divider_ip_tcl_text(tcl)
            .expect("parse tcl")
            .expect("divider model");
        assert_eq!(config.quotient_width, 32);
        assert_eq!(config.divisor_width, 32);
        assert_eq!(config.latency, 18);
        let model = generate_xilinx_divider_ip_replacement("Divide_ip", &config);
        assert!(model.contains("s_axis_dividend_tdata / s_axis_divisor_tdata"));
        assert!(model.contains("reg [17:0] valid_pipe"));
        assert!(model.contains("data_pipe[17]"));
    }

    #[test]
    fn generates_behavioral_replacement_for_floating_point_ip() {
        let model = XilinxFpIpConfig {
            dpi_func: "fp32_mul",
            subtract_func: None,
            is_double: false,
            latency: 5,
            operands: 2,
        };
        let replacement =
            generate_xilinx_fp_ip_replacement("ProcElem_fmul_32ns_32ns_32_4_max_dsp_1_ip", &model);
        assert!(replacement.contains("module ProcElem_fmul_32ns_32ns_32_4_max_dsp_1_ip"));
        assert!(replacement.contains("import \"DPI-C\" function int unsigned fp32_mul"));
        assert!(replacement.contains("m_axis_result_tvalid"));
    }

    #[test]
    fn generates_behavioral_replacement_files_in_rtl_dir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let wrapper = include_str!("../../testdata/Add_fadd_32ns_32ns_32_7_full_dsp_1.v");
        let tcl = include_str!("../../testdata/Add_fadd_32ns_32ns_32_7_full_dsp_1_ip.tcl");
        std::fs::write(
            tmp.path().join("Add_fadd_32ns_32ns_32_7_full_dsp_1.v"),
            wrapper,
        )
        .expect("write wrapper");
        std::fs::write(
            tmp.path().join("Add_fadd_32ns_32ns_32_7_full_dsp_1_ip.tcl"),
            tcl,
        )
        .expect("write tcl");

        let sources = read_rtl_sources(tmp.path()).expect("read rtl sources");
        generate_xilinx_ip_models(tmp.path(), &sources).expect("generate models");
        let model =
            std::fs::read_to_string(tmp.path().join("Add_fadd_32ns_32ns_32_7_full_dsp_1_ip.sv"))
                .expect("read generated model");
        assert!(model.contains("module Add_fadd_32ns_32ns_32_7_full_dsp_1_ip"));
        assert!(model.contains("import \"DPI-C\" function int unsigned fp32_add"));
    }
}
