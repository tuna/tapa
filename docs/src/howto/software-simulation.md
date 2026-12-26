# Software simulation

Use the host to check a kernel on a CPU before synthesis. This catches
many incorrect results, unmatched transfer counts and missing handshakes.
A successful run gives you a reference result to compare with RTL.

## What you need

[Install TAPA and g++](../start/installation.md) and get the
[vector addition sources](../start/first-run.md#get-the-example).
For a portable kernel you need no FPGA, XRT or vendor headers.

Use `tapa::u`, `tapa::i`, `tapa::fixed`, `tapa::axis`, `tapa::wait()` and
`[[tapa::...]]` attributes to keep the host build independent of Vitis.
`wait()` and synthesis attributes have no effect on the host.
If you include vendor headers directly, source your Vitis settings.
`tapa g++` adds the HLS include directory only when `XILINX_HLS` or
`XILINX_VITIS` is set.

`tapa analyze` can suggest [portable equivalents](../reference/cli.md#vendor-usage-warnings).
A usage remark is informational. Check separately for errors.

## Commands

Build the host with the kernel. Run it with the bitstream argument empty.
In this example leaving out `--bitstream` supplies that empty path.

```bash
tapa g++ -- vadd.cpp vadd-host.cpp -o vadd
./vadd 1000
```

## Expected output

```text
WARNING: Logging before InitGoogleLogging() is written to STDERR
I... task.h:...] running software simulation with TAPA library
kernel time: 0.0032 s
PASS!
```

The runtime identifies the simulation backend. The application prints
`PASS!` after comparing the output. The glog warning about initialization
is harmless here. Timings and log prefixes vary.

### Reproduce an ordering problem

```bash
TAPA_CONCURRENCY=1 ./vadd 1000
```

On Linux the default is one worker per physical core available to the
process, respecting CPU affinity and batch allocations. One worker still
interleaves tasks at blocking operations. If the result changes, look for
an implicit ordering assumption between tasks.

The runtime reads a signed decimal prefix after optional whitespace.
A missing number, a value below 1 or a value above `INT_MAX` selects one
worker. On macOS each task has its own thread and this setting has no effect.

## Stream logging

Use an existing directory. Start with a short input so you can compare
each pair and its sum.

```bash
mkdir -p logs
TAPA_STREAM_LOG_DIR="$PWD/logs" ./vadd 4
paste logs/a.txt logs/b.txt logs/c.txt
```

Files record values **written** to each channel. For this program the last
row should be `3 6 9`. Unnamed streams have no log. Give channels and
task instances distinct names to make traces easy to follow.

### Find the file for an instance

| Channel | File name | Example |
|---|---|---|
| Named stream in the top | `<name>.txt` | `a.txt` |
| Named stream in a child | `<path>.<name>.txt` | `Outer_1.Mid_0.q.txt` |
| Asynchronous memory channel | `<parent path>.<invoke>.<parameter>.<channel>.txt` | `copy.0.read_addr.txt` |

For nested streams the path starts at the top and joins instance names
with dots. A named invoke such as `.invoke(Mid, "mid", ...)` contributes
`mid`, or `mid_i` for replica `i`. An unnamed invoke contributes
`<Task>_<k>`. The parent counts invocations of that task from zero.
Two instances of `Outer` that each create two instances of `Mid`
produce four files for `q`.

The task name comes from the function whose body declares the stream
or makes the invocations. A parent counts calls to the same host function
object together even if that object overloads unary `&`. These names are
stable across schedulers.

For `async_mmap` use the invocation name or the zero-based index among
**all** the parent's invocations, followed by the parameter position and
one of `read_addr`, `read_data`, `write_addr`, `write_data` or `write_resp`.
With an unnamed fourth invocation the example path becomes
`3.0.read_addr.txt`.

### Interpret the values

- Primitive values print as text, one per line.
- A custom type with `operator<<` for a const reference uses that formatter.
  For `tapa::vec_t`, `tapa::packet` and `tapa::axis` every lane or field
  must support that operation.
- Other values print in hex in host byte order. The log includes padding,
  which can vary. A four-byte little-endian integer field holding `0x4222`
  appears as `0x22420000`.

<a id="what-software-simulation-doesand-does-notmodel"></a>

## What the simulator models

On Linux each task runs as a coroutine. A blocked channel operation can
yield to another task. Separate workers can also run tasks in parallel.
With `tapa::stream<T, Depth>`, the producer sees backpressure after
`Depth` unread words. RTL may have extra buffering.
The [compatibility stream](../tutorials/lab-03-vitis-hls.md#hls-compat-helpers-for-incremental-migration)
uses effectively unlimited software storage.

The first host `tapa::task` owns the scheduler. Keep it alive until all
other host `tapa::task` objects have been destroyed. If several host threads
submit work, join those threads inside the first task's scope. Both schedulers
report a fatal error if another host scope is still live when the first ends
or if a host starts a new scope during shutdown. Tasks running on workers can
still invoke children while the scheduler joins their parents.

An invocation waits for all joined tasks, including descendants scheduled
on other workers. Detached children and their descendants do not hold up
the parent. In simulation they end with the invocation, unwinding at the
next stream operation that encounters an empty or full channel. Unwritten
elements of a held output frame remain unsent.

```admonish warning title="Release frames explicitly in a detached producer"
If publishing an output frame can block, call `view.release()` before the
view goes out of scope. This lets the simulator unwind a blocked release.
Implicit release runs inside a non-throwing destructor. An interrupted
write there terminates the process.
```

The simulator cannot predict HLS scheduling, clock timing or all
[detached state across hardware invocations](../concepts/tasks.md#detached-tasks).
Use [fast RTL cosimulation](fast-cosim.md) to check the synthesized logic.

## Debugging with GDB

Rebuild with `-g -O0` after `tapa g++ --`. Start with a breakpoint in a
leaf such as `Add`. The [debug walkthrough](../start/first-debug.md#attach-gdb)
includes GDB and AddressSanitizer commands.

## Validation

Check the exit status and the application's own reference comparison.
Test small inputs, then repeat at the intended size and worker count.

## If something goes wrong

- For a stall, start with the [first blocked stream](../troubleshoot/deadlocks-and-hangs.md).
- For a mismatch, [trace the first incorrect element](../start/first-debug.md).
- For a build or runtime diagnostic, look up [common errors](../troubleshoot/common-errors.md).
