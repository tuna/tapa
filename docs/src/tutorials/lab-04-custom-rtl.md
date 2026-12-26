<a id="lab-4-custom-rtl-modules"></a>

# Lab 4 — Integrate custom RTL

Replace the adder in [vector addition](lab-01-vadd.md) with an RTL module
and check both implementations with the same test inputs. Use the
[custom-rtl example](https://github.com/tuna/tapa/tree/main/tests/functional/custom-rtl)
in a repository checkout. The commands below start at the repository root.

## When to use this

Use this path when you already have an RTL block, need a vendor IP core,
or want control over the implementation of one task. You keep a C++
model of the task for fast host-side tests. For the RTL steps, set up
[Vitis HLS and Vivado](../start/full-compilation.md#what-you-need).

## Overview

| Stage | What implements the adder | What to verify |
|---|---|---|
| Software simulation | C++ model | Input counts, output values and the host check |
| Initial compile | Empty RTL port shell | Port names, widths and directions |
| Repack and cosim | RTL supplied from `rtl/` | Stream handshakes and the host result |

<a id="software-simulation-with-the-behavior-model"></a>
<a id="step-1-write-the-c-behavior-model"></a>

## Run the C++ model

```bash
cd tests/functional/custom-rtl
tapa g++ -- vadd.cpp ../eot/vadd-host.cpp -o custom
./custom 1000
```

Expect `PASS!`. The example reuses the host under `../eot/`.
Inspect `Add` in `vadd.cpp`. It allocates a temporary array with `new`,
stores the integer-valued sums used by this test and writes them out in
a second loop. Keep this input assumption in mind if you change the test
to use fractional values.

<a id="step-2-wrap-with-tapatargetignore"></a>
<a id="step-3-integrate-into-the-top-level-task"></a>

## Identify the replacement boundary

The top task invokes `Add_Upper` on the two input FIFOs and the output
FIFO. The wrapper defines the interface the replacement must implement.

```cpp
[[tapa::target("ignore")]] void Add_Upper(
    tapa::istream<float>& a, tapa::istream<float>& b,
    tapa::ostream<float>& c, uint64_t n) {
  tapa::task().invoke(Add, a, b, c, n);
}
```

The attribute belongs on the wrapper. Software simulation still runs
`Add`. During synthesis TAPA generates a port shell for `Add_Upper`,
leaving the behavior model out of the hardware.

<a id="step-4-compile-to-generate-template-files"></a>

## Generate the port shell

```bash
tapa compile --top VecAdd --part-num xcu55c-fsvh2892-2L-e \
  --clock-period 3.33 -f vadd.cpp -o template.xo
cat work.out/template/Add_Upper.v
```

Expect a warning about **packaging an empty port shell**. Keep
`template.xo` separate. It cannot perform addition. At this step, the
useful output is the module declaration in `work.out/template/`.
An empty stream array produces no pins. A one-lane array uses the same
pin names as a scalar stream.

<a id="step-5-implement-the-rtl"></a>

## Check the RTL interface

Compare the generated shell with `rtl/Add_Upper.v`. The supplied example
uses previously generated RTL and helper files. For your own block use
the generated file and module names. Keep the implementation outside
`work.out/rtl/` and `work.out/template/` so synthesis cannot overwrite it.

| At a rising edge | Required behavior |
|---|---|
| `*_write` and `*_full_n` are both high | The output transfers one token. |
| A pending write sees `*_full_n` low | Keep the value stable until the write is accepted. |
| `*_read` and `*_empty_n` are both high | The input consumes exactly one token. |
| The consumer stalls | Preserve the order and contents of queued tokens. |

Check the full bus width, including stream control bits. For this example
the shell declares `a_s_dout` as `[32:0]` and `n` as `[63:0]`.
If an older replacement takes an eight-bit [Boolean scalar](../reference/api.md#boolean-scalar-ports),
regenerate the shell and match its one-bit input. Zero-extend internally
if needed, for example `wire [7:0] legacy_enable = {7'b0, enable};`.

<a id="step-6-repack-with-custom-rtl"></a>

## Repack with the replacement

```bash
tapa pack -o custom.xo --custom-rtl ./rtl/
```

This uses the existing synthesis results in `work.out`. Repeat the command
when only the replacement changes. You can also pass `--custom-rtl ./rtl/`
to the original `tapa compile` command and use `-o custom.xo` to do both
steps together.

`--custom-rtl` accepts files and directories. Repeat it for multiple
paths. TAPA checks `.v` ports against the generated templates and **warns**
on mismatches. Packaging can still succeed, so inspect every warning.
Other inputs, such as `.tcl` files, are packaged without format checks.
Helper modules can appear before or after the replacement module. When
packing a custom top, TAPA reads AXI pins from the named module and keeps
the helpers intact if it renames a bus for Vivado.

## Validation

```bash
./custom --bitstream=custom.xo 1000
```

Expect `PASS!` after the RTL simulation. If the host hangs, check that
the command names `custom.xo` and that the replacement supplied every
module, including its helpers. Then
[inspect handshakes in the waveform](../troubleshoot/cosim-issues.md).
The C++ model should agree on transferred values and counts. Its cycle
timing can differ.

<a id="example-using-a-vendor-floating-point-ip"></a>

## Adapt the pattern to a vendor IP

For a reciprocal square root block, model the computation in a leaf,
wrap it, and invoke `Rsqrt` between your reader and writer. Include
`<cmath>`, `<cstdint>` and `<tapa.h>`.

```cpp
void RsqrtCore(tapa::istream<float>& in, tapa::ostream<float>& out,
               uint64_t n) {
  for (uint64_t i = 0; i < n; ++i) {
    out.write(1.0f / std::sqrt(in.read()));
  }
}

[[tapa::target("ignore")]] void Rsqrt(
    tapa::istream<float>& in, tapa::ostream<float>& out, uint64_t n) {
  tapa::task().invoke(RsqrtCore, in, out, n);
}
```

Choose inputs and a numerical comparison appropriate to your IP's
precision and rounding. Generate a fresh shell for `Rsqrt` and repeat
the interface and cosimulation checks above.

## Full example

The [build targets](https://github.com/tuna/tapa/blob/main/tests/functional/custom-rtl/BUILD.bazel)
show how the repository builds both packages. Continue to
[Lab 5](lab-05-parallel-cosim.md) to run a different simulator per task.
