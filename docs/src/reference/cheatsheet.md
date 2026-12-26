# C++ quick reference

Use the first two sections to build a working two-task kernel. It copies
four numbers through a FIFO and checks every output. For individual types,
jump to [streams](#stream-types), [memory](#memory-types) or
[attributes](#synthesis-attributes). See the [C++ API](api.md) for overloads.

## Task structure

Create three files in an empty directory. Start with **`kernel.h`** so
both translation units agree on the top signature.

```cpp
#pragma once

#include <cstdint>
#include <tapa.h>

void Top(tapa::mmap<const float> src, tapa::mmap<float> dst, uint64_t n);
```

Put the task definitions in **`kernel.cpp`**. `Load` and `Store` can
run concurrently. Both loops transfer exactly `n` elements. `Top` only
creates the channel and connects the tasks.

```cpp
#include "kernel.h"

void Load(tapa::mmap<const float> mem, uint64_t n, tapa::ostream<float>& q) {
  for (uint64_t i = 0; i < n; ++i) q.write(mem[i]);
}

void Store(tapa::istream<float>& q, tapa::mmap<float> mem, uint64_t n) {
  for (uint64_t i = 0; i < n; ++i) mem[i] = q.read();
}

void Top(tapa::mmap<const float> src, tapa::mmap<float> dst, uint64_t n) {
  tapa::stream<float> q("q");
  tapa::task().invoke(Load, src, n, q).invoke(Store, q, dst, n);
}
```

## Host code

Save this as **`host.cpp`**. The host owns the input and output buffers.
An empty bitstream path selects software simulation.

```cpp
#include <iostream>
#include <vector>

#include <gflags/gflags.h>

#include "kernel.h"

DEFINE_string(bitstream, "", "Path to a compiled kernel");

int main(int argc, char** argv) {
  gflags::ParseCommandLineFlags(&argc, &argv, true);
  std::vector<float> input{1, 2, 3, 4};
  std::vector<float> output(input.size());
  const uint64_t n = input.size();

  tapa::invoke(Top, FLAGS_bitstream,
               tapa::read_only_mmap<const float>(input),
               tapa::write_only_mmap<float>(output), n);
  if (output != input) {
    std::cerr << "FAIL!\n";
    return 1;
  }
  std::cout << "PASS!\n";
  return 0;
}
```

## Build and run

With [TAPA and g++ installed](../start/installation.md), build the host
and kernel together. Analyze only the kernel.

```bash
tapa g++ -- kernel.cpp host.cpp -o app
./app
tapa analyze --top Top -f kernel.cpp
```

Look for `PASS!` and `work.out/tapa.json`. The remaining commands require
the [FPGA toolchain](../start/full-compilation.md). For a U55C platform
and xsim, compile and check the RTL.

```bash
tapa compile --top Top --platform xilinx_u55c_gen3x16_xdma_3_202210_1 \
  --clock-period 3.33 -f kernel.cpp -o kernel.xo
./app --bitstream=kernel.xo
```

For [hardware execution](../howto/build-and-run.md), link the XO and use
the xclbin with XRT on the matching board.

```bash
tapa link --package kernel.xo -o app.hw.xclbin
./app --bitstream=app.hw.xclbin
```

### Choose the invocation backend

| `FLAGS_bitstream` value | Backend |
|-------------------------|---------|
| *(empty)* | Software simulation |
| `kernel.xo` or `kernel.zip` | Fast cosimulation |
| `kernel.xclbin` | Vitis hardware emulation or on-board execution, as the xclbin was built (`hw_emu` or `hw`) |
| `kernel.vbin` | SLASH on the V80, through VRT (hardware or simulation vbin) |
| `tapa compile --aie-sim` package directory | AI Engine graph in `x86simulator` or `aiesimulator` |

## Stream types

| Type | Use in signature | Direction |
|------|-----------------|-----------|
| `tapa::stream<T, Depth>` | local variable in upper task | owner |
| `tapa::istream<T>&` | leaf task parameter | read only |
| `tapa::ostream<T>&` | leaf task parameter | write only |
| `tapa::streams<T, N>` | local variable | array owner |
| `tapa::istreams<T, N>&` | leaf task parameter | array read |
| `tapa::ostreams<T, N>&` | leaf task parameter | array write |
| `tapa::iframes<T, N>&` | leaf task parameter | whole frames of N, read in any order |
| `tapa::oframes<T, N>&` | leaf task parameter | whole frames of N, written in any order |

For PL tasks, use the operation that matches the protocol.

| Goal | Operation |
|---|---|
| Wait for data or space | `T value = in.read()` or `out.write(value)` |
| Try once | `in.try_read(value)` or `out.try_write(value)` returns true on success |
| Inspect this endpoint | `in.empty()` or `out.full()` |
| End a transaction | `out.close()` sends a marker, `in.open()` consumes it |
| Hold a frame | `auto view = frames.acquire()` waits for a frame and releases it at scope exit |

See the [AI Engine restrictions](../howto/aie.md#what-an-ai-engine-task-may-use)
before moving a task across targets.

Stream depth defaults to 2. Increasing it provides more buffering but uses
more FPGA resources. Start with the default and tune it from backpressure
observations and the synthesis resource report.

## Memory types

| Type | Signature | Access style |
|------|-----------|-------------|
| `tapa::mmap<T>` | by value | synchronous, pointer-like |
| `tapa::async_mmap<T>` | by reference `&` | decoupled AXI channels |
| `tapa::mmaps<T, N>` | by value | array of memory ports |
| `tapa::hmap<T, chan_count, chan_size>` | by value | one buffer across memory channels in an upper task |

```cpp
// mmap — simple loop
for (int i = 0; i < n; ++i) out[i] = in[i];

// async_mmap — overlapping reads (two-counter loop)
[[tapa::pipeline(1)]] for (int64_t i_req = 0, i_resp = 0; i_resp < n;) {
  if (i_req < n && mem.read_addr.try_write(i_req)) ++i_req;
  T val;
  if (mem.read_data.try_read(val)) result[i_resp++] = val;
}
```

For overlapping PL writes, drain `write_resp` as requests are issued.
See [asynchronous memory](../concepts/async-mmap.md#writes-must-drain-write_resp)
for the write pattern.

## Parallel task instances

In an upper task, pass a [channel array](../concepts/streams.md#stream-arrays)
to a replicated worker. The worker takes one `tapa::istream<float>&` and
an integer index. Each instance gets one lane and an index from `tapa::seq`.
Here `Produce` writes all four channels.

```cpp
tapa::streams<float, 4> ch("ch");
tapa::task()
    .invoke(Produce, ch)
    .invoke<tapa::join, 4>(Worker, ch, tapa::seq{});
```

## Synthesis attributes

Apply a loop attribute immediately before the loop. `tapa analyze` can
suggest a portable form for vendor pragmas. For the full placement rules
and target differences, see the [C++ API](api.md).

```cpp
// On the loop itself (or the function, for pipeline); the region
// attributes (tripcount, flatten, latency, dependence, balance) may also
// sit on a braced `if` or block to scope to that region.
[[tapa::pipeline(1)]]                     // initiation interval 1
[[tapa::pipeline(false)]]                 // do NOT pipeline this loop
[[tapa::unroll(4)]]                       // partially unroll; omit to unroll fully
[[tapa::tripcount(1, 800)]]               // HLS estimate, binding range on AI Engine
[[tapa::flatten(false)]]                  // do not flatten this nest
[[tapa::latency(1, 2)]]                   // constrain region latency
[[tapa::dependence("buf", "", "inter", "", 1, 8)]]  // real dependence, distance 8
[[tapa::balance]]                         // re-associate the expression tree

// On a variable or parameter declaration
[[tapa::partition("cyclic", 16)]]         // factor 16, dimension left to the vendor
[[tapa::partition("complete", -1, 2)]]    // dimension 2, no factor (-1 omits it)
[[tapa::storage("RAM_2P", "URAM")]]       // bind the array to URAM
[[tapa::aggregate]]                       // pack a struct into one wide word
[[tapa::bind_op("mul", "dsp")]]           // bind an operation to an implementation
[[tapa::array_map("inst", -1, "vertical")]]
[[tapa::frame(256)]]                      // stream port moving 256-element frames
[[tapa::ring(8)]]                         // top frame argument: 8-slot ring in device memory

// On a function
[[tapa::target("hls")]]                   // build the task with HLS (the default)
[[tapa::target("ignore")]]                // mark task for custom RTL replacement
[[tapa::target("aie")]]                   // run the task on the AI Engine array
```

For HLS, `inline` emits the inline pragma and `always_inline`.
Omitting it emits `inline off` and `noinline`.

## End-of-transaction macros

Each loop tests for a marker before the body reads data. Consume the
marker on the input with `open()` when it reaches the head of the queue.
Follow the [stream protocol](../concepts/streams.md) for multiple inputs.

```cpp
TAPA_WHILE_NOT_EOT(in)          { out.write(in.read(nullptr)); }
TAPA_WHILE_NEITHER_EOT(in1,in2) { /* both have data */ }
TAPA_WHILE_NONE_EOT(a, b, c)    { /* all three have data */ }
```
