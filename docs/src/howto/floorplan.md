<a id="floorplan-for-timing-closure"></a>

# Floorplan a design for timing closure

A floorplan assigns tasks to physical regions of the FPGA. TAPA balances
resource use and inserts pipeline registers on routes that cross super
logic regions (SLRs). Use this when implementation reports show congestion
or a long path **between** regions. For a slow path inside one HLS task,
first [inspect the loop schedule](performance-tuning.md).

This guide takes [VecAdd on a U55C](../start/full-compilation.md) from
synthesized RTL to a tested package with placement constraints. You can
stop after cosimulation, measure one plan, or explore several in parallel.

## Prerequisites

- Get a passing [software run](../start/first-run.md). Keep the `vadd`
  executable, kernel and header in the same folder.
- [Install CBC](../start/installation.md#install-cbc) on the planning host.
  Check `command -v cbc`.
- Choose a [supported device](../reference/cli.md#supported-devices).
  For a design with direct M-AXI ports, synthesize with the exact supported
  `--platform` and provide the memory assignments below.
- For implementation, use `xilinx-vitis` with a platform accepted by
  `v++`, or `xilinx-slash` with `slashkit` and the matching V80 static
  shell (`slash_v80_service` or `slash_v80_compute`).

## Assign memory banks

In `vadd/`, create `connectivity.ini`. Give the two readers and the writer
separate HBM banks.

```ini
[connectivity]
sp=VecAdd.a:HBM[0]
sp=VecAdd.b:HBM[1]
sp=VecAdd.c:HBM[2]
```

Use `<top-task>.<parameter>` exactly as in the C++ signature. For
`tapa::mmaps<T, N>`, index each port separately, as in `Bandwidth.chan[0]`.
Cover every direct M-AXI port. Omit the file if there are none.
For `xilinx-slash`, use [the SLASH configuration](v80.md#the-slash-configuration)
with the shell selected at synthesis.

## Basic workflow

**Already compiled VecAdd with the U55C platform?** Reuse `work.out` and
skip to the `floorplan` command below. Otherwise run the stages explicitly.
The `compile` shortcut goes straight from synthesis to packaging.

```bash
tapa -w work.out analyze --top VecAdd -f vadd.cpp
tapa -w work.out synth \
  --platform xilinx_u55c_gen3x16_xdma_3_202210_1 \
  --clock-period 3.33
```

For tight designs, add `--enable-synth-util` to `synth` to measure
utilization with an extra Vivado synthesis pass for each selected task.
For each leaf instance, the planner uses the Vivado measurement when
available, including a measured zero. Otherwise it uses the HLS estimate.
A measurement of a parent cannot be split among its descendants. Use
`--flatten-hierarchy` during synthesis to measure the leaves directly.
The planner accounts for FIFO storage separately.

```bash
tapa -w work.out floorplan --connectivity connectivity.ini
tapa -w work.out pack -o vecadd-planned.xo
```

Check for `work.out/floorplan.xdc` and the staged copy of your input,
`work.out/floorplan-connectivity.ini`. Keep them with this build. After
editing the kernel, repeat analysis and synthesis. After every synthesis,
repeat planning and packaging.

## Start with the defaults

| Option | Default | When to adjust |
|---|---|---|
| `--partition-strategy` | `auto` | Let TAPA choose the placement strategy for the first run. |
| `--pp-scheme` | `double` | Try `single` if the pipeline registers use too many resources. |
| `--usage-limit` | `0.7` | Set the initial per-slot resource target. The planner may raise an infeasible target. |
| `--max-seconds` | `600` | Raise this for a slow solve. One plan can require several solves. |

See [all planning flags](../reference/cli.md#tapa-floorplan).

## Package and validate

Check that the additional pipeline stages preserve the result. With
Vivado xsim available, run the same input as before.

```bash
./vadd --bitstream=vecadd-planned.xo 1000
```

Look for `PASS!` or use [Verilator](fast-cosim.md) for this check.
Cosimulation checks functionality. To measure clock frequency, run
implementation and read the timing report.

The package contains the planned RTL. Supply its two accompanying files
when you link for hardware. Skip this manual link if you plan to run
`--run-impl` or `--dse` below.

```bash
tapa -w work.out link --package vecadd-planned.xo \
  --floorplan-xdc work.out/floorplan.xdc \
  --connectivity work.out/floorplan-connectivity.ini \
  -o vecadd-planned.xclbin
```

### How the planner accounts for interfaces

For `xilinx-slash`, `link` inserts Full register slices on each HBM interface
selected by the connectivity map, then registers a generated pre-place script
with Vivado. It anchors the HBM bridges, slices and reset synchronizer to
SLR2, checks optimized URAM demand against the RM inventory, sources the
`--floorplan-xdc` file, and requests clock-region replication for eligible
high-fanout fabric controls. Registering the script in `utils_1` ensures that
the separate `impl_1` process executes it.

HLS can pack a [record](../reference/api.md#streams) more tightly than
its C++ layout. For internal streams, `floorplan` uses the generated FIFO
data width for storage and routing estimates. If the pin width is
unavailable it uses the graph's payload width plus one EoT bit.

A frame channel (a stream with a `tapa::iframes` or `tapa::oframes` end) is
placed with its ends. When they land in different slots, each frame-port end
gets its own copy of the channel's banks and only the element stream crosses
(see [Streams](../concepts/streams.md)); the planner charges the banks to
every frame-port end.

## Measure a plan with `--run-impl`

To package one plan and run hardware implementation in a single step, use
the device's implementation backend (`v++ --link` on U-series, SLASH
on V80). Allow time for place and route.

```bash
tapa --work-dir work.out floorplan \
  --connectivity connectivity.ini \
  --run-impl \
  --vivado-threads 2
```

Look in `work.out/` for three results.

| File | What to read |
|---|---|
| `floorplan-metrics.json` | Utilization and achieved clock frequency for the selected plan |
| `floorplan-timing.rpt` | The post-implementation critical paths |
| `floorplan.xclbin` or `floorplan.vbin` | Hardware bitstream for Vitis or SLASH, respectively |

Both `--run-impl` and `--dse` take a temporary copy of each HLS helper
module, IP generator and data file before implementation. The published
RTL uses those same copies. Keep the task modules unchanged until the
command finishes.

### How a candidate is selected

Every Vitis candidate must meet setup timing to enter the ranking. SLASH
ranks by achieved frequency even when the requested clock was missed.

For a PL-only Vitis design, exploration stops after post-route timing. TAPA
runs one full `v++ --link` with the winning package and constraints to
produce `floorplan.xclbin`. The top-level metrics and timing report come
from this final link. `dse/candidates.json` retains the exploration
measurements used for ranking.

A mixed PL and AI Engine design requires the graph built by `tapa synth`.
After `--skip-aie`, complete synthesis with `tapa synth --aie-only` at the
same platform, part and clock before running implementation. Each candidate links
its PL kernel with the compiled AI Engine graph and packages the resulting
XSA. Both mixed designs and SLASH complete hardware implementation during
exploration, so the winner needs no additional link.

If a critical path lies inside one task's combinational logic, pipeline
that operation or split it across cycles. Rerun synthesis and floorplanning.

## Explore plans with `--dse`

To compare utilization limits, run design-space exploration (DSE).
Each candidate goes through the device's implementation backend. The
highest measured frequency among eligible candidates wins.

```bash
tapa --work-dir work.out floorplan \
  --connectivity connectivity.ini \
  --dse \
  --dse-min 0.55 \
  --dse-max 0.90 \
  --dse-step 0.05 \
  --dse-jobs 2 \
  --vivado-threads 2
```

The sweep starts at `--dse-max` and moves toward `--dse-min`. After a
feasible plan, the next cap falls at least one percentage point below
the tightest resource limit that would still admit the plan. This can
move pipeline registers even when all tasks stay in the same slots.
TAPA implements each feasible plan so both routes can compete on timing.

`--dse-jobs` limits concurrent package/link jobs. `--vivado-threads` controls
Vivado synthesis parallelism within each job. Increasing either can
substantially increase memory use. Each worker writes diagnostics in its
own `dse/candidate_NNN/` directory as it finishes. On VCK5000 the workers
read the same compiled AI Engine graph and build the PL controller under
their own `aie/pl-control/` directories. The final
`dse/candidates.json` lists attempts in sweep order, including infeasible
plans. Equal frequencies favor the earlier attempt. See
`floorplan-metrics.json` for the winner.

## Remote execution

Planning itself runs locally and needs local `cbc`. With `--remote-host`,
`--run-impl` and `--dse` can run their Vitis/Vivado implementation jobs on the
remote machine. See [Remote Execution](remote-execution.md).

## Common problems

| Problem | What to check |
|---|---|
| `no floorplan device table matches ...` | Use a supported device family and, for direct M-AXI, its exact platform. |
| External memory requires a platform | Rerun `synth` with the exact supported `--platform`, then rerun `floorplan`. |
| `platform ... does not match floorplan device platform ...` | The device table was built for another shell of that part. Synthesize with the platform listed under [supported devices](../reference/cli.md#supported-devices). |
| Connectivity is missing or incomplete | Add one `sp=` assignment per direct M-AXI port and check top-task and parameter spelling. |
| Planning is infeasible | Review per-task area, try `--pp-scheme single`, and consider `--enable-synth-util` for better estimates. |
| Planning times out | Increase `--max-seconds`. It applies to each solve. |
| Timing still fails within a task | Restructure that task in HLS. Floorplanning addresses placement and routing. |
| Results differ after floorplanning | Rerun fast cosim. Then check custom RTL and protocol correctness. The extra latency should preserve the values. |
