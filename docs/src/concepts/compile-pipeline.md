# The Compile Pipeline

**Purpose:** Understand the stages of the TAPA compile pipeline.

**Prerequisites:** [The Programming Model](programming-model.md)

Each `tapa` subcommand maps to one pipeline stage. Knowing the stages helps
diagnose failures, parallelize synthesis, and use remote execution correctly.

---

## Why this exists

Compiling a TAPA design involves three distinct concerns: parsing C++ and
extracting the task graph, synthesizing each task to RTL with Vitis HLS, and
packaging the RTL into an `.xo` or `.zip` artifact. Separating these stages lets
you re-run only the parts that changed, run synthesis on a remote machine with
Xilinx tools, and parallelize synthesis across tasks.

---

## Mental model

```
C++ source
    │
    ▼  tapa analyze   (always local)
task graph JSON
    │
    ▼  tapa synth     (can run remotely, parallelizable with -j)
per-task RTL (Verilog)
    │
    ▼  tapa floorplan (optional; supported multi-SLR devices)
placement + timing constraints
    │
    ▼  tapa pack      (XO/SLASH packaging can run remotely)
    ├─ .xo (xilinx-vitis) ── tapa link (v++ --link) → .xclbin
    ├─ .zip (xilinx-vitis, AI Engine top, no PL kernel) ─ tapa link → .xclbin
    ├─ .zip (xilinx-slash) ─ tapa link (slashkit) → .vbin
    └─ .zip (xilinx-hls) → fast cosim or a downstream RTL flow
```

**`tapa analyze`** — Parses the input C++ files and records the task graph
in the work directory. Each `-f` is one translation unit; all inputs use the
same compiler flags, so tasks may be defined in one input and invoked from
another. No vendor tools are required for this step. See
[Multi-File Designs](../howto/multi-file.md) for source organization and
commands.

**`tapa synth`** — Runs Vitis HLS and produces the design's RTL. This is
usually the most time-consuming step. With `-j N`, up to N tasks are
synthesized in parallel. With `--remote-host`, synthesis runs on a remote
Linux machine that has Vitis HLS installed. For a design with AI Engine
tasks it also compiles the AI Engine graph, unless `--skip-aie` leaves it out.
With `--aie-place` it places the kernels on the array before graph compilation
(see [AI Engine Tasks](../howto/aie.md)).

**`tapa floorplan`** *(optional)* — Assigns tasks to SLRs on a supported
multi-die device, balances resource usage across them, and inserts pipeline
registers on channels that cross SLR boundaries. `pack` then packages the
floorplanned RTL, and `tapa link` applies the `floorplan.xdc` it writes
(`--floorplan-xdc`). Skip it if your design already meets
timing; see [Floorplan for Timing Closure](../howto/floorplan.md) for when it
helps and how to run it.

**`tapa pack`** — Combines the generated RTL into an `.xo` for the default
`xilinx-vitis` target, a `.zip` SLASH package for `xilinx-slash`, or a
`.zip` for `xilinx-hls`. For `xilinx-vitis`, an AI Engine top with no PL
kernel packs a `.zip` of its graph instead, except on a VCK5000, where it
packs an `.xo` with TAPA's PL kernel ([AI Engine
Tasks](../howto/aie.md#a-top-with-no-pl-kernel)). The XO, that graph ZIP and
the SLASH package feed `tapa link`; the `xilinx-hls` ZIP is for direct RTL
consumers and fast cosimulation.

**Shortcut:** `tapa compile` runs analyze, synth, and pack in the correct
order in a single command. It does not floorplan or link — for those, run
`tapa floorplan` between `synth` and `pack`, and `tapa link` on the package.
With `--aie-sim`, it runs `analyze` and then builds only the AI Engine graph,
as a simulator package at `--output`.

**`tapa link`** — Links a package into a bitstream on the tool host: `v++`
for `xilinx-vitis` (`.xclbin`, including AI Engine designs) or SLASH's
`slashkit` for `xilinx-slash` (`.vbin`). See [CLI Commands — tapa
link](../reference/cli.md#tapa-link), [Build & Run on
Board](../howto/build-and-run.md), and [Alveo V80 with
SLASH](../howto/v80.md).

---

## Minimal correct example

### All-in-one (most common)

```bash
tapa compile \
  --top VecAdd \
  --part-num xcu250-figd2104-2L-e \
  --clock-period 3.33 \
  -f vadd.cpp \
  -o vecadd.xo
```

Use `--platform` instead of `--part-num` when targeting a full Vitis platform:

```bash
tapa compile \
  --top VecAdd \
  --platform xilinx_u250_gen3x16_xdma_4_1_202210_1 \
  --clock-period 3.33 \
  -f vadd.cpp \
  -o vecadd.xo
```

### Running stages separately

`--work-dir` is a top-level `tapa` flag that applies to all subcommands. It
must be the same across all three stages when running them separately (default:
`work.out`).

Run `tapa analyze` first to extract the task graph (no vendor tools needed):

```bash
tapa --work-dir work.out analyze \
  --top VecAdd \
  -f vadd.cpp
```

Then run `tapa synth` to synthesize each task to RTL, optionally in parallel
and/or on a remote host:

```bash
tapa --work-dir work.out synth \
  --part-num xcu250-figd2104-2L-e \
  --clock-period 3.33 \
  -j 4
```

Finally, run `tapa pack` to produce the `.xo` file:

```bash
tapa --work-dir work.out pack \
  -o vecadd.xo
```

---

## Rules

- `tapa analyze` **always runs locally**, even when `--remote-host` is set.
- `tapa synth`, packaging, and `tapa link` run on the remote host when
  `--remote-host` is provided, as does `tapa floorplan` when it is measuring an
  implementation (`--run-impl` / `--dse`). Planning-only floorplanning and HLS
  ZIP assembly remain local.
- `tapa compile` is the shortcut for analyze, synth, and pack, and handles
  stage ordering automatically. Floorplanning requires running the steps
  separately.
- The `-j` / `--jobs` flag on `tapa synth` controls how many Vitis HLS
  processes run in parallel; it defaults to the core count of the machine
  running `tapa`. Keep it at or below the available core count on the
  synthesis machine.
- `--work-dir` is a top-level flag: `tapa --work-dir DIR <subcommand>`.

---

## Common mistakes

### Wrong: running `tapa synth` before `tapa analyze`

```bash
# WRONG — the task graph JSON does not exist yet; tapa synth will fail
# with a missing file error.
tapa --work-dir work.out synth --part-num xcu250-figd2104-2L-e --clock-period 3.33
```

### Right: always run `tapa analyze` first, or use `tapa compile`

```bash
# RIGHT — explicit ordering
tapa --work-dir work.out analyze --top VecAdd -f vadd.cpp
tapa --work-dir work.out synth   --part-num xcu250-figd2104-2L-e --clock-period 3.33
tapa --work-dir work.out pack    -o vecadd.xo

# RIGHT — shortcut that handles ordering automatically
tapa compile --top VecAdd --part-num xcu250-figd2104-2L-e \
             --clock-period 3.33 -f vadd.cpp -o vecadd.xo
```

---

## Hardware implementation

```admonish note
The linking step runs the vendor toolchain: `v++ --link` for `xilinx-vitis`
and SLASH's `slashkit` for `xilinx-slash`. `tapa link` stages the package,
connectivity, and floorplan constraints, invokes the tool, and reports the
achieved clock. See [Build & Run on Board](../howto/build-and-run.md) and
[Alveo V80 with SLASH](../howto/v80.md) for the full workflows.
```

---

## See also

- [Build & Run on Board](../howto/build-and-run.md)
- [Remote Execution](../howto/remote-execution.md)
- [CLI Commands](../reference/cli.md)

**Next step:** [Tasks](tasks.md)
