<a id="lab-3-migrating-from-vitis-hls"></a>

# Lab 3 — Migrate from Vitis HLS

Port a 512-bit vector addition kernel and check its extracted task graph.
You need [TAPA](../start/installation.md) to analyze the result. You can
read the Vitis input files without installing the vendor headers.

## Set a baseline

Download [the first input](code/vitis-hls/example_1_before.cpp).
Open `vadd`. Write down the producer, consumer and number of transfers
for each local stream before editing anything. One value here contains
**16 unsigned 32-bit integers**. `size` in this example counts vectors.
The second example uses a different convention.

Use the tables as a reference or [follow the edits](#example-1-a-vector-adder)
directly.

<a id="quick-reference-vitis-hls--tapa"></a>

## Translate the interfaces

| Vitis HLS | TAPA | Notes |
|-----------|------|-------|
| `#include <hls_stream.h>` | `#include <tapa.h>` | TAPA includes its own stream types |
| `T* port` + `#pragma HLS INTERFACE m_axi` | `tapa::mmap<T> port` (by value) | Remove all `m_axi` pragmas |
| `hls::stream<T>&` | `tapa::istream<T>&` or `tapa::ostream<T>&` | Direction is explicit in TAPA |
| `#pragma HLS dataflow` + direct calls | `tapa::task().invoke(...)` | Tasks run concurrently |
| Top function contains computation | Move computation into child tasks | TAPA upper-level tasks are orchestration-only |
| `hls::stream<T>` local variable | `tapa::stream<T>` local variable | Software simulation enforces the declared depth (default 2) |

### Types, waits and registers

| Vitis HLS | TAPA | Notes |
|-----------|------|-------|
| `#include <ap_int.h>` | `#include <tapa.h>` | Host simulation uses TAPA’s implementation |
| `ap_uint<W>` / `ap_int<W>` | `tapa::u<W>` / `tapa::i<W>` | TAPA supplies the host implementation and uses vendor types for synthesis |
| `ap_fixed<W, I, Q, O, N>` / `ap_ufixed<...>` | `tapa::fixed<W, I, Q, O, N>` / `tapa::ufixed<...>` | Map `AP_RND` to `tapa::q_mode::rnd` and `AP_SAT` to `tapa::o_mode::sat` |
| `ap_axiu<W, U, I, D>` / `ap_axis<...>` | `tapa::axis<tapa::u<W>, U, I, D>` / `tapa::axis<tapa::i<W>, ...>` | Parameterized by payload type, as the vendor's own `hls::axis` is |
| `hls_vector.h`, `hls::vector<T, N>` | `tapa::vec_t<T, N>` | Check units at the host boundary. |
| `ap_wait()` | `tapa::wait()` | Single wait |
| `ap_wait_n(n)` | `tapa::wait(n)` | Counted wait |
| a hand-rolled `HLS_REG` helper | `tapa::reg(x)`, `tapa::reg<T, Depth>(x)` | A real pipeline register — see the note in the [API reference](../reference/api.md) if yours registered only the return interface |

### Pragmas

Use `tapa analyze` to locate remaining vendor pragmas. Read the remarks
for their portable forms and consult the [attribute reference](../reference/api.md)
for the full grammar. For example, `#pragma HLS stream variable = handoff depth = 8`
selects `tapa::stream<T, 8>`. Only a separate `off` qualifier changes
that recommendation.

| Vitis HLS | TAPA |
|-----------|------|
| `#pragma HLS pipeline II = N` | `[[tapa::pipeline(N)]]` on the loop, or on the function when the pragma was at function scope |
| `#pragma HLS pipeline off` | `[[tapa::pipeline(false)]]` |
| `#pragma HLS pipeline II = N enable_flush` | `[[tapa::pipeline(N, "flp")]]` — Vitis deprecated `enable_flush` in favour of `style = flp` |
| `#pragma HLS unroll [factor = N]` | `[[tapa::unroll]]` / `[[tapa::unroll(N)]]` |
| `#pragma HLS loop_tripcount min = A max = B` | `[[tapa::tripcount(A, B)]]` |
| `#pragma HLS loop_flatten off` | `[[tapa::flatten(false)]]` |
| `#pragma HLS latency min = A max = B` | `[[tapa::latency(A, B)]]` |
| `#pragma HLS dependence variable = v ...` | `[[tapa::dependence("v", ...)]]` |
| `#pragma HLS expression_balance` | `[[tapa::balance]]` |
| `#pragma HLS array_partition variable = a complete dim = D` | `[[tapa::partition("complete", -1, D)]]` on the declaration |
| `#pragma HLS bind_storage variable = a type = T impl = I` | `[[tapa::storage("T", "I")]]` |
| `#pragma HLS resource variable = a core = C` | `[[tapa::storage(...)]]` (legacy spelling) |
| `#pragma HLS aggregate variable = a` | `[[tapa::aggregate]]` |
| `#pragma HLS array_map variable = a instance = i` | `[[tapa::array_map("i", -1)]]` |
| `#pragma HLS bind_op variable = a op = o impl = i` | `[[tapa::bind_op("o", "i")]]` |
| `#pragma HLS inline` on a helper | the `inline` keyword on that helper |
| `#pragma HLS inline off` on a helper | *omit* the `inline` keyword |
| `#pragma HLS inline region` at a call site | mark the **callee** `inline` |
| `#pragma HLS interface ...` | Remove this directive. TAPA synthesizes the top interface. |
| `#pragma HLS stream variable = q depth = N` | the depth template argument, `tapa::stream<T, N>` |

`inline region` covers a region. When it covers exactly one call, mark the
callee `inline`. For several calls, split the region or account for the
wider scope.

```admonish warning title="Check directives with no portable form"
A stream with `off`, a `dataflow` region inside a leaf, and vendor
directives outside the table can still tie the design to Vitis. Check
the analyzer's remarks. Unsupported directives pass through to the vendor.
```

```admonish note title="Qualify register helpers"
Vitis declares `reg` at global scope in `utils/x_hls_utils.h`, and TAPA
declares `tapa::reg`. While the argument is an `ap_*` type, an unqualified
`reg(x)` finds only the vendor's. Once the argument moves into namespace
`tapa` — the moment a value becomes a `tapa::ufixed` or a `tapa::u<W>` —
argument-dependent lookup finds `tapa::reg` too and the call stops
compiling.

The vendor's `reg` uses `PIPELINE II=1`, `LATENCY min=1 max=1` and
`INLINE off`. `tapa::reg<T, Depth>` sets the latency to `Depth` and
passes the value through a `volatile` copy and a wait at each stage.
Qualify the call to select the intended function. Switching functions can
change the hardware.
```

<a id="example-1-basic-vecadd-migration"></a>

## Example 1. A vector adder

Save a working copy of [the Vitis kernel](code/vitis-hls/example_1_before.cpp)
as `example_1_after.cpp`. Follow the changes below, including the pragmas
on the loops. Compare the result to the [complete port](code/vitis-hls/example_1_after.cpp).

<a id="step-1-replace-the-include"></a>

### Step 1. Replace the includes

```diff
-#include <hls_stream.h>
-#include <hls_vector.h>
+#include <tapa.h>
```

The migrated example uses `tapa::vec_t` and TAPA streams, so it builds for
both synthesis and self-contained software simulation. Vendor headers remain
available to Vitis HLS, but using them prevents the host build from being
vendor-independent. `tapa analyze` reports recognized vendor constructs as
remarks.

### Step 2. Replace pointer arguments with `tapa::mmap<T>`

Change the function signatures at both ends of each memory connection.

```diff
-void load_input(hls::vector<uint32_t, NUM_WORDS>* in,
+void load_input(tapa::mmap<tapa::vec_t<uint32_t, NUM_WORDS>> in,
```

```diff
-  hls::vector<uint32_t, NUM_WORDS>* in1,
-  hls::vector<uint32_t, NUM_WORDS>* in2,
-  hls::vector<uint32_t, NUM_WORDS>* out, int size) {
-#pragma HLS INTERFACE m_axi port = in1 bundle = gmem0
-#pragma HLS INTERFACE m_axi port = in2 bundle = gmem1
-#pragma HLS INTERFACE m_axi port = out bundle = gmem0
+  tapa::mmap<tapa::vec_t<uint32_t, NUM_WORDS>> in1,
+  tapa::mmap<tapa::vec_t<uint32_t, NUM_WORDS>> in2,
+  tapa::mmap<tapa::vec_t<uint32_t, NUM_WORDS>> out, int size) {
```

`tapa::mmap<T>` supports element-indexed reads and writes (`mem[i]`) just like a pointer, so the body of each task usually does not need to change.

### Step 3. Replace `hls::stream<T>&` with directional TAPA streams

Choose the direction from the operations performed by each task.

```diff
-void compute_add(hls::stream<hls::vector<uint32_t, NUM_WORDS>>& in1_stream,
-                 hls::stream<hls::vector<uint32_t, NUM_WORDS>>& in2_stream,
-                 hls::stream<hls::vector<uint32_t, NUM_WORDS>>& out_stream,
+void compute_add(tapa::istream<tapa::vec_t<uint32_t, NUM_WORDS>>& in1_stream,
+                 tapa::istream<tapa::vec_t<uint32_t, NUM_WORDS>>& in2_stream,
+                 tapa::ostream<tapa::vec_t<uint32_t, NUM_WORDS>>& out_stream,
```

Use `tapa::istream<T>&` for streams the task reads from, and `tapa::ostream<T>&` for streams the task writes to. The `read()` and `<<` operators work the same as in Vitis HLS.

### Step 4. Replace local `hls::stream<T>` declarations

Declare a FIFO for each edge in the top task.

```diff
-  hls::stream<hls::vector<uint32_t, NUM_WORDS>> in1_stream("input_stream_1");
-  hls::stream<hls::vector<uint32_t, NUM_WORDS>> in2_stream("input_stream_2");
-  hls::stream<hls::vector<uint32_t, NUM_WORDS>> out_stream("output_stream");
+  tapa::stream<tapa::vec_t<uint32_t, NUM_WORDS>> in1_stream("input_stream_1");
+  tapa::stream<tapa::vec_t<uint32_t, NUM_WORDS>> in2_stream("input_stream_2");
+  tapa::stream<tapa::vec_t<uint32_t, NUM_WORDS>> out_stream("output_stream");
```

`tapa::stream<T>` accepts a name string for the same debugging purpose as `hls::stream<T>`. To set a custom depth, use `tapa::stream<T, DEPTH>`. For stream arrays, use `tapa::streams<T, ARRAY_SIZE, DEPTH>`.

```admonish note
The default stream depth in TAPA is 2, matching the Vitis HLS default. Unlike Vitis HLS, TAPA enforces the depth during software simulation, which helps catch backpressure bugs before synthesis.
```

### Step 5. Replace `#pragma HLS dataflow` with `tapa::task().invoke(...)`

Replace the dataflow region with four task instances.

```diff
-#pragma HLS dataflow
-  load_input(in1, in1_stream, size);
-  load_input(in2, in2_stream, size);
-  compute_add(in1_stream, in2_stream, out_stream, size);
-  store_result(out, out_stream, size);
+  tapa::task()
+      .invoke(load_input, in1, in1_stream, size)
+      .invoke(load_input, in2, in2_stream, size)
+      .invoke(compute_add, in1_stream, in2_stream, out_stream, size)
+      .invoke(store_result, out, out_stream, size);
```

The readers, adder and writer can now make progress independently.
Before checking the result, replace the three loop pragmas with
`[[tapa::pipeline(1)]]` immediately before the corresponding `for` loops.

### Check your graph

```bash
tapa -w work.1 analyze --top vadd -f example_1_after.cpp
ls work.1/tapa.json
```

The name `vadd` is lowercase here. In `work.1/tapa.json`, inspect the
`tasks` field of the `vadd` entry. Expect two `load_input` instances,
one `compute_add` and one `store_result`. The three FIFOs carry 512-bit
vectors. Check that each endpoint has the direction you wrote down.

<a id="example-2-dataflow-in-a-loop"></a>

## Example 2 — A dataflow region inside a loop

Open [the second Vitis kernel](code/vitis-hls/example_2_before.cpp).
Here `size` counts scalar words. The code divides by `NUM_WORDS` before
starting a dataflow region for each vector.

```cpp
// Vitis HLS: dataflow region restarts each iteration
size /= NUM_WORDS;
for (int i = 0; i < size; i++) {
#pragma HLS dataflow
  load_input(in1, in1_stream, i);
  load_input(in2, in2_stream, i);
  compute_add(in1_stream, in2_stream, out_stream);
  store_result(out, out_stream, i);
}
```

TAPA does not allow computation in upper-level tasks. When the top is an
upper-level task, as required by `xilinx-vitis`, it cannot contain the loop
or `size /= NUM_WORDS`. Move the loop and the size calculation into each child
task. This is the reader.

```cpp
// TAPA: loop lives in the child tasks
void load_input(tapa::mmap<tapa::vec_t<uint32_t, NUM_WORDS>> in,
                tapa::ostream<tapa::vec_t<uint32_t, NUM_WORDS>>& inStream,
                int size) {
  size /= NUM_WORDS;
  [[tapa::pipeline(1)]]
  for (int i = 0; i < size; i++) {
    inStream << in[i];
  }
}
```

Keep the same four `.invoke` calls as in example 1 and pass the original
scalar count to each. All four children must agree on the number of
iterations. For `size = 64` they each process **four** vectors. The
integer division drops any incomplete tail. Pad inputs or handle the
remainder explicitly when adapting this example.

Download [the second port](code/vitis-hls/example_2_after.cpp) and
compare the two graphs.

```bash
tapa -w work.2 analyze --top vadd -f example_2_after.cpp
diff -u example_1_after.cpp example_2_after.cpp
```

The graph has the same four instances. The source diff should show the
size conversion inside the leaf tasks. Handshakes control progress.
If your original loop depended on a barrier between iterations, check
that dependency explicitly before using this transformation.

## HLS-compat helpers for incremental migration

`tapa::hls::stream<T, N>` aliases `tapa::stream<T, N>` with effectively
infinite depth in software simulation. Its hardware depth remains `N`
(default 2). It is useful when migrating local Vitis dataflow code before you
have tuned queue depths. The complete
[example_1_hls_compat.cpp](code/vitis-hls/example_1_hls_compat.cpp) shows the
same migrated design with this alias for its three local channels.

```cpp
// Finite depth in hardware; effectively infinite in software simulation.
tapa::hls::stream<float> s("s");
```

This alias does not relax task-port rules. A TAPA task boundary still uses
`tapa::istream<T>&` for a reader and `tapa::ostream<T>&` for a writer, not
`tapa::hls::stream<T>&`. There is no need to replace local compatibility
channels before synthesis. To test hardware backpressure during software
simulation, change them to `tapa::stream<T, N>` so the simulation enforces `N`.

**Check a real input before synthesis.** Compare the port with a known
result using the [same host pattern as Lab 1](lab-01-vadd.md#host-code).
Graph extraction alone cannot detect arithmetic differences.

Continue to [Lab 4](lab-04-custom-rtl.md) to replace a task with RTL.
