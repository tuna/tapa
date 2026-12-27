# C++ API

This page documents the TAPA C++ library (`#include <tapa.h>`). Types and functions live in the `tapa` namespace unless noted otherwise.

---

## Task Invocation

### `tapa::invoke`

The host's entry point: runs the top-level task `f` on `args` and returns the
kernel time in nanoseconds (in software simulation, the wall-clock time of the
run). `f` names the task function itself, not a pointer to it.

```cpp
template <typename Func, typename... Args>
int64_t invoke(Func&& f, const std::string& bitstream, Args&&... args);
```

Each memory argument takes a
[directional wrapper](#directional-mmap-wrappers-host-side-only); a stream
argument of the top takes a `tapa::stream`, which XRT carries only for a
stream that reaches a frame port ([Frames from and to the
host](../concepts/streams.md#frames-from-and-to-the-host)) and VRT not at
all. The path selects the backend:

| `bitstream` | Backend |
|-------------|---------|
| empty | Software simulation |
| `.xo` or `.zip` | Fast cosimulation of the package's RTL |
| `.xclbin` | XRT: Vitis hardware emulation for an xclbin built for `hw_emu`, the board otherwise |
| `.vbin` | An Alveo V80 through VRT, or SLASH simulation for a vbin linked with `--sim` |
| a package directory from `tapa compile --aie-sim` | The AI Engine simulator, PL tasks in software |

Any other path is an error.

For hybrid cosimulation and AI Engine simulation, call `tapa::invoke`
outside any active `tapa::task` scope. The call owns the scheduler and
waits for the joined software tasks and the simulator before returning.

### `tapa::task`

An upper-level task builds the hierarchy by chaining `.invoke()` calls on
a `tapa::task`. In [software simulation](../howto/software-simulation.md),
the outermost host `tapa::task` waits for all joined descendants on
destruction.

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

**Invoke modes:**

| Mode | Behavior |
|------|----------|
| `tapa::join` (default) | The task runs concurrently with siblings; the parent waits for it to finish before returning. |
| `tapa::detach` | Fire-and-forget; the parent does not wait for the task to finish. Use with care — the parent may return before the detached task completes. |

**Example:**

```cpp
void Top(tapa::istream<float>& in, tapa::ostream<float>& out, int n) {
  tapa::task()
      .invoke(LoadData, in, n)
      .invoke<tapa::detach>(MonitorTask, n)
      .invoke(StoreData, out, n);
}
```

### `tapa::seq`

Each fresh `tapa::seq{}` supplies the indices 0 through N−1 to the N
replicas of an `.invoke()` call. Use these indices to distribute work
across task instances.

```cpp
tapa::streams<float, 4> channels;
tapa::task().invoke<tapa::join, 4>(Worker, channels, tapa::seq{});
// Worker instance 0 gets channel[0], instance 1 gets channel[1], etc.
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
fast cosimulation; an `.xclbin` requests XRT execution. Parallel RTL
emulation uses XO or ZIP archives because the XRT path does not accept the
external stream ports used to connect those kernel instances.
Construct `tapa::executable` directly after the callable in a plain
`.invoke(...)` call. This overload takes no instance name, mode or replica
count. The executable cannot be copied or moved.

```cpp
class executable {
 public:
  explicit executable(std::string path);
};
```

**Usage:**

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

---

## Streams

Streams are the fundamental inter-task communication primitive. Each stream is a fixed-depth FIFO. Blocking operations stall until data or space is available; non-blocking operations return immediately.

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
vectors use the same order without padding between vectors, including
when the inner vectors or individual lanes are `const`. For example,
`vec_t<i<17>, 3>` has 51 payload bits. Its host queue slot holds seven
payload bytes followed by the EoT byte. Its FIFO wire is 52 bits wide.

For `ap_int<W>`, the host restores the sign extension used by vendor
arithmetic when unpacking stream elements and vector lanes or forwarding
equal-width integer arguments between tasks. This includes lanes in
immutable rows and individual `const` lanes.

Rebuild the host and device together to keep their stream layouts in
sync. A `vec_t<const vec_t<u<4>, 4>, 2>` carries a 32-bit payload and
occupies eight bytes in memory.

A `bool` or an enum with underlying type `bool` occupies a byte in an
mmap, stream or frame, including each lane of a nested `tapa::vec_t`.
For example, `vec_t<bool, 3>` has a 24-bit payload on a frame bank and
a 25-bit FIFO wire including EoT. The frontend can size a stream or
frame from the lane type even when the task only refers to the vector
through its port and never instantiates the vector itself.

Host queues keep values aligned for their C++ type. The stream transport
writes the payload and the EoT byte consecutively, without any trailing
padding from the host token.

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
trivially destructible, since software simulation copies elements byte for
byte; `tapa::hls::stream` takes any type.

The argument and port must have the same element type, including its
qualifiers. A type alias works. Two different types with the same width
can still carry different values. An input view supplies only readers,
and an output view supplies only writers. A frame port can take the
corresponding element stream.

In host code and during analysis, `stream::depth` and `streams::depth`
are `uint64_t` constants giving the requested FIFO depth. The simulation
depth can differ. `streams::length`, `istreams::length` and
`ostreams::length` give the channel count as a `uint64_t`. Use these
members in upper-level tasks. HLS and AI Engine kernels do not expose
them.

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
template <typename T, uint64_t Depth = 2>
class stream;
```

### `tapa::istream<T>`

Read-only view of a stream. Always passed by reference in task signatures: `tapa::istream<T>&`.

| Method | Blocking | Destructive | Description |
|--------|----------|-------------|-------------|
| `read()` | yes | yes | Blocks until an element is available, then returns it. |
| `read(bool& ok)` | no | yes | Non-blocking read; sets `ok` to whether an element was consumed and returns that element, or `T()` when the stream is empty. |
| `read(nullptr)` | no | yes | Non-blocking read that discards the success flag; returns `T()` when the stream is empty. Use after an `empty()` / `try_eot()` check has already established that data is there. |
| `read(U* dst, int n)` | yes | yes | Reads `n` values of `U` into `dst`. The sizes of `U` and `T` must divide one another, and the values line up with the elements byte for byte: a wider `U` takes `sizeof(U) / sizeof(T)` elements per value, and a narrower one takes `sizeof(T) / sizeof(U)` values from each element, so `n` must then be a multiple of that. Software simulation rejects a partial element before a bulk read or write starts. A `U` that is itself an array, such as a row of a two-dimensional array, follows the same size rule, including elements that span multiple rows: pass the array, `read(rows, n)`, rather than a pointer to its first element, which HLS takes to cover only the first row. On an AI Engine frame port (`[[tapa::frame(N)]]`) a value may cross a frame boundary. Aligned runs copy directly from tile memory. In HLS, independent bulk transfers run concurrently. |
| `try_read(T& val)` | no | yes | Non-blocking read; on success, consumes an element, writes it to `val`, and returns true; on failure, returns false and leaves `val` unchanged. |
| `operator>>(T& val)` | yes | yes | Blocking read into `val`; returns the stream so reads can be chained. Equivalent to `val = read()`. |
| `peek(bool& ok)` | no | no | Returns the next element without consuming it and sets `ok` to true, or returns `T()` and sets `ok` to false when the stream is empty. |
| `peek(nullptr)` | no | no | Peek that discards the success flag; returns `T()` when the stream is empty. |
| `peek(bool& ok, bool& is_eot)` | no | no | Peek that also reports whether the head element is the EoT marker. |
| `try_peek(T& val)` | no | no | Non-blocking peek; returns true if data was available. |
| `empty()` | no | no | Returns true if the stream contains no elements. |
| `try_eot(bool& is_eot)` | no | no | Returns true if a head element is available, and sets `is_eot` to whether it is the end-of-transaction marker. This is the primitive the EoT loop macros are built on. |
| `eot(bool& ok)` | no | no | Returns true if the head element is an end-of-transaction marker; sets `ok` to whether an element was available at all. Inverted argument order relative to `try_eot`. |
| `open()` | yes | yes | Blocks until a token is available, then consumes it. The token must be EoT; call after draining the transaction's data tokens. |
| `try_open()` | no | yes | Non-blocking variant of `open()`; consumes an available EoT token and returns true. |

A failed `try_read`, `try_peek` or `try_eot` leaves its output unchanged.
The non-blocking overloads of `read` and `peek` return `T()` on failure.

```admonish warning
Use `read()`, `read(bool&)`, `read(nullptr)`, `try_read()`, `try_peek()`,
`peek(bool&)` and `peek(nullptr)` only on data elements. Calling one on an
EoT marker is fatal in software simulation. Other targets may miss that
misuse. Check `try_eot()` first or use a `TAPA_WHILE_*_EOT` macro. Use
`peek(bool&, bool&)` to inspect both the value and the EoT flag.
```

### `tapa::ostream<T>`

Write-only view of a stream. Always passed by reference in task signatures: `tapa::ostream<T>&`.

| Method | Blocking | Destructive | Description |
|--------|----------|-------------|-------------|
| `write(const T& val)` | yes | yes | Blocks until space is available, then writes `val`. |
| `write(const U* src, int n)` | yes | yes | Writes `n` values of `U` from `src`, lined up with the elements as `read(dst, n)` lines them up. |
| `try_write(const T& val)` | no | yes | Non-blocking write; returns true if the element was written. |
| `operator<<(const T& val)` | yes | yes | Blocking write; returns the stream so writes can be chained. Equivalent to `write(val)`. |
| `full()` | no | no | Returns true if the stream is full. |
| `close()` | yes | yes | Writes an end-of-transaction marker; blocks until space is available. |
| `try_close()` | no | yes | Non-blocking variant of `close()`; returns true if the EoT was written. |

### `tapa::streams<T, N, Depth>`

Array of `N` streams of type `T`, each with depth `Depth`. Declared in an upper-level task and unpacked by index when passed to child tasks.

In host code and during analysis, indexing preserves both depths. For
example, a lane of `tapa::streams<int, 3, 2, 8>` has type
`tapa::stream<int, 2, 8>`. Its hardware depth is two and its software
simulation depth is eight.

### `tapa::istreams<T, N>` / `tapa::ostreams<T, N>`

Array of `N` read-only or write-only stream views. Always passed by reference in task signatures.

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

Frame ports of a leaf task: the stream moves frames of `N` elements, and the
task takes each one whole and reads (`iframes`) or writes (`oframes`) its
elements in any order. Always passed by reference; the argument is a
`tapa::stream<T, Depth>` the invoking task declares, or a stream port it
takes (an upper task, or the top's own stream argument). See
[Streams: frame ports](../concepts/streams.md#frame-ports).

| Member | Description |
|--------|-------------|
| `acquire()` | Blocks until a whole frame has arrived (`iframes`) or a frame is free to fill (`oframes`), and returns a view of it. A port holds one view at a time. |
| `view[i]` | Element `i`, `0 <= i < N`: an `iframes` view returns `T` by value. An `oframes` view returns a write-only slot for `view[i] = x`. A slot of an output frame the task does not write holds an unspecified value. |
| `view.release()` | Frees an input frame or publishes an output frame. Scope exit also releases the frame. In a detached producer, call `view.release()` explicitly so [software simulation](../howto/software-simulation.md) can cancel a blocked write. |

A chained write such as `view[0] = view[1] = x` assigns `x` to both slots.
Output slots are write-only, so `view[0] = view[1]` is a compile error.

```admonish note
All stream types (`istream`, `ostream`, `istreams`, `ostreams`, `iframes`, `oframes`) must be passed **by reference** in task signatures. Passing by value is a compile error.
```

### `tapa::fence()`

Keeps every stream or memory access after the call behind every one before
it. Without it, synthesis orders accesses to different ports only by their
data: HLS may issue a read in the same cycle as an earlier write, or ahead of
it, and the AI Engine compiler may move a read above a write in an earlier
loop. A task whose read waits on its own earlier write, such as one in a ring,
then deadlocks in hardware, though software simulation completes. In HLS the
fence is a clock boundary (`ap_wait()`) that port accesses do not cross,
while arithmetic still may; in a pipelined loop it costs a stage, not
initiation interval. On the AI Engine it is a scheduler barrier that no
instruction crosses. In software simulation it is a no-op. A frame port's
view orders its own accesses: in HLS its release waits for every access to
the frame before it. See [AI Engine Tasks](../howto/aie.md).

---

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

Decoupled memory access type. The kernel issues read/write requests and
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

One buffer of `chan_count * chan_size` elements, spread over `chan_count`
memory channels of `chan_size` elements each. Passed by value. Only an upper
task takes one: `tapa synth` rejects a leaf task's `hmap` parameter. The upper
task hands it to its tasks' `tapa::mmap<T>` parameters, which index the whole
buffer from 0; element `k` lives in channel `k / chan_size`. It may also hand
it whole to another upper task's `hmap` parameter of the same type, which
shares it with its own tasks so; `tapa analyze` rejects any other hmap.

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
Both dimensions must be positive. The host and `tapa analyze` reject a
`chan_size` of 2^32 or more, and `tapa synth` requires `chan_size * sizeof(T)`
to be a power of two of at least 4096 bytes, the smallest channel the crossbar
decodes. Widening an AXI port to transfer several elements per beat leaves
these channel boundaries unchanged. `tapa floorplan` rejects an hmap,
and an AI Engine task cannot take one. `tests/apps/gemv` spreads its matrix
over two channels this way.

### Directional mmap wrappers (host-side only)

Used in the top-level `tapa::invoke()` call to express direction hints. The kernel task signature uses plain `tapa::mmap<T>`, `tapa::mmaps<T, N>` or `tapa::hmap<T, chan_count, chan_size>`.

Wrappers may be temporary expressions or named mutable or const variables.
Each form passes the same buffer addresses, element counts, and direction hints.
The `write_only` and `read_write` wrappers need writable elements for
readback. A `const` wrapper around writable elements is fine.

| Wrapper | Direction |
|---------|-----------|
| `tapa::read_only_mmap<T>` | Host writes, kernel reads |
| `tapa::write_only_mmap<T>` | Kernel writes, host reads |
| `tapa::read_write_mmap<T>` | Both read and write |
| `tapa::placeholder_mmap<T>` | No host/device transfer; for an unused buffer |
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

---

## async_mmap Channels

`tapa::async_mmap<T>` exposes five public member channels. The kernel writes addresses to the request channels and reads results from the response channels. All channel operations are non-blocking where prefixed with `try_`.

| Channel | Type | Direction | Description |
|---------|------|-----------|-------------|
| `read_addr` | request | kernel → memory | Write an element index (not a byte address) to request one element, or a `tapa::burst` `{offset, n}` to request `n` consecutive elements. |
| `read_data` | `istream<T>` | memory → kernel | Read the data returned by a previously issued read request. |
| `write_addr` | request | kernel → memory | Write an element index, or a `tapa::burst` `{offset, n}`, to request writes. |
| `write_data` | `ostream<T>` | kernel → memory | Write the data to be written at the requested addresses, in request order. |
| `write_resp` | `istream<uint8_t>` | memory → kernel | Drain write-completion acknowledgements. Each response value encodes `burst_length - 1` (i.e., a value of 0 means one write completed, 255 means 256 writes completed), however the requests were made: a long burst can take several responses. |

A request channel has `full()`, `try_write` and `write` for either kind of request. `tapa::burst` holds two `int64_t`, `offset` and `n`; a burst holds fewer than 2^32 elements.

```admonish warning
The kernel must drain `write_resp` to avoid deadlock. If the response channel fills up, the memory subsystem stops issuing further write completions and the kernel stalls.
```

**Typical async_mmap read pattern:**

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

---

## Utilities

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

These lane operations work on the host, in HLS and on the AI Engine.

- `truncated<begin, end>(v)` selects lanes from `begin` up to but excluding
  `end`. `truncated<K>(v)` takes the first `K` lanes, and
  `truncated<K>(v, offset)` takes `K` lanes starting at a runtime offset.
- `cat(a, b)` puts the lanes of `a` before those of `b`. Either operand
  can be one scalar of the vector's lane type.
- `make_vec<N>(val)` broadcasts `val` to all `N` lanes.
- `v.has(val)` tests whether any lane equals `val`.

Lane shuffles, on every target including the AI Engine:
`interleave_zip<step>(a, b)` returns the lanes `{a[0:step], b[0:step],
a[step:2 * step], ...}` as a pair of vectors, `.first` holding the first `N`;
`interleave_unzip<step>(a, b)` inverts it, sending the runs of `step` lanes
of `{a, b}` alternately to `.first` and `.second`. `step` divides `N`. On a
native AI Engine shape each is one `aie::interleave_zip` /
`aie::interleave_unzip` shuffle; in HLS it is wiring.

Scalar compound assignments capture the scalar once before updating any lane.
This includes bits and ranges of the same vector's integer or fixed-point
lanes, even when a host program uses Vitis types directly. For example,
`v += v[0][0]` adds the original low bit of the first lane to every lane.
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

Portable arbitrary-width integers: `tapa::u<32>` is a 32-bit unsigned value
and `tapa::i<32>` a 32-bit signed one. Use the same types in software
simulation and synthesis; no vendor header is needed on the host.

```cpp
template <int W>
class u;  // unsigned
template <int W>
class i;  // signed
```

The host follows synthesized RTL. AMD's software integer library can give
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

Vitis HLS 2025.2 can reduce an unsigned comparison to a signed one if
both inputs come from narrower signed values. For example, when both
`tapa::u<32>` values `a` and `b` come from signed bytes, the generated
`a < b` can compare the original bytes as signed. Host values retain only
their declared bits. In this case `(a - b) < 0` gives the intended ordering
in both models because the subtraction produces a signed 33-bit result.

Both types support construction from builtin integers and floating-point
values, arithmetic and bitwise operations with builtins, bit selection
(`x[i]`, `x.set_bit(i, v)`), concatenation (`tapa::concat(a, b)` and
`(a, b)`), reductions (`and_reduce`, `or_reduce`, `xor_reduce` and their
complements), conversions (`to_int64`, `to_uint64`, `to_float`, `to_double`,
implicit `RetType`) and `reverse()`.

In software simulation with the default rounding mode, `to_float()` and
`to_double()` round all the declared bits directly to the requested
precision, with ties to even. An implicit integer conversion through
`RetType` keeps only the low 64 bits. Vitis 2025.2 C simulation can also
discard high bits in an explicit conversion. For example, calling
`to_double()` on an `ap_uint<65>` holding 2^64 returns zero there.

### `tapa::fixed<W, I, Q, O, N>` / `tapa::ufixed<W, I, Q, O, N>`

Portable fixed-point numbers, replacing `ap_fixed`/`ap_ufixed`. A value is a
`W`-bit two's-complement integer scaled by `2^-(W - I)`: `I` bits above the
binary point (including the sign bit for signed types), and `W - I` below.
Either count may exceed `W` or go negative. The same types work in software
simulation and synthesis.

```cpp
template <int W, int I, q_mode Q = q_mode::trn, o_mode O = o_mode::wrap,
          int N = 0>
class fixed;   // signed
template <int W, int I, q_mode Q = q_mode::trn, o_mode O = o_mode::wrap,
          int N = 0>
class ufixed;  // unsigned
```

`Q` says what happens to fractional bits the target cannot hold, `O` to a value that does not fit. Both mirror the vendor modes one for one, including their defaults:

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

The public member `V` holds the raw bits. Use `x(hi, lo)` and `x[i]` to
select a slice or bit. To copy all `W` bits of a wide integer into a
fixed-point value, use `x(W - 1, 0) = bits`. Vitis HLS 2025.2 can truncate
`x.V = bits` to the low 64 bits before assignment.

`to_int()`, `to_int64()` and `to_uint64()` truncate toward zero regardless
of `Q`. A negative signed value with `I <= 0` gives −1, as in hardware.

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

The portable types implement a commonly used subset. These vendor forms are
not implemented and fail at compile time: `tapa::fixed` shift operators and
its `&`/`|`/`^` against C integers. `tapa::u/i` additionally offer
`x.to_string(base, sign)` and stream extraction (`in >> x`).

The text of `tapa::u/i`, from `x.to_string(base, sign)` (base 2 by default)
and from `os << x`, is exactly the vendor's, quirks included: base 2 never
prints a sign and base 10 is signed by the type alone; bases 2, 8 and 16
carry a `0b`/`0o`/`0x` prefix and add one leading `0` digit to a positive
value whose digits cover fewer than `W` bits, up to 64 bits only when the
top digit's high bit is set (`tapa::u<9>(0x80)` prints `0x080`); past 64
bits hex digits are uppercase, every such value gets the `0`, and zero is a
bare `0`. `os << x` prints `x.to_string(16)`, `(8)` or `(10)` by the
stream's basefield; the vendor reads `std::cout`'s instead, which is not
reproduced.

The text of `tapa::fixed/ufixed` is exactly the vendor's too.
`x.to_string(base, sign)` (base 2 by default, signed by default as the type
is) prints '-' and the magnitude for a negative value when `sign`, else the
bit pattern; then the integer part as a `tapa::u<I + 1>` prints it, prefix
and leading `0` included, or the prefix and `0` when `I <= 0`; then, for a
nonzero fraction, a '.' and its exact decimal digits, or in base 2, 8 or 16
every one of its `W - I` bits in groups from the top, hex ending in `p0`:
`tapa::fixed<8, 4>(-1.5).to_string()` is `-0b01.1000`, `.to_string(16)` of
`1.5` is `0x1.8p0`. With `I > W` the integer part is the vendor's: the
pattern shifted up and cut back to `W + 1` bits. `os << x` prints the
decimal `to_string` rounded half up to the stream's precision in
significant digits, scientific when an integer needs more digits than that
(`1.23e+03` at precision 3) or a fraction starts with four or more zeros
(`9.91821e-05`), and pads it to the stream's width with its fill character as the vendor
does. The basefield plays no part. Where the vendor's output routine reads
past `-0`, TAPA prints `-0`. With a nonpositive precision no significant
digits remain, so TAPA prints `0` or `-0` according to the sign.

### `tapa::axis<T, WUser, WId, WDest>`

Vendor-agnostic AXI4-Stream packet, replacing `ap_axiu`/`ap_axis`. Parameterized by payload type, as the vendor's own `hls::axis` is: `ap_axiu<W, U, I, D>` becomes `tapa::axis<tapa::u<W>, U, I, D>` and `ap_axis<...>` becomes `tapa::axis<tapa::i<W>, ...>`.

```cpp
template <typename T, int WUser = 0, int WId = 0, int WDest = 0>
struct axis {
  T data;
  u<width_keep> keep;   // one bit per payload byte
  u<width_strb> strb;
  /* user */ last; /* id */ /* dest */
};
```

TDATA, TKEEP, TSTRB and TLAST are always present; TUSER, TID and TDEST are
present exactly when their width is non-zero. The layout is compatible with
`ap_axiu` for stream and mmap use. Accessing a disabled signal is inert.
`operator==` and `operator<<` are also provided.

The vendor's `EnableSignals` bit field, which turns TKEEP/TSTRB/TLAST off individually, has no portable form. `ap_axiu<W, U, I, D>` always has them.

### `tapa::wait()` / `tapa::wait(n)`

Yields one clock cycle on synthesis targets (lowered to the vendor `ap_wait()`), or `n` cycles for the overload (`ap_wait_n(n)`). Both are no-ops in software simulation, where tasks run as coroutines without a clock, and on the AI Engine. Use them in place of `ap_wait()` and `ap_wait_n()` to keep programs portable.

The simulation no-op is intentional: call `tapa::wait()` without a
`__SYNTHESIS__` guard so the same source works in software and synthesis.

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

End-of-transaction macros simplify consuming a stream until a sentinel marker is received. See [Streams](../concepts/streams.md#eot-loop-helper-macros) for the usage pattern.

| Macro | Description |
|-------|-------------|
| `TAPA_WHILE_NOT_EOT(stream)` | Loop body executes once per data element; loop exits when the EoT marker is seen. |
| `TAPA_WHILE_NEITHER_EOT(s1, s2)` | Two-stream variant; exits when either stream reaches EoT. |
| `TAPA_WHILE_NONE_EOT(s1, s2, s3)` | Three-stream variant. |

### Synthesis pragmas (C++ attributes)

These C++ attributes are recognised by TAPA and lowered to vendor pragmas during synthesis. They have no effect in software simulation, and they are how a TAPA program expresses synthesis directives without naming a vendor: write these instead of `#pragma HLS ...`.

In C++17, attributes on the same declaration or statement can share
the namespace prefix. For example, `[[using tapa: pipeline, unroll(2)]]`
on a loop lowers like `[[tapa::pipeline, tapa::unroll(2)]]`.

Use narrow string literals for a pipeline style such as
`[[tapa::pipeline("flp")]]` and for a macro name passed as the
`distance` argument of `dependence`. For an integer constant, tapacc keeps
the source spelling when available. If the constant is part of a larger
macro expansion with no separate source range, tapacc emits its expanded
tokens.

**On a statement.** Written on a loop, the attribute applies to *that* loop. `pipeline` and `unroll` must be written on the loop itself (or, for `pipeline`, on the function); the region attributes — `tripcount`, `flatten`, `latency`, `dependence`, `balance` — may also be written on an `if` (with braces, no `else`) or a bare block, applying to that region, which is what a bare pragma in the same position would have meant. A TAPA attribute on a subject it cannot lower to is a hard error, not a silent ignore. In code the preprocessor skips, which tapacc never parses, an attribute is removed with a remark instead: it takes no effect, whatever macros a vendor compiles the code with.

| Attribute | Lowers to | Description |
|-----------|-----------|-------------|
| `[[tapa::pipeline(II, style)]]` | `pipeline` | Pipeline the loop (or function) at initiation interval `II`. Both arguments are optional. The `style` is `"stp"` (stall), `"flp"` (flushable) or `"frp"` (free-running), the vendor default when omitted. `[[tapa::pipeline(false)]]` disables pipelining, just as `flatten(false)` disables flattening. TAPA emits `#pragma HLS pipeline off` for HLS and `chess_no_prepare_for_pipelining` for an [AI Engine loop](../howto/aie.md). |
| `[[tapa::unroll(factor)]]` | `unroll` | Unroll by `factor`; fully unroll when omitted. |
| `[[tapa::tripcount(min, max)]]` | `loop_tripcount` | Declare the loop's trip-count range. Estimation only — it does not change generated hardware. On the AI Engine it is a promise instead: see [AI Engine Tasks](../howto/aie.md). |
| `[[tapa::flatten(enable)]]` | `loop_flatten` | `false` (or `0`) disables flattening of the loop nest; omitted leaves the vendor's automatic flattening on. |
| `[[tapa::latency(min, max)]]` | `latency` | Constrain the latency of the loop or region. `max = 0` requests a combinational region. |
| `[[tapa::dependence(var, class, type, direction, dependent, distance)]]` | `dependence` | Describe a loop-carried dependence on `var`, in the vendor's argument order. `class` is `"array"`/`"pointer"`, `type` `"inter"`/`"intra"`, `direction` `"RAW"`/`"WAR"`/`"WAW"` — all validated at parse time; `dependent` non-zero asserts a real dependence at `distance` (a string for macro passthrough or an integer constant), the default asserts independence. All but `var` are optional; use `""` for a skipped position. |
| `[[tapa::balance]]` | `expression_balance` | Re-associate the expression tree in the region. |

**On a variable or parameter declaration.** These take the declaration they annotate; on a multi-declarator statement each variable gets its own pragma.

| Attribute | Lowers to | Description |
|-----------|-----------|-------------|
| `[[tapa::partition(type, factor, dim)]]` | `array_partition` | Partition an array using `"cyclic"`, `"block"` or `"complete"`. The optional `factor` and `dim` arguments are positional. With `"complete"`, tapacc rejects any explicit factor, including zero. To specify just the dimension, skip the factor with `-1`, as in `[[tapa::partition("complete", -1, 2)]]`. |
| `[[tapa::storage(type, impl, latency)]]` | `bind_storage` | Choose the memory the array binds to, e.g. `[[tapa::storage("RAM_2P", "URAM")]]`. |
| `[[tapa::aggregate]]` | `aggregate` | Pack a struct into a single wide word. |
| `[[tapa::bind_op(op, impl, latency)]]` | `bind_op` | Bind an operation to a specific implementation, e.g. `("mul", "dsp")`. |
| `[[tapa::array_map(instance, offset, orient)]]` | `array_map` | Map an array into a larger physical instance. `offset` is positional and optional — `-1` omits it. |
| `[[tapa::frame(N)]]` | — | On a stream parameter of a leaf task: the port moves whole frames of `N` elements, and `tapa analyze` rejects a stream that holds fewer, on every target. On the AI Engine the frames arrive in tile memory; final partial output frames are zero-padded. See [AI Engine Tasks](../howto/aie.md). |
| `[[tapa::ring(S)]]` | — | Sets the ring capacity to `S` frames (a power of two, default 4) for a top stream parameter that reaches a frame port or a `[[tapa::frame(N)]]` stream port. On an AI Engine top, an array gets `S` slots per lane on the VCK5000. GMIO ignores the setting. Only the Vitis flow uses rings. See [Frames from and to the host](../concepts/streams.md#frames-from-and-to-the-host). |

**On a function.**

| Attribute | Description |
|-----------|-------------|
| `[[tapa::target("hls")]]` | Build the task with HLS in the design's flow. This is the default; write it to keep a task off the AI Engine, including one an AI Engine upper task invokes. |
| `[[tapa::target("ignore")]]` | Mark a task for custom RTL replacement. TAPA generates a port-signature template but does not synthesize the task body. |
| `[[tapa::target("aie")]]` | Run the task on the Versal AI Engine array. On an upper task it is the default for the tasks below it that have no target of their own. See [AI Engine Tasks](../howto/aie.md). |

You can specify `target`, `frame`, and `ring` on any declaration of a task,
including a declaration in another translation unit. TAPA matches parameters
by position, even if a forward declaration renames them or omits their
names. A frame size on a function parameter pack applies to every port in
its expansion. If you specify any of these attributes more than once for a
task or parameter, the values must agree.

```admonish note
The `-1` sentinel in `partition` and `array_map` exists because the arguments are positional and zero is a meaningful value (`dim = 0` means *all* dimensions). Passing a dim where a factor is expected is silently accepted by the vendor and partitions the wrong dimension, so spell the sentinel rather than dropping the argument.
```

```admonish note
`tapa::reg<T>(x)` returns `x` through one pipeline register.
`tapa::reg<T, Depth>(x)` uses `Depth` stages for scalars and records alike,
with an initiation interval of one cycle. Depth zero passes `x` through
directly. The register forwards the value itself even for a record that
overloads unary `&`. Software simulation and the AI Engine return `x`
unchanged. `tapa::reg` replaces the hand-rolled
`HLS_REG` helper that vendor designs carry (a no-inline function with
`pipeline` and `interface ... register` pragmas). Note it is a real
register: a design whose `HLS_REG` registered only the return *interface*
will use more flip-flops after the switch.
```

```admonish note
One vendor construct has no attribute form: `#pragma HLS dataflow` *inside*
a leaf task, for concurrency between plain function calls. TAPA expresses
concurrency through the task graph, so the portable equivalent is to invoke
those functions as tasks (`tapa::task().invoke(...)`). Where a design
deliberately keeps a leaf task that drives its own internal stream, the
pragma stays and `tapa analyze` reports it as a remark.
```

```admonish tip
Function-level inlining is driven by the C++ `inline` keyword, not a TAPA
attribute. Mark a helper `inline` to inline it; omit the keyword to prevent
inlining. Do not hand-write HLS inline pragmas.
```

### `tapa::hls` sub-namespace

`tapa::hls::stream<T, N>` has hardware FIFO depth `N` (default 2) but
effectively infinite depth in software simulation. It is useful when
migrating leaf-local Vitis dataflow code because producers do not block on a
full software queue. `#include <tapa.h>` includes the alias.

This alias does not change TAPA task-port rules: a task boundary still uses
`tapa::istream<T>&` or `tapa::ostream<T>&`, not `stream` or `tapa::hls::stream`.
It is not necessary to replace leaf-local uses before synthesis, but switching
to `tapa::stream<T, N>` during debugging enforces the hardware depth in
software simulation and can expose backpressure bugs.
