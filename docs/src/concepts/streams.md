# Streams

A `tapa::stream<T, Depth>` is a bounded first-in, first-out channel
(FIFO) with one writer and one reader. Use it when a consumer needs the
producer's values in order. Use a [memory map](mmap.md) when the task
chooses an address for each access.

<a id="why-this-exists"></a>

## Choose a protocol

| If the reader needs… | Use… | Agree before writing the tasks |
|---|---|---|
| Exactly `n` values | [Blocking reads and writes](#blocking-read-and-write) | Both ends use the same count. |
| To make progress on several channels | [Non-blocking operations](#non-blocking-read-and-write) | Decide who retains a token when a write fails. |
| A variable-length transaction | [An end marker](#end-of-transaction-eot) | The producer sends one marker and the reader consumes it. |
| A whole block in arbitrary index order | [Frame ports](#frame-ports) | Both ends agree on the frame size. |

<a id="mental-model"></a>

## Declare the channel and its endpoints

An upper task owns the channel. Its children take **directional
references**. In this pair, the writer sends one integer and the reader
stores it in the first element of a memory buffer.

```cpp
void Producer(tapa::ostream<int>& out) {
  out.write(42);
}

void Consumer(tapa::istream<int>& in, tapa::mmap<int> result) {
  result[0] = in.read();
}

void Send(tapa::mmap<int> result) {
  tapa::stream<int, 16> data_q("data_q");
  tapa::task()
      .invoke(Producer, data_q)
      .invoke(Consumer, data_q, result);
}
```

Here `16` requests space for 16 elements. The default is two. A larger
FIFO can absorb a burst at the cost of additional FPGA resources. Hardware
may buffer extra words in prefetch or pipeline registers. Design the tasks
to make progress with the requested depth alone.

## Blocking read and write

```cpp
void Task(tapa::istream<int>& in, tapa::ostream<int>& out) {
  int data = in.read();   // blocks until data is available
  out.write(data);        // blocks until space is available
}
```

The same operations have operator forms. A read from an empty FIFO waits.
A write to a full FIFO waits.

```cpp
out << data;   // same as out.write(data)
in >> data;    // same as data = in.read()
```

## Non-blocking read and write

Non-blocking variants report whether they transferred a token. Always check
the result. A failed read consumes nothing. A failed write sends nothing.

```cpp
int next_value = 42;
if (out.try_write(next_value)) {
  // next_value was written; compute the next token.
}

int data;
if (in.try_read(data)) {
  // data was consumed; keep it until every later write succeeds.
}
```

If a consumer must forward data through a full output stream, retain the value
and retry the write before reading another input token.

## Readiness checks

`in.empty()` and `out.full()` report whether an operation would block.
Neither transfers a value. If you need the front value to make a routing
decision, use `peek`. This fragment forwards only when the output is ready.
It assumes an ordinary data stream without end markers.

```cpp
bool valid;
auto value = in.peek(valid);
if (valid && out.try_write(value)) {
  in.read(nullptr);
}
```

The successful write makes it safe to consume that input. The input
still holds the value on a failed write. `read(nullptr)` makes one
non-blocking attempt and returns a default value on an empty FIFO.
Use it only when you know data is available.

## End-of-Transaction (EoT)

The marker occupies a position in the FIFO. `try_eot(eot)` returns
whether it inspected a token. The output argument tells you which kind
of token it was. Inspecting one leaves it in place.

| Return | `eot` | Next action |
|---|---|---|
| `false` | Ignore | Try again later. |
| `true` | `false` | Consume the value with a read. |
| `true` | `true` | Consume the marker with `open()`. |

Never read an end marker as data. In this example the producer knows
the count. The consumer uses the marker and needs enough output space
for the transaction.

```cpp
// Producer
void Mmap2Stream(tapa::mmap<const float> mem, uint64_t n,
                 tapa::ostream<float>& stream) {
  for (uint64_t i = 0; i < n; ++i) {
    stream.write(mem[i]);
  }
  stream.close();  // send EoT token
}

// Consumer
void Stream2Mmap(tapa::istream<float>& stream, tapa::mmap<float> mem) {
  for (uint64_t i = 0;;) {
    bool eot;
    if (stream.try_eot(eot)) {
      if (eot) break;
      mem[i++] = stream.read(nullptr);
    }
  }
  stream.open();  // consume the EoT marker before the next transaction
}
```

### EoT loop helper macros

| Macro | When the body runs | When the loop ends |
|---|---|---|
| `TAPA_WHILE_NOT_EOT(stream)` | Data is available. | The next token is EoT. |
| `TAPA_WHILE_NEITHER_EOT(s1, s2)` | Both inputs have data. | Either reaches EoT. |
| `TAPA_WHILE_NONE_EOT(s1, s2, s3)` | All three inputs have data. | Any reaches EoT. |

The loop leaves markers in the FIFO. For unequal input lengths, plan how
to drain the other inputs when the first one finishes.

```cpp
void Consumer(tapa::istream<int>& in, tapa::ostream<int>& out) {
  TAPA_WHILE_NOT_EOT(in) {
    out.write(in.read(nullptr));
  }
  in.open();
  out.close();
}
```

```admonish tip
After observing EoT, the consumer calls `stream.open()` to consume the marker.
The same channel can carry another transaction after the marker is consumed.
```

## Stream arrays

Declare `tapa::streams<T, N, Depth>` for `N` channels of the same type.
The depth applies to each channel and defaults to two. A task can receive
an array through `tapa::istreams<T, N>&` or `tapa::ostreams<T, N>&`.

When a replicated task takes single endpoints, `invoke<tag, N>` distributes
lanes across instances. For example, this stage of the
[network switch](https://github.com/tuna/tapa/tree/main/tests/apps/network)
replicates a two-input, two-output switch.

```cpp
void InnerStage(int b, tapa::istreams<pkt_t, kN / 2>& in_q0,
                tapa::istreams<pkt_t, kN / 2>& in_q1,
                tapa::ostreams<pkt_t, kN>& out_q) {
  tapa::task().invoke<tapa::detach, kN / 2>(Switch2x2, b, in_q0, in_q1, out_q);
}
```

An invoke may also bind one element, such as `q[2]`, to a single stream port.
Hardware binds one fixed channel, so `tapa analyze` requires the index to be
an integer constant inside the array. An empty array supplies no channels.
An invocation with zero instances consumes none.

Each stream argument connects to a port of the enclosing task or to a channel
declared in that task. A global object with the same spelling has no such
endpoint. A local reference (`auto& ref = q`) shares the array's positions
for reads and writes. A directional reference such as
`tapa::istreams<int, 3>& in = q` shares the read position too.
A copy (`auto copy = q`) starts at the current positions and advances
independently. Constructing a stream or array handle from `std::move(q)`
also keeps both handles connected to the same queues.
Selecting a lane (`auto lane = q[2]`) leaves
both positions unchanged. Each channel still has one reader and one writer
across all aliases.

A new top-level `tapa::invoke` starts automatic selection at the first
lane again. Calling the top twice with the same array reuses the queues,
including any unread elements and EoT markers. A new software invocation
can wait for transfers on its stream arguments even after a kernel that
used those queues has finished.

## Frame ports

A transposition reads rows and writes columns. To index a block in any
order, give the leaf a `tapa::iframes<T, N>&` or `tapa::oframes<T, N>&`
port. `acquire()` returns a view of one frame. The following leaf
transposes each 32 × 32 matrix. The [FFT example](https://tapa.build/examples/#fft2d)
uses this kind of access.

```cpp
void Corner(tapa::iframes<float, 1024>& in, tapa::oframes<float, 1024>& out,
            int n) {
  for (int f = 0; f < n; ++f) {
    auto src = in.acquire();  // the next whole frame, read-only
    auto dst = out.acquire();  // an empty frame, write-only
    for (int r = 0; r < 32; ++r) {
      [[tapa::pipeline(1)]] for (int c = 0; c < 32; ++c) {
        dst[c * 32 + r] = src[r * 32 + c];
      }
    }
  }  // both released at the end of their scope, or earlier by release()
}
```

The other end of the stream may be a frame port or an ordinary `istream` /
`ostream`, which sees the frames' elements in order. The stream is still a
`tapa::stream<T, Depth>`, or a stream port the invoking upper task takes and
hands on, up to the stream's declaration or the kernel's own stream
argument. Both host simulation and the compiler bind a frame port to one
channel of a stream array. Pass `streams[i]` to select a channel or
`streams` to use the next one. Other channels can still carry ordinary
streams.

A leaf can take both ends of a feedback stream through separate input and
output ports. If it releases a frame and then reads those elements back,
call `tapa::fence()` between the release and the first read. This keeps
HLS from scheduling the read before the frame is available. See the
[fence reference](../reference/api.md#tapafence).

### How each target holds a frame

| Target | Where the view points |
|---|---|
| Programmable logic (PL) | One bank in a frame channel. The producer can fill one bank while the consumer accesses another. |
| AI Engine | A kernel buffer filled or drained by DMA. Two connected AI Engine frame ports use a direct buffer connection so neighboring kernels can share tile memory. |
| Software simulation | A local buffer. Input acquisition copies from the FIFO and output release copies back into it. The FIFO capacity is in addition to the frames held at the two ends. |

**PL storage.** The channel at the stream declaration contains
`max(2, Depth / N)` banks of `N` elements in one memory. The port accesses
the current bank in place. An intervening upper task forwards the frame
signals. At an AI Engine boundary a two-bank channel in the PL top moves
elements over the PLIO. An external stream argument gets a two-bank
channel there too.

**Placement.** When `tapa floorplan` separates the ends across slots,
each frame-port end gets a local channel with the same number of banks.
Elements travel over a pipelined stream. This costs extra banks and
delays the consumer by a frame. Ends in one slot share the channel.

**Tool version.** Vitis HLS 2024.1 or later provides the port-group
`hls::fence` needed to release a frame after its accesses. Earlier
releases cannot synthesize a task with a frame port.

### Frame lifetime

- Each end of the stream can hold one view at a time. Release the current
  frame before acquiring another through the same port or any alias.
  The opposite end can hold a view concurrently. In software simulation,
  reassigning a local port copy leaves its view with the original queue.
  Moving a view transfers responsibility for release. A view cannot be copied.
- Indexing an input view returns a value on every target. A saved value
  remains valid after release. Indexing an output view selects a write-only
  slot. Write to it before releasing the frame.
- A frame port's stream carries no end-of-transmission token; loop over a
  frame count.
- Frames on one port never overlap in time. In HLS the loop around an
  `acquire()` is not pipelined; pipeline the loops inside it.
- Both ends of a stream that move frames agree on `N`, and its depth holds
  at least one frame (`tapa analyze` checks both).
- A top task that is itself a leaf cannot take a frame port: nothing would
  hold its channel. Invoke the leaf from an upper top task.

### Frames from and to the host

XRT uses device memory for host-to-kernel frame transfers. On Vitis,
a top-level stream that reaches a frame port or a leaf's
`[[tapa::frame(N)]]` stream port uses a **ring of frame slots**.

1. The host supplies a `tapa::stream`, just as in software simulation.
2. The runtime moves each frame between the host stream and a free slot.
3. A kernel mover connects the slot to the frame channel. For a PL stream
   marked `[[tapa::frame(N)]]` the kernel side is an ordinary FIFO.
4. The kernel can finish only after its released output frames (or all
   written FIFO elements) have reached memory.

There are four slots by default. To change the count, annotate the top
parameter, for example `[[tapa::ring(8)]] tapa::istream<float>& rows`.

### Where the ring is used

- Every Vitis flow uses the ring, including xosim, Verilator cosimulation, hardware
  emulation and hardware. A stream argument that reaches neither stays an
  AXIS port, which only simulation can feed.
- An [AI Engine top on a VCK5000](../howto/aie.md#on-a-vck5000) gets
  the same rings in a PL kernel TAPA builds for it. Each lane of a stream
  array gets its own ring. A `[[tapa::ring(S)]]` on the array gives every
  lane `S` slots. During hybrid cosimulation, each software-side PLIO
  uses a separate queue with the simulation depth of its host lane,
  including lanes supplied through a directional view or slice.

### Package and runtime details

- In `kernel.xml` the argument is a memory argument (its own `m_axi` port,
  placed by connectivity like any other), followed after every argument
  of the top by three registers per ring: the host's and the kernel's frame
  counts, and the ring's shape. The three names use the ring's
  final [memory base](mmap.md#mmap-arrays). When another argument, including
  a memory lane or an AI Engine PLIO, already uses a name such as
  `rows_host_frames`, TAPA appends `_tapa` to the register name until it
  is free. XRT and cosimulation use those final registers and
  reject host scalar bindings to them. The original argument remains
  visible to the host. The runtime owns the ring buffer and rejects a host
  mmap binding at that argument index.
  Cosimulation shares one memory segment per argument name. If another
  mmap index in `kernel.xml` names the same segment, the runtime rejects
  a host mmap binding there too.
- Vitis records a ring's type as `tapa::stream<T>` in the XO and XCLBIN.
  Ordinary memory keeps its pointer type, so an ordinary memory `q` and
  user arguments named `q_host_frames`, `q_kernel_frames` and `q_ring_shape`
  all stay visible to XRT. Rebuild frame-stream designs and host programs
  together when updating TAPA.

### Capacity and cost

- Each frame needs a DMA transfer and several register accesses. A larger
  frame or more slots can amortize that cost. In hardware emulation each
  of them waits behind XRT's own polling of the running kernel, so a few
  frames there take minutes, at times over an hour.
- The host reads the kernel's registers during the run, so XRT opens the
  kernel for exclusive access: one process at a time.
- An input frame the kernel has not taken when an invoke ends carries into
  the next invoke on XRT, as in a stream; cosimulation starts each invoke
  afresh, so there it is dropped.
- `[[tapa::ring(S)]]` belongs on such a stream parameter of the top only;
  anywhere else it is an error. `S` must be a power of two from 1 through
  2³⁰. The shape register reserves one bit for direction and 31 bits for
  the slot count. A power of two keeps the host and kernel in step when
  their 32-bit frame counts wrap. Each element occupies a power of two
  from 1 through 64 bytes. The entire ring must fit in a host mapping.

## Rules

- Always pass TAPA task stream ports by reference: `istream<T>&`,
  `ostream<T>&`, `iframes<T, N>&`, `oframes<T, N>&`. Passing one by value is
  rejected.
- A TAPA task port uses `istream<T>&` or `ostream<T>&`, not `stream<T>`.
  `stream` declares a channel; an upper-level task declares inter-task channels
  in its body. A top-level kernel likewise exposes external stream ports as
  `istream`/`ostream`.
- Each stream instance must have exactly one reader and exactly one writer.
- Software simulation enforces `Depth` for `tapa::stream<T, Depth>`. An
  optional third template argument overrides the simulation depth.
  `tapa::hls::stream<T, Depth>` uses an effectively infinite simulation
  depth and requests `Depth` in hardware.
- Software simulation copies the elements of a `tapa::stream` byte for byte,
  so `T` must be trivially destructible, as every synthesizable type is: a
  `std::string`, `std::vector` or smart pointer is a compile error. Only
  `tapa::hls::stream` takes any type.
- Stream depth affects FPGA resource usage. Start with the default depth of
  2 and increase it only when a measured burst or rate mismatch requires
  more storage. Check the synthesis resource report after changing it. A
  stream holds at least one element: `tapa analyze` rejects a depth of 0.

## Common mistakes

| Symptom | Check |
|---|---|
| A diagnostic says the parameter declares a channel | Put `tapa::stream<T>` inside the upper task. Give the writer `tapa::ostream<T>&` and the reader `tapa::istream<T>&`. |
| A value disappears under load | Advance the producer only on a successful `try_write`. Preserve any value already read. |
| A consumer reads a closed channel | Inspect EoT before a data read and consume exactly one marker with `open()`. |
| A run hangs only with finite queues | Check the handshake order and peak occupancy. An unbounded compatibility stream can hide a circular wait. |

## See also

- [Task hierarchy](tasks.md)
- [Diagnose blocked readers and writers](../troubleshoot/deadlocks-and-hangs.md)
- [Stream API](../reference/api.md#streams)
- [Memory maps](mmap.md)
