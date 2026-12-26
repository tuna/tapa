<a id="deadlocks--hangs"></a>

# Deadlocks and hangs

Start with the smallest input that still hangs. If [software simulation](../howto/software-simulation.md)
also hangs, use its channel names and stream logs. If only the RTL stalls,
set a [cosimulation timeout](cosim-issues.md) and capture a waveform.

## Start with the stall warning

By default, a software task blocked on a channel for ten seconds without
progress triggers a warning. To test a suspect program with one worker,
lower the threshold and bound the run. On Linux, `timeout` exits with
status 124 if the program still has not finished after five seconds.

```bash
TAPA_CONCURRENCY=1 TAPA_STALL_WARN_SECONDS=1 timeout 5 ./vadd 4
```

A correct [VecAdd](../start/first-run.md) prints `PASS!`. To see a real
stall, make a **separate copy** of `vadd.cpp` named `short.cpp`. In `Add`
alone change the loop condition from `i < n` to `i + 1 < n`. Keep the
readers, writer and host unchanged.

```bash
tapa g++ -- short.cpp vadd-host.cpp -o short
TAPA_CONCURRENCY=1 TAPA_STALL_WARN_SECONDS=1 timeout 5 ./short 4
```

Look for this part of the warning.

```text
no stream progress for 1s; blocked on channel 'c' (empty).
```

`Add` sends three results. `Stream2Mmap` waits for the fourth on
`c_q`, named `"c"` in its constructor. Restore `i < n` and verify the
four-element run again.

| Observation | Start at | Follow the dependency |
|---|---|---|
| `empty` | The consumer | Find the producer. Is it blocked elsewhere or already finished? |
| `full` | The producer | Find the consumer. Is it waiting for a different stream first? |
| A host stream is still empty or full after completion | The host and its bound kernel | Compare the number of transfers, including any end marker. |

The runtime checks readiness again after the kernel or forwarding task
finishes. This preserves the final transfer. Other running kernels cannot
serve this channel. Closing a live input or replay copy also needs room
for its end-of-transmission token.

`TAPA_STALL_WARN_SECONDS=0` disables the warning. It pauses while the host
waits for hardware or RTL and resumes after the last such wait, including
when a detached task is canceled. Fast cosim reports progress only on
[host-bound channels](cosim-issues.md#stream-diagnostics).

## Diagnosis checklist

Check counts and dependencies before spending FPGA resources on deeper
FIFOs. Normal backpressure stops a producer temporarily. A deadlock has
no remaining transfer that can unblock the participants.

<a id="2-missing-loop-termination-or-element-count-mismatch"></a>

### Compare counts and termination

Write down the count for each endpoint, including each conditional write,
tail element and padding beat. With an unknown count, check that both
ends use the same [end-of-transmission protocol](../concepts/streams.md).

For example, a reader may always emit 1,139 memory beats while the
consumer uses an end pointer from the host. If the pointer says five,
the consumer exits after five and the remaining burst fills the FIFO.
Resizing the host buffer alone leaves that pointer unchanged. For a
fixed-count protocol, pad the payload **and** update the count or end
pointer to the fixed size before copying either to the device.

<a id="3-circular-dependency-between-tasks"></a>

### Follow a feedback cycle

If A waits for B before writing, and B needs A's first element to start,
identify who supplies the initial value. Define the initial state, storage
and drain order. `try_read` and `try_write` let a task attempt other work.
Two loops that only retry the same missing input still cannot progress.

<a id="4-async_mmap-write-responses-not-drained"></a>

### Count asynchronous write responses

A full `write_resp` queue can stop new addresses. A PL writer that issues
all writes in one loop and drains responses in the next may never finish
the first loop. [Drain responses while issuing writes](../concepts/async-mmap.md#writes-must-drain-write_resp).
Credit `response + 1` elements per acknowledgement and check the final
count. For AI Engine tasks see the [PL mover rules](../howto/aie.md#memory).

<a id="1-a-finite-burst-exceeds-the-fifo-capacity"></a>

### Check finite bursts against capacity

A finite burst can fill a FIFO before the consumer reaches its first
read. If the protocol requires storage for the burst, adjust the second
template argument. For example, `tapa::stream<int, 32> s("s")` holds 32
elements. The default `tapa::stream<int>` holds two.

For `tapa::stream`, the simulation depth defaults to the requested
depth. A blocking write to a full stream yields its coroutine and
retries when space becomes available. RTL cosimulation includes extra
hardware buffers, so a design relying on that space can still deadlock
in software. Conversely, `tapa::hls::stream` uses effectively unlimited
software depth, which can hide a capacity problem until RTL simulation.

## Isolation strategy

Use one coroutine worker to reduce scheduling variation. Tasks still
interleave at blocking operations. If changing worker count changes the
outcome, look for ordering assumptions outside stream or memory
handshakes.

```bash
mkdir -p logs
TAPA_CONCURRENCY=1 TAPA_STREAM_LOG_DIR="$PWD/logs" ./vadd 4
wc -l logs/{a,b,c}.txt
```

Each named stream has a log of written values. Expect four lines per
file in the original program. Compare the producer's trace with the
consumer's expected count. [Trace the values](../start/first-debug.md)
if the counts match.

## Finding the blocked task

Build with debug symbols and start the reproducer under GDB.

```bash
tapa g++ -- -g -O0 short.cpp vadd-host.cpp -o short
gdb --args ./short 4
```

At the GDB prompt enter `run`. When the warning appears, press Ctrl+C
and inspect the worker stacks.

```text
(gdb) info threads
(gdb) thread apply all bt
```

Look for stream operations and scheduler polling. Each native thread
shows its current coroutine. Suspended coroutines have no separate native
thread, so use the warning's channel name to locate their endpoints.

## Waveform debugging in fast cosim

For the [compiled example](../start/full-compilation.md), keep the xsim
work directory and capture a waveform.

```bash
./vadd --bitstream=vecadd.xo \
  -cosim_work_dir ./cosim_work \
  -cosim_timeout_seconds 600 -xsim_save_waveform 1000
```

Open `./cosim_work/run/cosim.sim/sim_1/behav/xsim/wave.wdb` in Vivado's
waveform viewer. Running `run_cosim.tcl` again starts a new simulation.

| VALID | READY | Meaning at the clock edge |
|---|---|---|
| 1 | 1 | Transfer |
| 1 | 0 | Consumer applies backpressure |
| 0 | 1 | Consumer is ready and the producer has no data available |
| 0 | 0 | No transfer. Inspect both endpoints. |

## Stream depth tuning reference

Return to the default depth where the protocol allows it. Increase
capacity for a measured burst or temporary rate mismatch, then check
[throughput and resource use](../howto/performance-tuning.md#prioritized-checklist).
The implementation cost depends on both depth and element width.
