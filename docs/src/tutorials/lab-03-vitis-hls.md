# Lab 3: Migrating from Vitis HLS

**Goal:** Port an existing Vitis HLS kernel to TAPA by replacing HLS-specific constructs with their TAPA equivalents.

**Prerequisites:** [Lab 1: Vector Addition](lab-01-vadd.md) and familiarity with the TAPA task model.

After this lab you will understand:
- The mechanical substitutions that cover most Vitis HLS kernels
- Why the dataflow-in-a-loop pattern must be restructured in TAPA
- How `tapa::hls::stream` supports incremental migration of large codebases

---

## Quick reference: Vitis HLS → TAPA

| Vitis HLS | TAPA | Notes |
|-----------|------|-------|
| `#include <hls_stream.h>` | `#include <tapa.h>` | TAPA includes its own stream types |
| `T* port` + `#pragma HLS INTERFACE m_axi` | `tapa::mmap<T> port` (by value) | Remove all `m_axi` pragmas |
| `hls::stream<T>&` | `tapa::istream<T>&` or `tapa::ostream<T>&` | Direction is explicit in TAPA |
| `#pragma HLS dataflow` + direct calls | `tapa::task().invoke(...)` | Tasks run concurrently |
| Top function contains computation | Move computation into child tasks | TAPA upper-level tasks are orchestration-only |
| `hls::stream<T>` local variable | `tapa::stream<T>` local variable | Same syntax; depth is enforced during software simulation (default depth: 2) |

### Types, waits and registers

| Vitis HLS | TAPA | Notes |
|-----------|------|-------|
| `#include <ap_int.h>` | `#include <tapa.h>` | Not needed at all in software simulation |
| `ap_uint<W>` / `ap_int<W>` | `tapa::u<W>` / `tapa::i<W>` | Self-implemented for the host; aliases the vendor type when synthesizing |
| `ap_fixed<W, I, Q, O, N>` / `ap_ufixed<...>` | `tapa::fixed<W, I, Q, O, N>` / `tapa::ufixed<...>` | Same for the modes: `AP_RND` is `tapa::q_mode::rnd`, `AP_SAT` is `tapa::o_mode::sat` |
| `ap_axiu<W, U, I, D>` / `ap_axis<...>` | `tapa::axis<tapa::u<W>, U, I, D>` / `tapa::axis<tapa::i<W>, ...>` | Parameterized by payload type, as the vendor's own `hls::axis` is |
| `hls_vector.h`, `hls::vector<T, N>` | `tapa::vec_t<T, N>` | |
| `ap_wait()` | `tapa::wait()` | |
| `ap_wait_n(n)` | `tapa::wait(n)` | |
| a hand-rolled `HLS_REG` helper | `tapa::reg(x)`, `tapa::reg<T, Depth>(x)` | A real pipeline register — see the note in the [API reference](../reference/api.md) if yours registered only the return interface |

### Pragmas

Every directive below becomes a C++ attribute; the full grammar is in the
[API reference](../reference/api.md). `tapa analyze` reports a remark for
each vendor pragma it still sees and names the portable form. For example,
`#pragma HLS stream variable = handoff depth = 8` maps to
`tapa::stream<T, 8>`. Only a separate `off` qualifier changes that
recommendation.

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
| `#pragma HLS interface ...` | nothing — TAPA synthesizes the top interface |
| `#pragma HLS stream variable = q depth = N` | the depth template argument, `tapa::stream<T, N>` |

```admonish note
`inline region` names a region rather than a function, so there is no
attribute for it. Where the region is exactly one call — the usual case —
marking the callee `inline` is equivalent: the callee is inlined into that
call site, which is what the region asked for. Where the region spans more
than one call, split it or accept the wider scope.
```

```admonish warning
Some vendor constructs have no portable form, and `tapa analyze` says so
rather than suggesting one: `#pragma HLS stream ... off` (a stream that is
not a FIFO), `#pragma HLS dataflow` *inside* a leaf task, and every
`#pragma HLS` directive absent from the table above, which passes to the
vendor as-is. They must remain vendor-specific, so portability is limited;
expect the remark.
```

```admonish note title="An unqualified `reg` becomes ambiguous"
Vitis declares `reg` at global scope in `utils/x_hls_utils.h`, and TAPA
declares `tapa::reg`. While the argument is an `ap_*` type, an unqualified
`reg(x)` finds only the vendor's. Once the argument moves into namespace
`tapa` — the moment a value becomes a `tapa::ufixed` or a `tapa::u<W>` —
argument-dependent lookup finds `tapa::reg` too and the call stops
compiling.

They are not the same function. The vendor's is `PIPELINE II=1` plus
`LATENCY min=1 max=1` and `INLINE off`; `tapa::reg` is a `volatile`
protocol-region shim with a depth parameter. Qualify the call for the one
you meant rather than letting the lookup decide, and if you switch, expect
the hardware to change.
```

---

## Example 1: Basic VecAdd migration

The full before and after files are at [example_1_before.cpp](code/vitis-hls/example_1_before.cpp) and [example_1_after.cpp](code/vitis-hls/example_1_after.cpp).

### Step 1: Replace the include

```diff
-#include <hls_stream.h>
-#include <hls_vector.h>
+#include <tapa.h>
```

The migrated example uses `tapa::vec_t` and TAPA streams, so it builds for
both synthesis and self-contained software simulation. Vendor headers remain
available to Vitis HLS, but using them prevents the host build from being
vendor-independent; `tapa analyze` reports recognized vendor constructs as
remarks.

### Step 2: Replace pointer arguments with `tapa::mmap<T>`

Vitis HLS uses raw pointers annotated with `#pragma HLS INTERFACE m_axi` to indicate off-chip memory. TAPA replaces this with `tapa::mmap<T>` passed by value, and no pragma is needed:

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

### Step 3: Replace `hls::stream<T>&` with directional TAPA streams

Vitis HLS `hls::stream<T>&` is direction-agnostic—the same type is used for
a producer or consumer parameter. TAPA makes the endpoint direction explicit:

```diff
-void compute_add(hls::stream<hls::vector<uint32_t, NUM_WORDS>>& in1_stream,
-                 hls::stream<hls::vector<uint32_t, NUM_WORDS>>& in2_stream,
-                 hls::stream<hls::vector<uint32_t, NUM_WORDS>>& out_stream,
+void compute_add(tapa::istream<tapa::vec_t<uint32_t, NUM_WORDS>>& in1_stream,
+                 tapa::istream<tapa::vec_t<uint32_t, NUM_WORDS>>& in2_stream,
+                 tapa::ostream<tapa::vec_t<uint32_t, NUM_WORDS>>& out_stream,
```

Use `tapa::istream<T>&` for streams the task reads from, and `tapa::ostream<T>&` for streams the task writes to. The `read()` and `<<` operators work the same as in Vitis HLS.

### Step 4: Replace local `hls::stream<T>` declarations

Local streams declared inside the top-level function become `tapa::stream<T>`:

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

### Step 5: Replace `#pragma HLS dataflow` with `tapa::task().invoke(...)`

Vitis HLS uses `#pragma HLS dataflow` to signal that a sequence of direct function calls should run as concurrent processes. TAPA replaces this with an explicit task graph:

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

All tasks in a `tapa::task().invoke(...)` chain run concurrently. The top-level function becomes pure orchestration — it declares streams, then hands everything off to child tasks.

---

## Example 2: Dataflow-in-a-loop

The full before and after files are at [example_2_before.cpp](code/vitis-hls/example_2_before.cpp) and [example_2_after.cpp](code/vitis-hls/example_2_after.cpp).

Vitis HLS permits `#pragma HLS dataflow` inside a for loop. Each iteration starts a new concurrent dataflow region:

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
task:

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

The top-level task then becomes:

```cpp
void vadd(...) {
  tapa::stream<...> in1_stream(...);
  tapa::stream<...> in2_stream(...);
  tapa::stream<...> out_stream(...);

  tapa::task()
      .invoke(load_input, in1, in1_stream, size)
      .invoke(load_input, in2, in2_stream, size)
      .invoke(compute_add, in1_stream, in2_stream, out_stream, size)
      .invoke(store_result, out, out_stream, size);
}
```

Each child runs its own loop for the full transaction, so there is no
outer-loop barrier to reproduce. Stream handshakes still synchronize data
production and consumption.

---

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

---

**Next step:** [Lab 4: Custom RTL Modules](lab-04-custom-rtl.md)
