# Glossary

A [task](../concepts/tasks.md) does work. A [stream](../concepts/streams.md)
moves values between tasks. A [memory map](../concepts/mmap.md) lets a task
choose which element to access. Use the terms below to follow a program
from C++ to a running device.

## A to F

### AI Engine (AIE)

An array of programmable compute tiles on supported AMD devices. Mark a
task with `[[tapa::target("aie")]]` to compile it into an
[AI Engine graph](../howto/aie.md). Tasks in programmable logic exchange
data with this graph over PLIO connections.

### analyze

[`tapa analyze`](cli.md#tapa-analyze) runs the Clang-based frontend
`tapacc` locally. It extracts tasks, ports and connections from C++
and records the graph in the work directory. Start here to check a
portable kernel without running vendor tools.

### async_mmap

An [asynchronous memory interface](../concepts/async-mmap.md). A leaf
takes `tapa::async_mmap<T>&` by reference and uses separate address, data
and response channels. It can issue another request while earlier ones
are outstanding. Drain write responses even when the task never reads.

### AXI and M-AXI

AXI is a hardware interface protocol. An M-AXI port initiates memory
transactions. A [connectivity file](cli.md#connectivity-file) maps
a kernel's direct M-AXI interfaces to memory resources on a platform.

### Backpressure

When a FIFO fills up, the next blocking write waits for space. If the
writer also stops reading its inputs, the wait can propagate upstream.
A [non-blocking write](../concepts/streams.md#non-blocking-read-and-write)
returns `false` when it cannot transfer a value.

### CBC

The solver used in [floorplanning](../howto/floorplan.md).
[Install CBC](../start/installation.md#install-cbc) on the machine
that computes the plan. Check `command -v cbc` or set `TAPA_CBC`.

### Cosimulation (cosim)

Run the host against simulated hardware and compare the result with
the host's reference. Use [fast cosim](#fast-cosim) to check packaged
RTL or [Vitis hardware emulation](../howto/vitis-cosim.md) to exercise
a linked platform model.

### Detached task

A child invoked with `.invoke<tapa::detach>()`. Its parent can finish
without waiting for the child or its descendants. Check
[lifetime across calls](../concepts/tasks.md#lifetime-across-calls)
before using a detached service that keeps state or returns.

### DSE

Design-space exploration. [`tapa floorplan --dse`](../howto/floorplan.md)
sweeps utilization caps, runs implementation and selects the highest
measured frequency among eligible plans. Inspect `dse/candidates.json`
for all attempts and `floorplan-metrics.json` for the winner.

### EoT

An [end-of-transaction marker](../concepts/streams.md#end-of-transaction-eot)
in a FIFO. The producer sends it with `close()`. The consumer can inspect
it with `try_eot` and removes it with `open()`. The marker uses one FIFO
slot and carries no data value.

### Fast cosim

[Simulate a package](../howto/fast-cosim.md) by passing `--bitstream=FILE.xo`
or `--bitstream=FILE.zip` to the host executable. The runtime launches
xsim or Verilator. You can do this before linking or running implementation.

### FIFO

First in, first out. A queue preserves the order in which its writer
sent values. Ordinary TAPA streams have one writer and one reader.

### Floorplan

[`tapa floorplan`](cli.md#tapa-floorplan) assigns logic to regions of a
supported device and pipelines crossings. Run it after `synth` and before
`pack`. Link the resulting package with its matching constraints.

### Fmax

Maximum clock frequency. A synthesis estimate can help you choose where
to optimize. Check [implementation timing](../howto/floorplan.md)
before drawing conclusions about a placed and routed design.

### Frame port

A leaf port, `tapa::iframes<T, N>&` or `tapa::oframes<T, N>&`, for
[blocks of N elements](../concepts/streams.md#frame-ports). Acquire a
frame, access its elements by index and release it. In PL an internal
frame channel uses `max(2, depth / N)` banks. On the AI Engine the port
becomes a kernel buffer. A Vitis top can exchange frames with the host
through a ring in device memory.

### FRT

The [FPGA runtime](../developer/architecture.md) behind TAPA's C++ host
library. It selects an execution backend for the file supplied by the host.

## G to M

### GMIO

Global memory I/O. On supported platforms an
[AI Engine top without a PL kernel](../howto/aie.md#a-top-with-no-pl-kernel)
can transfer frames directly between device memory and the array. Each
frame uses one transfer.

### HBM

High-bandwidth memory. A platform can expose separate HBM resources to a
kernel. Use the platform's bank names in
[`sp=` assignments](../howto/floorplan.md#assign-memory-banks).

### HLS

High-level synthesis. An HLS tool translates a computation written in
C++ into a hardware module. TAPA can synthesize individual PL tasks and
[connect their RTL](../concepts/compile-pipeline.md) into one design.

### Host

The program that allocates buffers, passes arguments to
[`tapa::invoke`](api.md#tapainvoke) and checks the result. Use the same host to
[simulate the kernel on a CPU](../start/first-run.md) and to
[run a bitstream](../howto/build-and-run.md).

### II

Initiation interval. The number of clock cycles between starts of
successive iterations of a pipeline. A loop with II = 1 can start an
iteration each cycle even if the result takes several cycles to arrive.
Check the [achieved II](../howto/performance-tuning.md) in the HLS report.

### Leaf task

A [task](../concepts/tasks.md) that performs computation without invoking
children. A leaf can become an HLS module, a custom RTL module or an
AI Engine kernel.

### link

[`tapa link`](cli.md#tapa-link) invokes the platform linker. For Vitis,
`v++ --link` takes an XO or an AI Engine graph ZIP and produces an
`.xclbin`. For SLASH, `slashkit` takes a SLASH ZIP and produces a `.vbin`.

### mmap

A [memory-mapped region](../concepts/mmap.md). Pass `tapa::mmap<T>` by
value and access elements by index. HLS schedules the transfers. Host
wrappers specify which way data moves between host and device.

### mmaps

An [array of memory regions](../concepts/mmap.md#mmap-arrays).
An upper task can pass `tapa::mmaps<T, N>` to a child taking the whole
array. Passing it to successive single `mmap<T>` parameters distributes
one region at a time.

## P to T

### pack

[`tapa pack`](cli.md#tapa-pack) gathers the generated RTL and metadata.
[Archive contents](output-files.md) depend on the target. For a mixed
Vitis design, keep the AI Engine graph alongside the XO.

### PL

Programmable logic. The part of the device where RTL modules, FIFOs
and their interconnect are implemented. A design can divide work between
PL and [AI Engine tiles](../howto/aie.md#marking-a-task).

### PLIO

Programmable logic I/O. Each PLIO connection carries data between PL and
the AI Engine array. A wide element can occupy
[several beats](../howto/aie.md#plio-beats) on a narrower connection.

### Remote execution

Run vendor tools on another Linux machine over SSH. Configure
[`--remote-host` or `~/.taparc`](../howto/remote-execution.md). TAPA
transfers inputs and retrieves results. Analysis and planning without
implementation stay local.

### RTL

Register-transfer level. A hardware description of the logic and
transfers between registers. Look under `work.out/rtl/` after synthesis
or inspect the [packaged files](output-files.md).

### SLASH

The shell, linker and runtime stack for the
[`xilinx-slash` target on Alveo V80](../howto/v80.md). The shell provides
control and HBM infrastructure. TAPA invokes `slashkit` to link the
application and uses `vrtd` for hardware access.

### SLR

Super logic region. One die in a multi-die FPGA. Crossings between
regions have limited routing capacity and can add delay.
[Floorplanning](../howto/floorplan.md) helps manage them.

### Stream

A [FIFO channel](../concepts/streams.md) declared in an upper task as
`tapa::stream<T, Depth>`. Its writer takes `tapa::ostream<T>&`, and its
reader takes `tapa::istream<T>&`.

### Stream depth

The channel's capacity in elements, two by default. Extra capacity can
absorb a burst. If producer and consumer disagree on how many values to
transfer, [check their protocol](../troubleshoot/deadlocks-and-hangs.md)
before increasing the depth.

### synth

[`tapa synth`](cli.md#tapa-synth) runs HLS, builds the connecting RTL
and, for AI Engine designs, compiles the graph unless you request
`--skip-aie`. Look under `hls/` in the work directory for task reports.

### TAPA_CONCURRENCY

The number of coroutine workers in [Linux software simulation](runtime-flags.md).
The default uses the physical cores available to the process. With one
worker, tasks still interleave at blocking points. On macOS each task
has its own thread and this variable has no effect.

### Top-level task

The kernel entry point selected with `--top`. For `xilinx-vitis` it must
be an upper task. A `xilinx-hls` design can have a leaf at the top.

## U to Z

### Upper-level task

A task that declares channels and invokes children with
[`tapa::task().invoke(...)`](api.md#tapatask). Children run concurrently.
Put the computation in leaves and use upper tasks to describe connections.

### vbin

A [SLASH container](../howto/v80.md) with the register map, clock and
either a hardware image or a simulator model. Select hardware with
`--vrt_bdf` or use a simulation build produced by `tapa link --sim`.

### Verilator

An open-source RTL simulator. Select it with
[`-cosim_simulator verilator`](../howto/fast-cosim.md) on Linux or macOS.
Use version 5.044 or later for the AXI masters generated by Vitis HLS.

### VRT

SLASH's C++ runtime layer above `vrtd`. TAPA implements the operations
its host needs in Rust. It loads `libvrtd` for a hardware vbin and
`libzmq` for [SLASH simulation](../howto/v80.md#slash-simulation).

### Work directory

The directory that holds [intermediate files](output-files.md) between
compiler stages. The default is `work.out/`. Pass `-w DIR` or
`--work-dir DIR` before the subcommand to select another directory.

### xclbin

A Vitis container loaded through XRT. Build for `hw` to run on the board
or for `hw_emu` to [run the platform simulator](../howto/vitis-cosim.md).
The runtime reads the target from the file.

### XO

A Xilinx object file. The `.xo` archive contains RTL and kernel metadata.
Pass it to the host for [fast cosim](../howto/fast-cosim.md) or to
`tapa link` for a platform build.

### XRT

Xilinx Runtime. The host uses it to load an xclbin, manage device
buffers and launch kernels. Check the [runtime requirements](../start/installation.md)
for the platform you want to run.

### xsim

Vivado's RTL simulator and the default backend for TAPA fast cosim.
Run it on a Linux machine with Vivado installed. Use
[`-xsim_save_waveform`](../howto/fast-cosim.md) to inspect signals
in the Vivado GUI.
