# Parallel RTL emulation

Run one simulator for each selected kernel instance. Leave the rest
in C++ so you can isolate a mismatch or fit a test into available memory.
[Lab 5](../tutorials/lab-05-parallel-cosim.md) walks through the complete
matrix multiplication example.

## Concept

Separate three choices when designing the test.

| Decision | Unit | Example |
|---|---|---|
| Which RTL to generate | One compilation per distinct top | `Scatter`, `ProcElem` and `Gather` produce three ZIPs. |
| How many simulators to launch | One per invocation with a nonempty executable path | The default Cannon grid has two scatterers, four processing elements and one gatherer. |
| How to connect them | One stream per producer–consumer pair | The host runtime manages shared-memory FIFOs. |

Each simulator models the cycles inside its kernel. Inter-kernel queues
and external memory use functional models. Use this flow to check
per-kernel RTL and end-to-end data movement. Measure whole-system timing
separately.

## API

### `tapa::executable`

Construct `tapa::executable(path)` at the call site. The object takes a
string and cannot be copied or moved. An empty path selects the C++
implementation. A compatible XO or ZIP selects RTL simulation. For a
hybrid package, TAPA runs the AI Engine tasks in software alongside the
PL simulator and handles the streams between them.

### `tapa::task::invoke` with `tapa::executable`

Place the executable immediately after the function, before its ordinary
arguments. In the [Cannon source](https://github.com/tuna/tapa/blob/main/tests/functional/parallel-emulation/cannon.cpp)
both calls below use one path, so they switch backends together.

```cpp
.invoke(Scatter, tapa::executable(FLAGS_scatter_bitstream), a_vec, a)
.invoke(Scatter, tapa::executable(FLAGS_scatter_bitstream), b_vec, b)
```

The calls belong to the same `tapa::task()` chain. Making successive
host-side `tapa::invoke` calls would wait for one to finish before
starting the next.

## Compiling each kernel

Use the `xilinx-hls` target for a standalone leaf. The default
`xilinx-vitis` target needs an upper task for its top. Use one compiler
work directory per top so the graph snapshots cannot overwrite each other.

From the repository root, with [the vendor environment](../start/full-compilation.md#what-you-need)
available, build the three archives.

```bash
cd tests/functional/parallel-emulation

tapa -w work.out/scatter compile --target xilinx-hls --top Scatter \
  --part-num xcu55c-fsvh2892-2L-e --clock-period 3.33 \
  -f cannon.cpp -o scatter.zip

tapa -w work.out/proc-elem compile --target xilinx-hls --top ProcElem \
  --part-num xcu55c-fsvh2892-2L-e --clock-period 3.33 \
  -f cannon.cpp -o proc-elem.zip

tapa -w work.out/gather compile --target xilinx-hls --top Gather \
  --part-num xcu55c-fsvh2892-2L-e --clock-period 3.33 \
  -f cannon.cpp -o gather.zip
```

## Host code

Keep the outer task in software. It owns the streams and passes the
individual executable paths through its task chain. Declare an independent
flag for every group of instances you want to switch, such as
`DEFINE_string(gather_bitstream, "", "RTL archive for Gather");`.
Set the **outer** bitstream to an empty string in `tapa::invoke`.

For Cannon, use the parallel kernel file and the shared application host.

```bash
tapa g++ -- cannon.cpp ../../apps/cannon/cannon-host.cpp -o cannon-host
./cannon-host
```

## Running

Start with the software result above. Check `PASS!` after every change.
The first command below uses one simulator. The second uses seven.

```bash
./cannon-host --gather_bitstream=gather.zip

./cannon-host \
  --scatter_bitstream=scatter.zip \
  --proc_elem_bitstream=proc-elem.zip \
  --gather_bitstream=gather.zip
```

### Work directory

Default temporary directories disappear on exit. To inspect the results
later, supply both work-directory flags. Otherwise simultaneous runs can
overwrite each other's files.

```bash
./cannon-host --proc_elem_bitstream=proc-elem.zip \
  -cosim_work_dir ./cosim_work -cosim_work_dir_parallel
```

For the default grid expect four directories named
`cosim_work/<pid>_<nanoseconds>/`, one for each processing element.

### Simulator backend

The same `-cosim_simulator` setting applies to every RTL instance.
Use xsim by default or select [Verilator](fast-cosim.md#choosing-a-simulator-backend).

```bash
./cannon-host \
  --scatter_bitstream=scatter.zip \
  --proc_elem_bitstream=proc-elem.zip \
  --gather_bitstream=gather.zip \
  -cosim_work_dir ./cosim_work -cosim_work_dir_parallel \
  -cosim_simulator verilator
```

### Controlling host-side concurrency

`TAPA_CONCURRENCY=1` reduces host worker threads. Each coroutine can
yield after launching its simulator. All the simulators can still be
live together. If memory is tight, omit executable paths to keep more
kernels in C++.

## Runtime flags reference

- [Host flags](../reference/runtime-flags.md#host-executable-flags-fast-cosim)
  control backend, timeout and saved artifacts.
- [Environment variables](../reference/runtime-flags.md#environment-variables)
  control worker count, shared-queue diagnostics and Verilator build
  serialization.

## Complete example

The [Cannon test directory](https://github.com/tuna/tapa/tree/main/tests/functional/parallel-emulation)
includes Bazel targets for both software and parallel RTL execution.
Use [the lab](../tutorials/lab-05-parallel-cosim.md) to understand the
grid, or [diagnose a stalled simulation](../troubleshoot/cosim-issues.md).
