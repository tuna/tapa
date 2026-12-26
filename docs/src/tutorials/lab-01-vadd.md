<a id="lab-1-vector-add"></a>

# Lab 1 — Vector addition

Change one computation in a running program and use the host to catch
the difference. Start with a working copy of
[vector addition](../start/first-run.md) and keep an unmodified copy
for later exercises.

## Design overview

Open `vadd.cpp`. Find the four `.invoke` calls at the end, then trace
element **1** through the graph. The host fills `a[1] = 1` and `b[1] = 2`.
What should each FIFO carry for that element?

```text
a[1] ── Mmap2Stream ── a_q ──┐
                             Add ── c_q ── Stream2Mmap ── c[1]
b[1] ── Mmap2Stream ── b_q ──┘
```

<a id="vecadd--the-top-level-task"></a>

## Start at the top task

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

`VecAdd` declares the connections. The four calls describe **four
concurrent instances**, even though two use the same function. The task
group waits for its joined children when the temporary is destroyed at
the end of the expression. Each child can stall independently.

The C++ identifier `a_q` refers to the FIFO. The string `"a"` gives it
a name in [stream logs](../start/first-debug.md#dump-stream-contents).

## `Mmap2Stream`

```cpp
void Mmap2Stream(tapa::mmap<const float> mmap, uint64_t n,
                 tapa::ostream<float>& stream) {
  for (uint64_t i = 0; i < n; ++i) {
    stream << mmap[i];
  }
}
```

Follow the first two calls. Each reader takes a read-only memory view
**by value** and an output endpoint **by reference**. At index 1, one
writes `1` to `a_q` and the other writes `2` to `b_q`. A full FIFO
blocks its writer. HLS may group consecutive memory accesses into bursts.

## `Add`

```cpp
void Add(tapa::istream<float>& a, tapa::istream<float>& b,
         tapa::ostream<float>& c, uint64_t n) {
  for (uint64_t i = 0; i < n; ++i) {
    c << (a.read() + b.read());
  }
}
```

This loop needs one value from **each** input per output. Both reads are
blocking. They pair the first value from each FIFO, then the second, and
so on. The second output is `3`. If the writer falls behind, `c_q` can
fill and stall `Add`. Eventually both readers can stall too. This is
[backpressure](../concepts/streams.md).

## `Stream2Mmap`

```cpp
void Stream2Mmap(tapa::istream<float>& stream, tapa::mmap<float> mmap,
                 uint64_t n) {
  for (uint64_t i = 0; i < n; ++i) {
    stream >> mmap[i];
  }
}
```

The writer consumes exactly `n` sums. When the second read succeeds,
it stores `3` at `c[1]`. The memory view permits writes.

## Host code

Open `vadd-host.cpp` and find the invocation.

```cpp
int64_t kernel_time_ns = tapa::invoke(
    VecAdd, FLAGS_bitstream, tapa::read_only_mmap<const float>(a),
    tapa::read_only_mmap<const float>(b), tapa::write_only_mmap<float>(c), n);
```

With an empty path the host runs the C++ simulation. On hardware, the
two read-only wrappers request input transfers. The write-only wrapper
requests a result transfer. These [host wrappers](../concepts/mmap.md#host-side-wrappers)
describe data movement separately from the kernel's `const` qualifiers.

## Make the check fail

In `Add`, replace the addition line with this subtraction.

```cpp
c << (a.read() - b.read());
```

Predict the first mismatch. Rebuild both source files and try four elements.

```bash
tapa g++ -- vadd.cpp vadd-host.cpp -o sub
./sub 4
```

The host still expects sums. Zero agrees, but the next three values fail
and the program exits with status 1.

```text
expected: 3, actual: -1
expected: 6, actual: -2
expected: 9, actual: -3
FAIL!
```

Now define the new operation for the independent check. Add this line at
the end of `vadd.h`. The host uses this macro if the header defines it.

```cpp
#define VADD_EXPECTED(a, b) ((a) - (b))
```

Repeat the build and run. Expect `PASS!`. Check the
[three streams](../start/first-debug.md#dump-stream-contents) with
`./sub 4`. Only the third column should have changed. Restore the
addition line and remove the macro before reusing this copy for other labs.

## Rules summary

- Keep arithmetic and loops in leaf tasks. Connect them in upper tasks.
- Pass `mmap` by value and directional streams by reference.
- Match the transfer count at both ends of each FIFO. Check your model
  with inputs that distinguish likely mistakes.
- Check the achieved initiation interval in the HLS report. Even a loop
  with `[[tapa::pipeline(1)]]` can stall on memory or stream handshakes.

Continue to [Lab 2](lab-02-async-mmap.md) to see memory requests and
responses as separate streams.
