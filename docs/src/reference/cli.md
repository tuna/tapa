# CLI commands

Choose the stage you need. Use `tapa --version` to identify an installation
and `tapa <command> --help` to confirm its flags. The manual tracks the
development branch. A [published build](https://tapa.build/releases/) can
have a different command set.

| Command | Input | Result |
|---|---|---|
| [`tapa g++`](#tapa-g) | Host and kernel C++ | Host executable for simulation and runtime checks |
| [`tapa compile`](#tapa-compile) | Kernel C++ and target | Analyze, synthesize and package in one command |
| [`tapa analyze`](#tapa-analyze) | Kernel sources and top task | Task graph and `tapa.json` |
| [`tapa synth`](#tapa-synth) | Analyzed graph and device | RTL, synthesis reports and any AI Engine graph |
| [`tapa floorplan`](#tapa-floorplan) | Synthesized design | Planned RTL and separate constraints |
| [`tapa pack`](#tapa-pack) | Synthesized or planned design | `.xo` or `.zip` |
| [`tapa link`](#tapa-link) | Package and required companion files | `.xclbin` or `.vbin` |
| [`tapa version`](#tapa-version) | Installed binary | Version string |
| [`tapa update`](#tapa-update) | Existing installation | Latest published version |

See [runtime flags](runtime-flags.md) for arguments passed to the host
executable, such as `-cosim_work_dir` and `-xocl_bdf`.

## Command order and state

```text
tapa [global options] <command> [command options]
```

Put global options before the first command. Build stages can share a
work directory in one invocation. This U55C example uses the kernel from
[vector addition](../start/first-run.md).

```bash
tapa -w work.out \
  analyze --top VecAdd -f vadd.cpp \
  synth --platform xilinx_u55c_gen3x16_xdma_3_202210_1 --clock-period 3.33 \
  pack -o vecadd.xo
```

TAPA parses the entire chain before creating the work directory or loading
remote settings. Ending with `pack --help` prints help without running
analysis. Stages execute left to right. `analyze`, `synth` and `floorplan`
save state in `tapa.json`. A following `synth`, `floorplan` or `pack` uses
that state in memory. Separate invocations read it from disk, so repeat
`-w work.out` when using a custom directory.

Short options accept separate or attached values. For example, `-j 1`,
`-j1` and `-j=1` all select one job. A command name used as an option
value, such as `--top synth`, stays with that option. Compiler flags can
start with a dash (`-c -Iinclude`). For other values starting with a dash,
attach the value to its option, as in `--output=-kernel.xo`.

## Global options

The default work directory is `./work.out/`. See [remote execution](../howto/remote-execution.md)
for where files live when vendor tools run over SSH.

| Flag | Description |
|------|-------------|
| `--work-dir DIR` / `-w DIR` | Working directory for intermediate artifacts (default: `./work.out/`). |
| `--temp-dir DIR` | Temporary directory, exported to child tools through `TMPDIR`. |
| `--verbose` / `-v` | Increase logging verbosity. Repeatable (e.g., `-vv`). |
| `--quiet` / `-q` | Decrease logging verbosity. Repeatable. |
| `--remote-host user@host[:port]` | Remote Linux host where vendor tools run. |
| `--remote-key-file PATH` | SSH private key file for authenticating to the remote host. |
| `--remote-xilinx-settings PATH` | Path to `settings64.sh` on the remote host. |
| `--remote-ssh-control-dir DIR` | Local directory for SSH multiplex control sockets. |
| `--remote-ssh-control-persist DURATION` | How long the SSH master socket stays alive (default: `30m`). |
| `--remote-disable-ssh-mux` | Disable SSH connection multiplexing. |
| `--version` / `-V` | Print the TAPA version and exit. |
| `--help` / `-h` | Print full or short help. Place after a command to see that command's options. |

## tapa compile

Use this shortcut for a straight build. It accepts options from
`analyze`, `synth` and `pack`. Run the stages separately to insert
[floorplanning](#tapa-floorplan). For an RTL build, also supply
`--platform` or a part and clock as described under [synthesis](#tapa-synth).

### Required flags

| Flag | Description |
|------|-------------|
| `--top TASK` / `-t TASK` | Top-level task function name. |
| `--input FILE` / `-f FILE` | Kernel source file. Each flag is one translation unit. Repeat for multi-file programs. |

### Commonly used optional flags

| Flag | Description |
|------|-------------|
| `--output FILE` / `-o FILE` | Output path (default: `work.xo`, or `work.zip` for the `xilinx-hls` and `xilinx-slash` targets and for a top on the AI Engine with no PL kernel); a missing `.xo` or `.zip` suffix is appended. |
| `--part-num PART` | Target FPGA part number (e.g., `xcu250-figd2104-2L-e`). |
| `--platform PLATFORM` / `-p PLATFORM` | Vitis [platform name or directory](#tapa-synth). Alternative to `--part-num`. [Remote AI Engine graph compilation](../howto/remote-execution.md#how-remote-execution-works) uploads the selected directory in full. |
| `--clock-period NS` | Target clock period in nanoseconds. It must stay positive after rounding to the nearest picosecond. Half-picosecond ties round up. |
| `--cflags FLAG` / `-c FLAG` | Compiler flag for the kernel (e.g., `-Iinclude`). Repeat the flag for multiple. |
| `--target {xilinx-vitis,xilinx-slash,xilinx-hls}` | Output target (default: `xilinx-vitis`). Also takes `TASK:TARGET` mappings, see `analyze`. |
| `-j N` / `--jobs N` | Number of parallel HLS jobs. |
| `--custom-rtl PATH` | Custom RTL file or directory to include in the output archive. Repeatable. Check older [Boolean scalar ports](api.md#boolean-scalar-ports) against the generated templates. |
| `--aie-sim {x86sim,aiesim}` | Compile an [AI Engine simulator package](../howto/aie.md#simulating-the-ai-engine-tasks) without HLS. Use a fresh output directory or one marked by a previous build. Run the host with `--bitstream=<package>`. The x86 simulator interacts with live software tasks. The cycle simulator replays a trace and checks its outputs. |

### Example

```bash
tapa compile \
  --top VecAdd \
  --platform xilinx_u55c_gen3x16_xdma_3_202210_1 \
  --clock-period 3.33 \
  -f vadd.cpp \
  -o vecadd.xo
```

## tapa analyze

Parse C++ sources and record the task graph in the work directory. Repeat
`--input` for multi-file programs. All files use the same compiler flags.
This stage always runs locally and does not require vendor tools. See
[Multi-File Designs](../howto/multi-file.md) for a complete example.

### Required flags

| Flag | Description |
|------|-------------|
| `--top TASK` / `-t TASK` | Top-level task function name. |
| `--input FILE` / `-f FILE` | Kernel source file. Each flag is one translation unit. Repeat for multi-file programs. |

### Optional flags

| Flag | Description |
|------|-------------|
| `--cflags FLAG` / `-c FLAG` | Compiler flag passed through to the kernel frontend, such as an include path. Repeat the flag for multiple. |
| `--target {xilinx-vitis,xilinx-slash,xilinx-hls}` | Output target (default: `xilinx-vitis`). Select one flow. `xilinx-slash` supports [V80 service and compute shells](../howto/v80.md). |
| `--target TASK:TARGET` | Build task `TASK` as `aie`, `hls` or `ignore`, overriding its `[[tapa::target]]`. Repeat for distinct tasks. The name must refer to a task under the top. See [AI Engine Tasks](../howto/aie.md). |
| `--aie-location TASK:COL,ROW[,INSTANCE]` | Pin AI Engine leaf task `TASK` to a tile by [graph key or unique C++ name](../howto/aie.md#configure-frames-ports-and-placement). For multiple instances, specify the zero-based `INSTANCE` in depth-first order across all parents in the original task graph. Repeatable. |
| `--aie-plio TASK.PORT:WIDTH` | Set the PLIO width on a stream crossing between the PL and AI Engine task `TASK` to 32, 64 or 128 bits. Use a graph key or unique C++ name. A stream array name covers all crossing lanes. The default is the widest of these that divides the element width. Wide elements take [several beats](../howto/aie.md#plio-beats). Repeatable. A leaf port and any upper ports forwarding the stream must agree on the width. |
| `--flatten-hierarchy` | Emit flattened RTL while preserving task behavior. The stored task graph remains hierarchical. |
| `--keep-hierarchy` | Preserve the task hierarchy. This is the default. |
| `--tapacc FILE` | Run this `tapacc` binary instead of the one searched for from the `tapa` binary's location. For build-system rules that supply the toolchain themselves. |


### Example

```bash
tapa --work-dir work.out analyze \
  --top VecAdd \
  -f vadd.cpp \
  --cflags=-Iinclude
```

### Vendor-usage warnings

Vendor headers such as `ap_int.h` and `hls_stream.h`, `#pragma HLS`
and intrinsics such as `ap_wait()` can trigger a `remark:` that names
the portable equivalent. For example, a pipeline pragma can produce
this diagnostic.

```
vadd.cpp:5:13: remark: '#pragma HLS pipeline' is vendor-specific; the portable TAPA form is [[tapa::pipeline(II)]]
```

A remark alone leaves analysis running. Fix any syntax or semantic
errors separately. See the [attribute reference](api.md#synthesis-pragmas-c-attributes).

## tapa synth

Synthesize the PL tasks with Vitis HLS, generate RTL and compile the
hardware graph for AI Engine tasks. Use `--aie-only` to rebuild just
that graph. Vendor tools can run on a [remote host](../howto/remote-execution.md).

Check the [upper-task port names](../troubleshoot/common-errors.md#argument-is-a-reserved-keyword)
before launching a long build.

### Required flags

| Flag | Description |
|------|-------------|
| `--part-num PART` | Target FPGA part number. Required if `--platform` is not set. |
| `--platform PLATFORM` / `-p PLATFORM` | Vitis platform name or directory. Required if `--part-num` is not set. [Remote AI Engine graph compilation](../howto/remote-execution.md#how-remote-execution-works) uploads that directory in full. See the lookup order below. |

For Vitis, TAPA first checks the exact local directory. It also tries
the final path component with `:` and `.` replaced by `_`. Only a bare
name falls back to the `platforms/` and `base_platforms/` directories
under `/opt/xilinx`, `$XILINX_VITIS` and `$XILINX_SDX`. Vitis ships base
platforms such as `xilinx_vck190_base_202520_1` under
`$XILINX_VITIS/base_platforms/`.

The `xilinx-slash` target accepts only built-in SLASH platforms. The
`slash_v80_service` and `slash_v80_compute` entries select part
`xcv80-lsva4737-2MHP-e-S` with a default period of 3.33 ns. Both
require `xilinx-slash` and use the built-in table.

### Optional flags

| Flag | Description |
|------|-------------|
| `--clock-period NS` | Target clock period in nanoseconds. Defaults to the platform clock and is required with `--part-num` alone. The selected period must stay positive after rounding to the nearest picosecond. Half-picosecond ties round up. |
| `--skip-aie` | Build only the PL half of a design with AI Engine tasks, without compiling the AI Engine graph. The `.xo` then serves hybrid cosimulation. Rejected for a top on the AI Engine with no PL kernel. On a VCK5000, the PL kernel TAPA builds for such a top's rings is its PL half. |
| `--aie-only` | Build only the hardware AI Engine graph. Requires an AI Engine partition and conflicts with `--skip-aie`. Skips HLS, RTL codegen, post-synthesis utilization, or PL timing reporting. |
| `--aie-place` | Assign unpinned AI Engine kernels to tiles on a VC1902 before graph compilation, respecting `--aie-location`. Requires an AI Engine task and conflicts with `--skip-aie`. Also works with `--aie-only` and `compile --aie-sim`. See [AI Engine placement](../howto/aie.md#configure-frames-ports-and-placement). |
| `-j N` / `--jobs N` | Number of parallel HLS and post-synthesis jobs (default: the host's available parallelism). |
| `--enable-synth-util` | Measure area with out-of-context Vivado synthesis once per distinct child task of the emitted top. With `--flatten-hierarchy`, this uses the flattened hierarchy. TAPA reuses a task's report under `report/` only when the part, generated RTL and sources are unchanged and the report matches its recorded digest. The table must include at least one recognized resource column. Each reported resource column must occur once and contain an integer in the measured row. If the report cannot be parsed or its area overflows, synthesis fails and the next run rebuilds that report. |
| `--keep-hls-work-dir` | Keep each task's Vitis HLS project under `hls/<task>/project` for debugging. Retries share this directory. A fresh HLS run clears it first and stops if cleanup fails. |
| `--skip-hls-based-on-mtime` | Reuse existing Verilog when sources and headers are older than the output and the recorded HLS script, source list, and compiler flags match. TAPA resolves relative source and include paths once per task before checking the cache or launching any HLS workers. TAPA reruns HLS if `<task>.v` cannot be parsed as the named module or if the cached report has an invalid achieved clock period or a mismatched task, part or target clock. Output from versions without recorded settings must be regenerated. |
| `--require-hls-cache` | With `--skip-hls-based-on-mtime`, fail without running HLS if the cached output is missing, stale or unusable, including an invalid task module or incompatible csynth report. |
| `--hls-fixtures` | Use hand-authored test fixtures already staged under `hls/<task>/{report,verilog}`. Requires fresh output, a parseable `<task>.v` declaring the task by its literal Verilog name (plain or escaped, with helpers allowed before or after it) and reports matching the requested task, part and clock. Fails without running HLS. Clears prior HLS cache settings for each fixture so normal cache reuse requires fresh synthesis. Conflicts with `--skip-hls-based-on-mtime`. |
| `--other-hls-configs TCL` | Extra Tcl appended verbatim to every generated HLS script. |
| `--override-report-schema-version VERSION` | Stamp `report.json` and `report.yaml` with this schema version instead of the built-in one. For testing report consumers. |

Pass each compiler flag with its own `--cflags` option at analysis.
For example, `--cflags=-Iboard-include --cflags=-DPIPELINED` both adds
a search directory and defines `PIPELINED`. In the HLS project you may
see a trailing slash on an include directory or an empty C++ comment on
a macro expression. These keep Vitis from joining an operand ending in
`-I`, `-D` or `-include` to the next flag. The same rule applies to
remote builds.

TAPA checks each fresh or cached HLS report against the requested task,
part and clock period before using its metrics. Part names are compared
case-insensitively. The target period may be rounded to the precision
shown in the report.

A successful synthesis replaces the generated `rtl/` and `template/` trees
and each regenerated task's HLS reports and Verilog. Outputs from removed
HLS tasks are discarded. Retained HLS project directories remain available
for diagnostics. Keep custom RTL outside these generated directories and
supply it with `pack --custom-rtl`.

An AIE-only build (`--aie-only`) preserves synthesized PL artifacts and
floorplan state only when the part number, platform, and clock period match
the previous PL synthesis. See [Iterating on the AI Engine
only](../howto/aie.md#iterating-on-the-ai-engine-only) for the full
state-preservation and report-refresh rules.

### Example

```bash
tapa --work-dir work.out synth \
  --platform xilinx_u55c_gen3x16_xdma_3_202210_1 \
  --clock-period 3.33 \
  -j 4
```

## tapa floorplan

Run after `synth` and before `pack` on a supported multi-SLR FPGA.
This step places tasks, balances resources, pipelines crossings and
regenerates the RTL. It writes `floorplan.xdc` separately from the
package. Pass this file with `tapa link --floorplan-xdc`. See
[floorplanning](../howto/floorplan.md) for a complete example.

For a mixed PL and AI Engine design, floorplanning places only the PL tasks
and keeps the AXI streams connecting them to the AI Engine graph. This also
works after `synth --skip-aie`. A graph with no PL kernel has no PL
floorplan. Use `synth --aie-place` to place AI Engine kernels.

### Supported devices

The following tables describe the slot grids and where memory and
control interfaces attach. Match the platform exactly.

| Device | Reference part | Banks | Platform the table was built from |
|---|---|---|---|
| Alveo U55C | `xcu55c-fsvh2892-2L-e` | `HBM[0]`–`HBM[31]`, no DDR | `xilinx_u55c_gen3x16_xdma_3_202210_1` |
| Alveo U250 | `xcu250-figd2104-2L-e` | `DDR[0]`–`DDR[3]`, one per SLR | `xilinx_u250_gen3x16_xdma_4_1_202210_1` |
| Alveo U280 | `xcu280-fsvh2892-2L-e` | `HBM[0]`–`HBM[31]`, `DDR[0]`, `DDR[1]` | `xilinx_u280_gen3x16_xdma_1_202211_1` |
| Alveo V80 (SLASH service shell) | `xcv80-lsva4737-2MHP-e-S` | `HBM[0]`–`HBM[63]`, `DDR[0]`–`DDR[3]` | `slash_v80_service` |
| Alveo V80 (SLASH compute shell) | `xcv80-lsva4737-2MHP-e-S` | `HBM[0]`–`HBM[63]`, `DDR[0]`–`DDR[11]` | `slash_v80_compute` |
| VCK190 | `xcvc1902-vsva2197-2MP-e-S` | `DDR`, `LPDDR`, through the NoC | `xilinx_vck190_base_202410_1` |

Other parts in these families can match by family. For an unknown
family the planner reports `no floorplan device table matches ...`.
A different platform on the same part still has a different shell, so
TAPA rejects it with `platform ... does not match floorplan device platform ...`.
The planner compares the platform directory name with the table entry,
treating dots and colons as underscores. It uses the same spelling to
select the V80 table. SLASH synthesis and linking still require the exact
built-in platform name.
This table limits floorplanning. Other stages support parts available
to the corresponding synthesis tools.

#### V80 placement and routing

Each V80 table uses a single column with three rows, one per SLR, following
the [TAPA floorplanning model](https://doi.org/10.1145/3609335) in section
4.1. The `area` values measure the reconfigurable module (RM) inside
`pblock_slash`. All five resource classes constrain placement.

| Shell | DDR anchored in SLR1 | DDR anchored in SLR2 | Control and HBM |
|---|---|---|---|
| Service | `DDR[1]` | `DDR[0]`, `DDR[2]`, `DDR[3]` | SLR2 |
| Compute | `DDR[3]`–`DDR[11]` | `DDR[0]`–`DDR[2]` | SLR2 |

- **Service capacity.** SLR0 has no RM placement region. SLR1 exposes
  96 URAM sites and SLR2 exposes 496. A 512-URAM design therefore needs
  both. Each SLR boundary has 18,870 super long lines (SLLs) in the routed
  shell report.
- **XDC.** `USER_SLR_ASSIGNMENT` applies to task and pipeline roots.
  Children inherit it, avoiding duplicate RAM accounting. The shell's
  `pblock_slash` bounds the RM. TAPA leaves this pblock intact and
  assigns each placed hierarchy to a single SLR.
- **HBM numbering.** The 64 tags represent `HBM_AXI_00` through
  `HBM_AXI_63`. AVED describes 32 pseudo-channels and places the HBM
  master units across the top of SLR2. The installed shell determines
  the endpoint mapping. Use `HBM0`, `HBM1` and so on in the actual
  [SLASH file](../howto/v80.md#the-slash-configuration).
- **NoC.** DDR and control follow the RM-side NoC units in the routed
  shell. The table accounts for slot anchors and SLR crossings.
  Vivado and SLASH handle HNoC, VNoC and NPS routes and timing. The
  model omits NoC bandwidth and per-bank locality.

#### VCK190 memory capacity

On the base platform, Vitis chooses a NoC master unit (NMU) at link
time for each `DDR` or `LPDDR` port. These tags neither fix placement
nor insert a fabric pipeline. The planner reserves one NMU in the
task's slot for each direct top `mmap` or `async_mmap` port and each
region of `mmaps`. Streams use none.

Each lower slot provides eight NMUs and each upper slot six, giving 28
across both memory types. Reserving them locally avoids unbudgeted
cross-slot routing. The planner rejects more than 28 such ports overall
or more than eight in one task.

<a id="synthesizing-with---platform-not---part-num"></a>

### Choose a part or platform

For direct M-AXI ports, synthesize with the exact `--platform` from the
table. Memory-bank placement depends on that shell. A design without
direct M-AXI can be planned by part alone.

The `--run-impl` and `--dse` flows also require the `xilinx-vitis` or
`xilinx-slash` target and a platform accepted by the installed `v++` or
SLASH.

### Optional flags (planning)

| Flag | Description |
|------|-------------|
| `--connectivity FILE` | Vitis or SLASH configuration mapping each direct M-AXI port to a memory bank. Required when the kernel has direct M-AXI ports (HBM/DDR pinning) — without it the planner cannot tell which bank a port reaches, and it stops with `floorplanning direct M-AXI ports requires --connectivity with sp=...`, naming every port it wants a line for. See [Connectivity file](#connectivity-file) for the exact syntax. |
| `--usage-limit FRAC` | Per-slot resource utilization target for a non-DSE plan. Raised if placement is infeasible (default `0.7`, conflicts with `--dse`). |
| `--partition-strategy {auto,flat,multi-level}` | Placement strategy (default `auto`, recommended for most designs). |
| `--pp-scheme {single,double,single_h_double_v}` | Pipeline-register distribution across SLR crossings (default `double`). |
| `--max-seconds N` | Time limit for one planning solve in seconds (default `600`). |

Placement sums slot boundary budgets to limit traffic across each row or
column cut. If a boundary cannot carry all channels, placement rounds its
budget down to the largest total width of whole channels that fits.
Routing keeps the chosen endpoints fixed and checks paths, individual wire
budgets and pipeline registers. If routing fails, another placement may
still work. Try a different `--partition-strategy` or `--usage-limit`.

### Connectivity file

Use one `sp=` line per direct M-AXI port in a Vitis configuration.

```ini
[connectivity]
sp=VecAdd.a:HBM[0]
sp=VecAdd.b:HBM[1]
sp=VecAdd.c:HBM[2]
```

The left-hand side is `<top-task>.<parameter>`, using the names from your
C++ signature. Use the bare top-task name, such as `VecAdd`, without a numeric
suffix. Bank targets are the platform's own tags. Use `HBM[n]` or `DDR[n]` on
the Alveo platforms, `DDR` or `LPDDR` on the VCK190 base platform.

For a `tapa::mmaps<T, N>` parameter, use bracket indices for the channels.

```ini
[connectivity]
sp=Bandwidth.chan[0]:DDR[0]
sp=Bandwidth.chan[1]:DDR[1]
```

On U-series devices, use the same source names for floorplanning and linking.
For example, use `chan[0]` for the array lane and `chan_0` for a separate
memory of that name. With both present, `tapa link` passes `chan_0` and
`chan_0_tapa` to `v++ --link`, subject to the
[memory naming rules](../concepts/mmap.md#mmap-arrays). If another argument
or physical interface shares a memory argument’s name, TAPA passes its
physical port from `kernel.xml` to `v++`.

The target stored by `analyze` determines the connectivity syntax.
For `xilinx-slash`, use slashkit's
[configuration](../howto/v80.md#the-slash-configuration) with `nk=`,
`sp=<instance>.m_axi_x:HBMn` and an optional `[clock]` section.

### Optional flags (implementation / DSE)

Use the device's implementation backend to measure Fmax. U-series uses
`v++ --link`, and SLASH builds a `.vbin` for the selected V80 shell.
Use the platform recorded at synthesis and install Vivado with Vitis
or `slashkit` on the tool host.

| Flag | Description |
|------|-------------|
| `--run-impl` | Plan one candidate at `--usage-limit`, package it (an XO for Vitis, a ZIP for SLASH), and implement it with Vitis or SLASH to measure its Fmax. |
| `--dse` | Design-space exploration: sweep exact logic-utilization caps across `--dse-min`…`--dse-max` and keep the highest-frequency implementation. |
| `--dse-min FRAC` / `--dse-max FRAC` / `--dse-step FRAC` | DSE cap range and step (defaults `0.55` / `0.9` / `0.03`; require `--dse`). The sweep starts at `--dse-max` and steps down. |
| `--dse-jobs N` | Max candidate package/link jobs to run concurrently (default `1`; requires `--dse`). |
| `--vivado-threads N` | Per-link Vivado synthesis jobs (`--vivado.synth.jobs` for Vitis, `--jobs` for slashkit; default `2`). Lower it on memory-constrained hosts. |
| `--slashkit PROGRAM` | SLASH linker on the tool host (default `slashkit`; `xilinx-slash` only, an error for another target). |
| `--vivado PROGRAM` | Vivado on the tool host (default `vivado`; `xilinx-slash` only, an error for another target). |
| `--vpp PROGRAM` | Vitis linker on the tool host (default `v++`; `xilinx-vitis` only, an error for another target). |

### Example

For a U55C build, create the [connectivity file](#connectivity-file)
and run this after synthesis. DSE includes implementation and can take
hours. For a single plan without implementation, omit the DSE and Vivado
options.

```bash
tapa -w work.out floorplan \
  --partition-strategy multi-level \
  --pp-scheme double \
  --connectivity connectivity.ini \
  --dse --dse-min 0.55 --dse-max 0.90 --dse-step 0.05 \
  --vivado-threads 2
```

A successful plan stages `floorplan.xdc` and `floorplan-connectivity.ini`
in the work directory. Use both if you link the selected design again.

## tapa pack

Package the synthesized or planned RTL. The [output files](output-files.md)
depend on the target stored in `tapa.json`.

| Target | Output | Companion files |
|---|---|---|
| `xilinx-vitis`, PL kernel | `.xo` | For AI Engine designs, `<name>.libadf.a` and `<name>.aie.cfg`. A VCK5000 also needs `<name>.aie_control.xo`. |
| `xilinx-vitis`, AI Engine top without a PL kernel | `.zip` | The graph and argument list travel together. |
| `xilinx-hls` | `.zip` | Use the RTL archive for fast cosimulation. |
| `xilinx-slash` | `.zip` | Includes the packaged IP, `kernel.xml` and `hls_data.json`. Fast cosimulation loads the same archive. |

Before copying custom RTL for an XO or SLASH package, `pack` requires a
target part and a positive clock period in `tapa.json`. SLASH reports
missing settings and zero clock periods before checking overlay files or
the synthesis report. Rerun `tapa synth` to restore the device settings.

Later `--custom-rtl` inputs win when filenames repeat. TAPA stages custom
files before replacing anything in `rtl/`. For XO and SLASH packages,
`pack` uses these same copies to check the final top and any ring
control registers for `kernel.xml` before publication. The top file must declare
the top module by its literal name. Helpers can precede it. A macro
cannot stand in for the module name.

With an active floorplan, `pack` checks the saved stream, AXI and control
routes in `tapa.json`. Placements, paths and resource usage must fit the
saved grid. Each channel can have one crossing path, with
different start and end slots and every Body register on that path.
The check uses known endpoint placements and shared memory terminals.
When `pack` can reconstruct the flattened PL graph, it checks for missing
stream and control crossings. A child placed apart from the global
controller needs Launch and Reset routes. Only a joined child needs a
Completion route. Detached children cannot have one. To replace a
conflicting plan, rerun `tapa floorplan` with your placement options and
then `tapa pack`.

For XO outputs, the Vitis packer replaces invalid UTF-8 sequences in the path
with U+FFFD. It writes or clears the listed AI Engine sidecars beside the
resulting XO.

For ZIP outputs, `pack` replaces the destination only after writing the
complete archive. If a repack fails, the previous ZIP remains available.
TAPA reserves directories named `.tapa-pack-*.partial` for ZIPs in progress
and skips them when collecting files for a package.

### Optional flags

| Flag | Description |
|------|-------------|
| `--output FILE` / `-o FILE` | Output file path (default: `work.xo` for the Vitis target, `work.zip` for the other targets and for a top on the AI Engine with no PL kernel); a missing `.xo` or `.zip` suffix is appended. |
| `--custom-rtl PATH` | Custom RTL file or directory to include in the output archive. Repeat the flag for multiple paths. Not available after `tapa floorplan`. See [Boolean scalar ports](api.md#boolean-scalar-ports) for the eight-bit replacement warning. |

### Example

```bash
tapa -w work.out pack -o vecadd.xo
```

## tapa link

The target recorded in the package selects the linker. With
`--remote-host`, linking runs on the selected tool host.

| Target | Backend | Required setup |
|---|---|---|
| `xilinx-vitis` | `v++ --link` and, where required, `v++ --package` | Synthesize with `--platform`. An XO link needs an installed platform name. Use the name in place of a directory path. |
| `xilinx-slash` | `slashkit` | Matching [service or compute shell](../howto/v80.md) and configuration |
| `xilinx-hls` | None | Use the packaged RTL directly. |

Use UTF-8 paths for files and directories passed to the linker. A UTF-8
symlink can name a file or directory whose native name is outside UTF-8.
The linker rejects an unrepresentable path before removing any previous
output. An AI Engine ZIP read directly by TAPA keeps its native path.

For XO links and floorplan sweeps, use the installed platform name
without leading or trailing whitespace. TAPA rejects directory markers
(`.` and `..`), paths and `.xpfm` names before replacing link outputs.

AI Engine ZIP links and VCK5000 controller builds also accept a platform
directory. TAPA passes its `.xpfm` to `v++` as an absolute path. If you
used a relative directory, run those steps from the same directory as
synthesis. Check [remote platform paths](../howto/remote-execution.md#how-remote-execution-works)
when linking on another machine.

Versal builds such as the VCK5000 can link to an `.xsa`. The packaging
step also handles AI Engine companion files or a graph-only design.
For the complete flows see [Alveo](../howto/build-and-run.md) and
[AI Engine tasks](../howto/aie.md#building-and-linking).

For an XO, keep the [companion files](output-files.md) required by its
task graph and platform beside the package. Missing or unexpected
companions stop the link. A mixed XO built with `--skip-aie` serves
hybrid cosimulation only. Run [`synth --aie-only`](../howto/aie.md#iterating-on-the-ai-engine-only)
with the same device and clock, then pack again before linking.

For a Vitis kernel link, TAPA selects Vivado's `Explore` placement directive
on Versal, including designs with an AI Engine graph. Other Vitis platforms
use `EarlyBlockPlacement`. Synthesis records whether the platform is Versal
so the linking client can select the output format and placement directive
even when only the tool host has the platform installed. If an `.xo`
lacks `flow.versal`, rerun `tapa synth --platform <name>` and `tapa pack`
before linking.

### Required flags

| Flag | Description |
|------|-------------|
| `--package FILE` | Packaged TAPA kernel: `.xo` for `xilinx-vitis`, or `.zip` when its top runs on the AI Engine with no PL kernel (on a VCK5000 TAPA builds one, so `.xo`); `.zip` for `xilinx-slash`. |
| `--output FILE` / `-o FILE` | Bitstream output: `.xclbin` for `xilinx-vitis`, `.vbin` for `xilinx-slash`. A SLASH link refuses an existing output path. |

### Optional flags

| Flag | Description |
|------|-------------|
| `--connectivity FILE` | Connectivity configuration. Required for `xilinx-slash` (slashkit's `nk=`/`sp=` file); for `xilinx-vitis`, the standard `sp=` config passed to `v++ --config`. TAPA stages rewritten configurations under `link/` in the work directory, choosing a separate path if the input already has the staged name. |
| `--clock-mhz MHZ` | Kernel frequency in MHz. The default comes from the synthesis clock period. Every SLASH `[clock]` frequency must match the request, including repeated entries. TAPA adds the section if absent. |
| `--floorplan-xdc FILE` | Floorplan constraints (`tapa floorplan`'s `floorplan.xdc`) applied during implementation. |
| `-j N` / `--jobs N` | Parallel synthesis jobs per hardware link (default `8`). Vitis passes `--vivado.synth.jobs` even for an AI Engine `.zip`, since Vivado synthesizes the platform IP. SLASH uses `--jobs`. |
| `--sim` | Produce a SLASH simulation vbin or a Vitis hardware emulation (`hw_emu`) xclbin for an embedded AI Engine design. Vitis accepts the graph's `.zip` or a mixed PL and AI Engine `.xo` with its `.libadf.a` and `.aie.cfg`. PL-only and VCK5000 packages have no simulation link. |
| `--vpp PROGRAM` | Vitis linker/packager on the tool host (default `v++`; Vitis links only, an error for a SLASH link). |
| `--slashkit PROGRAM` | SLASH linker on the tool host (default `slashkit`; SLASH links only, an error for a Vitis link). |
| `--vivado PROGRAM` | Vivado on the tool host (default `vivado`; SLASH links only, an error for a Vitis link). |

A SLASH hardware link requires a vbin and a fresh routed timing report.
A missed kernel clock derates the recorded frequency with a warning.
`link-metrics.json` records the requested and recorded MHz, kernel WNS
and Fmax. After a successful Vitis link, TAPA reports the
kernel's routed WNS and Fmax. If `v++` lowers the kernel clock to meet
timing, TAPA warns and reports the lower frequency. On the VCK190, `v++`
can fail the link when the design misses timing.

Simulation links have no routed timing report. SLASH simulation metrics
record the platform, shell and requested and recorded MHz.
A [Vitis emulation link](../howto/aie.md#hardware-emulation) leaves the
`.xsa` beside the xclbin for packaging an SD image. A graph-only `.zip`
also produces both files on hardware, with no PL kernel timing.
For a [VCK190 hardware link from an XO](../howto/aie.md#vck190-boot-files),
the `.xsa` is under `link/artifacts/` in the work directory. AI Engine
links defer graph startup until the runtime has set the parameters.

### Example

```bash
tapa -w work.out link --package vecadd.xo -o vecadd.xclbin
```

When using a floorplan, supply the [matching XDC and connectivity file](../howto/floorplan.md#package-and-validate).

## tapa g++

Compile TAPA host and kernel C++ for software simulation. This is a wrapper around `g++` that automatically sets `-std=c++17` plus the required TAPA include paths and link flags. Every remaining argument is forwarded to `g++` verbatim.

`tapa g++`, `tapa analyze` and local HLS search the selected TAPA headers as
system includes. When these paths include the system's `/usr/include`, TAPA
keeps it after the C++ headers so `<cstdlib>` can find `<stdlib.h>`.

After upgrading TAPA, rebuild the executable from source so its host and
kernel objects use the headers that match the runtime library.

### Optional flags

| Flag | Description |
|------|-------------|
| `--executable PATH` | Run this compiler instead of `g++` (default: `g++`). |

### Example

```bash
tapa g++ -- vadd.cpp vadd-host.cpp -o vadd
```

Use `--` to put the rest of the command line under the C++ compiler's
control. It is optional when the first forwarded argument is unambiguous.
Put `tapa g++` last in a chain.

See [Software Simulation](../howto/software-simulation.md) for how to run the resulting executable.

## tapa version

Print the installed TAPA version.

```bash
tapa version
```

## tapa update

Update TAPA to the latest release, replacing the current installation in
place. `tapa upgrade` is an alias. The updater extracts the download beside
the installation and checks the gzip archive and release layout before
replacing it. An invalid download leaves the installed release available
for a retry. You need write permission in the parent directory. Use `sudo`
for a system-wide install. Run the update as a standalone command.

```bash
tapa update
```

### Automatic update checks

At most once per 24 hours, a detached process checks the latest GitHub
release and caches its tag. If a newer version is available, the next
invocation prints a warning when it finishes. The background check does
not block or fail the build. To disable it, set the following variable.

```bash
export TAPA_NO_UPDATE_CHECK=1
```

The check requests `https://api.github.com/repos/tuna/tapa/releases/latest`
over HTTPS and caches the result under `$XDG_CACHE_HOME/tapa/` or
`~/.cache/tapa/`. Source and design data stay local.
