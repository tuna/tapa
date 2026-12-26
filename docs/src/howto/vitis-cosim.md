<a id="vitis-cosimulation"></a>

# Vitis hardware emulation

Use this check when the kernel passes [fast RTL cosimulation](fast-cosim.md)
and you need to exercise the platform shell and XRT. The following commands
target a programmable-logic kernel on an Alveo U55C. For an embedded
design with AI Engine tasks, follow the
[AI Engine hardware emulation path](aie.md#hardware-emulation) instead.

## What you need

- Linux with Vitis and XRT set up in the current shell.
- A platform accepted by the installed `v++` release.
- The `vecadd.xo` package and `vadd` host from
  [compile for an FPGA](../start/full-compilation.md).

Use `command -v v++ emconfigutil` and `platforminfo -l` to check the
environment. Allow time for the platform link and simulator startup.
Keep the input small.

## Commands

### Generate the hardware emulation bitstream

Set the platform to the one used when compiling the XO. Give the output
a distinct name so it stays separate from a hardware build.

```bash
platform=xilinx_u55c_gen3x16_xdma_3_202210_1
v++ -o vecadd.hw_emu.xclbin \
  --link --target hw_emu \
  "--vivado.prop=fileset.sim_1.xsim.elaborate.xelab.more_options={--cc clang}" \
  --kernel VecAdd --platform "$platform" vecadd.xo
```

The quoted option selects XSIM's bundled Clang for the C code generated
during elaboration. This matches the [repository build](https://github.com/tuna/tapa/blob/main/bazel/v%2B%2B_rules.bzl).
Keep the entire option in one argument.

Check for `vecadd.hw_emu.xclbin` before continuing. `--kernel` must match
the case-sensitive top name in the package. For this PL-only design use
`v++ --target hw_emu`. The Vitis path through `tapa link --sim` is for
embedded AI Engine designs.

### Run the hardware emulation

Use the same host and 1,000-element comparison as in the RTL check.

```bash
./vadd --bitstream=vecadd.hw_emu.xclbin 1000
```

The runtime reads the emulation target from the package and sets
`XCL_EMULATION_MODE` when that variable is absent. An existing setting
takes precedence. On this Alveo path, the runtime looks for a matching
`emconfig.json` and can call `emconfigutil` to generate one.

## Expected output

The host reports kernel time and prints `PASS!` on a match. Vitis can
also report `All the simulator processes exited successfully`. Exact
messages depend on the tool release.

## Validation

Check all three outcomes. The application exits with status zero,
the host comparison passes and the simulator processes exit successfully.
Use timings to diagnose the emulated run. Global memory and interconnect
are models. Measure end-to-end performance on the target board.

## If something goes wrong

| Where it stops | Check |
|---|---|
| Link | Match `--kernel` to `VecAdd` and use the platform reported by `platforminfo -l`. |
| `XSIM 43-3409` on `xsim_*.c` | Inspect `elaborate.log`. On a Vitis 2025.2 U55C run, [GCC 15's C23 defaults](https://gcc.gnu.org/gcc-15/porting_to.html) rejected a generated function declaration. Check the bundled Clang option above. |
| Emulation setup | Source XRT and the Vitis environment. Check for stale `XCL_EMULATION_MODE` or `EMCONFIG_PATH` settings. |
| Simulation | Reduce the input and follow the [cosimulation diagnostics](../troubleshoot/cosim-issues.md). |

For a physical card, build a separate [hardware bitstream](build-and-run.md).
