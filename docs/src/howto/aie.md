# AI Engine tasks

On AMD Versal devices, place a compute task on the AI Engine array and
keep data movement in programmable logic (PL). A stream crossing that
boundary becomes a PLIO connection. The same C++ program still runs in
software.

## Start with vector addition

Use the [AI Engine version of VecAdd](https://github.com/tuna/tapa/tree/main/tests/functional/aie-vadd).
It processes four floats per element. From a [source checkout](../developer/build.md),
build the CPU program and inspect its graph. This first check needs
TAPA and `g++`.

```bash
cd tests/functional/aie-vadd
tapa g++ -- vadd.cpp vadd-host.cpp -o vadd-host
./vadd-host 256
tapa -w graph analyze --top VecAdd -f vadd.cpp
```

Look for `PASS!` and three crossings in the analysis log. The two PL
readers send `a_q` and `b_q` into `Add_0`. The output `c_q` returns to
the PL writer. Each element fits in one 128-bit beat.

| Your next check | AI Engine tasks | PL tasks | What you need |
|---|---|---|---|
| [Functional graph](#simulating-the-ai-engine-tasks) | `x86simulator` | Host code | Vitis with AI Engine tools |
| [Timing estimate](#replay-with-aiesim) | `aiesimulator` | Software trace | AI Engine compiler license |
| [Hybrid cosimulation](#hybrid-cosimulation) | Host code | RTL | Platform and HLS/RTL tools |
| [Hardware emulation](#hardware-emulation) | Compiled graph | Emulated platform | Embedded platform, Vitis and boot files |
| [Hardware](#building-and-linking) | Tiles | FPGA fabric | Matched platform, toolchain, licenses and board |

Stay in `tests/functional/aie-vadd/` for the first three checks.
Use [aie-roundtrip](https://github.com/tuna/tapa/tree/main/tests/functional/aie-roundtrip)
to explore a second AI Engine stage connected through PL with 512-bit vectors.

## Marking a task

Apply `[[tapa::target("aie")]]` to a leaf to select its implementation.
Here is the addition loop without the test's optional frame annotations.

```cpp
using vec4f = tapa::vec_t<float, 4>;

[[tapa::target("aie")]]
void Add(tapa::istream<vec4f>& a, tapa::istream<vec4f>& b,
         tapa::ostream<vec4f>& c, int n) {
  [[tapa::pipeline]] for (int i = 0; i < n; ++i) c.write(a.read() + b.read());
}
```

To experiment without editing C++, use a task override. It takes
precedence over the attribute.

```bash
tapa -w graph analyze --top VecAdd -f vadd.cpp \
  --target xilinx-vitis --target Add:aie
```

### Resolve targets in a hierarchy

1. `TASK:TARGET` accepts `aie`, `hls` or `ignore`. Name a task reachable
   from the top. A helper function or misspelling is an error. Calls
   with zero instances generate no kernel, so a graph with only such
   AI Engine calls needs no AI Engine build.
2. An upper task passes its target to its children by default. An
   explicitly targeted child keeps its choice and passes it on. This
   lets a PL parent launch an AI Engine task and vice versa.
3. If two parents would give a task different targets, specify the
   shared task's target explicitly.
4. Marking an upper top sets a default for its children. The top keeps
   the PL control interface except for [a top with no PL kernel](#a-top-with-no-pl-kernel).
   A leaf top cannot be marked.

### Check stream names and control

Every stream between a PL task and an AI Engine task crosses into the array
through a PLIO channel, and `tapa analyze` lists each crossing. An upper task
whose tasks run on both is dissolved into its parent when the design is
built. Its streams become the parent's, named `<instance>_<stream>`.
For example, naming the call `"stage-0"` makes its local stream `mid`
a crossing named `stage_0_mid` on the AXIS interface. If the generated
identifier contains consecutive underscores, TAPA gives the crossing a
private AXIS name that Vivado accepts. Give each crossing a name distinct
from the other kernel arguments. The mixed task must be
invoked joined or detached and must invoke its own tasks joined or detached.
Hybrid cosimulation and a simulator package
run the body of such a task on the host and split the run among the tasks
it invokes, so a crossing may be declared at any level.

Each AI Engine kernel needs a unique generated name, as does each stream
in the AI Engine graph. TAPA joins instance names with underscores and
converts them to identifiers. For example, `"a-b"` and `"a_b"` would both
generate `a_b.cc`, and `x[0]` and `x_0` would both name the connection
`n_x_0`. TAPA diagnoses such collisions before generating the graph.

A hybrid top needs an argument XRT can control. Use a scalar, `mmap` or
[stream carried by a ring](../concepts/streams.md#frames-from-and-to-the-host)
(XRT sees a memory argument). A top with only AXIS ports becomes a
free-running `ap_ctrl_none` kernel that XRT cannot start or wait on.
`tapa synth` rejects it for hybrid designs. PL-only designs can have such
a top if they run outside XRT.

## What an AI Engine task may use

| Construct | On the AI Engine |
|---|---|
| `istream`, `ostream`, `istreams`, `ostreams` | Yes. Elements must be a positive multiple of 32 bits. An empty array takes no ADF ports. A PLIO carries a wide element over several [beats](#plio-beats). |
| `iframes`, `oframes` | Yes. Use `acquire()` for a view into the next buffer in tile memory. See [frame transfers](#frame-and-record-transfers). |
| `read()`, `write()`, `>>`, `<<`, `read(dst, n)`, `write(src, n)` | Yes, blocking. |
| `close`, `open`, `eot`, `try_eot`, `TAPA_WHILE_*EOT` | No. AI Engine streams carry no end-of-transmission token. Loop over an element count. |
| `try_read`, `try_write` | Accepted, but they block on the AI Engine. Use them only where the schedule guarantees progress. |
| `peek`, `empty`, `full` | No. AI Engine streams expose no occupancy. |
| `async_mmap` | Yes, served from the PL. Element widths must be powers of two from 32 to 1024 bits. See [Memory](#memory). |
| `mmap`, `mmaps`, `hmap` | No, except a `tapa::mmap` an upper task hands on (see [Memory](#memory)). Use an `async_mmap`, or read memory in a PL task and stream the data in. |
| Scalars | Yes. A runtime parameter carries the bits of a top scalar argument unchanged. It may be an 8-, 16-, 32- or 64-bit integer, a `bool` or a `float`, including a type alias. The graph records built-in arithmetic types on the AI Engine leaf, so a `double` stays unsupported under an alias. An invoke-site constant is compiled into the kernel. |
| Local variables and arrays | Yes. They live on the kernel's stack, which the graph sizes as ADF's default 1 KB plus the locals declared by the kernel and its callees. Each local counts once per concrete definition, including constructors and lambda call operators. The stack must fit in the tile's 32 KB data memory. |
| `[[tapa::pipeline]]` on a loop | Requests `chess_prepare_for_pipelining`. TAPA fully unrolls nested loops unless they specify their own unroll factor. On a function the attribute is ignored with a remark. |
| `[[tapa::pipeline(false)]]` on a loop | Requests `chess_no_prepare_for_pipelining`. This loop no longer forces its nested loops to unroll, which can increase the time between output beats. An enclosing enabled pipeline can still unroll them. |
| `[[tapa::unroll]]` | Lowered to `chess_flatten_loop`, the AI Engine compiler's full unroll, when full and `chess_unroll_loop(k)` with a factor. |
| `tapa::wait()`, `tapa::reg()` | Accepted. As in software simulation, `wait` does nothing and `reg` returns its argument. The core has no PL clock cycle to yield. |
| `[[tapa::tripcount(min, max)]]` on a loop | Lowered to `chess_loop_range(min, max)`. HLS only reports the range, but the AI Engine compiler optimizes on it. A loop that runs fewer than `min` or more than `max` times is undefined behavior on the AI Engine. |
| HLS-only attributes such as `partition`, `dependence` and `flatten` | Ignored with a remark. They still affect the PL build. The AI Engine compiler does not merge loop nests, so `flatten` has nothing to control there. |

For integers shared with AI Engine code, use types such as `uint32_t` from
`<cstdint>`. The AI Engine version of `<tapa.h>` does not declare `tapa::u`,
`tapa::i`, `tapa::fixed` or `tapa::ufixed`. Including the CPU implementation
from `<tapa/base/int.h>` can work in `x86sim`, but it requires `<istream>`
and `<ostream>`, which the device compiler does not provide.

When `if constexpr` tests a Boolean or integer literal spelled directly in
the source, TAPA excludes the discarded arm from stack and memory mover
estimates. The initializer still runs. In ordinary functions TAPA budgets
both arms of other conditions, including literals supplied by macros.
In templates it follows the instantiated body. The AI Engine compiler must
still resolve nondependent names such as `out.close()` in discarded code.

Keep template branch choices consistent between analysis and device
compilation. A test such as `sizeof(tapa::istream<int>) == sizeof(void*)`
can change on the device and use a port that analysis omitted. TAPA adds
a device assertion to a discarded arm when the condition is nondependent
and the arm has a separate source range. A macro that spells both arms
can prevent this check.

### Frame and record transfers

DMA fills or drains [frame ports](../concepts/streams.md#frame-ports).
When two AI Engine frame ports connect, neighboring kernels share tile
memory and other pairs use DMA. A PL task can feed or drain the port
through a normal `ostream` or `istream`, or through its own frame port.
That PL frame channel sits at the top of the PL kernel.

An AI Engine stream or frame transfers a trivially copyable record as
whole 32-bit words of its C++ layout. A static `width` member affects
`tapa::widthof` but leaves the record's transfer size unchanged.
[Numeric vector lanes](../reference/api.md#streams) pack at their declared
widths. Eight `unsigned _BitInt(4)` lanes in a `tapa::vec_t` fill one
32-bit stream word. The same layout applies to two `const` rows of four
lanes each. In a bulk `read(dst, n)` or `write(src, n)`, each
buffer value of type `U` occupies `sizeof(U)` bytes, including padding
between numeric lanes. A buffer of those same vectors uses eight bytes
per vector.

Copying a `[[tapa::frame(N)]]` stream handle within the task shares its
position. For example, after `auto src = in;`, reading from `src` also
advances `in`. A full frame is released immediately. When the task returns,
it discards any unread input padding and zero-pads a partial output frame
before releasing it.

### Termination and cycles

A PL task must not call `close()` or `try_close()` on a stream that feeds an
AI Engine task. The AI Engine would read the end-of-transmission token as
data. `tapa analyze` follows each lane through local aliases, helper
arguments and returned parameters. If a helper `view` returns its input
by reference, `view(out).close()` closes `out` even when another call to
`view` uses a different stream. A directly called lambda can also return a
captured stream.

Use references in PL leaves because HLS streams cannot be copied.
After `tapa::ostream<float>& alias{out}`, `alias.close()`,
`std::move(out).close()` and `(out << value).close()` all close the same
lane as `out.close()`. A direct address such as `(&out)->close()` or
`std::addressof(out)->close()` also closes that lane. In
`(a << value, b).close()`, the write goes to `a` and the close applies to `b`.

For `auto&& selected = choose ? a : b`, the check follows the selected
handle when `choose` is a compile-time constant. Otherwise it
checks both arms independently, just as a runtime index can select any
lane of an array. The same rule applies to direct addresses, as in
`(choose ? &a : &b)->close()`. HLS can reject a runtime choice between
distinct stream ports. The check does not correlate runtime tests or
reliably follow later assignments, stored pointers, object fields or
indirect calls.

Keep these choices consistent between analysis and HLS. A test such as
`sizeof(out) == 24` can select another stream on the device. In a mixed
design TAPA checks constant stream selections and lane indices when
compiling PL functions with stream parameters. It also guards discarded
`if constexpr` arms that can close or forward a stream. These checks
require a nondependent choice and a separate source range. TAPA leaves
macro arguments and selectors whose values depend on constant evaluation
unchanged.

A stream cycle, such as a ring of tasks or a round trip through the PL,
can deadlock if the AI Engine compiler moves a read ahead of an earlier
write. By default, TAPA keeps later stream accesses behind each write in
AI Engine tasks on a cycle. It applies the same rule to every AI Engine
task with `tapa::async_mmap`, even when a PL mover drains write responses.
This can reduce overlap between loop iterations. In a PL task, HLS may
issue a read in the same cycle as an earlier write or ahead of it.

Use `tapa::fence()` between a write phase and the next read phase.
Every later stream access stays behind every earlier one. On the AI
Engine this is a scheduling barrier, in HLS a clock boundary, and in
software a no-op because the task already runs in program order. When
also targeting PL, limit the writes between reads to the stream capacity.

Define `TAPA_AIE_PHASE_ORDERED_STREAMS` before including `tapa.h` only
if the tasks already fence every loop that writes into a cycle from the
loop that reads it. This skips the automatic fence after each write and
allows the compute loop to overlap more work.

### Vector lanes

On AIE1, `tapa::vec_t<T, N>` uses native vectors for the following lane
types and counts. Other whole-word shapes, such as `vec_t<float, 3>`, use
an array with scalar operations. Both let you read and assign lanes with
`v[i]`.

| Lane type | Native lane counts |
|---|---|
| `int8_t`, `uint8_t` | 16, 32, 64, 128 |
| `int16_t`, `uint16_t` | 8, 16, 32, 64 |
| `int32_t`, `uint32_t`, `float` | 4, 8, 16, 32 |

For example, `tapa::vec_t<uint16_t, 16>` carries 16 unsigned samples in
two 128-bit PLIO beats. `tapa::min` and `tapa::max` compare those samples
in unsigned order, including values above 32767. Either operand can be a
scalar of the lane type.

Use `truncated` and `cat` to work on parts of a wide element. This example
clips 16 samples and rotates the upper eight by one lane.

```cpp
const auto x = tapa::min(in.read(), uint16_t{0xc123});
auto lo = tapa::truncated<8>(x);
auto hi = tapa::truncated<8, 16>(x);
hi.shift(hi[0]);
out.write(tapa::cat(lo, hi));
```

An aligned slice of a native vector into a smaller native shape uses
vector extraction. Joining equal halves uses vector concatenation when
the halves and the result are native. The `Pack` task in
`tests/functional/aie-elements/` also reinterprets the samples as 32-bit
words and broadcasts one lane in a multiply-accumulate.

### Performance

- Write the inner loop with `tapa::vec_t`. On the AI Engine a native `vec_t<float, 4>`
  is one vector register, `a + b` is one vector add, and `acc += a * b` is one
  multiply-accumulate.
- Use a 32-bit loop counter and `[[tapa::pipeline]]` on the hot loop. A 64-bit
  counter keeps the loop from being software-pipelined. Pipeline the loops
  that fill and drain local arrays too, so that a short loop nested in them,
  such as one over the parts of a vector, is unrolled as well.
- Keep the accumulator in a local `vec_t` variable. The AI
  Engine compiler keeps an array in memory, so each multiply-accumulate would
  wait on a load and a store.
- Move whole vectors. Reading or writing one lane of
  a `vec_t` costs several instructions and a branch, even in an unrolled
  loop, and in the hot loop it costs more than the arithmetic it feeds.
- A lane that only feeds a multiply is the exception. `acc += x[k] * b`
  broadcasts lane `k` of a non-const native `x` inside the
  multiply-accumulate, with no extract. Copy `x` out of its array into a
  local first, so it is loaded once for all its lanes. `tests/apps/cannon`
  keeps A, B and C as rows of vectors and multiplies each row of B by one lane
  of A this way.
- Give each chain of multiply-accumulates its own accumulator. A float
  multiply-accumulate into the result of the one before it issues every
  second cycle. Independent accumulators fill the cycles in between.
  `tests/apps/cannon` computes four vectors of a row of C per iteration, one
  accumulator each.
- Move a frame port's data whole, with `read(dst, n)` and `write(src, n)`.
  They test for a frame boundary once per run of a frame, where `read()` and
  `write()` test twice per element, and the DMA moves the frames while the
  core computes. The core's own stream ports move only 32 bits per cycle.
  `tests/apps/cannon` carries its ring in frames. Each round but the
  last, a PE writes its blocks of A and B whole, multiplies, and then reads
  its neighbors' blocks whole. Its blocks from and to the PL travel as two
  halves on two frame ports, so over two PLIO channels at once.

## Memory

Bind `tapa::async_mmap<T>&` to a top memory argument. For each direction
the kernel uses, TAPA adds a PL task to move data between memory and the
AI Engine over PLIO. An unused memory parameter keeps its position and
needs no PL movers. The same C++ can also run in PL.

An upper task can forward `async_mmap<T>&` to one child. It can also
forward `tapa::mmap<T>` to children that each take their own `async_mmap`,
with a separate set of PL movers per child. Keep unrelated PL tasks off
that memory because their accesses have no ordering with the AI Engine.

### Count elements and beats

Offsets, burst lengths and acknowledgements count memory elements. For
example, a `tapa::async_mmap<tapa::vec_t<float, 16>>` transfers one
512-bit element per memory beat. On the write PLIO a request for three
elements takes one 128-bit beat for the request and twelve more for the
data, four per vector. The PL mover shifts in the least significant beat
first and writes each complete vector to memory. Its loop targets one
beat per PL clock and can drain write responses while waiting for the
next beat. The `Load` and `Store` tasks in `tests/functional/aie-mmap/`
use this layout.

The `read_data` and `write_data` channels keep the
[memory layout](../concepts/async-mmap.md#rules) even when passed to a
stream helper. The eight 4-bit lanes above occupy a 64-bit memory beat.
A write request for one such vector sends the 128-bit request header in
two 64-bit beats, then the vector in one more beat.

Simulator replay compares complete write requests. For numeric scalars
and vectors, the host and AI Engine zero the unused high bits of each
lane. Records travel as a complete object representation, including
padding. After arithmetic, a signed `_BitInt(17)` field can have different
padding bits on the host and the AI Engine even when its value agrees.
For bit-exact replay, pack such fields into `uint32_t` words explicitly.

### Request the next tile before computing

This example doubles 16 floats at a time. Supply a positive multiple of
16. The first address primes the pipeline and the last iteration skips
the request for another tile.

```cpp
[[tapa::target("aie")]] void Scale(tapa::async_mmap<float>& src,
                                   tapa::async_mmap<float>& dst, uint64_t n) {
  constexpr int kTile = 16;  // n is a positive multiple of kTile
  float tile[kTile];
  src.read_addr.write({0, kTile});  // request tile 0
  for (uint64_t t = 0; t < n / kTile; ++t) {
    if (t + 1 < n / kTile) src.read_addr.write({(t + 1) * kTile, kTile});
    src.read_data.read(tile, kTile);  // tile t, while t + 1 is on its way
    for (int i = 0; i < kTile; ++i) tile[i] *= 2;
    dst.write_addr.write({t * kTile, kTile});
    dst.write_data.write(tile, kTile);
    for (int done = 0; done < kTile;) {
      done += int{dst.write_resp.read()} + 1;
    }
  }
}
```

- Request a range at once with a burst, `{offset, n}` (see
  [async_mmap](../concepts/async-mmap.md)). Requesting the next tile before
  computing this one hides the round trip through the PL and memory behind
  the computation.
- Request ahead to avoid polling. Reads and writes block. On the AI Engine,
  `read_addr.full()` and `write_addr.full()` always return `false`. The data
  and response streams have no occupancy queries.
- A helper can take either address channel by `tapa::ostream<tapa::burst>&`
  and `write_resp` by `tapa::istream<uint8_t>&`. Each acknowledgement
  occupies one ADF word. The 32-bit minimum still applies to ordinary
  stream and memory ports.
- Send all the data for a write before requesting the next write.
  The request and data share a stream port.
- For a body that also runs in plain software simulation, drain
  [write responses](../concepts/async-mmap.md#writes-must-drain-write_resp)
  as you go. The example waits after each tile so the response FIFO cannot
  fill and stall the writer. Without a bitstream, no PL mover waits for
  queued writes to finish. A body used only with the compiled AI Engine
  graph or its PL movers can omit `write_resp` entirely to save a stream
  port. The mover then drains all responses. If the body reads responses,
  it must account for every element written.

Across source files, every definition of the same kernel must agree on
which memory ports read, write and use write responses. This applies
even to a port left idle in one file or a template instantiated in more
than one file.

### Budget the stream ports

Include ordinary streams when checking the kernel's limit of two inputs
and two outputs. Each row shows the extra cost of that operation.

| Memory operation | PLIO channels | Kernel inputs | Kernel outputs |
|---|---|---|---|
| Read requests and data | 2 | 1 | 1 |
| Write requests and data | 1 | 0 | 1 |
| Kernel reads `write_resp` | 1 | 1 | 0 |

Software simulation serves the port from host memory. Both AI Engine
simulators and hybrid cosimulation also support it wherever the task is
invoked.

## A top with no PL kernel

A top marked `[[tapa::target("aie")]]` stays on the AI Engine when no task
below it runs on the PL and it takes no memory (memory needs the PL tasks
above). The top's scalars become the graph's
runtime parameters, and its stream arguments move frames between host
memory and the array over GMIO, one transfer per frame.

```cpp
[[tapa::target("aie")]]
void Pipeline(tapa::istream<int>& src, tapa::ostream<int>& dst, int n) {
  tapa::stream<int, 2 * kFrame> mid("mid");
  tapa::task().invoke(AddOne, src, mid, n).invoke(Scale, mid, dst, n);
}
```

### Map host streams to frames

- Connect each stream argument to a frame port of a child task. Use
  `tapa::iframes` / `tapa::oframes`, or a `[[tapa::frame(N)]]` stream port.
  This applies to each lane of an `istreams` or `ostreams`
  argument. The lanes bind to consecutive host arguments in array order,
  each with its own queue. A transfer is one frame, so a frame port
  addresses it directly in tile memory. TAPA selects the largest 64-, 128-
  or 256-byte burst that divides the frame evenly. If none does, it uses
  the minimum of 64 bytes. The frame length stays unchanged.
- The tasks writing the output arguments report how many frames they
  released, and a run ends once those frames have reached the host. Invoke
  every task joined. A detached one never reports, and is rejected.
- The same host program passes the top streams as usual. On
  XRT each stream argument keeps one transfer in flight, so a frame should
  be large enough to cover the round trip to the host. Each output's
  transfer for a frame that might come next is retired after the run by a
  drain run. The graph runs once more, every kernel skipping its task and
  releasing one frame on each output it writes, which the runtime discards.
  Input frames the graph did not read stay for the next invoke, so push
  only what it reads. After a successful run, the runtime waits for the
  transfer threads to release their buffers before closing the graph.
- On an XRT device with GMIO, change stream bindings only between runs.
  Each queue slot must hold an element and its end flag. If a slot is too
  narrow, FRT rejects the launch before any new queue transfers data.
  Replace the binding and retry.
  A cancellation before the transfer threads start permits a fresh run.
  Cancelling after startup or losing a transfer thread stops the queues.
  If the XRT launch or wait call for an ordinary run fails, the graph
  may still use its original queues. In either case the device rejects new
  stream bindings and launches. If only a frame count read failed, a
  retry checks that count again and requires every reported frame to
  have reached the original queue.
  If setting a drain flag fails, the host can retry immediately. Once the
  runtime asks XRT to launch the drain, a launch or wait error can leave
  transfers in flight. A retry on that device fails until every output has
  received its drain frame. If a frame never arrives, the device cannot
  safely run the graph again.
- GMIO needs XRT on the board's own processor, as on the embedded VCK190.
  A VCK5000 reaches its array only through PL, so there TAPA builds a PL
  kernel named after the top instead ([below](#on-a-vck5000)).

For this GMIO design, `tapa pack` writes a `.zip` holding the
graph and the top's argument list. `tapa link` links the graph alone,
records the argument list in the xclbin, and leaves the `.xsa` beside it
for packaging an SD image. See [VCK190 boot files](#vck190-boot-files)
and [hardware emulation](#hardware-emulation).

### On a VCK5000

On a VCK5000, TAPA generates a PL kernel named after the top and a PL
controller for the graph. Scalar arguments remain runtime parameters.
The controller writes them.

- Each stream argument gets a [ring of frames](../concepts/streams.md#frames-from-and-to-the-host)
  in device memory and a PLIO called `<argument>_plio`.
- When an output task returns, it reports the number of released frames
  on a 32-bit `<argument>_count` PLIO. The kernel completes once that many
  frames have reached memory.
- Use `[[tapa::ring(S)]]` to set the slots per ring. GMIO ignores it.

An array has one ring per lane. An empty array has no ring or PLIO.
In a saved graph, each argument with a ring needs its `ring` slot count,
which `tapa analyze` records automatically. For example,
`[[tapa::ring(8)]] tapa::ostreams<int, 2>& dst` gives each of `dst[0]` and
`dst[1]` eight slots, with separate addresses and frame counters. Their
data PLIOs are `dst_0_plio` and `dst_1_plio`. Their count PLIOs are
`dst_0_count` and `dst_1_count`. The leaf each lane reaches determines its
frame length, even if the tasks use the lanes in a different order.

`tapa compile` writes an `.xo` with the graph and the PL controller beside
it, which `tapa link` links like a hybrid design's. Each output lane
takes two AI Engine-to-PL PLIOs, its frames and its count. That uses two of the six
64-bit channels an interface column has in that direction, or three when
the data PLIO is 128 bits wide. The PL controller takes one more. With
`--skip-aie` the kernel runs in hybrid cosimulation, the AI Engine tasks in
software ([Hybrid cosimulation](#hybrid-cosimulation)).
`//tests/functional/aie-gmio:aie-gmio-vck5000-hybrid` runs it.

<a id="knobs"></a>

## Configure frames, ports and placement

Apply `[[tapa::frame(N)]]` to an `istream` or `ostream` parameter of a leaf
to use whole frames without changing the body. Allocate at least `N`
elements of stream depth on every target. Both ends that use frames,
including `iframes` and `oframes`, must agree on `N`.

On the AI Engine, DMA fills a frame in tile memory before the task sees
it. Final partial outputs are zero-padded. Inputs discard unused padding
when the task returns. In PL the port remains an ordinary stream. A Vitis
top stream reaching this port uses a [ring](../concepts/streams.md#frames-from-and-to-the-host).

| Option | Where | Effect |
|---|---|---|
| `tapa analyze --aie-plio TASK.PORT:W` | `istream`, `ostream`, `istreams`, `ostreams`, `iframes` or `oframes` port of an AI Engine task | Set the PLIO width `W` of each PL↔AI Engine crossing through this port to 32, 64 or 128 bits. The default is the widest of these that divides the element width. |
| `tapa analyze --aie-location TASK:COL,ROW[,INSTANCE]` | AI Engine leaf task | Pins one kernel to a tile. When the task runs in several instances, `INSTANCE` selects one by its zero-based index in task-graph order, across all parent instances. Repeating the same pin is harmless. Each instance can occupy only one tile and each tile can host only one instance. |
| `tapa synth --aie-place` | VC1902 (VCK190 or VCK5000) | Assign each remaining kernel to its own tile before compiling the graph. Also available on `tapa compile`. |

For `--aie-location` and `--aie-plio`, TAPA looks up `TASK` among the keys
of `tasks` in `tapacc.json` first. Otherwise the exact C++ spelling in
`readable_name` must match one task in the graph. For example, use
`--aie-location 'ns::Read<1>:3,4'` and `--aie-plio 'ns::Read<1>.in:64'`.
If two overloads share a spelling, use the task key even when only one
overload runs on the AI Engine.

Count `INSTANCE` in the original graph in `tapacc.json`. Start at the
top task. Visit child task keys in lexicographic order and calls under
each key in list order. Follow each call through all its children before
moving to the next call. Count only occurrences of the selected leaf.
For example, if the top calls `Group` and `Leaf` and `Group` also calls
`Leaf`, instance zero is `Group_0_Leaf_0`. This holds even when the top
invokes `Leaf` first in C++ or the compiler inlines `Group`.

### PLIO beats

The stream depth, frame length and loop count all count C++ elements.
For example, one `tapa::vec_t<int32_t, 16>` takes four 128-bit AXIS beats
by default, or eight 64-bit beats with `--aie-plio Add.a:64`. A 96-bit
element takes three 32-bit beats. The PL adapter sends the least significant
word first, without padding, and delivers an element to a reader only when
all its beats have arrived. Backpressure can stop a transfer between beats.

A PLIO width can be set on a leaf port or an upper task port that forwards
the stream. All settings on a single crossing must agree. For example,
`--aie-plio Add.a:128` selects a 128-bit PLIO wherever `Add.a` reads a
stream from the PL, including through an upper task. An instance reading
from another AI Engine task keeps its internal connection. The PL kernel's
AXIS port uses the widest 32-, 64- or 128-bit beat that divides the element
width and fits the chosen PLIO. If the PLIO is wider, `v++` handles the
width conversion.

For `tapa::istreams` and `tapa::ostreams`, give the declared array name
without a lane index. For example, `--aie-plio Pipeline.src:64` sets every
lane of `src` that crosses the PL boundary to 64 bits.

The PL adapter asserts `TLAST` on the last beat of each element it sends.
For example, it sends a 512-bit element on a 64-bit AXIS port in eight
beats, with `TKEEP` set to `0xff` on all eight and `TLAST` asserted only on
the eighth. An earlier `TLAST` could interrupt a 128-bit vector read and
halt the core.

In the other direction, a core writing an unframed stream marks the last
word of each element with `TLAST`. This flushes a lone 32-bit word. DMA
from a frame port can mark just the end of each frame. For example, with
both passes of `tests/apps/fft2d` on the AI Engine, `cols` carries 512
vectors of 128 bits per matrix and `TLAST` marks the last vector. The PL
adapter ignores incoming `TLAST` and assembles elements by width. Tasks use
their element counts to finish the stream.

On a VCK5000, a width set on the top argument or a task it reaches applies
to the ring's frame data. An output ring's count always uses 32 bits.
For example, `--aie-plio Pipeline.dst:64` sets the width of `dst_plio`
and leaves `dst_count` alone. A GMIO connection has no PLIO to configure.

### Automatic placement

Placement and PLIO widths depend on the device, so they stay out of the
source. A source annotated for the AI Engine still builds for PL when
`--target` leaves the task there.

By default `aiecompiler` places all unpinned kernels. With `--aie-place`,
TAPA keeps the pinned kernels fixed and tries three layouts. One grows
from the busiest kernels near the centre. The others use task order to
break ties along rows or columns, so a replicated array can follow either
loop order. TAPA chooses the layout with the most neighbouring frame pairs
that can share memory, then the shortest total distance between kernels
and to the interface below row 0. An output ring contributes two
distances to the interface, one for the frame data and one for the
count. An input ring contributes one. This deterministic heuristic leaves
memory banks, DMA channels, interface ports and routing to `aiecompiler`.
The VC1902 has columns 0–49 and compute rows 0–7. If you give both a
platform and a part number, they must agree for automatic placement.

Use `--aie-place` on each synthesis that should use this policy. It keeps
the pins from analysis and writes all assignments to `aie/hw/graph.cpp`.
TAPA checks the compiler's hardware mapping against every assignment.
If a layout leaves too little room for buffers or routes, adjust the pins
or rerun without `--aie-place`. With `tapa compile --aie-sim aiesim` the
same switch places the simulated graph. The functional x86 simulator
does not model tile distances.

### Share source across targets

AI Engine kernels receive `-D` and `-U` options in the order you pass them
to `--cflags`. For example, `--cflags=-DTRACE --cflags=-UTRACE` leaves
`TRACE` undefined. TAPA defines its target macros after these options.

Where the two targets want different code, guard the AI Engine side with
`#if defined(TAPA_TARGET_AIE_)`. The AI Engine compile defines it, on x86sim
as on hardware. Software simulation, tapacc and HLS compile the other branch.
tapacc therefore neither checks nor lowers the guarded code, so it should use
only ports and locals the other branch also uses, and a TAPA attribute such
as `[[tapa::pipeline]]` takes no effect there. tapacc removes it, with a
remark, as it does in any code the preprocessor skips. `tests/apps/cannon` guards where its
PEs send their blocks. They send whole blocks before multiplying on the AI Engine, a chunk at a
time while multiplying on PL.

## Simulating the AI Engine tasks

### Run the functional simulator

Source Vitis `settings64.sh` in the shell where you build and run the
package. Check `command -v aiecompiler x86simulator`. Continue with
`vadd-host` from [the CPU check](#start-with-vector-addition).

```admonish warning
Use a fresh output path. TAPA replaces an existing directory only if it
has a `.tapa-aie-sim-build` marker, even from a failed build. Replacement
removes the entire directory, including any files you added.
```

```bash
tapa -w work.sim compile -f vadd.cpp -t VecAdd \
  --part-num xcvc1902-vsva2197-2MP-e-S --clock-period 3.2 \
  --aie-sim x86sim -o vadd.x86sim
./vadd-host --bitstream=vadd.x86sim 256
```

Expect three PL tasks running in software, three PLIO streams and
`PASS!`. The package is a directory containing the ADF graph compiled
for `x86simulator`. This step skips HLS.

Given the package, the host
program runs every PL task in software, starts the simulator, and relays each
PL↔AI Engine stream between them as the data flows, so a stream cycle through
the PL runs as on hardware. After the simulator exits, the host continues
scheduling PL tasks until the final output transfers reach their queues.
A PL task that shares no streams with the AI Engine still runs.

For a top without a PL kernel, the graph's entry point moves each frame of
the host's streams over GMIO as it arrives. The AI Engine tasks read scalars
from the host's arguments. Running without a bitstream uses software simulation.

### Set the clock and device

`--clock-period` sets the simulator graph's PLIO frequency. A period of 3.2 ns
requests 312.5 MHz in the generated graph and from `aiecompiler`. When the
flag is omitted, TAPA leaves the simulator toolchain's PLIO frequency at its
default.

`--part-num` reaches `aiecompiler` as `--part`, which older releases lack.
Vitis 2022.2, the only one that targets the VCK5000, rejects it. There, name
the platform instead (`--platform xilinx_vck5000_gen4x8_qdma_2_202220_1`).
If the platform is installed on the machine running `tapa`, it takes
precedence over `--part-num`. Its directory must contain one `.xpfm` with
one `hardwarePlatform` entry selecting the hardware archive. TAPA
reads the part and architecture from the same `deviceInfo` declaration
inside `platformInfo` in the hardware description. The archive's
`xsa.json` selects the `HPFM` file. Without it, the archive must have
just one `.hpfm` file. When the `.xpfm` is a
symbolic link, the graph compiler resolves its relative references
from the directory containing the link.
[Remote graph compilation](remote-execution.md#how-remote-execution-works)
uploads the entire selected platform directory to the build host.

### Interpret stream traces

The compiler records which task arguments carry each PL↔AI Engine
stream. You can leave a stream unnamed or give it a label for logging.
For an `async_mmap` port the host runs the PL movers in software against
the simulator, using the memory the host program passed.
A stream into the AI Engine ends
when the PL task writing it returns. It is then zero-padded to a whole frame
and PLIO beat. A final partial output frame arrives zero-padded, as on
hardware, and its padding is left unread in the stream.

TAPA writes one PLIO beat per line to both simulators. A `TLAST` marker
precedes each beat that ends on an element boundary. For a 512-bit element
on a 64-bit PLIO this marks every eighth beat. When the width converter
puts an element boundary inside a beat, the file can mark only the
boundaries that coincide with line ends. TAPA ignores `TLAST` when reading
simulator output, just as the [PL adapter](#plio-beats) does. For both
simulators, TAPA reads signed or unsigned decimal words. An output word
outside both 32-bit ranges is an error. A live output can end partway
through an element only if all the remaining words are zero padding.
If a live stream relay fails,
TAPA interrupts the simulator and reports the error even when another
stream is full or the simulator is waiting for more input.

### Replay with aiesim

Use `aiesimulator` to estimate the time between beats. It builds with
`aiecompiler --target=hw` and requires the AI Engine compiler license.

```bash
tapa -w work.replay compile -f vadd.cpp -t VecAdd \
  --part-num xcvc1902-vsva2197-2MP-e-S --clock-period 3.2 \
  --aie-sim aiesim -o vadd.aiesim
./vadd-host --bitstream=vadd.aiesim 256
```

The simulator reads each input in full at startup. The host first runs
the design in software and records both directions of each PLIO. It
then replays the inputs and compares each output word. A mismatch
identifies the first different, missing or extra word. Only trailing zeros
up to the end of the final transfer are allowed.

- **Graph-only top.** Fill inputs before `tapa::invoke` and drain outputs
  afterward. Size the queues for a whole run. Replay posts every input
  frame and reserves the output frame counts from software simulation.
  The kernels must report those counts. Even on a shared feedback queue
  the host records reads and writes separately. It releases the copies
  after the run, including when the original streams remain live.
- **Asynchronous memory.** Replay supplies the values read in software.
  The kernel must issue the same requests and writes. Check the record
  padding discussed under [memory](#memory) if values look equal but
  comparison fails.

Here is the output for 256 four-float elements with Vitis 2025.2.
Absolute times can vary. Check the count and the comparison message.

```text
c_q: 1024 of 1024 words, beats at 233.6..1865.6 ns (6.40 ns apart)
AI Engine simulation matches software simulation
PASS!
```

The times describe the AI Engine alone, fed as fast as its inputs allow.
PL tasks ran in software. Their handling of the outputs cannot affect
the simulated run.

On an AI Engine 1 device, a kernel reads about 32 bits from its input streams
per AI Engine cycle in total, however many stream ports it reads. That is one
128-bit beat every 3.2 ns at 1.25 GHz, so the two-input add above runs at
6.4 ns per output beat. Measure each kernel with
`--aie-sim aiesim` before sizing the pipeline. A frame port (`[[tapa::frame(N)]]`) is
filled by DMA and does not consume that budget.

## Hybrid cosimulation

The PL half of the design can run as RTL while the AI Engine tasks run in
software, driven by the unchanged host program. Build the PL kernel without
the AI Engine graph and pass the `.xo` as the bitstream. This example
uses the VCK190 platform distributed with Vitis 2025.2.

```bash
tapa --work-dir work.out compile -f vadd.cpp -t VecAdd \
  --platform xilinx_vck190_base_202520_1 --skip-aie -o vadd.xo
./vadd-host --bitstream=vadd.xo 256
```

Check for `PASS!`. The kernel leaves one AXIS port per boundary stream to the host. The compiler
records where each invocation runs, including tasks connected only by
private streams. The host expands the upper bodies listed in that plan,
runs the AI Engine calls in software and binds the boundary streams by
argument position. The PL calls run in the kernel. A software bridge
carries each AI Engine
`async_mmap` request to its PL mover in the RTL.

Hybrid cosimulation needs the execution plan in the kernel's `tapa.json`.
Rebuild the kernel and host from the same source if the plan is missing
or the call or stream counts disagree. An ordinary `.xo` whose arguments
the host binds directly needs no plan.

The PL kernel of a top with no PL task on a VCK5000 ([On a
VCK5000](#on-a-vck5000)) runs the same way. The host's streams feed its
rings, and the top's tasks run in software on streams of their own, bound
to the kernel's PLIOs. When an output task returns, the host zero-pads
any final partial frame and sends the resulting frame count to the kernel.
Elsewhere such a top has no PL half, and
`tapa synth` rejects `--skip-aie` for it.

## Building and linking

Return to the **repository root**. Use the `xilinx-vitis` flow with the
AI Engine compiler license and the matching platform installed. For
VCK5000 check [tool versions](#mixing-vitis-releases) first. Here the
VCK190 hardware build combines the PL kernel and AI Engine graph.

```bash
tapa --work-dir work.out compile -f tests/functional/aie-vadd/vadd.cpp -t VecAdd \
  --platform xilinx_vck190_base_202520_1 -o vadd.xo
tapa --work-dir work.out link --package vadd.xo -o vadd.xclbin
```

### Inspect synthesis results

`tapa compile` runs `analyze`, `synth` and `pack`. In synthesis, HLS
handles the PL tasks and `aiecompiler --target=hw` creates
`work.out/aie/hw/libadf.a`. Each boundary stream names an AXIS port on the
PL kernel. Its PLIO runs at the PL clock. Check the reported beats per
element and warnings for transfers narrower than 128 bits.

A successful hardware graph build adds an `aie` section to `report.json`
and `report.yaml`. PL-only and `--skip-aie` builds omit it.

| Key | Check |
|---|---|
| `tiles_used` | Total tiles used |
| `plio_map` | Direction, interface column, width and 64-bit channels consumed by each design PLIO |
| `per_kernel` | Tile assignment and program-memory use keyed by generated wrapper |

The wrapper is normally `tapa_aie_<instance>`. To avoid collisions with
the graph or a C++ name used in the task call, TAPA tries
`tapa_kernel_<instance>` and then `tapa_entry_<instance>`. If all three
names are taken, TAPA adds one or more `x` characters after `entry`.
For example, a graph with a detached task uses
`tapa_aie_forever` in XRT, so an instance called `forever` needs a
different wrapper. Before publishing the graph, TAPA checks that every
emitted wrapper name has a placement. In `compiler_report.json`, each
of `blockTypes`, `blockInstances` and `blockInstanceMapping` must use
unique IDs within that table. A PLIO's `dataWidth` must match its width
in the graph, including for the 32-bit controller PLIOs. If the report
omits this field or records `null`, TAPA uses the graph width instead.
Each tile's linker map must give one `Used` count in its single `PM`
memory map and declare 8-bit units. The report records that count as
`program_bytes`.

AIE1 columns allow eight 64-bit channels into the array and six out.
Each 128-bit PLIO occupies two channels. Check the synthesis log for the
total on each column. It includes both VCK5000 controller PLIOs on their
mapped columns. The report lists only design PLIOs. Exceeding either
limit stops the build.

### Keep the package files together

| File next to the host project | Purpose |
|---|---|
| `vadd.xo` | PL kernel |
| `vadd.libadf.a` | Hardware graph |
| `vadd.aie.cfg` | One `stream_connect` per crossing between the compute unit named after the top and `ai_engine_0` |
| `vadd.aie_control.xo` | PL controller required on platforms with `vck5000` in the name |

The VCK5000 controller uses two 32-bit PLIOs, `tapa_ctrl` into the graph
and `tapa_ctrl_ret` back, one 64-bit channel in each direction. No APU
control program is needed. Before compiling the controller for those
tiles, `tapa pack` checks the reported kernel placements and packet
controllers against the generated graph. Repacking removes the previous
controller before installing the new graph. If that build fails, rerun
`tapa pack` with the [platform's Vitis release](#mixing-vitis-releases).

When you pass a directory to `--platform`, TAPA checks its final name.
If you use a symbolic link to a VCK5000 platform, include `vck5000` in
the link name so that TAPA recognizes the controller requirement.

`tapa link` finds these files beside the XO and links the graph, PL XOs
and connectivity into an `.xsa`. It packages an `.xclbin` with
`--package.defer_aie_run` so that the cores wait until XRT or the PL
controller writes the runtime parameters and starts the graph.

### VCK190 boot files

For a VCK190 SD card with a Linux root filesystem, set `COMMON` to the
matching Versal common image directory. Cross-build the Arm host and
package it with the hardware archive and graph from the build above.
Keep `--package.defer_aie_run` when generating the boot files too.

```bash
bazel build --config=vck190 //tests/functional/aie-vadd:aie-vadd-host
v++ --package --target hw --platform xilinx_vck190_base_202520_1 \
  --package.boot_mode sd --package.defer_aie_run --package.no_image \
  --package.kernel_image "$COMMON/Image" \
  --package.sd_file bazel-bin/tests/functional/aie-vadd/aie-vadd-host \
  --package.out_dir package -o package/vadd.xclbin \
  work.out/link/artifacts/vadd.xsa vadd.libadf.a
```

`--package.no_image` stages the files for the boot partition in
`package/sd_card/` without creating a disk image. Use the set together,
including `BOOT.BIN`, `boot.scr`, `Image`, the host and `vadd.xclbin`.
After booting, run `./aie-vadd-host --bitstream=vadd.xclbin` from the
directory containing both files.

For a graph-only design, include the xclbin from `tapa link` as a separate
SD file. The host reads the stream arguments from its `USER_METADATA`
section. The xclbin that `v++ --package` generates lacks that section.

For example, build the GMIO test from the repository root. Even without
a PL kernel, Vivado synthesizes platform IP. Here `-j 1` limits that step
to one synthesis job at a time.

```bash
bazel build --config=vck190 //tests/functional/aie-gmio:aie-gmio-host
tapa --work-dir work.out compile -f tests/functional/aie-gmio/gmio.cpp \
  -t Pipeline --platform xilinx_vck190_base_202520_1 --aie-place -o pipeline.zip
tapa --work-dir work.out link --package pipeline.zip -o pipeline.xclbin -j 1
unzip pipeline.zip libadf.a
```

In the `v++` command above, use `pipeline.xsa` and `libadf.a` as inputs.
Set the host path to `bazel-bin/tests/functional/aie-gmio/aie-gmio-host`,
add `--package.sd_file pipeline.xclbin` and use `-o package/sd.xclbin`.
On the board, run `./aie-gmio-host --bitstream=pipeline.xclbin`.

### Hardware emulation

On an embedded platform such as the VCK190, `tapa link --sim` builds a
`hw_emu` xclbin for a Linux host running under QEMU. The Arm host controls
the simulated AI Engine graph through XRT. Any PL tasks run in XSIM.
Emulation skips PL placement and routing, so omit `--floorplan-xdc`.
TAPA selects XSIM's bundled Clang for the generated C code that connects
the Versal SystemC models. This keeps elaboration independent of the host
compiler's default C standard.

#### Graph-only emulation

Run this GMIO example from the repository root, with the matching Versal
common image in `$COMMON`. Use a clean output directory for the extracted
`libadf.a` and SD image.

```bash
bazel build --config=vck190 //tests/functional/aie-gmio:aie-gmio-host
tapa --work-dir work.out compile -f tests/functional/aie-gmio/gmio.cpp \
  -t Pipeline \
  --platform xilinx_vck190_base_202520_1 -o pipeline.zip
tapa --work-dir work.out link --package pipeline.zip --sim \
  -o pipeline.hw_emu.xclbin
unzip pipeline.zip libadf.a
v++ --package --target hw_emu --platform xilinx_vck190_base_202520_1 \
  --package.boot_mode sd --package.defer_aie_run \
  --package.kernel_image "$COMMON/Image" --package.rootfs "$COMMON/rootfs.ext4" \
  --package.sd_file bazel-bin/tests/functional/aie-gmio/aie-gmio-host \
  --package.sd_file pipeline.hw_emu.xclbin \
  --package.out_dir package -o package/sd.xclbin pipeline.hw_emu.xsa libadf.a
(cd package && ./launch_hw_emu.sh \
  -run-app "./aie-gmio-host --bitstream=pipeline.hw_emu.xclbin")
```

#### Mixed emulation

For a mixed PL and AI Engine design, use the `.xo` from
[building and linking](#building-and-linking), keeping the graph and
connectivity files next to it. The graph must be compiled for hardware,
so leave `--skip-aie` and `--aie-sim` off.

```bash
tapa --work-dir work.out link --package vadd.xo --sim -o vadd.hw_emu.xclbin
```

Use the same SD packaging command with your Arm host, `vadd.hw_emu.xclbin`,
`vadd.hw_emu.xsa` and `vadd.libadf.a`. The graph is already a separate file.
The VCK5000 uses a PL controller and has no embedded host for this flow.

#### Run the repository checks

To test these flows in this repository, set `COMMON` to the extracted
Versal common image directory containing `Image` and `rootfs.ext4`.
The tests cross-build their Arm hosts automatically. Use `--config=vck190`
when building a host separately. Allow time for compilation and packaging
as well as the emulator, which can run for up to two hours per test.
This example limits memory use by running one local test at a time.

```bash
bazel test --test_env=VERSAL_COMMON="$COMMON" \
  --local_test_jobs=1 --test_timeout=14400 \
  //tests/functional/aie-gmio:aie-gmio-hw-emu \
  //tests/functional/aie-mmap:aie-mmap-hw-emu \
  //tests/functional/aie-roundtrip:aie-roundtrip-hw-emu
```

Each test runs the host twice on the same boot. The GMIO test moves
frames over two lanes. The memory test runs the AI Engine kernels and
their PL movers together, doubling one quarter of the input in place
with 512-bit accesses and the other three with scalar accesses. The
round trip sends each 512-bit element across the PL and AI Engine
boundary four times.

The Bazel wrapper runs Vitis with `HOME=/tmp`. If `aiecompiler` works in
your shell but reports `AIEbuild feature license not found` in a test,
export `XILINXD_LICENSE_FILE` with the absolute path of your license file
and add `--test_env=XILINXD_LICENSE_FILE` to `bazel test`. This also
applies to the AI Engine simulator tests.

### Iterating on the AI Engine only

After `tapa analyze`, rebuild just the hardware graph with the same device
and clock arguments as your PL build.

```bash
tapa --work-dir work.out synth --aie-only --aie-place \
  --platform xilinx_vck190_base_202520_1
```

`--aie-only` is the counterpart of `--skip-aie`, and the two flags cannot be
combined. It requires an AI Engine partition and does not stage or run HLS,
generate RTL, run post-synthesis utilization, or print a PL timing summary. A
successful build publishes `work.out/aie/hw/libadf.a` after checking
kernel placements, PLIO names, directions and widths, and interface
channel limits. These checks run even when there is no top report to refresh.
Once compilation begins, the old graph is gone. If the
build fails, `tapa pack` cannot pick up the rejected archive. A work
directory last built with `--skip-aie` can still supply a hybrid package.
In that case `pack` ignores any graph left in the work directory. To link
a mixed design, successfully rebuild the graph and pack a fresh XO.

#### When you can reuse PL results

Existing PL results and floorplan state remain reusable only if the resolved
part number, platform, and requested clock period are identical to those of
the previous PL synthesis. Repeating AIE-only with those unchanged inputs
preserves `flow.synthed=true` and the floorplan. Changing any input clears both
the synthesized flag and floorplan, so run a full `tapa synth` before packing.
A work directory invalidated by `tapa analyze` is never promoted to synthesized
by AIE-only. In every case the typed PL metrics already in `tapa.json` are
preserved.

With valid synthesized state and an existing `report.json` or `report.yaml`,
AIE-only refreshes both reports with the new hardware mapping. For a design
with a PL kernel, the reports reuse its preserved metrics. For a graph that
runs entirely on the AI Engine without rings, they use the original top.
AIE-only leaves stale reports alone and creates no root reports if both are
absent. The compiler output and console remain available until a full synth
writes the root report.

A full `tapa synth` for a graph without a PL kernel clears earlier PL
measurements, generated RTL, templates and cached HLS outputs. This happens,
for example, when switching from VCK5000 rings to VCK190 GMIO. Projects
saved with `--keep-hls-work-dir` remain available for diagnostics.

### Mixing Vitis releases

TAPA sources the installation's `settings64.sh` before running each
tool. Set the roots for each stage if the platform needs an older linker.

| Tool | Installation root | Fallback |
|---|---|---|
| `vitis_hls` | `XILINX_HLS` | `XILINX_VITIS` |
| `vivado` | `XILINX_VIVADO` | `XILINX_VITIS` |
| `aiecompiler`, `v++` | `XILINX_VITIS` | — |

For `xilinx_vck5000_gen4x8_qdma_2_202220_1`, pack and link with Vitis
2022.2. Its AI Engine compiler miscompiles `tests/apps/fft2d` and stalls
on `tests/apps/cannon`. PL frame ports also require Vitis HLS 2024.1 or
newer. In `tests/apps/fft2d/`, synthesize with 2024.1, then switch roots
for packaging and linking.

```bash
export XILINX_VITIS=/opt/Xilinx/Vitis/2024.1 \
  XILINX_HLS=/opt/Xilinx/Vitis_HLS/2024.1 XILINX_VIVADO=/opt/Xilinx/Vivado/2024.1
tapa --work-dir work.out analyze -f fft2d.cpp -t Fft2d \
  --target=RowPass:aie --target=ColPass:aie
tapa --work-dir work.out synth --platform xilinx_vck5000_gen4x8_qdma_2_202220_1
export XILINX_VITIS=/opt/Xilinx/Vitis/2022.2 \
  XILINX_HLS=/opt/Xilinx/Vitis_HLS/2022.2 XILINX_VIVADO=/opt/Xilinx/Vivado/2022.2
tapa --work-dir work.out pack -o fft2d.xo
tapa link --package fft2d.xo -o fft2d.xclbin
```

Vivado 2022.2 and 2023.1 hang in `opt_design` on the RTL that Vitis HLS
2024.1 writes for the PL frame ports of `tests/functional/frame-views`.
Use Vitis HLS 2025.2 for those ports.

## Running the xclbin

`tapa::invoke` on the `.xclbin` runs both halves through XRT, with the
unchanged host program. Before it starts the PL kernel, the runtime writes
each scalar argument an AI Engine task reads into that task's runtime
parameter and runs the graph for one iteration. Once the PL kernel is done,
it waits for the graph to finish. A graph with a detached task runs until the
PL kernel is done and is then stopped. The next `tapa::invoke` resets it, so
its tasks start again from the top. The reported kernel time measures the PL kernel from start to done.

### Graph control on each board

VCK190 uses XRT's native graph API. On VCK5000, FRT writes the runtime
parameters, iteration count and core-enable to `tapa_aie_pl_control` in
PL before starting the kernel. It writes core-disable after completion.
`tapa link` defers graph startup to the controller. No APU control program or host `xrtGraphOpen`
call is used. Each write reaches only the tile it names. The graph assigns
each tile a unique five-bit packet ID for writes and another for replies.
The same ID may occur in both directions. `tapa pack` checks these assignments
in the compiled graph's reports. It resolves the reset sequence to packet
IDs at build time. The controller uses the full 32-bit tile key to route
each write from the host.
Each kernel's stack and its iteration count stay on the kernel's tile.
FRT requires single-buffered RTPs and rejects a runtime parameter or
iteration count outside the kernels' tiles. Each tile address must fit in
the controller's 18-bit address field.

On VCK5000, the next `tapa::invoke` restarts a graph with a detached task
through the controller. Before writing parameters, it resets the cores,
then the DMA channels and locks of the buffers behind its frame ports, so
each task starts again at its first frame whatever number of frames the
last invoke moved. Such a graph keeps the buffers of a frame port to the PL
in its kernel's tile. A frame port joined to another AI Engine task's shares
a buffer the compiler places, and `tapa pack` rejects the graph if that
buffer lies outside the kernels' tiles. An AI Engine tile performs a lock
operation when it is read, so the controller reads each lock and takes the
answers on `tapa_ctrl_ret`.
