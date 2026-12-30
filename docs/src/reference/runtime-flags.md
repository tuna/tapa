# Runtime flags

Pass these flags to the **host executable**. Put environment variables
before the command and flags after it. For options to `tapa compile`
and other build steps, see [CLI commands](cli.md).

```bash
TAPA_CONCURRENCY=1 ./vadd 4
./vadd --bitstream=vecadd.xo -cosim_simulator verilator 1000
```

The application defines its own `--bitstream` option and forwards the
path to `tapa::invoke`. The [quick reference](cheatsheet.md#host-code)
shows the host code. These examples use [VecAdd](../start/first-run.md).

## Environment variables

Set variables before launching the process. Some settings are cached on
first use. To change them reliably, start a new run.

### Software simulation

| Variable | Default | Effect |
|---|---|---|
| `TAPA_CONCURRENCY` | Physical cores available under CPU affinity | Number of coroutine workers on Linux. Use `1` to simplify scheduling. It has no effect on HLS jobs or on macOS, where each task has its own thread. |
| `TAPA_STREAM_LOG_DIR` | Unset | Existing directory for [named stream logs](../howto/software-simulation.md#stream-logging). The file name includes the task instance path. Unnamed streams have no log. |
| `TAPA_STREAM_LEFTOVER_LOG_COUNT` | `10` | Maximum leftover tokens reported when a nonempty stream is destroyed. Invalid or nonpositive values warn and use the default. |
| `TAPA_STALL_WARN_SECONDS` | `10` | Seconds without stream progress before a [stall warning](../troubleshoot/deadlocks-and-hangs.md). Set `0` to disable it. |
| `TAPA_HOME` | Installation prefix set by the installer | Locates TAPA runtime libraries. Update after relocating the installation or moving a host executable to a new machine. |

`TAPA_CONCURRENCY` reads a signed decimal prefix after optional whitespace.
If a supplied value lacks a prefix or lies outside `1` through `INT_MAX`,
the runtime uses one worker.

The stall detector reports up to eight stalls per process, then prints a
suppression notice. It pauses during kernel execution. Invalid durations,
including those outside the unsigned 64-bit nanosecond range, warn and
use the default.

<a id="example-single-worker-simulation"></a>

### Run on one worker

```bash
TAPA_CONCURRENCY=1 ./vadd 4
```

<a id="example-enable-stream-logging"></a>

### Record named writes

```bash
mkdir -p logs
TAPA_STREAM_LOG_DIR="$PWD/logs" ./vadd 4
```

See the [four-element trace](../start/first-debug.md) for expected values.

## Host executable flags (fast cosim)

The examples use gflags, which accepts both `-cosim_work_dir` and
`--cosim_work_dir`. Except for `-cosim_simulator`, a nondefault flag
sets the runtime variable shown below. Leaving a flag at its default
preserves an existing environment setting. Unset the variable if you
want the built-in default.

| Host flag | Environment variable | Effect |
|---|---|---|
| `-cosim_simulator NAME` | — | `xsim` by default (Linux, Vivado) or `verilator` (Linux/macOS, 5.044+). |
| `-cosim_work_dir DIR` | `FRT_COSIM_WORK_DIR` | Keep generated files. Otherwise a temporary directory is removed on exit. Use a UTF-8 path for XSim. Avoid spaces with Verilator and GNU Make. |
| `-cosim_work_dir_parallel` | `FRT_COSIM_WORK_DIR_PARALLEL` | Give each concurrent instance a unique subdirectory under the work directory. |
| `-cosim_timeout_seconds N` | `FRT_COSIM_TIMEOUT_SECONDS` | Stop the simulator process group after `N` seconds of wall time. `0` disables the limit by default. |
| `-cosim_setup_only` | `FRT_COSIM_SETUP_ONLY` | Write the simulation environment and inputs, then exit before simulation. |
| `-cosim_resume_from_post_sim` | `FRT_COSIM_RESUME_FROM_POST_SIM` | Reopen existing simulated buffers and run the host checks. |
| `-xsim_part_num PART` | `FRT_XSIM_PART_NUM` | Override the part number recorded in the archive. |
| `-xsim_save_waveform` | `FRT_XSIM_SAVE_WAVEFORM` | Record a Vivado waveform database. Keep the work directory too. |
| `-xsim_start_gui` | `FRT_XSIM_START_GUI` | Open the Vivado GUI for interactive debugging. |

### Additional simulator settings

Each automatic XSim or Verilator launch inherits the current host
environment. FRT looks for `vitis_hls` on `PATH`, falling back to `vivado`.
It sources that installation's `settings64.sh` and then
`$XILINX_XRT/setup.sh` when present. Each successful script adds or
overrides variables for the next step. XRT emulation applies the same
setup once per process.

| Variable | Default | Effect |
|---|---|---|
| `FRT_STREAM_DEBUG` | Unset | Log successful host-bound stream reads and writes. Use a small input. |
| `FRT_COSIM_YIELD` | `1` | Yield briefly on empty reads or full writes to let other simulators progress. Set `0` to busy-wait. |
| `FRT_XSIM_LEGACY` | `0` | Set to `1` for older Vivado versions that use the `xelab.more_options` fileset property. The default uses `xsim.elaborate.xelab.more_options`. Both pass the same DPI options to `xelab`. |
| `FRT_VERILATOR_BUILD_LOCK` | `frt-verilator-build.lock` in `$TMPDIR` | Lock file for serializing Verilator builds across cosimulation processes on a host. |
| `VERILATOR_BIN` | `verilator` on `PATH` | Path to the [Verilator executable](../troubleshoot/cosim-issues.md#verilator-issues). |

<a id="example-save-waveforms-from-a-named-work-directory"></a>

### Save a waveform

```bash
./vadd --bitstream=vecadd.xo \
  -cosim_work_dir ./cosim_work -xsim_save_waveform 1000
```

Inspect `cosim_work/run/cosim.sim/sim_1/behav/xsim/wave.wdb` in Vivado.

<a id="example-setup-manual-xsim-run-and-resume"></a>

### Separate setup, simulation and checking

Use `-cosim_setup_only` to generate the files, run
[xsim](../howto/fast-cosim.md#setup-manual-xsim-run-and-resume) or
[Verilator](../howto/fast-cosim.md#manual-verilator-run), then pass
`-cosim_resume_from_post_sim` with the same directory, archive and
inputs. Resume alone does not run RTL.

## Board selection and V80 libraries

These flags use PCIe bus, device and function (BDF) addresses. Check
the address on the machine running the host program.

| Host flag | Environment variable | Effect |
|---|---|---|
| `-xocl_bdf BDF` | `FRT_XOCL_BDF` | Select the XRT device for an xclbin. By default devices are tried in index order until one accepts the xclbin. Specify a card on a shared host. |
| `-vrt_bdf BDF` | `FRT_VRT_BDF` | Required for a hardware vbin. VRT opens the selected V80 through `vrtd`. Read the [card-reset warning](../howto/v80.md#on-the-board) first. |
| — | `FRT_VRTD_LIBRARY` | Explicit path to `libvrtd.so.1` for SLASH hardware. Tried before the loader search path and standard SLASH install prefixes. |
| — | `FRT_ZMQ_LIBRARY` | Explicit path to `libzmq.so.5` for SLASH simulation. Tried before the loader search path. |
