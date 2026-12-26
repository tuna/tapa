//! Shared Verilator cosim scaffold for the integration cosim tests:
//! probe for a `verilator` binary, stage the embedded RTL assets and a
//! C++ testbench in a tempdir, run `verilator --cc --exe --build`, and
//! assert the simulator prints PASS. The warning suppressions are the
//! union of the per-test lists (`-Wno-fatal` already keeps warnings
//! non-fatal, so extra suppressions only silence stderr noise).

use std::ffi::OsString;
use std::fmt::Write;
use std::process::Command;
use tapa_codegen::support_assets::VerilogAssets;

/// Verilator executable: `VERILATOR_BIN` when set (the Bazel-managed
/// hermetic binary staged in runfiles), else `verilator` from `PATH`.
fn verilator_bin() -> OsString {
    std::env::var_os("VERILATOR_BIN").unwrap_or_else(|| "verilator".into())
}

/// `VERILATOR_ROOT` for the hermetic binary: the @verilator module's
/// executable bakes in a placeholder root, so derive the real one from
/// the binary's location (`<root>/bin/verilator`). `None` for system
/// installs, which self-root.
fn verilator_root() -> Option<std::path::PathBuf> {
    let bin = std::path::PathBuf::from(verilator_bin());
    let root = bin.parent()?.parent()?;
    root.join("include")
        .join("verilated.mk")
        .exists()
        .then(|| root.to_path_buf())
}

/// A `verilator` command, whatever the caller's environment holds.
///
/// `VERILATOR_BIN` is removed: Verilator's own Perl frontend consumes that
/// variable to pick its backend binary, so leaving it pointed at a wrapper
/// would make the wrapper re-exec itself forever. `VERILATOR_ROOT` is the
/// one the binary's install layout implies, or unset for a system install,
/// which roots itself: an exported one may name another install, or none.
pub fn command() -> Command {
    let mut command = Command::new(verilator_bin());
    command
        .env_remove("VERILATOR_BIN")
        .env_remove("VERILATOR_ROOT");
    if let Some(root) = verilator_root() {
        command.env("VERILATOR_ROOT", root);
    }
    command
}

/// Is verilator runnable? Cosim tests skip cleanly without it — unless
/// `VERILATOR_BIN` is explicitly configured, in which case a broken
/// binary is a hard failure rather than a silent green skip (the
/// fail-closed contract for Bazel runs, mirroring frt's probe).
pub fn available() -> bool {
    let configured = std::env::var_os("VERILATOR_BIN").is_some();
    let ok = command()
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success());
    if !ok && configured {
        let bin = std::path::PathBuf::from(verilator_bin());
        panic!("VERILATOR_BIN is set but not runnable: {}", bin.display());
    }
    ok
}

/// Embedded Verilog asset source by file name.
pub fn asset_source(name: &str) -> Vec<u8> {
    VerilogAssets::get(name)
        .unwrap_or_else(|| panic!("{name} is an embedded asset"))
        .data
        .into_owned()
}

/// Stage the complete support library for a simulator.
pub fn stage_assets(root: &std::path::Path) -> Vec<String> {
    let mut sources: Vec<String> = Vec::new();
    for name in VerilogAssets::iter() {
        std::fs::write(root.join(name.as_ref()), asset_source(&name)).expect("write embedded RTL");
        sources.push(name.into_owned());
    }
    sources
}

/// Build the `top` module against the same support library shipped with
/// every design, the `extra` inline `(file, contents)` sources,
/// and the C++ `testbench`, with `-Gname=value` generic overrides from
/// `gparams`; then run the simulator and assert it exits zero after
/// printing PASS. Skips with a note when `verilator` is not installed.
pub fn run_cosim(top: &str, gparams: &[(&str, u32)], extra: &[(&str, &str)], testbench: &str) {
    if !available() {
        eprintln!("skipping {top} cosim: verilator not found via VERILATOR_BIN or PATH");
        return;
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let mut sources = stage_assets(root);
    for (name, contents) in extra {
        std::fs::write(root.join(name), contents).expect("write inline source");
        sources.push((*name).to_string());
    }
    std::fs::write(root.join("tb.cpp"), testbench).expect("write testbench");

    let build = command()
        .current_dir(root)
        .args(["--cc", "--exe", "--build", "--top-module", top])
        .args(
            gparams
                .iter()
                .map(|(name, value)| format!("-G{name}={value}")),
        )
        .args([
            "-Wno-WIDTH",
            "-Wno-UNUSEDSIGNAL",
            "-Wno-UNOPTFLAT",
            "-Wno-CASEINCOMPLETE",
            "-Wno-fatal",
            "--Mdir",
            "obj_dir",
            "-o",
            "sim",
        ])
        .args(sources)
        .arg("tb.cpp")
        .output()
        .expect("spawn verilator");
    assert!(
        build.status.success(),
        "verilator build failed ({top}, {gparams:?}):\n{}\n{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr),
    );

    let run = Command::new(root.join("obj_dir").join("sim"))
        .output()
        .expect("run simulator");
    assert!(
        run.status.success() && String::from_utf8_lossy(&run.stdout).contains("PASS"),
        "{top} cosim failed ({gparams:?}):\n{}\n{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr),
    );
}

/// Run every seed even after a failure. The scenario defines `Trial::run`
/// and owns its traffic, handshake checks and expected results.
pub fn run_seeded_cosim(
    top: &str,
    gparams: &[(&str, u32)],
    extra: &[(&str, &str)],
    seeds: u32,
    scenario: &str,
) {
    const DRIVER: &str = r#"
#include <verilated.h>
#include <cstdint>
#include <cstdio>
#include <random>
#include <memory>

static std::mt19937_64 rng;
inline int rnd(int n) { return (int)(rng() % (uint64_t)n); }
inline bool chance(int pct) { return rnd(100) < pct; }

struct Trial {
  uint64_t seed;
  long cycle = 0;
  int errors = 0;

  void fail(const char* what) {
    if (errors++ < 5) std::printf("seed %llu cycle %ld: %s\n", (unsigned long long)seed, cycle, what);
  }

  bool run();
};

int main(int argc, char** argv) {
  Verilated::commandArgs(argc, argv);
  bool ok = true;
  for (uint64_t seed = 1; seed <= kSeeds; ++seed) {
    rng.seed(seed);
    ok = Trial{seed}.run() && ok;
  }
  std::printf(ok ? "PASS\n" : "FAIL\n");
  return ok ? 0 : 1;
}
"#;
    // The C++ oracle and the Verilog instance use the same parameter values.
    let mut testbench = format!(
        "#include \"V{top}.h\"\nusing Dut = V{top};\nconstexpr unsigned kSeeds = {seeds};\n{DRIVER}\n"
    );
    for (name, value) in gparams {
        writeln!(testbench, "constexpr auto TB_{name} = {value};").unwrap();
    }
    testbench.push_str(scenario);
    run_cosim(top, gparams, extra, &testbench);
}

/// Drive all FIFO-compatible primitives from the same reset state. Each
/// scenario chooses the reset duration and the sequence of transfers.
pub fn run_fifo_cosim(top: &str, gparams: &[(&str, u32)], scenario: &str) {
    const DRIVER: &str = r#"
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <deque>
#include <utility>
#include <vector>

inline uint32_t next_random(uint32_t* state) {
    uint32_t value = *state;
    value ^= value << 13;
    value ^= value >> 17;
    value ^= value << 5;
    *state = value;
    return value;
}

inline void check(bool condition, const char* message, int code = 1) {
    if (!condition) {
        std::printf("FAIL: %s\n", message);
        std::exit(code);
    }
}

// The relay and handshake pipeline have the same accepted-transfer
// contract. Each workload chooses its own producer and consumer demand.
template <typename Tick, typename Demand>
int check_relay(Dut& dut, Tick posedge, int count, Demand demand) {
    std::vector<unsigned> got;
    int sent = 0;
    for (int cycle = 0; cycle < 200000 && (int)got.size() < count; ++cycle) {
        const auto request = demand(cycle);
        const bool write = sent < count && dut.if_full_n && request.first;
        const bool read = dut.if_empty_n && request.second;
        dut.if_write = write;
        dut.if_din = write ? (unsigned)sent : 0u;
        dut.if_read = read;
        dut.eval();
        if (read) got.push_back((unsigned)dut.if_dout);
        if (write) ++sent;
        posedge();
    }

    if ((int)got.size() != count) {
        printf("FAIL: relayed %d of %d items (deadlock or loss)\n", (int)got.size(), count);
        return 1;
    }
    for (int i = 0; i < count; i++) {
        if (got[i] != (unsigned)i) {
            printf("FAIL: got[%d]=%u expected %d (reorder or corruption)\n", i, got[i], i);
            return 2;
        }
    }
    return 0;
}

int main(int argc, char** argv) {
    Verilated::commandArgs(argc, argv);
    Dut dut;
    dut.clk = 0;
    dut.reset = 1;
    dut.if_write_ce = 1;
    dut.if_read_ce = 1;
    dut.if_write = 0;
    dut.if_read = 0;
    dut.if_din = 0;
    const auto posedge = [&]() {
        dut.clk = 1; dut.eval();
        dut.clk = 0; dut.eval();
    };
"#;
    let testbench = format!(
        r#"#include <verilated.h>
#include "V{top}.h"
using Dut = V{top};
{DRIVER}{scenario}
}}
"#
    );
    run_cosim(top, gparams, &[], &testbench);
}
