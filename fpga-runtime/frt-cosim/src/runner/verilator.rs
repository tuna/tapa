use super::{configure_sim_command, environ::xilinx_environ, SimRunner};
use crate::context::CosimContext;
use crate::error::{CosimError, Result};
use crate::metadata::KernelSpec;
use crate::tb::verilator::VerilatorTbGenerator;
use crate::tb::{rtl_code, rtl_tokens};
use askama::Template;
use regex_lite::Regex;
use std::collections::{BTreeSet, HashMap};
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
                // IP replacement and assignment rewrites need a private inode
                // even when an old work directory links back to the input.
                // Avoid copy_file_range, which can expose zeroed RTL on ZFS.
                let source = std::fs::metadata(f)?;
                if !source.is_file() {
                    return Err(CosimError::Metadata(format!(
                        "expected a regular file at {}",
                        f.display()
                    )));
                }
                let mut input = std::fs::File::open(f)?;
                let mut copy = tempfile::NamedTempFile::new_in(&rtl_dir)?;
                std::io::copy(&mut input as &mut dyn std::io::Read, &mut copy)?;
                copy.as_file().set_permissions(source.permissions())?;
                copy.persist(rtl_dir.join(fname))
                    .map_err(std::io::Error::from)?;
            }
        }
        prepare_rtl(&rtl_dir)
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

/// Inspect each staged source once. Finish rewriting the original files
/// before adding models so a protected stub cannot overwrite its replacement.
fn prepare_rtl(rtl_dir: &Path) -> Result<()> {
    static IP: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?m)^\s*(\w+_ip)\s+\w+\s*\(").unwrap());
    let mut required = BTreeSet::new();
    let mut implemented = BTreeSet::new();
    for entry in std::fs::read_dir(rtl_dir)? {
        let path = entry?.path();
        if !crate::has_ext(&path, &["v", "sv", "vh"], false) {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        if crate::has_ext(&path, &["v", "sv"], false) && !content.contains("`pragma protect") {
            if let Some(name) = path.file_stem().and_then(|s| s.to_str()) {
                implemented.insert(name.to_owned());
            }
        }
        let code = LazyLock::new(|| rtl_code(&content));
        if content.contains("_ip") {
            required.extend(IP.captures_iter(&code).map(|caps| caps[1].to_owned()));
        }
        if content.contains("always @(*)") {
            let fixed = rewrite_combinational_nba(&content, &code);
            if fixed != content {
                std::fs::write(path, fixed)?;
            }
        }
    }

    for name in required.difference(&implemented) {
        let tcl = std::fs::read_to_string(rtl_dir.join(format!("{name}.tcl"))).unwrap_or_default();
        if let Some(model) = parse_xilinx_ip(name, &tcl)? {
            let replacement = model.render().map_err(CosimError::metadata)?;
            std::fs::write(rtl_dir.join(format!("{name}.sv")), replacement)?;
        } else {
            warn_if_unmodeled_fp_ip(name);
        }
    }
    Ok(())
}

/// Verilator converts non-blocking assignments inside combinational
/// `always @(*)` blocks to blocking ones. Apply that conversion explicitly.
fn rewrite_combinational_nba(content: &str, code: &str) -> String {
    // Match plain assignments immediately after a statement boundary. A line
    // break alone can also occur inside a comparison or a larger expression.
    static NBA: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^\s*\w+[ \t]*(<=)[^\n;]*;").unwrap());

    let mut result = String::with_capacity(content.len());
    let mut copied = 0;
    // Depth zero means a single statement or a 'begin' still to come.
    let mut depth = None;
    let mut parentheses = 0usize;
    let mut tokens = rtl_tokens(code);
    while let Some((word, mut tail)) = tokens.next() {
        match (word, depth) {
            ("always", _) => {
                depth = None;
                let Some(body) = tail
                    .trim_start_matches(|c: char| c != '\n' && c.is_whitespace())
                    .strip_prefix("@(*)")
                else {
                    continue;
                };
                tail = body;
                tokens = rtl_tokens(body);
                depth = Some(0);
                parentheses = 0;
            }
            (_, None) => continue,
            ("(", _) => parentheses += 1,
            (")", _) => parentheses = parentheses.saturating_sub(1),
            ("begin", Some(level)) => depth = Some(level + 1),
            ("end", Some(level)) if level > 1 => depth = Some(level - 1),
            ("end", _) => depth = None,
            (";", Some(0)) if parentheses == 0 => depth = None,
            (";" | "endcase" | "else", _) => {}
            _ => continue,
        }
        if depth.is_none() || parentheses != 0 {
            continue;
        }
        if let Some(caps) = NBA.captures(tail) {
            if word == "always" || caps[0].contains('\n') {
                let operator = code.len() - tail.len() + caps.get(1).unwrap().start();
                result.push_str(&content[copied..operator]);
                copied = operator + 1;
            }
        }
    }
    result.push_str(&content[copied..]);
    result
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
    let width = quotient.checked_add(divisor).ok_or_else(|| {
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Only the combinational block should change. In particular the next
    /// clocked assignment must still be nonblocking.
    fn check_block(combinational: &str, rewritten: &str) {
        let module = |block: &str| {
            format!(
                "module m;
{block}
always @(posedge clk) begin
    q <= d;
end
endmodule
"
            )
        };
        let src = module(combinational);
        assert_eq!(
            rewrite_combinational_nba(&src, &rtl_code(&src)),
            module(rewritten)
        );
    }

    #[test]
    fn nba_rewrite_stays_inside_combinational_block() {
        let block = "always @(*) begin
    a <= b;
end";
        check_block(block, &block.replace("a <= b;", "a = b;"));
    }

    /// A keyword within a pin name must not open or close a block. Both
    /// underscores and dollar signs are ordinary identifier characters.
    #[test]
    fn nba_rewrite_ignores_begin_inside_identifiers() {
        let block = "always @(*) begin
    state_begin <= state$end;
    done <= next;
end";
        check_block(block, &block.replace(" <= ", " = "));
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
        assert_eq!(
            rewrite_combinational_nba(src, &rtl_code(src)),
            src.replace("y <= b;", "y = b;")
        );
    }

    /// Keywords in comments must not perturb the depth either way.
    #[test]
    fn nba_rewrite_ignores_keywords_in_comments() {
        let block = r#"always @(*) begin
    // end of the hot path
    /* begin
    x <= q;
    */
    $display("begin");
    a <= b; /* begin */
end"#;
        check_block(block, &block.replace("a <= b;", "a = b;"));
    }

    #[test]
    fn nba_rewrite_preserves_comparisons_in_nested_conditions() {
        let src = "\
always @(*)
begin
    if (enable) begin
        if (
            a <= b) result <= c;
        else
            result <= (a <= b) ? c : d;
    end
    flag =
        a <= b;
    valid <= enable;
end
";
        assert_eq!(
            rewrite_combinational_nba(src, &rtl_code(src)),
            src.replace("result <= (", "result = (")
                .replace("valid <=", "valid =")
        );
    }

    /// A single-line `always @(*) a <= b;` must be rewritten on that line,
    /// and the rewrite must not leak one line past it into sequential logic.
    #[test]
    fn nba_rewrite_single_line_form_does_not_leak() {
        check_block("always @(*) a <= b;", "always @(*) a = b;");
    }

    /// The statement-on-next-line form rewrites exactly that statement.
    #[test]
    fn nba_rewrite_next_line_form_stops_after_the_statement() {
        check_block("always @(*)\n    a <= b;", "always @(*)\n    a = b;");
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
set_property -dict [list CONFIG.dividend_and_quotient_width 32 \
                          CONFIG.divisor_width 32 \
                          CONFIG.operand_sign {Unsigned} \
                          CONFIG.latency_configuration {Manual} \
                          CONFIG.ACLKEN {true} \
                          CONFIG.latency {18}] [get_ips Divide_ip]
";
        let model = render_ip("Divide_ip", tcl);
        assert!(model.contains("wire [31:0] quotient"));
        assert!(model.contains("wire [31:0] remainder"));
        assert!(model.contains("s_axis_dividend_tdata / s_axis_divisor_tdata"));
        assert!(model.contains("reg [17:0] valid_pipe"));
        assert!(model.contains("data_pipe[17]"));

        let invalid = tcl.replacen("32", &usize::MAX.to_string(), 1);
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
        let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
        let mut spec = KernelSpec::new("Add".into(), crate::metadata::Mode::Hls, Vec::new());
        spec.verilog_files
            .push(data.join("Add_fadd_32ns_32ns_32_7_full_dsp_1.v"));
        spec.tcl_files
            .push(data.join("Add_fadd_32ns_32ns_32_7_full_dsp_1_ip.tcl"));
        let run = |spec: &KernelSpec| {
            VerilatorRunner {
                dpi_lib: PathBuf::new(),
            }
            .prepare(spec, &CosimContext::default(), tmp.path())
            .unwrap();
        };

        let name = "Add_fadd_32ns_32ns_32_7_full_dsp_1_ip.sv";
        let path = tmp.path().join("rtl").join(name);
        run(&spec);
        let model = std::fs::read_to_string(&path).unwrap();
        assert!(model.contains("module Add_fadd_32ns_32ns_32_7_full_dsp_1_ip"));
        assert!(model.contains("import \"DPI-C\" function int unsigned fp32_add"));

        // An earlier simulation can leave an alias of a protected input.
        // Rewriting its NBA and replacing the stub must leave the source intact.
        let original = "`pragma protect\nalways @(*) begin\n    x <= a;\nend\n";
        let stub = tmp.path().join(name);
        std::fs::write(&stub, original).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::hard_link(&stub, &path).unwrap();
        spec.verilog_files.push(stub.clone());
        run(&spec);
        assert_eq!(std::fs::read_to_string(stub).unwrap(), original);
        assert_eq!(std::fs::read_to_string(path).unwrap(), model);
    }
}
