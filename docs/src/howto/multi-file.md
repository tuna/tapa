# Multi-file designs

Give TAPA **one analysis command with every kernel source**. Build
those sources with the host for CPU simulation. The two commands below
use the same include directory.

## Source organization

From the repository root, open the
[multi-file example](https://github.com/tuna/tapa/tree/main/tests/functional/multi-file).

```bash
cd tests/functional/multi-file
```

| File | Definitions or declarations | Build input |
|---|---|---|
| `multi-file.h` | Task and helper declarations, plus the definition of `Combine<T>` | Include from C++. |
| `a.cpp` | `MultiFileTop`, `Produce` and `ScaleValue` | Host and kernel builds |
| `b.cpp` | `Consume`, which calls `ScaleValue` | Host and kernel builds |
| `../multi-file-ext/helper.h` | Inline `CeilDiv` | Add its directory with `-I`. |
| `multi-file-host.cpp` | Buffer setup, `tapa::invoke` and result comparison | Host build only |

Here is the relevant part of the shared header. Both translation units
must see the same declarations.

```cpp
#pragma once
#include <cstdint>
#include <tapa.h>

void Produce(tapa::mmap<const float> a, tapa::mmap<const float> b, uint64_t n,
             tapa::ostream<float>& a_q, tapa::ostream<float>& b_q);

void Consume(tapa::istream<float>& c_q, tapa::mmap<float> c, uint64_t n);

void MultiFileTop(tapa::mmap<const float> a, tapa::mmap<const float> b,
                  tapa::mmap<float> c, uint64_t n);

template <typename T>
void Combine(tapa::istream<T>& a_q, tapa::istream<T>& b_q,
             tapa::ostream<T>& c_q, uint64_t n) {
  for (uint64_t i = 0; i < n; ++i) {
    c_q << (a_q.read() + b_q.read());
  }
}

float ScaleValue(float value);
```

`a.cpp` and `b.cpp` both include this header. The top in `a.cpp` can therefore
invoke `Consume` even though its definition is in `b.cpp`. A declaration must
be visible at the invocation site, and the corresponding definition must be in
one of the sources passed to TAPA.

Place their definitions in a header
so the required instantiations are visible. TAPA supports leaf template tasks
and explicit specializations (`template <>`) of leaf and upper templates.
An upper task needs an explicit specialization. An explicit
specialization is defined once, like any function, and declared where it is
invoked.

## Build for software simulation

Use a small odd size so the last tile is only partially filled.

```bash
tapa g++ -- \
  a.cpp b.cpp multi-file-host.cpp \
  -I../multi-file-ext \
  -o multi-file

./multi-file 17
```

Look for `PASS!`. The host checks `(a[i] + b[i]) * 2`. The factor
of two tests the call from `Consume` in `b.cpp` to `ScaleValue` in
`a.cpp`. A missing implementation can therefore break the host link
even if each translation unit compiles.

## Analyze and compile the kernel

For analysis only, repeat `-f` for every translation unit and `-c` for every
shared compiler flag. Leave the host file out of this command.

```bash
tapa --work-dir work.out analyze \
  --top MultiFileTop \
  -f a.cpp \
  -f b.cpp \
  -c -I../multi-file-ext
```

Check that `work.out/tapa.json` includes `Produce` and `Consume` in the
same graph. Once Vitis is available, use the same inputs with `tapa compile`.

```bash
tapa --work-dir work.out compile \
  --top MultiFileTop \
  --part-num xcu250-figd2104-2L-e \
  --clock-period 3.33 \
  -f a.cpp \
  -f b.cpp \
  -c -I../multi-file-ext \
  -o multi-file.xo
```

Running `analyze` separately for each file gives you separate compiler
states. All `-f` inputs in one invocation share the same flags. Include
headers normally and list only the translation units.

### How the two synthesis paths find definitions

HLS compiles the rewritten sources together so that helpers can live in
separate files. Only the first source containing a shared PL task or
generated entry wrapper provides its definition. When several sources
include the same generated AI Engine memory mover, HLS builds the mover
from just the first of those sources.

Each AI Engine kernel includes one translation unit. For a task or explicit
specialization (`template <>`), it includes the first source that defines
the task, directly or through a header. For an implicit template
instantiation, it includes the source containing the generated wrapper.
Define the kernel's helpers where this source can see them, for example
as inline functions in the same header.

## Rules for multi-file programs

- Select one top task with `--top`. Other files can contain leaf tasks and
  ordinary helper functions.
- Declare tasks before invoking them, usually in a shared header, and include
  every definition with `-f`.
- Tasks must be externally linked free functions. Do not declare a task
  `static`, put it in an anonymous namespace, or make it a member function.
- A task definition shared by multiple translation units must be identical
  everywhere and build the same task graph. Keep port names consistent
  across definitions, even for unused ports. A forward declaration can
  use different names or omit them. Do not use a per-file macro to change
  a shared upper task's children, instance names, port bindings, FIFO
  depths, or number of channels. When comparing graphs, the analyzer
  treats `""` as an omitted name. It checks each shared upper body for
  computation and calls outside its invocation chain before replacing
  the body with a hardware interface.
- If a source is listed more than once, or its compilation database gives
  `tapacc` several commands for it, each command must agree on the shared
  task graph. The compiler emits one copy of the source and one set of
  hardware instances. Keep target, frame and ring annotations stable across
  the compiler's indexing and rewriting passes.
- Repeated inclusions of a header share one rewritten file. Separate
  conditional branches can define different tasks. If two inclusions need
  different rewrites of the same text, put those definitions in separate
  branches or files.
- Ordinary helpers also need a visible declaration at each call site. Define
  non-inline helpers once; define inline helpers in a shared header.
- Use `-c` for include paths and other flags shared by every kernel source.
  Use the same include paths when building the host.

## Common errors

| Diagnostic | Check |
|---|---|
| `task has no definition in any scanned translation unit` | Add `-f` for the file containing the definition. |
| `task builds a different task graph in two translation units` | Compare conditional compilation, port bindings and FIFO declarations in the shared header. |
| Header not found | Match `-I` in the host build with `-c -I…` in analysis. |
| Undefined reference in the host link | Include every C++ source defining a needed task or helper. |

For more cases see [common errors](../troubleshoot/common-errors.md).
