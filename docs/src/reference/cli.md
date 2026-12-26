# CLI Commands

Reference for all `tapa` CLI subcommands. For task-oriented guides, see [Build and Run](../howto/build-and-run.md) and the other How-To pages. The general invocation form is:

```
tapa [global options] <subcommand> [subcommand options]
```

```admonish note
`tapa compile` is a shortcut that runs `tapa analyze`, `tapa synth`, and `tapa pack` in sequence in a single command. When using the individual subcommands, pass `--work-dir` as a **global** flag before the subcommand name: `tapa --work-dir DIR <subcommand>`.
```

Subcommands are also chainable — they are processed left to right, sharing one work directory, so `tapa analyze … synth … pack …` is a single invocation:

```bash
tapa --work-dir work.out \
  analyze --top VecAdd -f vadd.cpp \
  synth --part-num xcu250-figd2104-2L-e --clock-period 3.33 \
  pack -o vadd.xo
```

Short options accept a separate or attached value. For example, `-j 1`,
`-j1` and `-j=1` all select one job. A command name used as an option
value, as in `--top synth`, stays with that option. Compiler flags may
start with a dash (`-c -Iinclude`). For other values starting with a dash,
attach them to the option, as in `--output=-kernel.xo`.

Each of `analyze`, `synth` and `floorplan` saves its state in `tapa.json`.
An immediately following `synth`, `floorplan` or `pack` uses that same
snapshot in memory. A separate invocation reads it from the work directory.

TAPA parses the whole chain before it creates the work directory or loads
remote settings. For example, ending the chain above with `pack --help`
prints the packaging options and exits before analysis starts.

This page lists every flag, including a few for build-system plumbing and internal testing; `tapa <subcommand> --help` prints the same surface from the installed binary.

## Global Options

These options must appear before the subcommand name.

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

---

## tapa compile

Run analyze, synth, and pack in a single command. It accepts the options
documented for those three stages.

### Required flags

| Flag | Description |
|------|-------------|
| `--top TASK` / `-t TASK` | Top-level task function name. |
| `--input FILE` / `-f FILE` | Kernel source file; each flag is one translation unit. Repeat for multi-file programs. |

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
| `--aie-sim {x86sim,aiesim}` | Build only the AI Engine graph, with no HLS run, as a package directory at `--output` (a new path or a directory marked by an earlier `--aie-sim` build) for `x86simulator` or the cycle-approximate `aiesimulator`. The host program runs it with `--bitstream=<package>`: against `x86simulator` live, its PL tasks in software; against `aiesimulator` as a replay of a software run, checked and timed. See [AI Engine Tasks](../howto/aie.md). |

### Example

```bash
tapa compile \
  --top VecAdd \
  --part-num xcu250-figd2104-2L-e \
  --clock-period 3.33 \
  -f vadd.cpp \
  -o vadd.xo
```

---

## tapa analyze

Parse C++ sources and record the task graph in the work directory. Repeat
`--input` for multi-file programs; all files use the same compiler flags.
This stage always runs locally and does not require vendor tools. See
[Multi-File Designs](../howto/multi-file.md) for a complete example.

### Required flags

| Flag | Description |
|------|-------------|
| `--top TASK` / `-t TASK` | Top-level task function name. |
| `--input FILE` / `-f FILE` | Kernel source file; each flag is one translation unit. Repeat for multi-file programs. |

### Optional flags

| Flag | Description |
|------|-------------|
| `--cflags FLAG` / `-c FLAG` | Compiler flag passed through to the kernel frontend, such as an include path. Repeat the flag for multiple. |
| `--target {xilinx-vitis,xilinx-slash,xilinx-hls}` | Output target (default: `xilinx-vitis`). Controls the synthesis and linking flow; `xilinx-slash` builds for the SLASH service shell, see [Alveo V80 with SLASH](../howto/v80.md). |
| `--target TASK:TARGET` | Build task `TASK` as `aie`, `hls` or `ignore`, overriding its `[[tapa::target]]`. Repeatable; a `TASK` that is no task under the top, such as a typo or a helper function, is an error. See [AI Engine Tasks](../howto/aie.md). |
| `--aie-location TASK:COL,ROW[,INSTANCE]` | Pin AI Engine leaf task `TASK` to a tile by [graph key or unique C++ name](../howto/aie.md#configure-frames-ports-and-placement). For multiple instances, specify the zero-based `INSTANCE` in task-graph order across all parents. Repeatable. |
| `--aie-plio TASK.PORT:WIDTH` | Set the PLIO width on a stream crossing between the PL and AI Engine task `TASK` to 32, 64 or 128 bits. Use a graph key or unique C++ name. A stream array name covers all crossing lanes. The default is the widest of these that divides the element width. Wide elements take [several beats](../howto/aie.md#plio-beats). Repeatable. A leaf port and any upper ports forwarding the stream must agree on the width. |
| `--flatten-hierarchy` | Emit flattened RTL while preserving task behavior. The stored task graph remains hierarchical. |
| `--keep-hierarchy` | Preserve the task hierarchy. This is the default. |
| `--tapacc FILE` | Run this `tapacc` binary instead of the one searched for from the `tapa` binary's location. For build-system rules that supply the toolchain themselves. |


### Example

```bash
tapa --work-dir work.out analyze \
  --top VecAdd \
  -f vadd.cpp \
  -c -Iinclude
```

### Vendor-usage warnings

`analyze` emits soft `remark:` diagnostics when a program uses vendor-specific constructs — vendor headers (`ap_int.h`, `hls_stream.h`, …), `#pragma HLS …`, or wait intrinsics like `ap_wait()`. Each remark names the portable TAPA form:

```
vadd.cpp:5:13: remark: '#pragma HLS pipeline' is vendor-specific; the portable TAPA form is [[tapa::pipeline(II)]]
```

The usage diagnostics are remarks, not errors; unrelated syntax or semantic
errors can still reject the program. The remarks point to the vendor-agnostic
spelling (see the [API reference](api.md)).

---

## tapa synth

Run Vitis HLS using the task graph produced by `tapa analyze` and generate
the design's RTL, compiling the AI Engine graph of a design with AI Engine
tasks, or rebuild only that graph with `--aie-only`.
This stage can run on a remote host via `--remote-host`.

### Required flags

| Flag | Description |
|------|-------------|
| `--part-num PART` | Target FPGA part number. Required if `--platform` is not set. |
| `--platform PLATFORM` / `-p PLATFORM` | Vitis platform name or directory. Required if `--part-num` is not set. [Remote AI Engine graph compilation](../howto/remote-execution.md#how-remote-execution-works) uploads that directory in full. The exact local directory takes precedence. TAPA also tries the final component with `:` and `.` replaced by `_`. Only a bare name falls back to lookup under `platforms/` and `base_platforms/` of `/opt/xilinx`, `$XILINX_VITIS`, and `$XILINX_SDX`; Vitis ships its base platforms (for example `xilinx_vck190_base_202520_1`) under `$XILINX_VITIS/base_platforms/`. The built-in SLASH shells resolve from a typed table instead of a platform directory: `slash_v80_service` and `slash_v80_compute` build part `xcv80-lsva4737-2MHP-e-S` at default clocks of 3.33 ns. Both require the `xilinx-slash` target, which accepts only built-in SLASH platforms. |

### Optional flags

| Flag | Description |
|------|-------------|
| `--clock-period NS` | Target clock period in nanoseconds. Defaults to the platform clock and is required with `--part-num` alone. The selected period must stay positive after rounding to the nearest picosecond. Half-picosecond ties round up. |
| `--skip-aie` | Build only the PL half of a design with AI Engine tasks, without compiling the AI Engine graph; the `.xo` then serves hybrid cosimulation. Rejected for a top on the AI Engine with no PL kernel; on a VCK5000, the PL kernel TAPA builds for such a top's rings is its PL half. |
| `--aie-only` | Build only the hardware AI Engine graph. Requires an AI Engine partition and conflicts with `--skip-aie`; does not run HLS, RTL codegen, post-synthesis utilization, or PL timing reporting. |
| `--aie-place` | Assign unpinned AI Engine kernels to tiles on a VC1902 before graph compilation, respecting `--aie-location`. Requires an AI Engine task and conflicts with `--skip-aie`. Also works with `--aie-only` and `compile --aie-sim`. See [AI Engine placement](../howto/aie.md#configure-frames-ports-and-placement). |
| `-j N` / `--jobs N` | Number of parallel HLS and post-synthesis jobs (default: the host's available parallelism). |
| `--enable-synth-util` | Measure area with out-of-context Vivado synthesis once per distinct child task of the emitted top. With `--flatten-hierarchy`, this uses the flattened hierarchy. TAPA reuses a task's report under `report/` only when the part, generated RTL and sources are unchanged and the report matches its recorded digest. Each reported resource column must occur once and contain an integer in the measured row. If the report cannot be parsed or its area overflows, synthesis fails and the next run rebuilds that report. |
| `--keep-hls-work-dir` | Keep each task's Vitis HLS project under `hls/<task>/project` for debugging. Retries share this directory. A fresh HLS run clears it first and stops if cleanup fails. |
| `--skip-hls-based-on-mtime` | Reuse existing Verilog when sources and headers are older than the output and the recorded HLS script, source list, and compiler flags match. TAPA resolves relative source and include paths once per task before checking the cache or launching any HLS workers. TAPA reruns HLS if `<task>.v` cannot be parsed as the named module or if the cached report has an invalid achieved clock period or a mismatched task, part or target clock. Output from versions without recorded settings must be regenerated. |
| `--require-hls-cache` | With `--skip-hls-based-on-mtime`, fail without running HLS if the cached output is missing, stale or unusable, including an invalid task module or incompatible csynth report. |
| `--hls-fixtures` | Use hand-authored test fixtures already staged under `hls/<task>/{report,verilog}`. Requires fresh output, a parseable `<task>.v` declaring the task module and reports matching the requested task, part and clock. Fails without running HLS. Clears prior HLS cache settings for each fixture so normal cache reuse requires fresh synthesis. Conflicts with `--skip-hls-based-on-mtime`. |
| `--other-hls-configs TCL` | Extra Tcl appended verbatim to every generated HLS script. |
| `--override-report-schema-version VERSION` | Stamp `report.json` and `report.yaml` with this schema version instead of the built-in one. For testing report consumers. |

TAPA checks each fresh or cached HLS report against the requested task,
part and clock period before using its metrics. Part names are compared
case-insensitively. The target period may be rounded to the precision
shown in the report.

A successful synthesis replaces the generated `rtl/` and `template/` trees
and each regenerated task's HLS reports and Verilog. Outputs from removed
HLS tasks are discarded; retained HLS project directories remain available
for diagnostics. Keep custom RTL outside these generated directories and
supply it with `pack --custom-rtl`.

An AIE-only build (`--aie-only`) preserves synthesized PL artifacts and
floorplan state only when the part number, platform, and clock period match
the previous PL synthesis; see [Iterating on the AI Engine
only](../howto/aie.md#iterating-on-the-ai-engine-only) for the full
state-preservation and report-refresh rules.

### Example

```bash
tapa --work-dir work.out synth \
  --part-num xcu250-figd2104-2L-e \
  --clock-period 3.33 \
  -j 4
```

---

## tapa floorplan

Floorplan a design for a supported multi-die (multi-SLR) FPGA. Run it after
`synth` and before `pack` to place tasks, balance resource usage, and pipeline
connections between SLRs. It regenerates the RTL that `pack` packages and
writes `floorplan.xdc`, which the package does not carry: pass it to `tapa
link --floorplan-xdc`. See [Floorplan for Timing
Closure](../howto/floorplan.md) for the guided workflow.

For a mixed PL and AI Engine design, floorplanning places only the PL tasks
and keeps the AXI streams connecting them to the AI Engine graph. This also
works after `synth --skip-aie`. A graph with no PL kernel has no PL
floorplan. Use `synth --aie-place` to place AI Engine kernels.

### Supported devices

Floorplanning needs a device table describing the slot grid and where each memory bank and control interface attaches. Tables ship for:

| Device | Reference part | Banks | Platform the table was built from |
|---|---|---|---|
| Alveo U55C | `xcu55c-fsvh2892-2L-e` | `HBM[0]`–`HBM[31]`, no DDR | `xilinx_u55c_gen3x16_xdma_3_202210_1` |
| Alveo U250 | `xcu250-figd2104-2L-e` | `DDR[0]`–`DDR[3]`, one per SLR | `xilinx_u250_gen3x16_xdma_4_1_202210_1` |
| Alveo U280 | `xcu280-fsvh2892-2L-e` | `HBM[0]`–`HBM[31]`, `DDR[0]`, `DDR[1]` | `xilinx_u280_gen3x16_xdma_1_202211_1` |
| Alveo V80 (SLASH service shell) | `xcv80-lsva4737-2MHP-e-S` | `HBM[0]`–`HBM[63]`, `DDR[0]`–`DDR[3]` | `slash_v80_service` |
| Alveo V80 (SLASH compute shell) | `xcv80-lsva4737-2MHP-e-S` | `HBM[0]`–`HBM[63]`, `DDR[0]`–`DDR[11]` | `slash_v80_compute` |
| VCK190 | `xcvc1902-vsva2197-2MP-e-S` | `DDR`, `LPDDR`, through the NoC | `xilinx_vck190_base_202410_1` |

Floorplanning also accepts other part strings in these same device families;
an unknown family is rejected with `no floorplan device table matches ...`.
A table's slots and pblocks describe the shell it was built from, so a design
synthesized with another `--platform` on the same part is rejected with
`platform ... does not match floorplan device platform ...`, whatever it binds.
Without `--platform`, a design with no direct M-AXI port is planned by part
alone.
The other steps (`analyze`, `synth`, `pack`) work on parts supported by Vitis
HLS; only floorplanning has this restricted device table.

Following TAPA's coarse-grained floorplan model (TRETS 2023, Section 4.1), each V80 table uses one slot per physical SLR in a 1-column by 3-row grid. Its `area` values represent the capacity exposed to the SLASH reconfigurable module after applying `pblock_slash`; the service shell exposes 96 URAM sites in SLR1 and 496 in SLR2. All five resource classes constrain placement; for example, a 512-URAM design cannot assign every URAM hierarchy to SLR2. SLR0 has no TAPA RM placement region in the service shell. HBM ports are anchored to SLR2. DDR and control ports are anchored to the SLR of their RM-side NoC site: in the service shell, `DDR[1]` is in SLR1 while `DDR[0]`, `DDR[2]`, `DDR[3]` and the control port are in SLR2; in the compute shell, `DDR[3]`–`DDR[11]` are in SLR1 while `DDR[0]`–`DDR[2]` and the control port are in SLR2. The V80 XDC assigns task and pipeline hierarchy roots with `USER_SLR_ASSIGNMENT`, letting their descendants inherit placement without duplicate RAM accounting. It retains the SLR/NOC and logic/DSP ranges, omits explicit BRAM/URAM site ranges, and clips generated slot ranges to `pblock_slash`. The service shell's two SLR boundaries each have an 18,870-SLL capacity in the routed shell report.

The 64 `HBM[n]` tags name SLASH AXI endpoints (`HBM_AXI_00`–`HBM_AXI_63`); they are not a claim that V80 has 64 HBM pseudo-channels. AVED describes 32 pseudo-channels, while the exact endpoint-to-pseudo-channel pairing is a property of the installed SLASH service shell. AVED places the HBM_NMUs across the top of SLR2. The RM-side HBM terminal is therefore anchored in SLR2. The DDR and control terminals follow the RM-side NoC units of the routed shell, not the external DDR controllers or the nearest usable SLR, which keeps them out of static SLR0. This table models the RM-side slot anchor and SLR crossing budget; it does not model HNoC/VNoC/NPS routes, NoC bandwidth, or per-bank NoC locality. Vivado/SLASH implements and times those hard-NoC paths.

On the VCK190 base platform, `DDR` and `LPDDR` are reached through the NoC: every slot holds NoC master units (NMUs), and Vitis picks one for each kernel port at link time. A port bound to either tag therefore pins no placement and gets no fabric pipeline, but it takes one NMU in its task's slot: each direct M-AXI port counts, that is each `tapa::mmap` or `tapa::async_mmap` parameter of the top task and each region of a `tapa::mmaps`; streams take none. The table records each slot's PL NMUs, eight in each lower slot and six in each upper one, 28 in all for `DDR` and `LPDDR` together. The planner puts no more of these ports in a slot than it has NMUs, so the NoC compiler never takes one from another slot across fabric the plan did not budget, and it rejects a design with more than 28 of them, or a task with more than eight.

### Synthesizing with `--platform`, not `--part-num`

When the top task has direct M-AXI ports, synthesize with the exact
`--platform` shown in the table rather than `--part-num`. Memory-bank
placement is platform-specific, and a different platform is rejected.
`--part-num` is sufficient only when there are no direct M-AXI ports.

The `--run-impl` and `--dse` flows also require the `xilinx-vitis` or
`xilinx-slash` target and a platform accepted by the installed `v++` or
SLASH.

### Optional flags (planning)

| Flag | Description |
|------|-------------|
| `--connectivity FILE` | Vitis link `sp=` config mapping each direct M-AXI port to a memory bank. Required when the kernel has direct M-AXI ports (HBM/DDR pinning) — without it the planner cannot tell which bank a port reaches, and it stops with `floorplanning direct M-AXI ports requires --connectivity with sp=...`, naming every port it wants a line for. See [Connectivity file](#connectivity-file) for the exact syntax. |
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

A standard Vitis link config, one `sp=` line per direct M-AXI port:

```ini
[connectivity]
sp=VecAdd.a:HBM[0]
sp=VecAdd.b:HBM[1]
sp=VecAdd.c:HBM[2]
```

The left-hand side is `<top-task>.<parameter>`, using the names from your
C++ signature. Use the bare top-task name, such as `VecAdd`, without a numeric
suffix. Bank targets are the platform's own sp tags: `HBM[n]` or `DDR[n]` on
the Alveo platforms, `DDR` or `LPDDR` on the VCK190 base platform.

For a `tapa::mmaps<T, N>` parameter, use bracket indices for the channels:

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

On V80, write slashkit's own
configuration instead (`nk=`, `sp=<instance>.m_axi_x:HBMn`, optional
`[clock]`); see [Alveo V80 with SLASH](../howto/v80.md#the-slash-configuration).

### Optional flags (implementation / DSE)

These run the floorplanned design through the device's implementation backend to measure Fmax. U-series devices use `v++ --link`; V80 uses SLASH to build the service-shell `.vbin`. They require a `xilinx-vitis` or `xilinx-slash` TAPA target, the exact platform used at synthesis, and Vivado plus either Vitis or SLASH (`slashkit`) on the tool host.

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

```bash
tapa --work-dir work.out synth --platform xilinx_u55c_gen3x16_xdma_3_202210_1 --clock-period 3
tapa --work-dir work.out floorplan \
  --partition-strategy multi-level \
  --pp-scheme double \
  --connectivity connectivity.ini \
  --dse --dse-min 0.55 --dse-max 0.90 --dse-step 0.05 \
  --vivado-threads 2
tapa --work-dir work.out pack -o kernel.xo
```

A published floorplan stages `floorplan.xdc` and the connectivity config
(`floorplan-connectivity.ini`) in the work directory; pass them to `tapa
link` (`--floorplan-xdc`, `--connectivity`) when building the bitstream.

---

## tapa pack

Package RTL from the work directory into a single output artifact: an XO for
the default `xilinx-vitis` target, or a ZIP for `xilinx-hls` and
`xilinx-slash`. Reads RTL produced by `tapa synth`. A design with AI Engine
tasks also gets `<name>.libadf.a` and `<name>.aie.cfg` next to the XO, and on
a VCK5000 `<name>.aie_control.xo`; a top on the AI Engine with no PL kernel
packs into a ZIP instead. See [AI Engine Tasks](../howto/aie.md) and
[Output Files](output-files.md). On `xilinx-slash`, the ZIP carries the
packaged IP directory, `kernel.xml`, and `hls_data.json` for slashkit, and
fast cosim loads it unchanged. The packaged artifact feeds `tapa link`,
which produces the `.xclbin` (or `.vbin`) bitstream.

Before copying custom RTL for an XO or SLASH package, `pack` requires a
target part and a positive clock period in `tapa.json`. SLASH reports
missing settings and zero clock periods before checking overlay files or
the synthesis report. Rerun `tapa synth` to restore the device settings.

With an active floorplan, `pack` checks the saved stream, AXI and control
routes in `tapa.json`. Each channel can have one crossing path, with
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
tapa --work-dir work.out pack -o vadd.xo
```

---

## tapa link

Link a packaged TAPA kernel into a hardware or simulation bitstream. The
package's recorded flow target picks the backend: `xilinx-vitis` runs
`v++ --link` (and `v++ --package` with AI Engine sidecars, on a Versal
platform such as the VCK5000, whose link makes an `.xsa`, or on the graph
alone for a top on the AI Engine), `xilinx-slash` runs SLASH's `slashkit`
against the service shell. Both run through the tool
runner, so they execute on the `--remote-host` machine when one is configured.
`xilinx-hls` has no link backend. A Vitis link takes the platform recorded
in the package, so synthesize with `--platform`. An `.xo` link needs an
installed platform name. AI Engine ZIP links and the VCK5000 controller
build also accept a platform directory. TAPA passes its `.xpfm` to `v++`
as an absolute path. For a relative directory, run those steps from the
same directory as synthesis. See [Build & Run on
Board](../howto/build-and-run.md) and [Alveo V80 with SLASH](../howto/v80.md)
for the guided workflows.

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
tapa --work-dir work.out link --package vadd.zip \
  --connectivity v80.cfg -o vadd.vbin
```

---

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

The `--` separator is optional — it is only needed when your first forwarded argument could be mistaken for one of `tapa g++`'s own flags. `tapa g++` is terminal: no further subcommand can be chained after it.

See [Software Simulation](../howto/software-simulation.md) for how to run the resulting executable.

---

## tapa version

Print the installed TAPA version.

```bash
tapa version
```

---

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

Separately, `tapa` checks for new releases automatically: at most once every 24 hours it fetches the latest release tag in the background (a detached process that never blocks or fails your command), caches the result, and prints a warning at the end of the **next** invocation when a newer release exists. Set `TAPA_NO_UPDATE_CHECK=1` to disable the check.

```admonish note
The automatic check requests only
`https://api.github.com/repos/tuna/tapa/releases/latest` and writes its cache
under `$XDG_CACHE_HOME/tapa/` (or `~/.cache/tapa/`). It does not send project
sources or design data; the HTTPS request itself still goes to GitHub.
```
