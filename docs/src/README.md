<a id="welcome"></a>

# TAPA documentation

TAPA is a high-level synthesis (HLS) framework for AMD Xilinx FPGAs.
You write C++ functions, launch them as concurrent tasks, and connect them
with typed streams and memory interfaces. Test the graph on a CPU, then
synthesize the same kernel into Verilog RTL.

## Start with a CPU

For the first simulation, use x86-64 Linux with GCC 7.5 or newer.
You can wait until the hardware steps to set up Vitis and a board.

1. [Install TAPA](start/installation.md) and check the version.
2. [Run vector addition](start/first-run.md). Build the host and kernel,
   check for `PASS!` and inspect the four tasks the compiler found.
3. [Trace four values](start/first-debug.md) through the streams.
4. [Change the design in Lab 1](tutorials/lab-01-vadd.md) or
   [build the RTL](start/full-compilation.md).

## Choose your path

| If you want to… | Start here |
|---|---|
| Understand how C++ becomes hardware | [Programming model](concepts/programming-model.md) · [Compilation stages](concepts/compile-pipeline.md) |
| Port an existing kernel | [Migrate from Vitis HLS](tutorials/lab-03-vitis-hls.md) · [Custom RTL](tutorials/lab-04-custom-rtl.md) |
| Learn from working designs | [Five labs](tutorials/learning-path.md) · [Examples and benchmarks](tutorials/examples-catalog.md) |
| Verify a kernel before linking | [Fast RTL cosimulation](howto/fast-cosim.md) · [Vitis hardware emulation](howto/vitis-cosim.md) |
| Target a board | [Alveo U-series](howto/build-and-run.md) · [V80](howto/v80.md) · [AI Engine](howto/aie.md) |
| Improve throughput or timing | [Performance tuning](howto/performance-tuning.md) · [Floorplanning](howto/floorplan.md) |
| Work on the compiler | [Build from source](developer/build.md) · [Architecture](developer/architecture.md) · [Contribute](developer/contributing.md) |

## Most common tasks

- **Look up a symbol** in the [C++ quick reference](reference/cheatsheet.md)
  or the [full C++ API](reference/api.md).
- **Find a flag or report** in the [CLI](reference/cli.md),
  [runtime flags](reference/runtime-flags.md) or [output files](reference/output-files.md).
- **Unblock a run** with [common errors](troubleshoot/common-errors.md),
  [deadlocks](troubleshoot/deadlocks-and-hangs.md) or
  [cosimulation issues](troubleshoot/cosim-issues.md).

## Match the manual to your build

This manual follows the [main branch](https://github.com/tuna/tapa).
The installer uses [published releases](https://tapa.build/releases/).
Check `tapa --version` and `tapa <command> --help` if your installation
differs. The `docs` folder under each Git tag records that release's
manual. For help, [report a reproducible issue](developer/contributing.md#reporting-issues).

## Sponsors

[UCLA VAST](https://vast.cs.ucla.edu/) led the original research and
provided FPGA access. [Tsinghua University TUNA Association](https://tuna.moe/)
provides infrastructure and community maintenance.
[Moonshot AI](https://www.moonshot.ai/) provides Kimi model tokens for development.
See the [papers and application designs](reference/publications.md).
