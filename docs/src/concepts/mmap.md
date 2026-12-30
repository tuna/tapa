<a id="memory-access-mmap"></a>

# Memory maps

A `tapa::mmap<T>` gives a kernel an addressable view of memory. In a
leaf, `mem[i]` accesses element `i`. In programmable logic, HLS maps
the access to AXI4 memory transactions.

<a id="why-this-exists"></a>

## Choose a memory interface

| Access pattern | Interface | Example |
|---|---|---|
| Index a single region | `tapa::mmap<T>` | Read the two vectors in [Lab 1](../tutorials/lab-01-vadd.md). |
| Issue requests before previous reads return | `tapa::async_mmap<T>&` | Overlap reads and writes in [Lab 2](../tutorials/lab-02-async-mmap.md). |
| Distribute independent regions among replicas | `tapa::mmaps<T, N>` | Pass each bank to a different worker. |
| Address a logical range across channels | [`tapa::hmap`](../reference/api.md#tapahmapt-chan_count-chan_size) | See [the matrix-vector example](https://tapa.build/examples/#gemv). |

Start with a plain memory map if HLS can schedule the requests. It can
pipeline and burst suitable patterns.

<a id="mental-model"></a>

## Trace an input from top to leaf

The upper task forwards a port. The leaf receives the view by value
and chooses which elements to read.

```cpp
void Mmap2Stream(tapa::mmap<const float> mem, uint64_t n,
                 tapa::ostream<float>& stream) {
  for (uint64_t i = 0; i < n; ++i) {
    stream << mem[i];   // array subscript operator
  }
}
```

The invocation `.invoke(Mmap2Stream, a, n, a_q)` connects the parent's
`a` parameter to `mem`. Each iteration reads one element and sends it to
the consumer of `a_q`. Passing a view by value does not copy the buffer.

## Host-side wrappers

Choose a wrapper from the **kernel's** perspective. The runtime uses
the direction to decide which host buffers to transfer.

| Wrapper | Kernel view | Host-to-device before execution | Device-to-host after execution |
|---------|-------------|---------------------------------|--------------------------------|
| `tapa::read_only_mmap<T>(vec)` | Reads the buffer | Yes | No |
| `tapa::write_only_mmap<T>(vec)` | Writes the buffer | No | Yes |
| `tapa::read_write_mmap<T>(vec)` | Reads and writes | Yes | Yes |
| `tapa::placeholder_mmap<T>(vec)` | Leaves the host's data unused | No | No |

The kernel task still receives a plain `mmap<T>` or `mmaps<T, N>` parameter.
Use `const` on the element type when the kernel needs a read-only view.
The transfer wrapper alone adds no C++ access restrictions. Host views
created with `slice`, `vectorized` or `reinterpret` keep the transfer mode.

If you pass a named `mmap` or `mmaps` without a direction tag, the
runtime transfers writable elements both ways and `const` elements only
to the device. The host buffer's element type sets this default, even
if the kernel parameter adds `const`.

For host buffers with `const` elements, the only wrappers you can pass
to `tapa::invoke` are `read_only` and `placeholder`. The other directions
would write results back into read-only storage.

An empty buffer is valid for a zero-element run. On hardware and in
SLASH simulation the runtime supplies a one-page placeholder without
transferring data. Make sure the kernel performs no accesses for that run.

In vector addition, the result buffer has no useful initial value.
The runtime needs to send the inputs and retrieve just the result.

```cpp
tapa::invoke(
    VecAdd, FLAGS_bitstream,
    tapa::read_only_mmap<const float>(a),
    tapa::read_only_mmap<const float>(b),
    tapa::write_only_mmap<float>(c),
    n);
```

## Aligned allocator

XRT can use a page-aligned host buffer directly on a PCIe card. Give the
vector a `tapa::aligned_allocator<T>` to avoid an alignment-related copy.
The buffer also satisfies the alignment of `T` if that exceeds a page.

```cpp
std::vector<float, tapa::aligned_allocator<float>> a(n);
std::vector<float, tapa::aligned_allocator<float>> b(n);
std::vector<float, tapa::aligned_allocator<float>> c(n);
```

On an embedded Arm host such as the VCK190, the device also needs a
physically contiguous buffer. Alignment alone cannot guarantee this
across pages. TAPA stages buffers larger than 4 KiB through XRT-owned
memory on AArch64, even when the host pointer is aligned. Transfer
directions still follow the `mmap` access mode.

## Shared mmap

The same `mmap` argument can be passed to multiple child tasks, or to several
ports of one task, which share it as separate tasks do. Give each task or
port a disjoint region or add synchronization when sharing. Here one buffer
is split into regions by an `offset` argument, and two instances of the same
leaf task read different regions of it:

```cpp
// Leaf task: reads the region starting at element n * offset.
void Mmap2Stream(tapa::mmap<float> mem, int offset, uint64_t n,
                 tapa::ostream<float>& stream) {
  for (uint64_t i = 0; i < n; ++i) {
    stream.write(mem[n * offset + i]);
  }
  stream.close();
}

void Load(tapa::mmap<float> srcs, uint64_t n,
          tapa::ostream<float>& a, tapa::ostream<float>& b) {
  tapa::task()
      .invoke(Mmap2Stream, srcs, 0, n, a)
      .invoke(Mmap2Stream, srcs, 1, n, b);
}
```

The [shared-memory example](https://github.com/tuna/tapa/tree/main/tests/functional/shared-mmap)
includes the matching consumers and host.

Keep writes to shared addresses ordered by an explicit protocol. Two
unordered accesses to the same address can race when one is a write.

### Avoid a shared read stall

The hardware shares one read data channel for a memory map. Consider
two readers of separate regions.

1. Task A issues asynchronous reads and waits for a message from B before
   draining `read_data`.
2. Task B needs to finish its own reads before sending that message.
3. If A's unread responses fill the shared channel ahead of B's, neither
   task can proceed. Software simulation can miss this stall.

Drain outstanding reads while waiting for the other task. See
[non-blocking memory access](async-mmap.md#minimal-correct-example).

## mmap arrays

Use `tapa::mmaps<T, N>` for `N` separate regions. The corresponding host
wrappers are `read_only_mmaps`, `write_only_mmaps` and `read_write_mmaps`.
In the following excerpts `M` is the number of regions in each array.

```cpp
// Host side
tapa::invoke(VecAdd, FLAGS_bitstream,
             tapa::read_only_mmaps<float, M>(a),
             tapa::read_only_mmaps<float, M>(b),
             tapa::write_only_mmaps<float, M>(c), n);

// Kernel side
void VecAdd(tapa::mmaps<float, M> a, tapa::mmaps<float, M> b,
            tapa::mmaps<float, M> c, uint64_t n) { /* ... */ }
```

### How the compiler distributes regions

Only an upper task can take `mmaps`. Passing the array to an individual
`mmap<T>` parameter selects the next region. A child upper task can also
accept the whole array with the same `mmaps<T, N>` type. It hands out
regions starting at the first, independent of its parent's position.
An `hmap` similarly passes whole to an `hmap` of the same type.
`tapa synth` rejects a `mmaps` port on a leaf.

### Hardware names

A numbered lane keeps its hardware name even if another memory or frame
ring has that name in C++. For example, `mmaps<int, 2> a` and `mmap<int> a_0`
use `m_axi_a_0`, `m_axi_a_1` and `m_axi_a_0_tapa`. TAPA repeats the suffix
until the new name is free. Host argument order stays the same. Rebuild
older designs with this collision from `tapa analyze` through packaging
and relink them before use. Earlier RTL could connect both memories to
one bus.

An empty `mmaps<T, 0>` can pass through as a whole array or supply a call
with zero replicas. Both `tapa analyze` and software simulation report an
error if a task tries to bind an individual `mmap<T>` port to this array.

## Rules

- Take `mmap<T>` by value. Forward the enclosing task's parameter
  directly. Declare buffers on the host and use them through the ports.
- Make the transfer directions match the kernel accesses. Use
  `read_write_mmap` for a buffer that contains input and receives results.
- Align each device base address to **64 bytes** and, for `async_mmap`,
  to a whole element. A 512-bit `tapa::vec_t<float, 16>` needs 64 bytes of
  alignment. A 1024-bit `async_mmap` needs 128 bytes. TAPA, XRT and the
  cosimulators provide this alignment. Supply it too if you program kernel
  addresses directly.

## Common mistakes

| Observation | What to check |
|---|---|
| The analyzer rejects a memory port | Use `tapa::mmap<float> mem`. The asynchronous form takes a reference. |
| A result is correct in simulation but unchanged on the host after a board run | Check the copy-back column in the [wrapper table](#host-side-wrappers). |
| A replicated task runs out of regions | Count every replica and every individual port bound to that array. |

## See also

Read [asynchronous memory](async-mmap.md) for explicit request control or
[performance tuning](../howto/performance-tuning.md) for measurement.
