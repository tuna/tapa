<a id="fast-hardware-simulation"></a>

# Fast RTL cosimulation

Run the packaged RTL with the same inputs and host check used in
[software simulation](software-simulation.md). You can test RTL logic
and stream handshakes before spending time on a hardware link. The
simulator models external memory and interconnect functionally. Use
[Vitis hardware emulation](vitis-cosim.md) for a platform-level check.

## What you need

Start with `vecadd.xo` and the matching `vadd` host from
[compile for an FPGA](../start/full-compilation.md). For a different
kernel, use the host built for its interface.

| Backend | Requirements | Check first |
|---|---|---|
| xsim (default) | Vivado on Linux | `command -v vivado xsim` |
| Verilator | Verilator 5.044 or later on Linux or macOS, plus build tools | `verilator --version` |

You can run a supported RTL archive with Verilator on a machine without
Vivado. Synthesizing a new archive still requires the appropriate HLS tools.

## Commands

### Basic run

Compare a short CPU run with a run of the XO. Keep the input size the same.

```bash
./vadd 1000
./vadd --bitstream=vecadd.xo 1000
```

Check for `PASS!` in **both** runs. The RTL run also launches the
simulator. The first launch can spend minutes generating and compiling
models. For `xilinx-hls` and `xilinx-slash` pass the corresponding RTL
ZIP, for example `./vadd --bitstream=vecadd.zip 1000`.

### Choosing a simulator backend

To repeat the same test with Verilator, change one host flag.

```bash
./vadd --bitstream=vecadd.xo -cosim_simulator verilator 1000
```

Each Verilator run uses a fresh directory. It elaborates the kernel to
check its ports, then builds the SystemVerilog wrapper and C++ driver.
With `-cosim_work_dir`, inspect the inputs in `rtl/`, `tb.sv` and
`tb.cpp` and the completed build in `obj_dir/`. Set `OBJCACHE=ccache`
to reuse compiled C++ across runs if ccache is installed.

FRT searches for the DPI library using native file names. For an XSim
library path outside UTF-8 it creates a link beside the extracted RTL.
Keep the XSim work and temporary directories on UTF-8 paths so Tcl can
name them.

If several installations share the machine, set `VERILATOR_BIN` to the
full path of the intended executable. Older releases can reject the AXI master that
Vitis HLS generates for an `mmap` port, and the failure surfaces as a
misleading Verilog parsing error. See [Cosimulation
Issues](../troubleshoot/cosim-issues.md) for the full diagnosis.

**Check the recorded part.** Both XO and HLS ZIP packages carry it in
`tapa.json`. Use `-xsim_part_num` only if you need to override that part.
Using another family can select the wrong model for a primitive, including
a V80 floating-point operator.

### Which vendor IP can Verilator model?

TAPA reads the packaged Tcl configuration for supported floating-point
and unsigned divider IP, including the latency and clock enable.

| Unit | Modeling detail |
|---|---|
| Shared add/subtract | Operation bit 0 selects subtraction. |
| Single-precision unfused multiply-add | The product rounds before the addition. |
| Nonblocking `Fixed_to_Float` | Signed 32- or 64-bit integer input with zero fractional bits converts directly to single precision. Requires explicit latency, one input per enabled clock, no reset and no output backpressure. |
| Unsigned divider | The quotient and remainder each occupy whole bytes. For a 15-bit dividend and an 11-bit divisor, the quotient starts at bit 16. Only declared input bits enter the division. Widths and latency must be positive. An overflowing combined width is an error. |

### Saving waveforms

Choose a fresh persistent directory for this run. Without one the
simulator deletes the temporary directory on exit, including the waveform.

```bash
./vadd --bitstream vecadd.xo \
    -cosim_work_dir ./cosim_work \
    -xsim_save_waveform \
    1000
```

Look for a `.wdb` file under `cosim_work/`. Use
[the waveform checklist](../troubleshoot/cosim-issues.md) to find the
first handshake that fails.

### Setup, manual xsim run, and resume

Use this workflow when you need to inspect or modify the generated xsim
environment before running it. Keep the archive, host, inputs and work
directory the same across all three steps. Use the generated testbench
with the DPI library from the same build. Step 2 performs the simulation.

```bash
cosim="$PWD/cosim_work"

# Step 1: generate the work directory and dpi_config.json, then exit.
./vadd --bitstream=vecadd.xo \
    -cosim_work_dir "$cosim" \
    -cosim_setup_only \
    1000

# Step 2: inspect the files if needed, then run xsim yourself.
TAPA_DPI_CONFIG="$cosim/dpi_config.json" \
  HOME="$cosim/run" \
  vivado -mode batch -source "$cosim/run_cosim.tcl"

# Step 3: reopen the simulated buffers and run host-side checks.
./vadd --bitstream=vecadd.xo \
    -cosim_work_dir "$cosim" \
    -cosim_resume_from_post_sim \
    1000
```

For step 1, setting `FRT_COSIM_SETUP_ONLY=1` on the host command has the
same effect as `-cosim_setup_only`. The host exits as soon as it writes
the simulator inputs, before the application's correctness checks.
The work directory may be a symbolic link. Keep the generated `run/`,
`rtl/` and `obj_dir/` directories and their staged subdirectories free of
directory links.
For step 2, pass the absolute path in `TAPA_DPI_CONFIG`. You can also
pass the JSON text directly when it fits in an environment variable.
If you edit stream paths in `dpi_config.json`, keep each port's `dir`
and `dpi_width_bytes`. The driver checks both before the first beat.
Use at most one input and one output per queue. A queue can be
created after setup. It must exist when the simulator attaches.
The final command reopens the saved buffers and lets the application
check the results. It needs no simulator or DPI library. A host buffer
larger than its saved mapping is rejected.

### Manual Verilator run

For a manual build, add `-cosim_simulator verilator` to steps 1 and 3
above and start in a fresh work directory. Setup writes `tb.sv` and
`tb.cpp` without running Verilator. Use the DPI library from the same
installation. On Linux, replace step 2 for the VecAdd example with the
following commands.

```bash
dpi=/absolute/path/to/libfrt_dpi_verilator.so
(
  cd "$cosim/rtl" || exit 1
  unset VERILATOR_BIN
  verilator --cc --top-module tb_VecAdd --prefix VVecAdd --Mdir ../obj_dir \
    --no-timing --unroll-count 0 -Wno-fatal -Iinclude -y ip ./*.v "$cosim/tb.sv" \
    --exe ../tb.cpp -LDFLAGS '"$$TAPA_DPI_LIBRARY"' &&
  TAPA_DPI_LIBRARY="$dpi" make -C ../obj_dir -f VVecAdd.mk VVecAdd &&
  TAPA_DPI_CONFIG="$cosim/dpi_config.json" ../obj_dir/VVecAdd
)
```

Run from `rtl/` so relative ROM paths resolve. Keep `-y ip` so Verilator
can find generated models even if a packaged file has the same stem.
For other designs,
take `--top-module` from the module declaration in `tb.sv` and use
`V` followed by the kernel name for the prefix, makefile and executable.
Replace the glob with the packaged source list in archive order if the
design includes SystemVerilog, headers or order-dependent macros.
Verilator stages nested `.vh` and `.svh` paths relative to the top
source under `rtl/include/`. Use the relative path in your include
directive. A bare header name selects the top directory's file or,
if absent, a unique nested match. The kernel is the `dut` instance
inside the wrapper. Automatic runs also check the elaborated kernel
ports before building the wrapper.

### Parallel runs

For multiple kernels, run the upper task in software. Pass a
`tapa::executable` after the child function in each `.invoke` that
should run RTL. Sequential calls to `tapa::invoke` in `main` would run
one at a time. With a persistent work directory, add
`-cosim_work_dir_parallel` to prevent collisions. Each instance reserves
a separate `cosim-*` directory under the work directory. To resume a
setup-only run after manual simulation, use its subdirectory as
`-cosim_work_dir` and omit `-cosim_work_dir_parallel`. Follow
[Lab 5](../tutorials/lab-05-parallel-cosim.md) for the working example.

## Check Verilator without Vitis

The repository includes [hand-written RTL fixtures](https://github.com/tuna/tapa/tree/main/tests/apps/vadd/hls-fixtures/PROVENANCE.md)
for the vector adder. Use them to check TAPA's graph extraction, RTL
assembly, packaging and Verilator runner on a machine without vendor
tools. They stand in for HLS output. Their report numbers are illustrative.
Changing the C++ arithmetic will **not** change these modules.

From the repository root, use a fresh `work.fixture` directory. The part
and clock must match the fixture reports.

```bash
cd tests/apps/vadd
tapa g++ -- vadd.cpp vadd-host.cpp -o vadd
tapa -w work.fixture analyze --top VecAdd --target xilinx-hls -f vadd.cpp
mkdir work.fixture/hls
cp -R hls-fixtures/*/ work.fixture/hls/
tapa -w work.fixture synth --part-num xcu55c-fsvh2892-2L-e \
  --clock-period 3.33 --hls-fixtures
tapa -w work.fixture pack -o fixture.zip
./vadd --bitstream=fixture.zip -cosim_simulator verilator 1000
```

Expect `PASS!`. To check your own changes to a kernel, generate fresh
RTL with [the regular synthesis flow](../start/full-compilation.md).

## Runtime flags reference

The [host flags](../reference/runtime-flags.md#host-executable-flags-fast-cosim)
control simulator selection, timeouts and output directories. Supply
them to the host executable.

## Expected output

A completed run returns control to the host. For `vadd` look for
`PASS!` and exit status zero. A clean simulator exit alone does not
establish that the output values agree. Compare the host result.

## If something goes wrong

- **No simulator launches** — check the bitstream path and unset
  `FRT_COSIM_SETUP_ONLY` if you previously used setup mode.
- **The simulator never finishes** — set `-cosim_timeout_seconds` to
  a budget that includes the simulator build and keep the work directory.
- **Wrong values or a tool error** — follow
  [cosimulation issues](../troubleshoot/cosim-issues.md) before linking.
