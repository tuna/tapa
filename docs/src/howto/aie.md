# AI Engine Tasks

On a Versal device, a TAPA task can run on the AI Engine array instead of the
programmable logic (PL). The task keeps its C++ body; marking it moves it to an
AI Engine tile, and every stream between it and a PL task becomes a PLIO
connection. Software simulation is unchanged: an AI Engine task runs as an
ordinary task.

The working example is `tests/functional/aie-vadd/`.
`tests/functional/aie-roundtrip/` moves 512-bit vectors through two AI Engine
stages separated by a PL stage.

## Marking a task

Mark a leaf task, or an upper task to make the AI Engine the default for the
tasks below it:

```cpp
using vec4f = tapa::vec_t<float, 4>;

[[tapa::target("aie")]]
void Add(tapa::istream<vec4f>& a, tapa::istream<vec4f>& b,
         tapa::ostream<vec4f>& c, int n) {
  [[tapa::pipeline]] for (int i = 0; i < n; ++i) c.write(a.read() + b.read());
}
```

The same choice can be made on the command line without editing the source,
so one source builds both a PL-only and a PL+AI Engine design. The mapping wins
over the attribute:

```bash
tapa analyze ... --target xilinx-vitis --target Add:aie
```

`TASK:TARGET` takes `aie`, `hls` or `ignore`; a name that is no task under the
top, such as a typo or a helper function, is an error. An invoke with zero
instances contributes no kernel. A PL design that names an AI Engine task
only in such calls needs no AI Engine build. An upper task's target
is only a default: a task below it with a target of its own, from the
attribute or the command line, keeps that target and hands it down instead. An
AI Engine upper task may therefore invoke `[[tapa::target("hls")]]` tasks, and
a PL upper task may invoke AI Engine tasks. A task that would inherit the AI
Engine through one invoker but is also invoked by a PL task is an error; give
it a target. Marking the top task makes the AI Engine the default for the
tasks it invokes, while the top itself stays the PL kernel, which owns the
control interface, unless it needs none (see [A top with no PL
kernel](#a-top-with-no-pl-kernel)); a leaf top cannot be marked.

Every stream between a PL task and an AI Engine task crosses into the array
through a PLIO channel, and `tapa analyze` lists each crossing. An upper task
whose tasks run on both is dissolved into its parent when the design is
built. Its streams become the parent's, named `<instance>_<stream>`.
For example, naming the call `"stage-0"` makes its local stream `mid`
a crossing named `stage_0_mid` on the AXIS interface. Give each crossing
a name distinct from the other kernel arguments. The mixed task must be
invoked joined or detached and must invoke its own tasks joined or detached.
Hybrid cosimulation and a simulator package
run the body of such a task on the host and split the run among the tasks
it invokes, so a crossing may be declared at any level.

Each AI Engine kernel needs a unique generated name, as does each stream
in the AI Engine graph. TAPA joins instance names with underscores and
converts them to identifiers. For example, `"a-b"` and `"a_b"` would both
generate `a_b.cc`, and `x[0]` and `x_0` would both name the connection
`n_x_0`. TAPA diagnoses such collisions before generating the graph.

A hybrid top must also keep at least one scalar or memory (`mmap`) argument,
or a stream argument carried by a ring ([Frames from and to the
host](../concepts/streams.md#frames-from-and-to-the-host)), which XRT sees
as a memory argument: a top with only AXIS stream ports packages as
`ap_ctrl_none`, a free-running kernel XRT can neither start nor wait on, so
`tapa synth` rejects it. (A PL-only design may still be such a stream top;
it just cannot be run through XRT.)

## What an AI Engine task may use

| Construct | On the AI Engine |
|---|---|
| `istream`, `ostream`, `istreams`, `ostreams` | Yes. Elements must be a positive multiple of 32 bits. A PLIO carries a wide element over several [beats](#plio-beats). |
| `iframes`, `oframes` | Yes: the kernel's buffer ports, filled or drained by DMA; `acquire()` takes the next buffer and its view addresses tile memory directly. Between two AI Engine frame ports the graph connects the buffers, so neighbouring kernels share tile memory and others are joined by DMA. A PL task feeds or drains one through an ordinary `ostream` or `istream`, or through a frame port of its own, whose frame channel sits in the PL kernel's top. See [frame ports](../concepts/streams.md#frame-ports). |
| `read()`, `write()`, `>>`, `<<`, `read(dst, n)`, `write(src, n)` | Yes, blocking. |
| `close`, `open`, `eot`, `try_eot`, `TAPA_WHILE_*EOT` | No. AI Engine streams carry no end-of-transmission token: loop over an element count. |
| `try_read`, `try_write` | Accepted, but they block on the AI Engine. Use them only where the schedule guarantees progress. |
| `peek`, `empty`, `full` | No. AI Engine streams expose no occupancy. |
| `async_mmap` | Yes, served from the PL. Element widths must be powers of two from 32 to 1024 bits. See [Memory](#memory). |
| `mmap`, `mmaps`, `hmap` | No, except a `tapa::mmap` an upper task hands on (see [Memory](#memory)). Use an `async_mmap`, or read memory in a PL task and stream the data in. |
| Scalars | Yes. A runtime parameter carries the bits of a top scalar argument unchanged. It may be an 8-, 16-, 32- or 64-bit integer, a `bool` or a `float`, including a type alias. The graph records the underlying arithmetic type on the AI Engine leaf. A `double` is unsupported even under an alias. An invoke-site constant is compiled into the kernel. |
| Local variables and arrays | Yes. They live on the kernel's stack, which the graph sizes as ADF's default 1 KB plus the locals declared by the kernel and its callees. Each local counts once per concrete definition, including constructors and lambda call operators. The stack must fit in the tile's 32 KB data memory. |
| `[[tapa::pipeline]]` on a loop | Requests `chess_prepare_for_pipelining`. TAPA fully unrolls nested loops unless they specify their own unroll factor. On a function the attribute is ignored with a remark. |
| `[[tapa::pipeline(false)]]` on a loop | Requests `chess_no_prepare_for_pipelining`. This loop no longer forces its nested loops to unroll, which can increase the time between output beats. An enclosing enabled pipeline can still unroll them. |
| `[[tapa::unroll]]` | Lowered to `chess_flatten_loop`, the AI Engine compiler's full unroll, when full and `chess_unroll_loop(k)` with a factor. |
| `tapa::wait()`, `tapa::reg()` | Accepted. As in software simulation, `wait` does nothing and `reg` returns its argument: the core has no PL clock cycle to yield. |
| `[[tapa::tripcount(min, max)]]` on a loop | Lowered to `chess_loop_range(min, max)`. HLS only reports the range, but the AI Engine compiler optimizes on it: a loop that runs fewer than `min` or more than `max` times is undefined behavior on the AI Engine. |
| HLS-only attributes such as `partition`, `dependence` and `flatten` | Ignored with a remark; they still affect the PL build. The AI Engine compiler does not merge loop nests, so `flatten` has nothing to control there. |

An AI Engine stream or frame transfers a trivially copyable record as
whole 32-bit words of its C++ layout. A static `width` member affects
`tapa::widthof` but leaves the record's transfer size unchanged.
[Numeric vector lanes](../reference/api.md#streams) pack at their declared
widths. Eight `unsigned _BitInt(4)` lanes in a `tapa::vec_t` fill one
32-bit stream word, including two `const` rows of four lanes each.
In a bulk `read(dst, n)` or `write(src, n)`, each
buffer value of type `U` occupies `sizeof(U)` bytes, including padding
between numeric lanes. A buffer of those same vectors uses eight bytes
per vector.

Copying a `[[tapa::frame(N)]]` stream handle within the task shares its
position. For example, after `auto src = in;`, reading from `src` also
advances `in`. A full frame is released immediately. When the task returns,
it discards any unread input padding and zero-pads a partial output frame
before releasing it.

A PL task must not call `close()` or `try_close()` on a stream that feeds an
AI Engine task. The AI Engine would read the end-of-transmission token as
data. `tapa analyze` follows the lane through helper arguments and local
aliases. Use references in PL leaves because HLS streams cannot be
copied. After `tapa::ostream<float>& alias{out}`, both `alias.close()` and
`std::move(out).close()` close the same lane as `out.close()`.

For `auto&& selected = choose ? a : b`, the check follows the selected
handle when `choose` is a compile-time constant. Otherwise it
checks both arms independently, just as a runtime index can select any
lane of an array. The check does not correlate runtime tests or reliably
follow later assignments, pointers or handles returned by helpers.

A stream cycle, such as a ring of tasks or a round trip through the PL,
can deadlock if the AI Engine compiler moves a read ahead of an earlier
write. By default, TAPA keeps later stream accesses behind each write in
AI Engine tasks on a cycle. It applies the same rule to every AI Engine
task with `tapa::async_mmap`, even when a PL mover drains write responses.
This can reduce overlap between loop iterations. In a PL task, HLS may
issue a read in the same cycle as an earlier write or ahead of it.

`tapa::fence()` keeps every stream access after it behind every one before
it: on the AI Engine as a scheduler barrier, in HLS as a clock boundary, and
in software simulation, which runs in program order, as a no-op. A ring that
also builds for PL fences its writes from its reads and writes no more
between its reads than its streams hold. A source whose tasks
place one between each loop that writes a cycle and the loop that reads it
may define `TAPA_AIE_PHASE_ORDERED_STREAMS` before including `tapa.h`; those
tasks then skip the fence after every write, which is what lets a loop that
computes also write the cycle at full speed.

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
- Accumulate into a local `vec_t` variable, not an array element. The AI
  Engine compiler keeps an array in memory, so each multiply-accumulate would
  wait on a load and a store.
- Move whole vectors rather than single lanes. Reading or writing one lane of
  a `vec_t` costs several instructions and a branch, even in an unrolled
  loop, and in the hot loop it costs more than the arithmetic it feeds.
- A lane that only feeds a multiply is the exception: `acc += x[k] * b`
  broadcasts lane `k` of a non-const native `x` inside the
  multiply-accumulate, with no extract. Copy `x` out of its array into a
  local first, so it is loaded once for all its lanes. `tests/apps/cannon`
  keeps A, B and C as rows of vectors and multiplies each row of B by one lane
  of A this way.
- Give each chain of multiply-accumulates its own accumulator. A float
  multiply-accumulate into the result of the one before it issues every
  second cycle; independent accumulators fill the cycles in between.
  `tests/apps/cannon` computes four vectors of a row of C per iteration, one
  accumulator each.
- Move a frame port's data whole, with `read(dst, n)` and `write(src, n)`.
  They test for a frame boundary once per run of a frame, where `read()` and
  `write()` test twice per element, and the DMA moves the frames while the
  core computes; the core's own stream ports move only 32 bits per cycle.
  `tests/apps/cannon` carries its ring in frames this way: each round but the
  last, a PE writes its blocks of A and B whole, multiplies, and then reads
  its neighbors' blocks whole. Its blocks from and to the PL travel as two
  halves on two frame ports, so over two PLIO channels at once.

## Memory

An AI Engine task reaches memory through a `tapa::async_mmap<T>&` port bound
to a memory argument of the top. The AI Engine has no memory interface of its
own: for each direction the body uses, TAPA adds a PL task to the PL kernel,
bound to that memory, and joins it to the task over PLIO. The same source
runs as a PL task too. An AI Engine upper task in between hands on either
its `async_mmap<T>&`, to one task, or a `tapa::mmap<T>`, which each of its
tasks takes as its own `async_mmap` with its own PL tasks.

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
- Every operation blocks, as on AI Engine streams: request ahead instead of
  polling. `full()` is always false.
- A write request's data follows it before the next write request: the two
  share one stream port, since a kernel has only two output stream ports.
- For a body that also runs in plain software simulation, drain
  [write responses](../concepts/async-mmap.md#writes-must-drain-write_resp)
  as you go. The example waits after each tile so the response FIFO cannot
  fill and stall the writer. Without a bitstream, no PL mover waits for
  queued writes to finish. A body used only with the compiled AI Engine
  graph or its PL movers can omit `write_resp` entirely to save a stream
  port. The mover then drains all responses. If the body reads responses,
  it must account for every element written.
- Reads cost two PLIO channels (requests, data) and the kernel an output and
  an input stream port; writes cost one channel and an output port, plus an
  input port and a channel when the body reads `write_resp`. Together with
  its stream ports they must fit the kernel's two inputs and two outputs.
- No PL task may bind the same memory: nothing orders its accesses against
  the AI Engine task's.
- Software simulation serves the port from host memory, as for a PL task.
  The AI Engine simulators and hybrid cosimulation serve it too (see below),
  wherever the task is invoked.

## A top with no PL kernel

A top marked `[[tapa::target("aie")]]` stays on the AI Engine when no task
below it runs on the PL and it takes no memory (memory needs the PL tasks
above). The design then has no PL kernel: the top's scalars are the graph's
runtime parameters, and its stream arguments move frames between host
memory and the array over GMIO, one transfer per frame.

```cpp
[[tapa::target("aie")]]
void Pipeline(tapa::istream<int>& src, tapa::ostream<int>& dst, int n) {
  tapa::stream<int, 2 * kFrame> mid("mid");
  tapa::task().invoke(AddOne, src, mid, n).invoke(Scale, mid, dst, n);
}
```

- Each stream argument must reach a frame port of a task below:
  `tapa::iframes` / `tapa::oframes`, or a `[[tapa::frame(N)]]` stream port.
  This applies to each lane of an `istreams` or `ostreams`
  argument. The lanes bind to consecutive host arguments in array order,
  each with its own queue. A transfer is one frame, so a frame port
  addresses it directly in tile memory. TAPA selects the largest 64-, 128-
  or 256-byte burst that divides the frame evenly. If none does, it uses
  the minimum of 64 bytes. The frame length stays unchanged.
- The tasks writing the output arguments report how many frames they
  released, and a run ends once those frames have reached the host. Invoke
  every task joined: a detached one never reports, and is rejected.
- The host program is unchanged: it passes the top streams as usual. On
  XRT each stream argument keeps one transfer in flight, so a frame should
  be large enough to cover the round trip to the host. Each output's
  transfer for a frame that might come next is retired after the run by a
  drain run: the graph runs once more, every kernel skipping its task and
  releasing one frame on each output it writes, which the runtime discards.
  Input frames the graph did not read stay for the next invoke, so push
  only what it reads. After a successful run, the runtime waits for the
  transfer threads to release their buffers before closing the graph.
- On an XRT device with GMIO, change stream bindings only between runs.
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

With nothing to make an `.xo` of, `tapa pack` writes a `.zip` holding the
graph and the top's argument list. `tapa link` links the graph alone,
records the argument list in the xclbin, and leaves the `.xsa` beside it
for packaging an SD image. See [VCK190 boot files](#vck190-boot-files)
and [hardware emulation](#hardware-emulation).

### On a VCK5000

The same source builds for a VCK5000, whose graph TAPA's PL controller
drives. The top's PL kernel is TAPA's: each stream argument is a ring of
frames in device memory, as for a PL top ([Frames from and to the
host](../concepts/streams.md#frames-from-and-to-the-host)), which moves its
frames to or from the graph over a PLIO named `<argument>_plio`. The task
writing an output argument sends how many frames it released, once it
returns, on a 32-bit PLIO `<argument>_count`; the kernel is done once that
many frames are in memory. Its scalars stay runtime parameters, which the
PL controller writes. `[[tapa::ring(S)]]` on a stream argument sets the
number of slots per ring. GMIO ignores this setting.

An array has one ring per lane. For example,
`[[tapa::ring(8)]] tapa::ostreams<int, 2>& dst` gives each of `dst[0]` and
`dst[1]` eight slots, with separate addresses and frame counters. Their
data PLIOs are `dst_0_plio` and `dst_1_plio`. Their count PLIOs are
`dst_0_count` and `dst_1_count`. The leaf each lane reaches determines its
frame length, even if the tasks use the lanes in a different order.

`tapa compile` writes an `.xo` with the graph and the PL controller beside
it, which `tapa link` links like a hybrid design's. Each output lane
takes two AI Engine-to-PL PLIOs, its frames and its count: two of the six
64-bit channels an interface column has in that direction, or three when
the data PLIO is 128 bits wide. The PL controller takes one more. With
`--skip-aie` the kernel runs in hybrid cosimulation, the AI Engine tasks in
software ([Hybrid cosimulation](#hybrid-cosimulation));
`//tests/functional/aie-gmio:aie-gmio-vck5000-hybrid` runs it.

## Knobs

| Knob | Where | Effect |
|---|---|---|
| `[[tapa::frame(N)]]` | `istream`/`ostream` parameter of a leaf task | The port moves whole frames of `N` elements, and its stream must hold at least one: `tapa analyze` rejects a shallower stream on every target, since the AI Engine fills a frame before its reader sees any of it. On the AI Engine the frames arrive in tile memory, filled by DMA, instead of through the core's stream port. The body is unchanged. A final partial output frame is zero-padded; an input frame releases and discards unused padding when the task returns. On PL the port is an ordinary stream, and on Vitis a stream argument of the top that reaches it moves through a [ring](../concepts/streams.md#frames-from-and-to-the-host). Where both ends of a stream move frames, here or through `tapa::iframes` / `tapa::oframes`, they must agree on `N`. |
| `tapa analyze --aie-plio TASK.PORT:W` | `istream`, `ostream`, `istreams`, `ostreams`, `iframes` or `oframes` port of an AI Engine task | Set the PLIO width `W` of each PL↔AI Engine crossing through this port to 32, 64 or 128 bits. The default is the widest of these that divides the element width. |
| `tapa analyze --aie-location TASK:COL,ROW[,INSTANCE]` | AI Engine leaf task | Pins one kernel to a tile. When the task runs in several instances, `INSTANCE` selects one by its zero-based index in task-graph order, across all parent instances. Repeating the same pin is harmless. Each instance can occupy only one tile and each tile can host only one instance. |
| `tapa synth --aie-place` | VC1902 (VCK190 or VCK5000) | Assign each remaining kernel to its own tile before compiling the graph. Also available on `tapa compile`. |

For `--aie-location` and `--aie-plio`, TAPA looks up `TASK` among the keys
of `tasks` in `tapacc.json` first. Otherwise the exact C++ spelling in
`readable_name` must match one task in the graph. For example, use
`--aie-location 'ns::Read<1>:3,4'` and `--aie-plio 'ns::Read<1>.in:64'`.
If two overloads share a spelling, use the task key even when only one
overload runs on the AI Engine.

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
source; a source annotated for the AI Engine still builds for PL when
`--target` leaves the task there.

By default `aiecompiler` places all unpinned kernels. With `--aie-place`,
TAPA keeps the pinned kernels fixed and tries three layouts. One grows
from the busiest kernels near the centre. The others use task order to
break ties along rows or columns, so a replicated array can follow either
loop order. TAPA chooses the layout with the most neighbouring frame pairs
that can share memory, then the shortest total distance between kernels
and to the interface below row 0. This deterministic heuristic leaves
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

AI Engine kernels receive `-D` and `-U` options in the order you pass them
to `--cflags`. For example, `--cflags=-DTRACE --cflags=-UTRACE` leaves
`TRACE` undefined. TAPA defines its target macros after these options.

Where the two targets want different code, guard the AI Engine side with
`#if defined(TAPA_TARGET_AIE_)`. The AI Engine compile defines it, on x86sim
as on hardware; software simulation, tapacc and HLS compile the other branch.
tapacc therefore neither checks nor lowers the guarded code, so it should use
only ports and locals the other branch also uses, and a TAPA attribute such
as `[[tapa::pipeline]]` takes no effect there: tapacc removes it, with a
remark, as it does in any code the preprocessor skips. `tests/apps/cannon` guards where its
PEs send their blocks: whole before multiplying on the AI Engine, a chunk at a
time while multiplying on PL.

## Simulating the AI Engine tasks

Software simulation runs AI Engine tasks as ordinary tasks. To check their AI
Engine build, compile the graph as a simulator package and run the unchanged
host program against it:

```bash
tapa --work-dir work.out compile -f vadd.cpp -t VecAdd \
  --part-num xcvc1902-vsva2197-2MP-e-S --clock-period 3.2 \
  --aie-sim x86sim -o vadd.x86sim
./vadd-host --bitstream=vadd.x86sim 256
```

Choose a new output directory for the first build. Rebuilding replaces the
whole directory, including any files you added. TAPA only replaces an existing
directory if it contains the `.tapa-aie-sim-build` marker from a previous
build, even if that build failed.

`--aie-sim x86sim` builds the ADF graph for `x86simulator` into the package
directory and nothing else: there is no HLS run. Given the package, the host
program runs every PL task in software, starts the simulator, and relays each
PL↔AI Engine stream between them as the data flows, so a stream cycle through
the PL runs as on hardware. After the simulator exits, the host continues
scheduling PL tasks until the final output transfers reach their queues.
A PL task that shares no streams with the AI Engine still runs.

For a top without a PL kernel, the graph's entry point moves each frame of
the host's streams over GMIO as it arrives. The AI Engine tasks read scalars
from the host's arguments. Running without a bitstream uses software simulation.
To run a package, source the Vitis `settings64.sh` to put the simulators on
`PATH`.

`--clock-period` sets the simulator graph's PLIO frequency: a period of 3.2 ns
requests 312.5 MHz in the generated graph and from `aiecompiler`. When the
flag is omitted, TAPA leaves the simulator toolchain's PLIO frequency at its
default.

`--part-num` reaches `aiecompiler` as `--part`, which older releases lack:
Vitis 2022.2, the only one that targets the VCK5000, rejects it. There, name
the platform instead (`--platform xilinx_vck5000_gen4x8_qdma_2_202220_1`).
If the platform is installed on the machine running `tapa`, it takes
precedence over `--part-num`. Its directory must contain one `.xpfm` with
one `hardwarePlatform` entry selecting the hardware archive. TAPA
reads the part and architecture from the same `deviceInfo` declaration
inside `platformInfo` in the archive's `.hpfm`. When the `.xpfm` is a
symbolic link, the graph compiler resolves its relative references
from the directory containing the link.
[Remote graph compilation](remote-execution.md#how-remote-execution-works)
uploads the entire selected platform directory to the build host.

The compiler records which task arguments carry each PL↔AI Engine
stream. You can leave a stream unnamed or give it a label for logging.
For an `async_mmap` port the host runs the PL movers in software against
the simulator, using the memory the host program passed.
A stream into the AI Engine ends
when the PL task writing it returns; it is then zero-padded to a whole frame
and PLIO beat. A final partial output frame arrives zero-padded, as on
hardware, and its padding is left unread in the stream.

TAPA writes one PLIO beat per line to both simulators. A `TLAST` marker
precedes each beat that ends on an element boundary. For a 512-bit element
on a 64-bit PLIO this marks every eighth beat. When the width converter
puts an element boundary inside a beat, the file can mark only the
boundaries that coincide with line ends. TAPA ignores `TLAST` when reading
simulator output, just as the [PL adapter](#plio-beats) does. For both
simulators, TAPA reads signed or unsigned decimal words. An output word
outside both 32-bit ranges is an error. If a live stream relay fails,
TAPA interrupts the simulator and reports the error even when another
stream is full or the simulator is waiting for more input.

`--aie-sim aiesim` builds the graph for the cycle-approximate `aiesimulator`
instead, with `aiecompiler --target=hw` as for hardware, which needs the AI
Engine compiler licence. It reads each input in full when it starts, so it
cannot be fed as the data flows: the host program runs the whole design in
software, keeping a copy of each PL↔AI Engine stream, and then the
simulator replays the copies of the inputs. For a top with no PL kernel the
copies record the frames software simulation read from each input and
wrote to each output. If a feedback queue supplies both ports, replay
records its reads and writes separately. The run releases the copies
even when the host keeps the original streams. The graph's entry point posts
every input frame before the run and room for as many output frames as
software simulation wrote; the kernels must report that many. A replay runs
from `tapa::invoke`; the host fills the input streams before it and drains
the outputs after it, so they must hold a whole run. An `async_mmap` port's
channels are copied too: the requests and writes the kernel makes must
match those of software simulation, which hands it the data that software
simulation read. Each output must match the words software simulation wrote
to that stream. The simulator may append zeros up to the end of the final
transfer. A mismatch reports the first differing, missing, or extra word.
Each output is printed with the simulated time of its beats:

```text
dst_q: 256 of 256 words, beats at 256.0..656.0 ns (6.35 ns apart)
AI Engine simulation matches software simulation
```

The times are the AI Engine's alone, fed as fast as its inputs allow; the PL
tasks ran in software, and nothing the PL does with an output reaches the
simulator.

On an AI Engine 1 device, a kernel reads about 32 bits from its input streams
per AI Engine cycle in total, however many stream ports it reads. That is one
128-bit beat every 3.2 ns at 1.25 GHz, so the two-input add above runs at
6.4 ns per output beat. Measure each kernel with `--aie-sim aiesim` rather
than planning on the port count. A frame port (`[[tapa::frame(N)]]`) is
filled by DMA and does not consume that budget.

## Hybrid cosimulation

The PL half of the design can run as RTL while the AI Engine tasks run in
software, driven by the unchanged host program. Build the PL kernel without
the AI Engine graph and pass the `.xo` as the bitstream:

```bash
tapa --work-dir work.out compile -f vadd.cpp -t VecAdd \
  --platform xilinx_vck190_base_202520_1 --skip-aie -o vadd.xo
./vadd-host --bitstream=vadd.xo 256
```

The kernel leaves one AXIS port per boundary stream to the host. The compiler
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
VCK5000](#on-a-vck5000)) runs the same way: the host's streams feed its
rings, and the top's tasks run in software on streams of their own, bound
to the kernel's PLIOs. When an output task returns, the host zero-pads
any final partial frame and sends the resulting frame count to the kernel.
Elsewhere such a top has no PL half, and
`tapa synth` rejects `--skip-aie` for it.

## Building and linking

`tapa compile` (or `analyze`, `synth`, `pack`) builds both halves. The flow
must be `xilinx-vitis`, because `v++` links the AI Engine graph with the PL
kernel. Run this example from the repository root.

```bash
tapa --work-dir work.out compile -f tests/functional/aie-vadd/vadd.cpp -t VecAdd \
  --platform xilinx_vck190_base_202520_1 -o vadd.xo
tapa --work-dir work.out link --package vadd.xo -o vadd.xclbin
```

- `tapa synth` compiles the AI Engine tasks into `work.out/aie/hw/libadf.a`
  with `aiecompiler --target=hw`, which needs the AI Engine compiler licence,
  and synthesizes only the PL tasks. Each PL↔AI Engine stream becomes an
  AXIS port of the PL kernel named after the stream, and its PLIO runs at the
  PL kernel clock. TAPA reports the number of AXIS beats per element and
  warns when the PL transfers fewer than 128 bits per beat.

  After a successful hardware AI Engine build, `report.json` and `report.yaml`
  have a root-level `aie` block. It records `tiles_used`, a `plio_map` with each
  logical PLIO's direction, interface column, width and consumed 64-bit
  channels, and `per_kernel` tile and program-memory usage. PL-only builds
  and `--skip-aie` omit this block. The `per_kernel` keys name the generated
  wrappers, normally `tapa_aie_<instance>`. If the C++ task or the graph
  already uses that name, TAPA tries `tapa_kernel_<instance>` and then
  `tapa_entry_<instance>`. For example, in a graph with a detached task,
  XRT uses `tapa_aie_forever` for the graph itself, so an instance named
  `forever` needs a different wrapper name. Before publishing the graph,
  TAPA requires a placement under each wrapper name it emitted.

  For the supported AIE1 flow, synth also logs each occupied interface column's
  usage against 8 PL-to-AI Engine and 6 AI Engine-to-PL 64-bit channels; a
  128-bit PLIO consumes two channels. The check includes the two VCK5000
  controller PLIOs on their mapped columns. The report's `plio_map` lists
  only the design's PLIOs. A mapping over either limit is an error.
- `tapa pack` writes the PL kernel as `vadd.xo` and, next to it, the graph as
  `vadd.libadf.a` and the PLIO connectivity as `vadd.aie.cfg`, one
  `stream_connect` per boundary stream between the kernel's compute unit
  (named after the top task) and `ai_engine_0`. A VCK5000 build (on a
  platform whose name contains `vck5000`, such as
  `xilinx_vck5000_gen4x8_qdma_2_202220_1`) also writes
  `vadd.aie_control.xo`, a PL kernel that controls the graph through two
  32-bit PLIOs of its own, `tapa_ctrl` into the graph and `tapa_ctrl_ret`
  back, one 64-bit channel in each direction. No APU control program is
  needed. Pack checks the reported kernel placements and packet controllers
  against the generated graph before compiling the controller for those
  tiles. Repacking removes the previous controller before installing a new
  graph. If the controller build fails, rerun `tapa pack` with the platform's
  [Vitis release](#mixing-vitis-releases). `tapa link` requires the
  controller alongside the VCK5000 graph. For a directory, TAPA checks
  the final directory name supplied to `--platform`. A symbolic link to a
  VCK5000 platform should therefore include `vck5000` in the link name.
- `tapa link` finds the sidecars next to the `.xo`, links the graph, PL XOs and
  connectivity into an `.xsa`, and packages that into the `.xclbin` with
  `--package.defer_aie_run`. This keeps the cores idle until XRT or the PL
  controller has written the runtime parameters and starts the graph.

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

For a graph-only top, extract the archive from the ZIP. Build the SD image
with the matching Versal common image in `$COMMON` and the Arm host
executable beside the xclbin.

```bash
tapa --work-dir work.out compile -f pipeline.cpp -t Pipeline \
  --platform xilinx_vck190_base_202520_1 -o pipeline.zip
tapa --work-dir work.out link --package pipeline.zip --sim \
  -o pipeline.hw_emu.xclbin
unzip pipeline.zip libadf.a
v++ --package --target hw_emu --platform xilinx_vck190_base_202520_1 \
  --package.boot_mode sd --package.defer_aie_run \
  --package.kernel_image $COMMON/Image --package.rootfs $COMMON/rootfs.ext4 \
  --package.sd_file pipeline-host --package.sd_file pipeline.hw_emu.xclbin \
  --package.out_dir package -o package/sd.xclbin pipeline.hw_emu.xsa libadf.a
cd package && ./launch_hw_emu.sh \
  -run-app "./pipeline-host --bitstream=pipeline.hw_emu.xclbin"
```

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

After `tapa analyze`, rebuild just the hardware graph with the usual device and
clock arguments:

```bash
tapa --work-dir work.out synth --aie-only --aie-place \
  --platform xilinx_vck190_base_202520_1
```

`--aie-only` is the counterpart of `--skip-aie`, and the two flags cannot be
combined. It requires an AI Engine partition and does not stage or run HLS,
generate RTL, run post-synthesis utilization, or print a PL timing summary. A
successful build publishes `work.out/aie/hw/libadf.a` after checking
kernel placements, PLIO names and directions, and interface channel limits.
These checks run even when there is no top report to refresh.
Once compilation begins, the old graph is gone. If the
build fails, `tapa pack` cannot pick up the rejected archive. A work
directory last built with `--skip-aie` can still supply a hybrid package.
Otherwise, rebuild the graph successfully before packing.

Existing PL results and floorplan state remain reusable only if the resolved
part number, platform, and requested clock period are identical to those of
the previous PL synthesis. Repeating AIE-only with those unchanged inputs
preserves `flow.synthed=true` and the floorplan. Changing any input clears both
the synthesized flag and floorplan, so run a full `tapa synth` before packing.
A work directory invalidated by `tapa analyze` is never promoted to synthesized
by AIE-only. In every case the typed PL metrics already in `tapa.json` are
preserved rather than replaced with zero or missing measurements.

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

Each tool runs from its own installation, whose `settings64.sh` TAPA sources
first: `vitis_hls` from `XILINX_HLS` and `vivado` from `XILINX_VIVADO`, each
falling back to `XILINX_VITIS`, and `aiecompiler` and `v++` from
`XILINX_VITIS`. Running the steps one at a time, each with its own roots,
compiles with a newer release than the platform's. The VCK5000 platform
`xilinx_vck5000_gen4x8_qdma_2_202220_1` is a Vitis 2022.2 platform, whose AI
Engine compiler miscompiles `tests/apps/fft2d` and stalls on
`tests/apps/cannon`, and PL frame ports need Vitis HLS 2024.1 or newer; so
synthesize with 2024.1, then pack and link with 2022.2:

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
2024.1 writes for the PL frame ports of `tests/functional/frame-views`;
synthesize those with Vitis HLS 2025.2 instead.

## Running the xclbin

`tapa::invoke` on the `.xclbin` runs both halves through XRT, with the
unchanged host program. Before it starts the PL kernel, the runtime writes
each scalar argument an AI Engine task reads into that task's runtime
parameter and runs the graph for one iteration. Once the PL kernel is done,
it waits for the graph to finish. A graph with a detached task runs until the
PL kernel is done and is then stopped; the next `tapa::invoke` resets it, so
its tasks start again from the top. The reported kernel time is still the PL
kernel's, from start to done.

VCK190 uses XRT's native graph API. On VCK5000, FRT instead sends register
writes to `tapa_aie_pl_control` in the PL: runtime parameters, the iteration
count and core-enable before the PL kernel starts, then core-disable after it
completes. The graph does not run before that: `tapa link` packages it with its
start deferred to the controller. No APU control program or host `xrtGraphOpen`
call is used. Each write reaches only the tile it names. The graph assigns
each tile a unique five-bit packet ID for writes and another for replies.
The same ID may occur in both directions. `tapa pack` checks these assignments
in the compiled graph's reports and builds the controller's routing table.
Each kernel's stack and its iteration count stay on the kernel's tile.
FRT requires single-buffered RTPs and rejects a runtime parameter or
iteration count outside the kernels' tiles. Each tile address must fit in
the controller's 18-bit address field.

On VCK5000, the next `tapa::invoke` restarts a graph with a detached task
through the controller too, before the writes above: it resets the cores,
then the DMA channels and locks of the buffers behind its frame ports, so
each task starts again at its first frame whatever number of frames the
last invoke moved. Such a graph keeps the buffers of a frame port to the PL
in its kernel's tile. A frame port joined to another AI Engine task's shares
a buffer the compiler places, and `tapa pack` rejects the graph if that
buffer lies outside the kernels' tiles. An AI Engine tile performs a lock
operation when it is read, so the controller reads each lock and takes the
answers on `tapa_ctrl_ret`.
