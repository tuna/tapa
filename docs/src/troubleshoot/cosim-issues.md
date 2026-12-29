# Cosimulation issues

Reproduce the failure with the same host, data and small input size on
both backends. For [VecAdd](../start/full-compilation.md), run these
commands from the directory containing the host and package.

```bash
./vadd 1000
./vadd --bitstream=vecadd.xo -cosim_timeout_seconds 600 1000
```

| First symptom | Next check |
|---|---|
| CPU run fails or stalls | [Trace software values](../start/first-debug.md) or [find the blocked task](deadlocks-and-hangs.md) |
| Missing tool, failed elaboration or parser error | [xsim](#xsim-issues) or [Verilator](#verilator-issues) |
| Register offset or control map error | [Check package metadata](#check-package-metadata) |
| No completion | [Bound the run](#fast-cosim-runs-indefinitely) and [inspect stream progress](#stream-diagnostics) |
| Host returns `FAIL!` only with RTL | [Compare transfers](#compare-transfers-in-a-waveform) |

<a id="fast-cosim-vs-software-simulation-mismatches"></a>

## When software and RTL disagree

1. **Check handshakes.** Software interleaves coroutines across workers.
   RTL tasks advance concurrently on clock edges. Encode any required
   ordering with stream or memory handshakes. Check for [shared static
   state](common-errors.md#task-instances-disagree-about-state).
2. **Check asynchronous memory.** A PL task can wait for a response
   before issuing its request, even outside a loop. For a blocking
   single-element access, [use `tapa::fence()`](../concepts/async-mmap.md#rules).
   In a pipelined loop, overlap issue and drain with non-blocking calls.
   To isolate the memory protocol, try a simpler `tapa::mmap` access.
3. **Check the model.** Fast cosimulation uses functional DRAM models.
   Use it to check values. Measure memory latency and sustained throughput
   on the board.

## HBM cross-channel access limitation

Each AXI interface in fast cosimulation can access one HBM channel. Check
the mapping for every port. If a single interface must reach multiple
pseudo-channels, validate those accesses on hardware.

## Fast cosim runs indefinitely

A large valid workload can take hours to reach `ap_done`. The default
timeout is zero, which leaves the run unbounded. Use a positive
`-cosim_timeout_seconds` value that covers simulator startup and the
workload. The command above allows ten minutes.

When the limit expires, the runtime sends SIGINT to the xsim or Verilator
process group. It gives the launcher and its workers five seconds to flush
waveforms, then sends SIGKILL to the group and reports the timeout. Retry
with a small input before treating the timeout as a design bug. If the small
case also stalls, keep a `-cosim_work_dir`, inspect the stream-progress
diagnostics below, and debug the saved waveform. The timeout itself cannot
identify which task or protocol is blocked.

## Check package metadata

### `kernel.xml places arg ... at register offset ...`

XRT writes each argument at the offset in the `.xo`'s `kernel.xml`. Fast
cosim checks those offsets against the control slave
(`<top>_control_s_axi.v`). It follows the signal names HLS generated to
distinguish arguments such as `a` and `A`. When the slave omits the
signal names from its comments, fast cosim can recover their case from
a complete register map in argument order. If a scalar or stream already
uses `mem_offset`, TAPA appends `_tapa` until the address signal is free.
The host and `kernel.xml` still name the memory `mem`. A mismatched
offset would cause the kernel to read the wrong register on hardware.

An older TAPA can produce this mismatch for an arbitrary-precision scalar
wider than 64 bits (`tapa::u<80>`, `ap_uint<80>`). It can also happen when
someone edits `kernel.xml` by hand. Rebuild the `.xo` with the current
`tapa`.

### `cannot resolve address of control register ...`

Check the named low word in the selected control slave. In handwritten
RTL, use a module-level `localparam` with a literal byte offset such as
`localparam ADDR_N_DATA_0 = 8'h1c;`. Both the literal and the declared
type must hold that offset. For example, `[3:0]` is too narrow for byte 28.

If the reader reports a conflict, check that `ADDR_N_0` and
`ADDR_N_DATA_0` agree. A comment cannot override a named declaration.

### `ambiguous control register maps for kernel ...`

A package can include control slaves for helper modules. Fast cosim
prefers the slave instantiated by the top kernel. In a file with several
modules and one direct instance in the top, only that module supplies
register offsets. If the instantiation cannot be identified, fast cosim
looks for `<top>_control_s_axi.v`. If equally plausible files disagree on
offsets, check that the archive contains the top and its matching slave.

### `cannot resolve whole-byte width of HLS AXI data pin ...`

For an HLS ZIP, check the named pin on the top module. Use a packed range
such as `[2*64-1:0]` or `[DATA_BITS-1:0]` with `parameter DATA_BITS = 128`.
Check that the default fits its declared type. The reader understands
`$clog2`. Replace calls such as `$bits(int)` in bounds with their known
values. If the reader reports conflicting widths, check that `RDATA` and
`WDATA` agree on the same bus. For each eight data bits, `WSTRB` needs
one bit. For example, a 128-bit bus needs a 16-bit strobe. The graph's
element width can differ from the physical bus width, so it cannot
resolve a conflict.

## xsim issues

### ``cosim error: simulator tool `vivado` not found``

Source the Vivado environment for the release installed on this machine.
For example, on a 2025.2 installation under `/opt/AMDDesignTools`, run
the following in the same shell as the host.

```bash
source /opt/AMDDesignTools/2025.2/Vivado/settings64.sh
command -v vivado xsim
./vadd --bitstream=vecadd.xo 1000
```

<a id="xsim-hangs-at-elaboration"></a>

### Elaboration stops or runs for a long time

Verify that `tapa compile` exited with status zero. A partial archive can
leave elaboration stuck. Rebuild in a fresh work directory and compare the
first error in `elaborate.log` with the top-level log. For a failure during
`v++ --target hw_emu`, check the [platform emulation guide](../howto/vitis-cosim.md).

### Segfault inside xsim

Check the xsim and DPI logs for malformed RTL, a failing custom module, or a
tool crash. Verify that the XO completed packaging successfully and that any
custom RTL passes independent lint/simulation. If the evidence points to the
simulator itself, retry with a supported Vitis/Vivado version.

## Verilator issues

### ``cosim error: simulator tool `verilator` not found``

Check the executable the runtime will use. If several versions are
installed, set `VERILATOR_BIN` to the full path of a compatible executable.

```bash
"${VERILATOR_BIN:-verilator}" --version
```

For Debian and Ubuntu, `sudo apt install verilator` installs the
distribution package. Check its version before running cosimulation.

### Verilator compilation error (Verilog parsing error)

Use **Verilator 5.044 or newer**. Older packages can reject the AXI
master generated by Vitis HLS for an `mmap`, even in VecAdd. One
diagnostic looks like this.

```
%Error: rtl/Stream2Mmap_mmap_m_axi.v:2046:27: Expecting expression to be
        constant, but can't determine constant for FUNCREF 'log2'
```

If your package is older, [build a compatible version](https://verilator.org/guide/latest/install.html)
or run with Vivado xsim.

<a id="no-waveform-support-with-verilator"></a>

### Capture a Vivado waveform

`-xsim_save_waveform` requires the xsim backend. Select that backend for
Vivado waveform inspection.

<a id="cosim-produces-wrong-output-fail-but-xsim-does-not-hang"></a>

## Compare transfers in a waveform

```bash
./vadd --bitstream=vecadd.xo \
  -cosim_work_dir ./cosim_work \
  -xsim_save_waveform 1000
```

Open `./cosim_work/run/cosim.sim/sim_1/behav/xsim/wave.wdb` in Vivado.
Running `run_cosim.tcl` again starts a new simulation.

1. Add the AXI address, data, VALID and READY signals.
2. Count a transfer on each clock edge with VALID and READY both high.
3. Compare reads with host inputs and writes with expected addresses.
   Find the first incorrect transfer and trace its producer.

## Stream diagnostics

The DPI runtime reports stalled streams on stderr at most once every
10 seconds. It checks a monotonic clock on the first empty read or full
write and every 1,024 misses of each kind. When retries are infrequent,
reports can be farther apart. Each message names a stalled port and shows
its queue state. The success and miss counters cover **all ports in the
simulator process**. They cannot identify how many transfers one particular
queue completed.

```
frt-dpi: progress[a_fifo_s]: read_ok=16 read_empty=40000000 write_ok=0 write_full=0 q_head=8 q_tail=8
```

| Field | Meaning |
|-------|---------|
| `progress[port]` | The port that triggered the report (the one currently stalling). |
| `read_ok` | Total successful reads across all ports in this process. |
| `read_empty` | Total empty-read attempts (queue had no data). |
| `write_ok` | Total successful writes across all ports. |
| `write_full` | Total full-write attempts (queue had no space). |
| `q_head` / `q_tail` | Shared-memory queue counters for the stalling port. `q_tail` = elements pushed by the producer. `q_head` = elements popped by the consumer. `q_head == q_tail` means the queue is empty. |

### Enabling verbose per-element logging

Use `FRT_STREAM_DEBUG=1` on a small test with host-bound streams. For
example, with the [Lab 5 host and gather package](../tutorials/lab-05-parallel-cosim.md),
log successful reads and writes to a file.

```bash
FRT_STREAM_DEBUG=1 ./cannon-host --gather_bitstream=gather.zip 2>streams.log
```

### Interpreting stall patterns

| Observation over time | Check |
|---|---|
| A consumer's `q_tail` stays at zero | Verify that the producer started and both endpoints bind the same stream. |
| `q_head == q_tail` and the consumer waits | The queue is empty. Check the producer's per-port trace against the required count. |
| `write_full` keeps growing | Find the blocked writer. Check the consumer and whether the queue can hold the finite burst. |

`TAPA_CONCURRENCY` controls host workers. It does not change the
simulator clock. For a stall on an internal RTL channel, inspect the
[waveform handshakes](deadlocks-and-hangs.md#waveform-debugging-in-fast-cosim).
