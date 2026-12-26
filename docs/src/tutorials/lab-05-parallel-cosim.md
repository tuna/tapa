<a id="lab-5-parallel-rtl-emulation"></a>

# Lab 5 — Parallel RTL emulation

Check one stage of a matrix multiplier in RTL while its neighbors run
in C++. Then add the other RTL kernels. You need a repository checkout,
[Vitis HLS and Vivado](../start/full-compilation.md#what-you-need), and
a working [fast cosimulation](../howto/fast-cosim.md) environment.

<a id="step-1-write-the-kernels"></a>

## Step 1 — Run the software graph

From the repository root, build the
[parallel version of Cannon](https://github.com/tuna/tapa/tree/main/tests/functional/parallel-emulation).
It shares its host and header with the small Cannon example but has a
different kernel source.

```bash
cd tests/functional/parallel-emulation
tapa g++ -- cannon.cpp ../../apps/cannon/cannon-host.cpp -o cannon-host
./cannon-host
```

Check for `PASS!`. In `cannon.cpp`, find `Cannon` and count the
invocations for the default 2 × 2 grid.

| Kernel | Instances | Job |
|---|---|---|
| `Scatter` | 2 | Read the input matrices in 512-bit beats of 16 floats and distribute their blocks. |
| `ProcElem` | 4 | Exchange input tiles and compute the four result blocks. |
| `Gather` | 1 | Collect output blocks and write the matrix back to memory. |

Look at the second argument in the last call.

```cpp
.invoke(Gather, tapa::executable(FLAGS_gather_bitstream), c_vec, c)
```

An empty path selects software for that instance. A path to a compiled
kernel selects RTL emulation. The top orchestration stays in the host.

<a id="step-2-compile-each-kernel-separately"></a>

## Step 2 — Substitute one RTL kernel

Compile `Gather` first because the graph has only one instance. Each of
the three kernels is a leaf task. The `xilinx-hls` target accepts a leaf
as the top and produces a ZIP archive.

```bash
tapa -w work.out/gather compile --target xilinx-hls \
  --top Gather --part-num xcu55c-fsvh2892-2L-e \
  --clock-period 3.33 -f cannon.cpp -o gather.zip
./cannon-host --gather_bitstream=gather.zip
```

Expect a simulator launch followed by the same matrix check. If it fails,
compare the first output block with the software run before adding more
simulators.

<a id="step-3-run-parallel-emulation"></a>

## Step 3 — Add the other two kernel types

Use a different compiler work directory for each top. One archive serves
all instances of that kernel.

```bash
tapa -w work.out/scatter compile --target xilinx-hls \
  --top Scatter --part-num xcu55c-fsvh2892-2L-e \
  --clock-period 3.33 -f cannon.cpp -o scatter.zip

tapa -w work.out/proc-elem compile --target xilinx-hls \
  --top ProcElem --part-num xcu55c-fsvh2892-2L-e \
  --clock-period 3.33 -f cannon.cpp -o proc-elem.zip
```

The full run starts **seven** simultaneous simulations for the default
grid. On a smaller machine, leave one or more flags out. Each omitted
kernel type stays in software.

```bash
./cannon-host \
  --scatter_bitstream=scatter.zip \
  --proc_elem_bitstream=proc-elem.zip \
  --gather_bitstream=gather.zip \
  -cosim_work_dir ./cosim_work -cosim_work_dir_parallel
```

<a id="step-4-verify"></a>

## Step 4 — Verify the result

Look for `PASS!` and inspect `cosim_work/`. Each simulated instance
should have a separate directory. The compiler uses **three** work
directories, one per kernel type. The runtime needs **seven**, one per
instance. Keep `-cosim_work_dir_parallel` when saving results from a
multi-instance run.

- **Memory pressure** — omit the processing-element flag first. It removes
  four simulations. `TAPA_CONCURRENCY=1` affects host scheduling only.
- **Mismatch** — narrow the failure to one kernel type and use
  `-xsim_save_waveform` to [inspect the RTL](../troubleshoot/cosim-issues.md).
- **Timing questions** — each simulator models its own RTL. The queues
  between them live in shared memory, so this experiment cannot establish
  the cycle count of the whole design.

The [parallel emulation guide](../howto/parallel-rtl-emulation.md) covers
the runtime API and how to apply this pattern to your own design.
