# The programming model

A TAPA program describes a graph of C++ tasks. Each task can make
progress concurrently with its neighbors. The graph says **who can
communicate**. The stream and memory operations say **when data moves**.

## Why this exists

Consider the [vector addition example](../start/first-run.md). One
function reads values from memory. A second adds pairs. A third stores
the sums. If the reader had to finish before the adder started, the
intermediate storage would have to hold the whole input. Instead, the
adder can take the first pair while the readers fetch later values.

The programmer expresses that concurrency with task invocations. HLS
schedules the operations inside a leaf. TAPA connects the resulting
modules and builds the control logic for the graph.

## Mental model

```text
Host   ── tapa::invoke(VecAdd, path, …) ──► kernel boundary

        ┌────────────────── VecAdd ────────────────────────┐
a ─────►│ Mmap2Stream ── a_q ──┐                           │
        │                      Add ── c_q ── Stream2Mmap   ├──► c
b ─────►│ Mmap2Stream ── b_q ──┘                           │
        └──────────────────────────────────────────────────┘
```

| Part | Responsibility |
|---|---|
| Host | Own the buffers, choose the execution backend, start the kernel and check results. |
| Top task | Define the kernel boundary selected by `--top`. For the default `xilinx-vitis` target this is an upper task. |
| Upper task | Declare channels and instantiate children. An upper task can contain other upper tasks. |
| Leaf task | Perform arithmetic, memory accesses, loops and channel operations. |
| Stream | Transfer ordered values from one writer to one reader. Each end can block. |
| Memory map | Expose an addressable region. Independent tasks sharing a region must coordinate access. |

### Follow one stall

Suppose the writer is waiting for memory.

1. The adder can still write until `c_q` fills.
2. Its next blocking write waits for space. The adder eventually stops
   consuming pairs.
3. The input FIFOs fill and their readers of memory also stall.
4. When the writer accepts another sum, the graph can make progress again.

This propagation is **backpressure**. It is normal. A
[deadlock](../troubleshoot/deadlocks-and-hangs.md) occurs when the
remaining participants cannot satisfy each other's waits.

## Minimal correct example

The excerpts below are from the [complete runnable example](../start/first-run.md).
Use [Lab 1](../tutorials/lab-01-vadd.md) to inspect each leaf's loop and
check its element count.

### Kernel file (`vadd.cpp`)

```cpp
void VecAdd(tapa::mmap<const float> a, tapa::mmap<const float> b,
            tapa::mmap<float> c, uint64_t n) {
  tapa::stream<float> a_q("a");
  tapa::stream<float> b_q("b");
  tapa::stream<float> c_q("c");

  tapa::task()
      .invoke(Mmap2Stream, a, n, a_q)
      .invoke(Mmap2Stream, b, n, b_q)
      .invoke(Add, a_q, b_q, c_q, n)
      .invoke(Stream2Mmap, c_q, c, n);
}
```

Each call creates an instance. The two `Mmap2Stream` instances use
different memory views and FIFOs. The order of the calls sets up the
graph. It gives no guarantee about which instance will finish first.
By default the group waits for every child to finish. See
[detached tasks](tasks.md#detached-tasks) for the exception.

### Host file (`vadd-host.cpp`)

```cpp
int64_t kernel_time_ns = tapa::invoke(
    VecAdd, FLAGS_bitstream, tapa::read_only_mmap<const float>(a),
    tapa::read_only_mmap<const float>(b), tapa::write_only_mmap<float>(c), n);
```

The host supplies a backend path and describes the kernel's use of each
buffer. The return value is the reported kernel time in nanoseconds.
The example parses `--bitstream` into `FLAGS_bitstream`.

| What the host passes | What runs |
|---|---|
| Empty path | [C++ software simulation](../howto/software-simulation.md) |
| `.xo` or `.zip` containing supported RTL | [Fast RTL cosimulation](../howto/fast-cosim.md) |
| `.xclbin` built for `hw_emu` | [Vitis hardware emulation](../howto/vitis-cosim.md) |
| Hardware `.xclbin` | [An FPGA through XRT](../howto/build-and-run.md) |
| `.vbin` | [Alveo V80 through SLASH](../howto/v80.md), or simulation for a package linked with `--sim` |
| Package produced with `--aie-sim` | [An AI Engine simulator](../howto/aie.md) |

## Rules

Compile the host and kernel together for software simulation. Pass only
kernel sources to `tapa analyze` or `tapa compile`. Select one top per
compilation. See [multi-file designs](../howto/multi-file.md) for larger
projects.

| Argument | How a task receives it | How to return a result |
|---|---|---|
| Scalar such as `uint64_t n` | By value | A change is local. Send results through a FIFO or memory. |
| `tapa::istream<T>&` or `tapa::ostream<T>&` | By reference | Write to the output endpoint. |
| `tapa::mmap<T>` | By value, forwarding the parent's port | Write to a writable view. |
| `tapa::async_mmap<T>&` | By reference | Drive the [request and response channels](async-mmap.md) from a leaf. |

An upper task can declare channels, constants and local
[sequences](../reference/api.md#tapaseq), use `assert`, and construct one
task chain. A local copy of an `mmap` has no parent port to wire. Pass
the parameter itself. Keep earlier bindings unchanged in both declaration
initializers and the task chain. For example, `tapa::seq other{++next.pos};`
advances `next` in simulation while hardware still uses its declared start.

### Binding scalars to a child

- **Runtime values** must come from a parent parameter. Use the same type
  (aliases and cv qualifiers are ignored) or equal-width non-Boolean
  integers. `tapa::u<W>`, `tapa::i<W>`, their vendor equivalents and native
  `_BitInt(W)` count as `W`-bit integers. Forwarding preserves every bit,
  including the sign bit. Perform other conversions in a leaf.
- **Integer constant expressions** can be literals, named `constexpr`
  values or constant-initialized `const` integers. An enum port accepts only
  constants of its own enum type and keeps their underlying bits. A
  `const` runtime parameter remains a runtime value.
- **Conversions** of integer constants and `tapa::seq` indices use the
  destination floating-point format (including `_Float16`, `__bf16`,
  `float` and `double` where supported) or fixed-point scale, rounding
  and overflow modes. Binding `-3` to `tapa::fixed<13, 5>` gives
  `0x1d00`. A graph constant can occupy up to 64 bits.
- **User-defined conversions** run after analysis sees the original
  argument. For a custom record, forward a parent parameter of the
  record type, or pass the integer and construct the record in the leaf.
- **Floating-point constants**, including named `constexpr` and `const`
  values, are rejected as invocation arguments.

### Use explicit dimensions for interface handles

Analysis and software simulation share the C++ layouts of streams,
frame views and memory handles. A stream array carries its length in
its type. For example, `tapa::istreams<int, 2>` and `tapa::istreams<int, 3>`
have the same handle size in both modes. HLS uses arrays of two and
three ports, so the device sizes differ.

Keep task arguments, replica counts, packet fields and leaf branches
independent of a handle's `sizeof`, `alignof`, base subobject addresses
and implementation-specific type traits. Specify dimensions explicitly.
Use `tapa::widthof<T>()` for the bit width of element type `T`.
Upper tasks can also read [stream depth and length](../reference/api.md#streams).

Rebuild your C++ applications and libraries together after updating TAPA.

## Common mistakes

<a id="wrong-calling-the-top-level-task-directly-from-host-code"></a>
<a id="right-always-use-tapainvoke"></a>

Calling `VecAdd(...)` directly bypasses runtime backend selection, device
buffer setup and timing. Use `tapa::invoke` as the host entry point.
Inside the graph, use `.invoke` on the task group. If two branches must
run in a particular order, add a channel and define the handshake.

## See also

Read [tasks](tasks.md) for the hierarchy rules, [streams](streams.md)
for channel protocols, [memory maps](mmap.md) for buffer transfers, or
[compilation stages](compile-pipeline.md) for the generated files.
