# C++ API

Include `<tapa.h>` in the host and kernel. For a complete program, start
with the [two-task copy example](cheatsheet.md). The declarations below
show the public calling forms. Use the type names in namespace `tapa`.

| At this boundary | Use | Pass as |
|---|---|---|
| Host to kernel | [`tapa::invoke`](#tapainvoke) | Function, executable path, top arguments |
| Parent to child | [`tapa::task`](#tapatask) | One `.invoke` per call or group of replicas |
| Task to task | [Streams and frames](#streams) | Directional lvalue references |
| Task to memory | [`mmap`, `mmaps` or `hmap`](#memory-mmap) | Value |
| Task to asynchronous memory | [`async_mmap`](#async_mmap-channels) | Lvalue reference |
| Host buffer to top memory | [Directional wrapper](#directional-mmap-wrappers-host-side-only) | Buffer with transfer direction |

For numeric types, AXI packets and timing helpers see [utilities](#utilities).
For synthesis directives see [C++ attributes](#synthesis-pragmas-c-attributes).

## Task invocation

### `tapa::invoke`

Call the top-level task from the host. Pass the function name itself as
`f`. The result is the kernel time in nanoseconds. In software simulation
it measures elapsed wall time for the run.

```cpp
template <typename Func, typename... Args>
int64_t invoke(Func&& f, const std::string& bitstream, Args&&... args);
```

A [`tapa::seq`](#tapaseq) can supply successive scalar arguments.
Passing `std::move(next)` more than once consumes one position per argument
from left to right on every backend.

Wrap each memory argument with the appropriate direction. For a stream
argument pass a `tapa::stream`. XRT supports a top stream that reaches
a [frame port](../concepts/streams.md#frames-from-and-to-the-host).
VRT has no top-stream interface. The path selects the backend.

| `bitstream` | Backend |
|-------------|---------|
| empty | Software simulation |
| `.xo` or `.zip` | Fast cosimulation of the package's RTL |
| `.xclbin` | XRT runs an `hw_emu` build in Vitis hardware emulation and a hardware build on the board |
| `.vbin` | An Alveo V80 through VRT, or SLASH simulation for a vbin linked with `--sim` |
| a package directory from `tapa compile --aie-sim` | The AI Engine simulator, PL tasks in software |

Any other path is an error.

For hybrid cosimulation and AI Engine simulation, call `tapa::invoke`
outside any active `tapa::task` scope. The call owns the scheduler and
waits for the joined software tasks and the simulator before returning.

### `tapa::task`

In an upper task, construct one `tapa::task` and chain its `.invoke()`
calls. Children run concurrently. In [software simulation](../howto/software-simulation.md),
the outermost host `tapa::task` waits for all joined descendants when
it goes out of scope. The declarations show the three main forms.

```cpp
struct task {
  // Invoke func with the given arguments using the default join mode.
  template <typename Func, typename... Args>
  task& invoke(Func&& func, Args&&... args);

  // Invoke func with an explicit mode (tapa::join or tapa::detach).
  template <auto mode, typename Func, typename... Args>
  task& invoke(Func&& func, Args&&... args);

  // Invoke func N times with the given mode.
  template <auto mode, int N, typename Func, typename... Args>
  task& invoke(Func&& func, Args&&... args);
};
```

A `tapa::task` cannot be copied or moved. Chain calls on the same object.
For synthesis, pass the task function itself as `func`. Declaring a task
`noexcept` leaves its ports and scheduling unchanged.

Each form also takes an optional UTF-8 instance name right after `func`,
as in `.invoke(Worker, "worker", args...)`. A literal or a constant character
array names the instance in the generated RTL and the floorplan in place
of the task name and index. With a repeat count `N`, instance `i` is named
`<name>_<i>`. See [task naming rules](../concepts/tasks.md) for empty and
unavailable names.

A zero or negative repeat count creates no instances. The task definition
remains in the graph, and the call must still name a task and supply its
arguments. It consumes no channels and propagates no frame or target
requirements.

#### Invocation modes

| Mode | Parent completion | Typical use |
|---|---|---|
| `tapa::join` (default) | Waits for the child | Finite work that must complete before the parent returns |
| `tapa::detach` | Can finish while the child runs | A continuous service such as a packet switch |

A detached task has target-specific [lifetime across calls](../concepts/tasks.md#lifetime-across-calls).
Use a joined task to observe any result that the parent needs.

This upper task connects two leaves with one FIFO. It assumes
`LoadData` and `StoreData` each transfer `n` elements.

```cpp
void Top(tapa::mmap<const float> src, tapa::mmap<float> dst, int n) {
  tapa::stream<float> q("q");
  tapa::task()
      .invoke(LoadData, src, n, q)
      .invoke(StoreData, q, dst, n);
}
```

### `tapa::seq`

Each fresh `tapa::seq{}` supplies the indices 0 through N−1 to the N
replicas of an `.invoke()` call. Use these indices to distribute work
across task instances.

```cpp
tapa::streams<float, 4> channels;
tapa::task()
    .invoke(Produce, channels)
    .invoke<tapa::join, 4>(Worker, channels, tapa::seq{});
// Worker 0 reads channels[0], worker 1 reads channels[1], and so on.
```

To continue a sequence across arguments or calls, declare an automatic
local `tapa::seq next;` and pass `std::move(next)` at each use. References
to `next` share its position. When choosing a reference with `?:`, use a
compile-time condition so synthesis can identify the selected sequence.
Each replica takes its arguments from left to right, so passing the same
sequence twice yields pairs (0, 1), (2, 3), and so on. A nonpositive
repeat count consumes no positions.

In C++17, `tapa::seq{5}` starts at 5. Pass the sequence as an rvalue
without `const` or `volatile`. For calls with replicas, `tapa analyze`
rejects a counter it cannot identify or a start it cannot evaluate at
compile time. The position must fit in an `int` after each increment,
even when the child port is narrower.

If several translation units define the same upper task, `tapa analyze`
checks each emitted sequence value after conversion to the child port
type. A disagreement reports the port and replica.

### `tapa::executable`

Wraps a kernel path for the host-only `tapa::task().invoke()` overload. An
empty path selects software simulation. A nonempty `.xo` or `.zip` starts
fast cosimulation. An `.xclbin` requests XRT execution. Parallel RTL
emulation uses XO or ZIP archives because the XRT path does not accept the
external stream ports used to connect those kernel instances.
Construct `tapa::executable` directly after the callable in a plain
`.invoke(...)` call. This overload takes no instance name, mode or replica
count. The executable cannot be copied or moved.

For a hybrid design, the same task chain also schedules the software
tasks and stream transfers in the compiler's host plan. TAPA selects
stream lanes, memory views and `tapa::seq` values once in argument
order. The device and software tasks use the same selection. Keep the
storage backing each memory argument alive until the work completes.

An override selects a child's executable when its parent runs in
software. While TAPA records an enclosing hybrid package, the package's
plan already assigns each child to a fabric. Those calls keep their
place in the plan and start no extra executable.

```cpp
class executable {
 public:
  explicit executable(std::string path);
};
```

Place the executable immediately after the task function.

```cpp
tapa::task().invoke(MyKernel, tapa::executable("my_kernel.xo"), arg1, arg2);
```

### Boolean scalar ports

A `bool` or an enum with underlying type `bool` uses one control bit as a
scalar task argument. The host and AI Engine runtime parameters still
carry each value in one byte.

```admonish warning
Custom RTL templates use one-bit inputs for these scalars. If your
replacement uses an older eight-bit port, rerun `tapa compile` to
regenerate the templates and update the port to match. For a recognized
`.v` replacement, `tapa pack --custom-rtl` warns about the width mismatch
and continues. Verilog zero-extends a generated unsigned one-bit signal
connected to the old eight-bit input.
```

## Streams

Use a fixed-depth FIFO between a producer and consumer. A blocking
operation waits for data or space. For the non-blocking forms, check
the success result before advancing a counter. Start with the
[stream guide](../concepts/streams.md) for protocol examples. The
[AI Engine](../howto/aie.md#what-an-ai-engine-task-may-use) has a
different set of supported operations.

### Payload layout

| Element | Internal FIFO | Host transport | Vitis top-level AXI4-Stream |
|---|---|---|---|
| Numeric scalar of `W` bits | `W + 1` bits | `ceil(W / 8)` bytes plus one marker byte | `8 * ceil(W / 8)` TDATA bits, TLAST carries EoT |
| `vec_t<i<17>, 3>` | 52 bits | 7 payload bytes plus one marker byte | 56 TDATA bits |
| `vec_t<bool, 3>` | 25 bits | 3 payload bytes plus one marker byte | 24 TDATA bits |

For direct elements of type `tapa::u`, `tapa::i`, `tapa::fixed`, `tapa::ufixed`,
their vendor equivalents or a native `_BitInt(W)`, the payload is the declared
`W` bits. Internal FIFO wires carry these bits plus one EoT bit. The host
transports `ceil(W / 8)` payload bytes followed by one EoT byte. Vitis
top-level AXI4-Stream ports carry `8 * ceil(W / 8)` TDATA bits, with zero
padding above the payload and EoT on TLAST. The unsigned QDMA envelope
preserves the raw bit pattern, including the sign and any fractional bits.
All TKEEP bytes are valid.

A `tapa::vec_t` stream with these integer or fixed-point lanes places
lane 0 at bit 0 and each subsequent lane immediately above it. Nested
vectors follow the same order without padding, even when the inner
vectors or individual lanes are `const`. For example,
`vec_t<i<17>, 3>` has 51 payload bits. Its host queue slot holds seven
payload bytes followed by the EoT byte. Its FIFO wire is 52 bits wide.

For `ap_int<W>`, the host restores the sign extension used by vendor
arithmetic when unpacking stream elements and vector lanes or forwarding
equal-width integer arguments between tasks. This also applies to
`const` lanes and rows.

Rebuild the host and device together when the wire format changes.
For example, `vec_t<const vec_t<u<4>, 4>, 2>` carries 32 payload bits
on a stream but occupies eight bytes in memory.

A `bool` or an enum with underlying type `bool` occupies a byte in an
mmap, stream or frame, including each lane of a nested `tapa::vec_t`
with or without `const` rows or lanes. For example, `vec_t<bool, 3>`
has a 24-bit payload on a frame bank and a 25-bit FIFO wire including
EoT. The frontend can size a stream or frame from the lane type even
when the task only refers to the vector through its port and never
instantiates the vector itself.

On the host and in HLS, read a vector with `const` lanes or rows using
a form that returns the value, such as `read()`, `read(success)` or
`peek(success)`. A frame can also transfer the whole vector. Operations
that assign to a destination, such as `try_read(value)` and `operator>>`,
require an assignable element.

Host queues keep values aligned for their C++ type. The stream transport
writes the payload and the EoT byte consecutively, without any trailing
padding from the host token.

#### Records and padding

Host streams use a record's C++ storage layout, including padding, even
if the record overloads unary `&`. Check field positions and payload width.
For example, a `uint8_t` followed by a `uint32_t` can occupy 64 bits on
the host, with the second field at bit 32. Vitis HLS can pack the same
fields into 40 FIFO bits with the second at bit 8.
TAPA does not translate these layouts. To specify a portable wire format,
pack the two values into a `tapa::u<40>` explicitly at both ends.

### `tapa::stream<T, Depth>`

Owner type for a point-to-point FIFO. Declare inter-task channels inside an
upper-level task and pass directional views to children as `istream<T>&`
(read end) or `ostream<T>&` (write end). The default depth is 2. `T` must be
trivially destructible because software simulation copies elements byte
for byte. The compatibility alias `tapa::hls::stream` takes any type.

The argument and port must have the same element type, including its
qualifiers. A type alias works. Two different types with the same width
can still carry different values. An input view supplies only readers,
and an output view supplies only writers. A frame port can take the
corresponding element stream.

On the host and during analysis, `stream::depth` and `streams::depth`
give the requested FIFO depth. Simulation can use a different depth.
`streams::length`, `istreams::length` and `ostreams::length` give the
channel count. These `uint64_t` constants are available in upper-level
tasks. HLS and AI Engine kernels do not expose them.

A reference such as `tapa::stream<int>& alias{q}` names the same FIFO as
`q`. A reference to an array of streams also shares its position when
successive calls take one lane each.

In host code, upper tasks and AI Engine kernels, a local copy of an
ordinary element stream handle also shares the FIFO. After
`auto copy = q`, all uses of `q` and `copy` together must still have one
writer and one reader. In a PL leaf, HLS stream objects cannot be copied.
Use a reference such as `auto& alias = q` or `auto&& lane = qs[0]`.

Construct channels directly in the upper task. `tapa analyze` must be
able to trace each stream argument to a channel or parent port. A
compile-time choice such as `true ? q : r` names `q` in an argument or
an initializer. A runtime choice or a helper returning a stream handle
cannot supply a child argument.

```cpp
template <typename T, uint64_t Depth = 2, uint64_t SimulationDepth = Depth>
class stream;
```

### `tapa::istream<T>`

Declare a reader as `tapa::istream<T>&`. **Consumes** means that a
successful operation removes the head token.

| Method | Blocking | Consumes | Description |
|--------|----------|-------------|-------------|
| `read()` | yes | yes | Blocks until an element is available, then returns it. |
| `read(bool& ok)` | no | yes | Return data and set `ok`, or return `T()` with `ok == false` if empty. |
| `read(nullptr)` | no | yes | Discard the success flag. Returns `T()` if empty. Use only after establishing that the next token is data. |
| `read(U* dst, int n)` | yes | yes | Transfer `n` values of type `U` into `dst`. See [bulk transfers](#bulk-transfers). |
| `try_read(T& val)` | no | yes | Set `val` and return true on success. |
| `operator>>(T& val)` | yes | yes | Assign `val = read()` and return the stream for chaining. |
| `peek(bool& ok)` | no | no | Return the next data element or `T()`. `ok` reports availability. |
| `peek(nullptr)` | no | no | Discard the success flag. Returns `T()` if empty. |
| `peek(bool& ok, bool& is_eot)` | no | no | Inspect the value and both status flags, including a possible marker. |
| `try_peek(T& val)` | no | no | Copy the next data value to `val` and return true on success. |
| `empty()` | no | no | True when there is no token. |
| `try_eot(bool& is_eot)` | no | no | Return availability. If a head token exists, set `is_eot` to its marker bit. |
| `eot(bool& ok)` | no | no | Return the marker bit. `ok` reports availability. |
| `open()` | yes | yes | Wait for a token, then consume it. The token must be EoT. |
| `try_open()` | no | yes | Return false if empty. Otherwise consume the token, which must be EoT. |

The `read` and `peek` overloads returning `T` construct the result from
the token on success and return `T()` on a non-blocking miss.
`try_read` and `try_peek` assign to the destination on success.
A failed `try_read`, `try_peek` or `try_eot` leaves its output unchanged.

```admonish warning
Use `read()`, `read(bool&)`, `read(nullptr)`, `try_read()`, `try_peek()`,
`peek(bool&)` and `peek(nullptr)` only on data elements. Calling one on an
EoT marker is fatal in software simulation. Other targets may miss that
misuse. Check `try_eot()` first or use a `TAPA_WHILE_*_EOT` macro. Use
`peek(bool&, bool&)` to inspect both the value and the EoT flag.
```

### `tapa::ostream<T>`

Declare a writer as `tapa::ostream<T>&`. **Enqueues** means that a
successful operation adds data or a marker.

| Method | Blocking | Enqueues | Description |
|--------|----------|-------------|-------------|
| `write(const T& val)` | yes | yes | Blocks until space is available, then writes `val`. |
| `write(const U* src, int n)` | yes | yes | Transfer `n` values of type `U` from `src`. See [bulk transfers](#bulk-transfers). |
| `try_write(const T& val)` | no | yes | Return true if the write succeeds. |
| `operator<<(const T& val)` | yes | yes | Call `write(val)` and return the stream for chaining. |
| `full()` | no | no | Returns true if the stream is full. |
| `close()` | yes | yes | Wait for space and send an end-of-transaction marker. |
| `try_close()` | no | yes | Return true if the EoT marker was written. |

### Bulk transfers

`read(dst, n)` and `write(src, n)` count **buffer values of type `U`**.
Their byte layout must line up with whole stream elements of type `T`.
One of `sizeof(T)` and `sizeof(U)` must divide the other.
The stream element and the source buffer of a write can contain vectors
with `const` lanes or rows. A read needs a writable buffer.

- A wider `U` spans `sizeof(U) / sizeof(T)` stream elements per value.
- A narrower `U` uses `sizeof(T) / sizeof(U)` values per element. Make
  `n` a multiple of that ratio. Software rejects partial elements
  before starting the transfer.
- An array value, such as a row in a two-dimensional buffer, follows the
  same rule. Pass `read(rows, n)` even if an element spans rows. HLS can
  treat a pointer to the first element as covering only the first row.

Independent bulk transfers run concurrently in HLS. An AI Engine
`[[tapa::frame(N)]]` port allows a value to cross a frame boundary.
Aligned runs copy directly from tile memory.

### `tapa::streams<T, N, Depth>`

Declare `N` independent channels with depth `Depth` each in an upper
task. [Select a constant lane or distribute lanes](../concepts/streams.md#stream-arrays)
among replicas. Each lane still has one producer and one consumer.

In host code and during analysis, indexing preserves both depths. For
example, a lane of `tapa::streams<int, 3, 2, 8>` has type
`tapa::stream<int, 2, 8>`. Its requested FIFO depth is two and its software
simulation depth is eight.

### `tapa::istreams<T, N>` / `tapa::ostreams<T, N>`

Take an array of `N` directional views by reference.

Pass an array for an array parameter, even if it has just one lane.
The host starts each `tapa::invoke` with a private view at the first lane.
A top task can take that view by const reference and select a fixed lane
such as `q[0]`. Automatic lane selection for a child task advances the
cursor and requires a mutable view. A child taking a const reference
binds the complete view of the declared length and leaves its position
unchanged, including with a `tapa::executable` override.

For ordinary Vitis top-level AXI4-Stream ports, the host binds the
channels in increasing index order. Each lane has its own interface,
including `q_0` for a one-channel array `q`. If a parameter already uses
that name, TAPA appends `_tapa` until the lane has a distinct name.
Empty arrays have no channels. See [frame ports](../concepts/streams.md#frame-ports)
for streams that use memory rings.

Copying or moving an array view keeps both handles connected to the same
channels. Each starts at the current position and advances independently.
A temporary such as `View{q}` takes its position before the call binds any
ports and retains it across replicas.
For example, if `Pair` takes two single input streams, `invoke(Pair, q, q)`
uses consecutive lanes. `invoke(Pair, q, View{q})` tries to read the same
lane twice and fails analysis.

### `tapa::iframes<T, N>` / `tapa::oframes<T, N>`

A leaf can acquire a whole frame of `N` elements, then read or write
its slots in any order. Pass the frame port by reference. The parent
supplies a local `tapa::stream<T, Depth>` or forwards a stream argument.
See [frame ports](../concepts/streams.md#frame-ports).

| Member | Description |
|--------|-------------|
| `acquire()` | Blocks until a whole frame has arrived (`iframes`) or a frame is free to fill (`oframes`), and returns a view of it. A port holds one view at a time. |
| `view[i]` | Element `i`, `0 <= i < N`: an `iframes` view returns `T` by value. An `oframes` view returns a write-only slot for `view[i] = x`. Write before releasing the frame. A slot of an output frame the task does not write holds an unspecified value. |
| `view.release()` | Frees an input frame or publishes an output frame. Scope exit also releases the frame. In a detached producer, call `view.release()` explicitly so [software simulation](../howto/software-simulation.md) can cancel a blocked write. |

A chained write such as `view[0] = view[1] = x` assigns `x` to both slots.
Output slots are write-only, so `view[0] = view[1]` is a compile error.

```admonish note
All stream types (`istream`, `ostream`, `istreams`, `ostreams`, `iframes`, `oframes`) must be passed **by reference** in task signatures. Passing by value is a compile error.
```

### `tapa::fence()`

Keep every later port access behind every earlier one. Without a fence,
HLS may issue a read on one port alongside or ahead of a write to another
when the operations have no data dependency. An AI Engine compiler can
also move a read above a write in a previous loop. A ring that needs its
own earlier write to unblock that read can deadlock in hardware.

| Target | Meaning of `tapa::fence()` |
|---|---|
| HLS | Clock boundary (`ap_wait()`) for port accesses. Arithmetic can cross. In a pipelined loop it adds a stage while preserving the initiation interval. |
| AI Engine | Scheduling barrier that instructions cannot cross. |
| Software | No operation. The task already executes in program order. |

A frame view orders its own accesses. In HLS, release waits for all
earlier accesses to that frame. See [examples of blocking memory accesses](../concepts/async-mmap.md#blocking-operations-and-fences).

## Memory (mmap)

### `tapa::mmap<T>`

A pointer-like handle for synchronous bulk memory access. Backed by a contiguous host allocation. In a task signature, `tapa::mmap<T>` is passed **by value**.

```cpp
template <typename T>
class mmap {
 public:
  explicit mmap(T* ptr);
  mmap(T* ptr, uint64_t size);
  template <typename Container>
  explicit mmap(Container& container);  // accepts std::vector etc.

  T* data() const;
  uint64_t size() const;

  template <uint64_t N>
  mmap<vec_t<T, N>> vectorized() const;  // reinterpret as wider element type

  template <typename U>
  mmap<U> reinterpret() const;  // reinterpret element type
};
```

The size counts elements. `vectorized<N>()` groups each `N` elements into
one vector and keeps the element qualifiers on the vector. For example,
`mmap<const int>` becomes `mmap<const vec_t<int, N>>`. An explicit
`reinterpret<U>()` must also preserve `const` and `volatile`.

Reinterpreting the view, binding a device buffer,
and allocating with `tapa::aligned_allocator` throw `std::bad_array_new_length`
if the byte count exceeds `size_t`. For `reinterpret<U>()`, the larger element
size must be a multiple of the smaller one. The view must contain a whole
number of `U` elements and its address must satisfy `alignof(U)`.

This is the host's class. In HLS a task's `tapa::mmap<T>` parameter is a
plain `T*`, so task code uses only subscripts (`mem[i]`) and pointer
arithmetic on it. A `const tapa::mmap<T>` fixes the address, like `T* const`.
The elements remain writable unless `T` is const.

Pass non-volatile `mmap`, `mmaps` and `hmap` handles to `task::invoke`.
Ordinary calls between tasks can use `volatile` elements. Host buffer
binding through `tapa::invoke` or `tapa::executable` requires non-volatile
elements, even when an empty path selects software simulation.

A `tapa::mmap<const T>` parameter takes a `tapa::mmap<T>`,
an `mmaps<T, N>` region or a host's writable wrapper, as `T*` converts to
`const T*`. This conversion also works when a task calls a read-only C++
helper with a writable memory handle. The element types must otherwise
match. Analysis rejects dropping `const` or substituting another type,
even one with the same width.

### `tapa::async_mmap<T>`

The kernel issues read and write requests and
collects responses through five FIFO channels. These channels are the only
way to access memory through this handle. It exposes no pointer, size or
synchronous view. Task signatures take it **by reference**, usually
as `tapa::async_mmap<T>&`. A `const` reference can bind only to existing
channels. Each element fills one AXI memory beat. The width of `T`
must be a power of two from 8 to 1024 bits on the PL or 32 to 1024 bits
on the AI Engine. `tapa analyze` rejects other widths.
See [element sizing](../concepts/async-mmap.md#rules) for examples.

See [async_mmap channels](#async_mmap-channels) below for channel details.

### `tapa::mmaps<T, N>`

Array of `N` `tapa::mmap<T>` regions. Passed by value as a single argument
and unpacked by the framework one region per child invocation. Only an upper
task takes one. `tapa synth` rejects a leaf task's `mmaps` parameter.

For an array `mem`, `sizeof(mem)` in a child task argument measures the
handle, including its list of regions and its position in the list. Use
`mem[i].size()` in host code to get the element count of region `i`.

Copying an array preserves its current position. This includes capturing
it by value in a lambda and copying a tagged host array into its untagged
`mmaps<T, N>` base. The copy then advances independently.

An upper task may hand its whole array to another upper task's
`mmaps<T, N>` parameter of the same type, which hands its regions out
afresh from the first. `tapa analyze` rejects any other array. A top-level
`tapa::invoke` also starts at the first region, leaving the caller's position
unchanged.

```cpp
template <typename T, uint64_t N>
class mmaps;
```

`slice<Offset, Count>()` returns a `mmaps<T, Count>` view of consecutive
regions. The range may end at `N`. Each region retains its buffer address and
element count, so writes through the slice update the original buffer.
A const array supports indexing and slicing on the host. Passing the next
region to a child requires a mutable array.

### `tapa::hmap<T, chan_count, chan_size>`

Pass a single contiguous buffer by value to an upper task. It holds
`chan_count * chan_size` elements. Element `k` belongs to channel
`k / chan_size`, but the child's `mmap<T>` can index the entire buffer
starting at zero.

An upper task can forward the same `hmap` type to another upper task or
bind it to `mmap<T>` ports. Analysis rejects a mismatched `hmap`.
Synthesis rejects a leaf task that takes `hmap` directly.

```cpp
template <typename T, int chan_count, int64_t chan_size>
class hmap : public mmap<T> {
 public:
  hmap(const mmap<T>& mem);  // mem.size() must be chan_count * chan_size
};
```

The host passes the whole buffer in a directional wrapper, as for
`tapa::mmap<T>`, and `tapa::invoke` hands the kernel one buffer argument per
channel. It checks the size first, in software simulation and with a
bitstream alike (`hmap<T, 2, 1024> must have size = 2048, got ...`). The
kernel has one M-AXI port per channel, `<name>_0` to
`<name>_<chan_count - 1>`, behind a crossbar that every task taking the hmap
shares, an upper task through one M-AXI port per channel of its own.
For example, if `a` and `a_0` each have two channels, the ports in argument
order are `a_0`, `a_1`, `a_0_0` and `a_0_1`. The next argument keeps the
same index in `kernel.xml` and the AI Engine graph.

For Vitis and SLASH, `tapa pack` checks that every numbered master appears
in the top RTL. For a single-channel `hmap` named `a`, custom RTL may use
`m_axi_a` if `m_axi_a_0` is absent. When both appear, `m_axi_a_0` wins.

#### Channel size limits

Both dimensions must be positive. The host and `tapa analyze` reject a
`chan_size` of 2^32 or more, and `tapa synth` requires `chan_size * sizeof(T)`
to be a power of two of at least 4096 bytes, the smallest channel the crossbar
decodes. Widening an AXI port to transfer several elements per beat leaves
these channel boundaries unchanged. `tapa floorplan` rejects a child
connection through an hmap. An AI Engine task cannot take one.
`tests/apps/gemv` spreads its matrix over two channels this way.

### Directional mmap wrappers (host-side only)

Specify transfer direction at the top-level `tapa::invoke()` call. In the
kernel signature use `tapa::mmap<T>`, `tapa::mmaps<T, N>` or
`tapa::hmap<T, chan_count, chan_size>`.

Wrappers may be temporary expressions or named mutable or const variables.
Each form passes the same buffer addresses, element counts, and direction hints.
The `write_only` and `read_write` wrappers need writable elements for
readback. A `const` wrapper around writable elements is fine.

| Wrapper | Direction |
|---------|-----------|
| `tapa::read_only_mmap<T>` | Host writes, kernel reads |
| `tapa::write_only_mmap<T>` | Kernel writes, host reads |
| `tapa::read_write_mmap<T>` | Both read and write |
| `tapa::placeholder_mmap<T>` | Unused buffer with no host/device transfer |
| `tapa::placeholder_mmaps<T, N>` | Array variant of `placeholder_mmap` |
| `tapa::read_only_mmaps<T, N>` | Array variant of `read_only_mmap` |
| `tapa::write_only_mmaps<T, N>` | Array variant of `write_only_mmap` |
| `tapa::read_write_mmaps<T, N>` | Array variant of `read_write_mmap` |

### `tapa::aligned_allocator<T>`

STL-compatible allocator that aligns host buffers to both the page size
and `alignof(T)`, even when an element needs stricter alignment than a
page. See [Aligned allocator](../concepts/mmap.md#aligned-allocator)
for when XRT can use the buffer directly.

```cpp
std::vector<float, tapa::aligned_allocator<float>> buf(n);
tapa::invoke(MyKernel, bitstream, tapa::read_only_mmap<float>(buf), n);
```

## async_mmap channels

Use the five channels of `tapa::async_mmap<T>` to count requests, data
and completions independently. Offsets and lengths count elements. On PL
the `try_` forms let a loop make progress on whichever channel is
ready. [AI Engine operations](../howto/aie.md#memory) block.

| Channel | Type | Direction | Description |
|---|---|---|---|
| `read_addr` | Request | Kernel → memory | Request one element by index or `n` consecutive elements with `tapa::burst{offset, n}`. |
| `read_data` | `istream<T>` | Memory → kernel | Receive previously requested data. |
| `write_addr` | Request | Kernel → memory | Issue an index or burst for a write. |
| `write_data` | `ostream<T>` | Kernel → memory | Send values in request order. |
| `write_resp` | `istream<uint8_t>` | Memory → kernel | Add `response + 1` elements to the completion count. A value of 0 acknowledges one element and 255 acknowledges 256. |

Both request ports support `full()`, `try_write` and `write`.
`tapa::burst` contains two `int64_t` fields, `offset` and `n`.
A burst contains fewer than 2³² elements.

```admonish warning
[Drain write responses](../concepts/async-mmap.md#writes-must-drain-write_resp)
as you issue writes in PL. A full response queue can stall the kernel.
A request may take multiple responses, and a response can cover multiple
requests. Count elements to detect completion.
```

### Overlap read requests and data

Here `i_req` counts accepted addresses and `i_resp` counts values
forwarded to the next task. Continue until all `n` values arrive.

```cpp
void Reader(tapa::async_mmap<float>& mem, tapa::ostream<float>& out, int n) {
  [[tapa::pipeline(1)]] for (int i_req = 0, i_resp = 0; i_resp < n;) {
    if (i_req < n && mem.read_addr.try_write(i_req)) {
      ++i_req;
    }
    float val;
    if (mem.read_data.try_read(val)) {
      out.write(val);
      ++i_resp;
    }
  }
}
```

## Utilities

Choose the representation and operation for your interface.

| You need | API |
|---|---|
| Multiple lanes in one value | `tapa::vec_t<T, N>` |
| Exact integer width | `tapa::u<W>`, `tapa::i<W>` |
| Integer and fractional bits | `tapa::fixed`, `tapa::ufixed` |
| AXI4-Stream data and sideband signals | `tapa::axis` |
| A PL timing boundary or a register | `tapa::wait`, `tapa::reg` |
| Logical bit width | `tapa::widthof` |

### `tapa::vec_t<T, N>`

An N-element SIMD vector of type `T`. Supports element access via
`operator[]`, element-wise arithmetic, and reductions (`sum`, `product`).
[Streams](#streams) pack integer and fixed-point lanes at their declared
widths. In host memory and `mmap` buffers each lane retains its C++ object
layout, including any padding. Direct lane access such as `mem[i][k]`
preserves this layout. For example, four `tapa::i<17>` lanes start at
bits 0, 32, 64 and 96 in memory and at bits 0, 17, 34 and 51 on a stream.

```cpp
template <typename T, int N>
struct vec_t {
  static constexpr int length = N;
  static constexpr int width = widthof<T>() * N;  // total bit width

  T& operator[](int pos);
  const T& operator[](int pos) const;
};
```

On the [AI Engine](../howto/aie.md#vector-lanes), a native vector's
mutable subscript returns a lane proxy. Assign to it directly or use
`get(i)` to capture a scalar before changing the vector. Unsigned lanes
keep their unsigned values for scalar access and for `tapa::min` and
`tapa::max`. For signed and unsigned integer lanes, addition, subtraction,
negation and multiplication wrap to the lane width on every target. The
same rule applies to `sum(v)` and `product(v)`. For example, two
`uint16_t` samples multiply to the low 16 bits of their unsigned product.

When you save a product with `const auto p = x[k] * y;`, it captures
both operands. You can change `x` or `y` before `acc += p;` and still
accumulate the original product.

#### Select, join and reorder lanes

These operations work on the host, in HLS and on the AI Engine.

- `truncated<begin, end>(v)` selects lanes from `begin` up to but excluding
  `end`. `truncated<K>(v)` takes the first `K` lanes, and
  `truncated<K>(v, offset)` takes `K` lanes starting at a runtime offset.
- `cat(a, b)` puts the lanes of `a` before those of `b`. Either operand
  can be one scalar of the vector's lane type.
- `make_vec<N>(val)` broadcasts `val` to all `N` lanes.
- `v.has(val)` tests whether any lane equals `val`.

For a shuffle, choose a `step` that divides `N`.

- `interleave_zip<step>(a, b)` alternates runs from `a` and `b`, starting
  with `a[0:step]` and `b[0:step]`. The result is a pair of vectors,
  with the first `N` lanes in `.first`.
- `interleave_unzip<step>(a, b)` reverses this mapping. It sends runs of
  `step` lanes from the combined sequence alternately to `.first` and
  `.second`.

Each operation uses a single `aie::interleave_zip` or
`aie::interleave_unzip` shuffle on native AI Engine shapes. In HLS the
mapping becomes wiring.

#### Update a vector in place

Scalar compound assignments capture the scalar once before updating any lane.
This includes bits and ranges of the same vector's integer or fixed-point
lanes, even when a host program uses Vitis types directly. For example,
`v += v[0][0]` adds the original low bit of the first lane to every lane.
With `tapa::fixed<96, 96>` lanes, `v += v[0](95, 0)` adds all 96 original
bits on both the host and HLS.
`shift(val)` discards the first element and appends the value of `val`
captured before the shift.

On the host and in HLS, a vector operand of the same length supplies
one lane per element. If `rows` has type `vec_t<vec_t<int, 2>, 2>`,
`rows += rows[0]` adds the original `rows[0][0]` to both elements of
the first row and the original `rows[0][1]` to both elements of the second.
If a custom lane type prevents both copying the operand and saving it by
default construction followed by assignment, TAPA keeps a reference.
In that case an update can affect later reads of an aliased operand.

### `tapa::u<W>` / `tapa::i<W>`

Choose `tapa::u<32>` for a 32-bit unsigned value and `tapa::i<32>` for
a 32-bit signed value. Both work in software and HLS. The host can
compile these types without vendor headers.

```cpp
template <int W>
class u;  // unsigned
template <int W>
class i;  // signed
```

#### Integer arithmetic and promotion

TAPA models synthesized RTL on the host. AMD's software integer library can give
different results for mixed signed and unsigned operands.

- Host arithmetic, comparisons, conversions and formatting use only the
  low `W` bits. For example, casting the byte `0xe3` to `tapa::u<5>` with
  `tapa::bit_cast` gives the value 3. Casting that object back to a byte
  recovers `0xe3`. Arithmetic may change the padding.
- Addition and multiplication widen to fit their results. For example,
  `tapa::u<8>(200) + tapa::u<8>(100)` gives a `tapa::u<9>` holding 300.
  Narrowing assignments truncate the bit pattern.
- Comparisons, division and remainder first promote both operands to
  the wider width, with a minimum of 32 bits. Each signed operand
  sign-extends and each unsigned operand zero-extends. The operation is
  unsigned if an unsigned operand already has that width. Otherwise it
  is signed. Thus `tapa::i<8>(-1) < tapa::u<8>(255)` and
  `tapa::i<32>(-1) == tapa::u<32>(0xffffffff)` are both true.
- Division truncates toward zero. The remainder has the converted
  dividend's sign. With `s = tapa::i<8>(-37)` and `u = tapa::u<13>(4674)`,
  `s / u` is 0 and `s % u` is −37. With `tapa::u<32>(5)` as the divisor,
  the dividend converts to 4294967259 and the remainder is 4.
- The result converts to its declared type after the operation. For
  example, the most negative `tapa::i<32>` divided by `tapa::i<32>(-1)`
  wraps at 32 bits before the quotient widens to 33 bits. A builtin
  dividend gets the result type of the reverse operation for both
  `/` and `%`. Thus `1000 / tapa::i<8>(3)` is a `tapa::i<9>` holding −179.

#### Shifts, reductions and rotations

- Shifting by a negative amount shifts the other way. Software simulation
  uses the low 32 bits of the magnitude. For counts wider than 32 bits, use
  `tapa::u` or `tapa::i` counts to get the same conversion in synthesis.
  Oversized native shift counts can give different results in the vendor
  simulator and synthesis.
- `xor_reduce()` and `xnor_reduce()` use the declared `W` bits in TAPA
  software simulation and synthesized RTL. The Vitis 2025.2 C++ simulator
  can include sign-extension bits for negative values such as
  `ap_int<13>(-1)`. In that simulator, reduce `ap_uint<W>(x)` to get
  the same parity as the RTL.
- In software simulation, `lrotate(n)` and `rrotate(n)` rotate the `W` bits
  modulo `W`. A negative count reverses direction. Use counts in
  `[0, W)` for the vendor types.

#### Slices and assignment

- Use `x(hi, lo)` or `x.range(hi, lo)` for a slice in both software
  simulation and HLS. To read exactly `Hi - Lo + 1` bits as an unsigned
  value, write `tapa::u<Hi - Lo + 1>(x(Hi, Lo))`. Software simulation and
  `tapa analyze` also accept `x.range<Hi, Lo>()`. Vitis HLS 2025.2 lacks
  that member template.
- With a TAPA integer, a selected bit acts as `tapa::u<1>`. A slice
  reference supplies unsigned bits at the parent width. For arithmetic
  with a TAPA integer, the parent's signedness determines the result type
  together with the other operand. For example, if `x` is a mutable
  `tapa::i<8>` holding −1, `tapa::u<8>(1) + x(7, 0)` gives a
  `tapa::i<10>` holding 256. With a builtin or another slice, the slice
  contributes an unsigned type. When a builtin is on the left of a
  comparison, HLS converts the slice to an unsigned 64-bit word. For
  `tapa::u<8> x = 3`, `-19 < x(7, 0)` is false and `x(7, 0) > -19` is
  true. Compare two explicitly typed TAPA integers to avoid this asymmetry.
- For mutable `tapa::i<88> x` and `tapa::i<12> y`, the sum
  `x(87, 0) + y[0]` uses native 64-bit arithmetic in software simulation
  and an unsigned 89-bit result in Vitis HLS 2025.2. To keep all 89 bits
  on both targets with mutable or const inputs, write
  `tapa::u<88>(x(87, 0)) + tapa::u<1>(y[0])`.
- `tapa::concat(hi, lo)` is writable when both arguments are mutable lvalues.
  If either argument is const or temporary, it returns an unsigned value
  whose width is the sum of the operand widths.
- Slice and concatenation assignments read the entire source before writing.
  If a `tapa::u<8>` named `x` holds 5, then `x(7, 1) = x` leaves it holding 11.
  A mutable slice can also supply the operand for compound assignment.
  For `tapa::i<130> x = -1`, `x ^= x(128, 0)` leaves only bit 129 set.
  With two 80-bit destinations, `(hi, lo) = wide(159, 0)` copies all 160 bits
  of the selected range. When both destinations are the same variable, the
  low part is written last.
- Assigning to a single bit tests the whole source for a nonzero value.
  Both `x[0] = 2` and `x[0] = 0.5` set the bit.
  For a writable concatenation, first convert it to its full unsigned
  width. With two 67-bit operands, use
  `x[0] = tapa::u<134>(tapa::concat(hi, lo))`. Direct assignment of the
  proxy fails in software simulation and `tapa analyze`. Vitis HLS 2025.2
  accepts it but tests only the low 64 bits.

#### Mixed-sign comparisons in Vitis HLS

Vitis HLS 2025.2 can reduce an unsigned comparison to a signed one if
both inputs come from narrower signed values. For example, when both
`tapa::u<32>` values `a` and `b` come from signed bytes, the generated
`a < b` can compare the original bytes as signed. Host values retain only
their declared bits. In this case `(a - b) < 0` gives the intended ordering
in both models because the subtraction produces a signed 33-bit result.

#### Integer conversions

Both types support construction from builtin integers and floating-point
values, arithmetic and bitwise operations with builtins, bit selection
(`x[i]`, `x.set_bit(i, v)`), concatenation (`tapa::concat(a, b)` and
`(a, b)`), reductions (`and_reduce`, `or_reduce`, `xor_reduce` and their
complements), conversions (`to_int64`, `to_uint64`, `to_float`, `to_double`,
implicit `RetType`) and `reverse()`.

Unscoped enums in integer and fixed-point arithmetic use the same
integer overloads as Vitis. For example, an enum with underlying type
`unsigned char` contributes eight unsigned bits and an ordinary enum
whose values fit in `int` contributes an `int`. Character types without
their own overload, such as `char16_t`, also undergo integral promotion.
Use an explicit conversion for a scoped enum.

In software simulation with the default rounding mode, `to_float()` and
`to_double()` round all the declared bits directly to the requested
precision, with ties to even. An implicit integer conversion through
`RetType` keeps only the low 64 bits. Vitis 2025.2 C simulation can also
discard high bits in an explicit conversion. For example, calling
`to_double()` on an `ap_uint<65>` holding 2^64 returns zero there.

### `tapa::fixed<W, I, Q, O, N>` / `tapa::ufixed<W, I, Q, O, N>`

Use `fixed` for signed values and `ufixed` for unsigned values in
software and HLS. Choose `W` total bits and `I` integer bits, including
the sign bit for a signed type. The remaining `W - I` bits are
fractional. Multiply the raw integer by `2^-(W - I)` to recover the
value. The signed type uses two's complement. Either bit count can
exceed `W` or be negative.

For example, `tapa::fixed<8, 4>` has a step of 1/16. It represents
−1.5 exactly. Its range is −8 through 7.9375.

```cpp
template <int W, int I, q_mode Q = q_mode::trn, o_mode O = o_mode::wrap,
          int N = 0>
class fixed;   // signed
template <int W, int I, q_mode Q = q_mode::trn, o_mode O = o_mode::wrap,
          int N = 0>
class ufixed;  // unsigned
```

#### Quantization and overflow

`Q` selects how to handle discarded fractional bits. `O` selects how to
handle an out-of-range result. The modes and defaults follow the vendor
types.

| `tapa::q_mode` | vendor | meaning |
|---|---|---|
| `trn` (default) | `AP_TRN` | truncate toward minus infinity |
| `trn_zero` | `AP_TRN_ZERO` | truncate toward zero |
| `rnd` | `AP_RND` | round, ties toward plus infinity |
| `rnd_zero` | `AP_RND_ZERO` | round, ties toward zero |
| `rnd_min_inf` | `AP_RND_MIN_INF` | round, ties toward minus infinity |
| `rnd_inf` | `AP_RND_INF` | round, ties away from zero |
| `rnd_conv` | `AP_RND_CONV` | round, ties to even |

| `tapa::o_mode` | vendor | meaning |
|---|---|---|
| `wrap` (default) | `AP_WRAP` | keep the low bits; on overflow, apply the vendor's `N`-saturation-bit rule |
| `wrap_sm` | `AP_WRAP_SM` | sign-magnitude wrap; signed types only |
| `sat` | `AP_SAT` | clamp to the largest representable magnitude |
| `sat_zero` | `AP_SAT_ZERO` | replace with zero |
| `sat_sym` | `AP_SAT_SYM` | clamp to a range symmetric about zero, except that signed one-bit results retain both raw values (−1 and 0) |

#### Fixed-point arithmetic

`+`, `-` and `*` widen to keep the result exact. The result uses the
default quantization and overflow modes. In software simulation a builtin
integer operand contributes its full width and signedness, including
`__int128` and `unsigned __int128` when the compiler supports them.

For division, HLS widens the raw dividend by the number of fractional
bits in the divisor (at least zero) and shifts it left by that amount.
The scaled dividend and raw divisor then follow the integer promotion
rules above. For example, dividing `tapa::ufixed<31, 31>(6)` by
`tapa::fixed<31, 30>(-2)` gives 0. Scaling makes the dividend 32 bits
wide, so the division is unsigned. A 30-bit unsigned dividend in the
same expression gives −3. TAPA software simulation follows the RTL here.
AMD software simulation can give a signed quotient in both cases.

A builtin integer divided by a fixed-point value takes the type of the
reverse division. The quotient converts to that type, so
`1 / tapa::fixed<12, 6>(0.25)` is a `tapa::fixed<13, 7>` holding 4.

#### Raw bits and conversions

Assignment uses the same conversion as construction and returns the
destination by reference. For example, assigning `tapa::u<65>(1) << 64`
to a `tapa::fixed<68, 67>` sets bit 65 because bit 0 is fractional.
A selected bit contributes 0 or 1. A slice contributes the unsigned
value of the selected raw bits, even when its parent is signed.

The public member `V` holds the raw bits. Use `x(hi, lo)` and `x[i]` to
select a slice or bit. To copy all `W` bits of a wide integer into a
fixed-point value, use `x(W - 1, 0) = bits`. Vitis HLS 2025.2 can truncate
`x.V = bits` to the low 64 bits before assignment.

`to_int()`, `to_int64()` and `to_uint64()` truncate toward zero regardless
of `Q`. A negative signed value with `I <= 0` gives −1, as in hardware.

Construct `tapa::i<N>` or `tapa::u<N>` directly to keep an integer part
wider than 64 bits. For example, `tapa::i<96>(tapa::fixed<16, 8>(-2.75))`
gives −2. A slice supplies the selected raw bits as an unsigned integer.
These conversions also work with Vitis fixed-point numbers and slices
of Vitis integer and fixed-point values.

In software simulation with the default rounding mode, `to_float()` and
`to_double()` round the scaled value directly to the requested precision,
with ties to even. For example, setting every bit of `tapa::ufixed<1024, 0>`
gives `1 - 2^-1024`, which rounds to 1.0 even though its raw integer would
overflow a `double`.

In software simulation, a non-finite floating-point input overflows in
the direction of its sign bit. For example, `sat` clamps positive infinity
to the largest representable value and default `wrap` produces zero.

`o_mode::wrap_sm` on an unsigned type is a compile error.
Comparisons follow TAPA's fixed-point conversion rules and can differ from a
comparison of the exact real values.

### Intentional subset

The portable fixed-point types omit shifts and bitwise `&`, `|` and
`^` with C integers. Unsupported uses fail at compile time.
The integer types also support `x.to_string(base, sign)` and extraction
with `in >> x`.

#### Format an integer

- `x.to_string(base, sign)` defaults to base 2. Binary omits the sign.
  Decimal follows the signedness of the type.
- Bases 2, 8 and 16 use `0b`, `0o` and `0x`. For positive values whose
  digits cover fewer than `W` bits, widths up to 64 bits add a leading
  zero only if the high bit of the first digit is set. For example,
  `tapa::u<9>(0x80)` prints as `0x080`.
- Beyond 64 bits, hexadecimal digits are uppercase. Every such positive
  value gets the leading zero. Zero prints as `0`.
- `os << x` chooses hexadecimal, octal or decimal from the destination
  stream's basefield. The vendor implementation consults `std::cout`.

#### Format a fixed-point value

`x.to_string(base, sign)` defaults to base 2 and the type's signedness.
When `sign` is true, a negative value uses a minus sign and its magnitude.
Otherwise it prints the bit pattern.

1. The integer part follows `tapa::u<I + 1>` formatting, including the
   prefix and leading zero. For `I <= 0`, use the prefix and `0`. For
   `I > W`, the vendor format shifts the pattern up and truncates to
   `W + 1` bits.
2. A nonzero fraction adds a decimal point followed by exact decimal
   digits, or all `W - I` bits grouped from the high end for bases 2,
   8 and 16. Hexadecimal adds `p0`.

| Expression | Result |
|---|---|
| `tapa::fixed<8, 4>(-1.5).to_string()` | `-0b01.1000` |
| `tapa::fixed<8, 4>(1.5).to_string(16)` | `0x1.8p0` |

`os << x` rounds the decimal result half up to the stream's precision
in significant digits and ignores the basefield. A nonpositive field width
adds no padding. For a positive width, the first fill character itself
takes the field width, as in Vitis. For example, at width 5 with fill
`*`, the value `1.5` prints as `******1.5`.
It uses scientific notation for an integer
that requires more digits than the precision (`1.23e+03` at precision 3)
or a fraction with four or more leading zeros (`9.91821e-05`). TAPA
preserves `-0` even where the vendor routine reads past it. Nonpositive
precision leaves only `0` or `-0` according to the sign.

### `tapa::axis<T, WUser, WId, WDest>`

Declare an AXI4-Stream packet by payload type. Convert `ap_axiu<W, U, I, D>`
to `tapa::axis<tapa::u<W>, U, I, D>`. For `ap_axis`, use `tapa::i<W>`
as the payload.

```cpp
template <typename T, int WUser = 0, int WId = 0, int WDest = 0>
struct axis {
  T data;
  u<width_keep> keep;
  u<width_strb> strb;
  /* user */ last; /* id */ /* dest */
};
```

TDATA, TKEEP, TSTRB and TLAST are always present. TUSER, TID and TDEST are
present exactly when their width is non-zero. The layout is compatible with
`ap_axiu` for stream and mmap use. Accessing a disabled signal is inert.
`operator==` and `operator<<` are also provided.

Use `Packet::width_keep` and `Packet::width_strb` for the mask widths of
your packet type. Both masks carry one bit per byte as counted by the
vendor type on the same compiler. For padded integers, the compiler can
count storage bytes or round the declared bit width up to bytes.
With the Vitis 2025.2 headers, `tapa::axis<tapa::u<65>>` has 16 mask
bits on GCC 15 and 9 on Clang 21.

The vendor's `EnableSignals` bit field, which turns TKEEP/TSTRB/TLAST off individually, has no portable form. `ap_axiu<W, U, I, D>` always has them.

### `tapa::wait()` / `tapa::wait(n)`

In HLS, `tapa::wait()` inserts one clock cycle (`ap_wait()`).
`tapa::wait(n)` inserts `n` cycles (`ap_wait_n(n)`). Both are no-ops
on the host and AI Engine. Call them without a `__SYNTHESIS__` guard.
Use a stream or other handshake to coordinate separate tasks.

### `tapa::reg<T, Depth>(x)`

In PL, `tapa::reg<T>(x)` forwards `x` through one pipeline register.
Choose `Depth` stages for scalars or records at an initiation interval of
one cycle. Depth zero passes the value through. The register forwards a
record even if it overloads unary `&`. Software and the AI Engine return
the value unchanged.

When replacing a custom `HLS_REG` helper, review flip-flop use. A helper
that registered only the return interface can use fewer registers.

### `tapa::widthof<T>()`

Returns `T::width` when available. For native signed and unsigned `_BitInt(W)`
on compilers that support them, it returns `W`. All other types use
`sizeof(T) * CHAR_BIT`. Scalar ports and stream payloads use the declared
`W` for bit-precise integers and fixed-point numbers. Memory elements retain
their C++ size and alignment.

```cpp
template <typename T>
inline constexpr int widthof();

template <typename T>
inline constexpr int widthof(T object);  // deduce T from argument
```

### EoT macros

The macros test for a marker before entering the loop body. Read the
data in the body and use `open()` to consume the marker after the loop.
For unequal input lengths, handle the unfinished inputs explicitly.
See [examples](../concepts/streams.md#eot-loop-helper-macros).

| Macro | Description |
|-------|-------------|
| `TAPA_WHILE_NOT_EOT(stream)` | Enter when the head holds data. Exit when it holds EoT. |
| `TAPA_WHILE_NEITHER_EOT(s1, s2)` | Enter when both inputs hold data. Exit when either reaches EoT. |
| `TAPA_WHILE_NONE_EOT(s1, s2, s3)` | Enter when all three inputs hold data. Exit when any reaches EoT. |

### Synthesis pragmas (C++ attributes)

Write synthesis attributes on declarations or statements, directly or
through macros. TAPA lowers them to vendor directives during synthesis.
Software simulation ignores the synthesis directives. Avoid
`#pragma clang attribute` for TAPA attributes. It leaves no attribute on
the declaration for tapacc to rewrite.

In C++17, attributes on the same declaration or statement can share
the namespace prefix. For example, `[[using tapa: pipeline, unroll(2)]]`
on a loop lowers like `[[tapa::pipeline, tapa::unroll(2)]]`.

Use narrow string literals for a pipeline style such as
`[[tapa::pipeline("flp")]]` and for a macro name passed as the
`distance` argument of `dependence`. For an integer constant, tapacc keeps
the source spelling when available. If the constant is part of a larger
macro expansion with no separate source range, tapacc emits its expanded
tokens.

#### Loops and regions

Place `pipeline` and `unroll` directly on the intended loop. `pipeline`
can also apply to a function definition. A forward declaration has no
body to pipeline. To restrict `tripcount`, `flatten`,
`latency`, `dependence` or `balance` to a region, apply it to a bare
block or a braced `if` without an `else`.

An attribute on an unsupported subject is an error, including when a macro
supplies the attribute. In skipped code, tapacc removes TAPA attributes
with a remark, including GNU spellings
such as `__attribute__((tapa_pipeline(2)))`. Other attributes in the
same list stay in place. Removed attributes have no effect even if the
vendor later enables that code. The preprocessor does not expand macros in
skipped code.

| Attribute | Lowers to | Description |
|-----------|-----------|-------------|
| `[[tapa::pipeline(II, style)]]` | `pipeline` | Pipeline the loop (or function) at initiation interval `II`. Both arguments are optional. The `style` is `"stp"` (stall), `"flp"` (flushable) or `"frp"` (free-running), the vendor default when omitted. `[[tapa::pipeline(false)]]` disables pipelining, just as `flatten(false)` disables flattening. TAPA emits `#pragma HLS pipeline off` for HLS and `chess_no_prepare_for_pipelining` for an [AI Engine loop](../howto/aie.md). |
| `[[tapa::unroll(factor)]]` | `unroll` | Unroll by `factor`; fully unroll when omitted. |
| `[[tapa::tripcount(min, max)]]` | `loop_tripcount` | Declare the loop's trip-count range. Estimation only — it does not change generated hardware. On the AI Engine it is a promise instead: see [AI Engine Tasks](../howto/aie.md). |
| `[[tapa::flatten(enable)]]` | `loop_flatten` | `false` (or `0`) disables flattening of the loop nest; omitted leaves the vendor's automatic flattening on. |
| `[[tapa::latency(min, max)]]` | `latency` | Constrain the latency of the loop or region. `max = 0` requests a combinational region. |
| `[[tapa::dependence(var, class, type, direction, dependent, distance)]]` | `dependence` | Describe a loop-carried dependence on `var`, in the vendor's argument order. `class` is `"array"`/`"pointer"`, `type` `"inter"`/`"intra"`, `direction` `"RAW"`/`"WAR"`/`"WAW"` — all validated at parse time; `dependent` non-zero asserts a real dependence at `distance` (a string for macro passthrough or an integer constant), the default asserts independence. All but `var` are optional; use `""` for a skipped position. |
| `[[tapa::balance]]` | `expression_balance` | Re-associate the expression tree in the region. |

#### Variables and parameters

Apply variable directives to parameters or local variables, including
static locals. Each variable in a declaration with multiple declarators
gets its own pragma. Region directives can precede a local declaration
but cannot apply to a parameter.

| Attribute | Lowers to | Description |
|-----------|-----------|-------------|
| `[[tapa::partition(type, factor, dim)]]` | `array_partition` | Partition an array using `"cyclic"`, `"block"` or `"complete"`. The optional `factor` and `dim` arguments are positional. With `"complete"`, tapacc rejects any explicit factor, including zero. To specify just the dimension, skip the factor with `-1`, as in `[[tapa::partition("complete", -1, 2)]]`. |
| `[[tapa::storage(type, impl, latency)]]` | `bind_storage` | Choose the memory the array binds to, e.g. `[[tapa::storage("RAM_2P", "URAM")]]`. |
| `[[tapa::aggregate]]` | `aggregate` | Pack a struct into a single wide word. |
| `[[tapa::bind_op(op, impl, latency)]]` | `bind_op` | Bind an operation to a specific implementation, e.g. `("mul", "dsp")`. |
| `[[tapa::array_map(instance, offset, orient)]]` | `array_map` | Map an array into a larger physical instance. `offset` is positional and optional — `-1` omits it. |
| `[[tapa::frame(N)]]` | — | On a stream parameter of a leaf task: the port moves whole frames of `N` elements, and `tapa analyze` rejects a stream that holds fewer, on every target. On the AI Engine the frames arrive in tile memory; final partial output frames are zero-padded. See [AI Engine Tasks](../howto/aie.md). |
| `[[tapa::ring(S)]]` | — | Sets the ring capacity to `S` frames (a power of two, default 4) for a top stream parameter that reaches a frame port or a `[[tapa::frame(N)]]` stream port. On an AI Engine top, an array gets `S` slots per lane on the VCK5000. GMIO ignores the setting. Only the Vitis flow uses rings. See [Frames from and to the host](../concepts/streams.md#frames-from-and-to-the-host). |

#### Functions

| Attribute | Description |
|-----------|-------------|
| `[[tapa::target("hls")]]` | Build the task with HLS in the design's flow. This is the default; write it to keep a task off the AI Engine, including one an AI Engine upper task invokes. |
| `[[tapa::target("ignore")]]` | Mark a task for custom RTL replacement. TAPA generates a port-signature template but does not synthesize the task body. |
| `[[tapa::target("aie")]]` | Run the task on the Versal AI Engine array. On an upper task it is the default for the tasks below it that have no target of their own. See [AI Engine Tasks](../howto/aie.md). |

You can specify `target`, `frame`, and `ring` on any declaration of a task,
including one after its definition or in another translation unit. TAPA
matches parameters by position, even if a declaration renames them or
omits their names. A frame size on a function parameter pack applies to
every port in its expansion. Repeated annotations for the same task or
parameter must agree.

#### Positional arguments and inlining

Use `-1` for an omitted positional argument in `partition` or `array_map`.
Zero has a meaning of its own. For example, `dim = 0` selects all
dimensions. Dropping the factor argument can put the dimension in the
factor slot and silently change the result.

Use the C++ `inline` keyword to inline a helper. Omit the keyword to
prevent inlining. TAPA emits the matching HLS directives.

For concurrency between functions, express the calls as tasks using
`tapa::task().invoke(...)`. If a leaf deliberately uses an internal
stream and plain function calls, its `#pragma HLS dataflow` can stay.
There is no attribute equivalent for that case. `tapa analyze` reports
the pragma as a remark.

### `tapa::hls` sub-namespace

`tapa::hls::stream<T, N>` has hardware FIFO depth `N` (default 2) but
effectively infinite depth in software simulation. It is useful when
migrating leaf-local Vitis dataflow code because producers do not block on a
full software queue. `#include <tapa.h>` includes the alias.

At a task boundary, keep the directional `tapa::istream<T>&` and
`tapa::ostream<T>&` ports. You can keep the alias inside the leaf for
synthesis. To expose backpressure bugs earlier, switch to a bounded
`tapa::stream<T, N>` while debugging the software model.
