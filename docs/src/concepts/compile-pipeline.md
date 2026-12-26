<a id="the-compile-pipeline"></a>

# Compilation stages

Start with `tapa compile` to turn a kernel into a package. Use separate
commands when you need to inspect an intermediate result, add a floorplan
or replace one task's RTL.

<a id="why-this-exists"></a>

## Decide where to stop

| Goal | Last step | Evidence |
|---|---|---|
| Check the algorithm on a CPU | [`tapa g++` and the host](../start/first-run.md) | The host compares results with its reference. |
| Check the graph boundary | `analyze` | `work.out/tapa.json` contains the selected top and its ports. |
| Inspect generated modules | `synth` | `work.out/rtl/` and the area and timing estimates are available. |
| Assign tasks to device regions | [`floorplan`](../howto/floorplan.md) | The design has placement constraints and updated crossings. |
| Test RTL with the host | `pack`, then [fast cosimulation](../howto/fast-cosim.md) | The host checks the packaged design. |
| Run a board | `link`, then the host | Check implementation timing and verify results on the target. |

<a id="mental-model"></a>

## How files move through the compiler

```text
C++ kernel sources
    │  tapa analyze
    ▼
task graph and rewritten sources
    │  tapa synth
    ▼
per-task RTL and reports
    │  tapa floorplan (optional)
    ▼
RTL, with placement constraints if planned
    │  tapa pack
    ├─ Vitis XO or AI Engine graph ZIP ── tapa link ──► .xclbin
    ├─ SLASH ZIP ──────────────────────── tapa link ──► .vbin
    └─ HLS ZIP ───────────────────────────────────────► RTL consumer
```

- **Analyze** parses C++ locally and records the graph. Each `-f` names
  a translation unit. Units share the compiler flags and can invoke tasks
  defined in other units. Portable kernels need no vendor tools at this step.
- **Synthesize** runs Vitis HLS for leaf tasks and builds the connecting
  RTL. For [AI Engine tasks](../howto/aie.md), this stage also compiles
  the graph unless you specify `--skip-aie`. Use `--aie-place` for
  placement on the array before graph compilation.
- **Floorplan** balances resources across regions of a supported device
  and pipelines crossings. Package the modified RTL, then pass the
  generated constraints to `link` with `--floorplan-xdc`.
- **Pack** gathers the RTL and metadata. A `xilinx-vitis` design normally
  produces an XO. An [AI Engine top without a PL kernel](../howto/aie.md#a-top-with-no-pl-kernel)
  produces a graph ZIP except on VCK5000, where TAPA adds a PL kernel
  and produces an XO. `xilinx-slash` and `xilinx-hls` both produce ZIPs
  for different consumers.

<a id="minimal-correct-example"></a>

## Compile the vector adder

Use the kernel from [your first run](../start/first-run.md), with
[Vitis and Vivado available](../start/full-compilation.md#what-you-need).

<a id="all-in-one-most-common"></a>

### Build a package in one command

```bash
tapa compile --top VecAdd -f vadd.cpp \
  --platform xilinx_u55c_gen3x16_xdma_3_202210_1 \
  --clock-period 3.33 -o vecadd.xo
```

This runs `analyze`, `synth` and `pack`. Floorplanning and linking are
separate. The `--aie-sim` variant is a different shortcut. It analyzes
the sources and builds just the AI Engine graph simulator package.

### Running stages separately

```bash
tapa -w work.out analyze --top VecAdd -f vadd.cpp
tapa -w work.out synth --platform xilinx_u55c_gen3x16_xdma_3_202210_1 \
  --clock-period 3.33 -j 4
tapa -w work.out pack -o vecadd.xo
```

Pause after `synth` to [inspect the reports](../reference/output-files.md)
or [add a floorplan](../howto/floorplan.md). If you only need RTL, you
can replace `--platform …` with `--part-num xcu55c-fsvh2892-2L-e` and
keep the explicit clock period. Use a platform when you need to link.

## Rules

Use the same `-w` or `--work-dir` before each subcommand. The default
is `work.out`. The stages share `tapa.json`. Independent tops or builds
need their own directories.

- **Parallelism** — `synth -j N` limits simultaneous HLS jobs. The
  default follows the available parallelism where `tapa` runs. Check
  memory as well as CPU capacity on the synthesis machine.
- **Remote execution** — with `--remote-host`, synthesis, vendor
  packaging and linking use the tool host. Floorplanning uses it for
  implementation measurements (`--run-impl` or `--dse`). Analysis,
  planning alone and HLS ZIP assembly stay local.

## Common mistakes

<a id="wrong-running-tapa-synth-before-tapa-analyze"></a>
<a id="right-always-run-tapa-analyze-first-or-use-tapa-compile"></a>

| Symptom | Likely cause | What to do |
|---|---|---|
| `synth` cannot find the graph | Analysis failed, or the work directory changed. | Confirm `tapa.json` exists in the selected directory. |
| The package still contains an older design | A source or placement changed after packaging. | Repeat the changed stage and every dependent stage. |
| The linker has no platform | Synthesis selected only a part. | Build with the installed platform identifier. |
| Placement has no effect on linking | The linker did not receive the constraints. | Supply the XDC from the same build as the package. |

## Hardware implementation

`tapa link` stages the package, connectivity and any constraints for
the vendor tools. It invokes `v++` for Vitis and `slashkit` for SLASH.
Compare the achieved frequency with the target. HLS estimates alone
cannot predict post-route timing.

## See also

- [Link and run on an Alveo board](../howto/build-and-run.md)
- [Use the SLASH flow on V80](../howto/v80.md)
- [Run tools on a remote machine](../howto/remote-execution.md)
- [Look up a command](../reference/cli.md)
