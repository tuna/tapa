<a id="your-first-run"></a>

# Run vector addition

Build a complete TAPA program, check its output and inspect the task
graph. Everything on this page runs on a Linux CPU.

<a id="when-to-use-this"></a>

## What you need

[Install TAPA](installation.md) and make sure `tapa --version` and
`g++ --version` work in this terminal. Start in a directory where you can
create a new `vadd` folder.

## Get the example

```bash
curl -fsSLO https://tapa.build/examples/vadd.tar.gz
tar -xzf vadd.tar.gz
cd vadd
```

If you already have the [repository](https://github.com/tuna/tapa), use
`cd tests/apps/vadd` from its root instead. These three files work together.

| File | Responsibility |
|---|---|
| [`vadd.cpp`](https://github.com/tuna/tapa/blob/main/tests/apps/vadd/vadd.cpp) | Defines the `VecAdd` kernel, its tasks and the streams between them |
| [`vadd.h`](https://github.com/tuna/tapa/blob/main/tests/apps/vadd/vadd.h) | Declares the kernel interface for both C++ files |
| [`vadd-host.cpp`](https://github.com/tuna/tapa/blob/main/tests/apps/vadd/vadd-host.cpp) | Fills two vectors, calls the kernel and checks every result |

<a id="commands"></a>

## Build and run

```bash
tapa g++ -- vadd.cpp vadd-host.cpp -o vadd
./vadd 1000
```

`tapa g++` supplies TAPA's headers and libraries. The `--` separates
TAPA options from the arguments passed to `g++`. Build **both** C++ files
for simulation. Here `1000` is the number of elements to add.

## Expected output

Look for these two lines among the compiler command, log messages and timing.

```text
running software simulation with TAPA library
PASS!
```

A warning about logging before `InitGoogleLogging()` is harmless here.
The running time varies with the machine and workload.

## What this proves

The host passes an empty bitstream path to `tapa::invoke`, selecting the
CPU simulator. The host fills `a[i] = i` and `b[i] = 2*i`. It prints
`PASS!` only if every output matches `a[i] + b[i]`.
This checks the C++ result. RTL behavior and the achievable clock need
separate checks.

## Inspect the graph

Give the compiler just the kernel and the name of its top task.

```bash
tapa analyze --top VecAdd -f vadd.cpp
ls work.out/tapa.json
```

Open `work.out/tapa.json` and look for `VecAdd`. There are **four task
instances** from **three leaf functions**. Two readers run the same
function on different inputs. Each feeds one input of `Add`, which feeds
the writer.

```text
Mmap2Stream(a) ── a_q ──┐
                       Add ── c_q ── Stream2Mmap(c)
Mmap2Stream(b) ── b_q ──┘
```

All four tasks can make progress concurrently. The streams determine
when data can move. [Lab 1](../tutorials/lab-01-vadd.md) walks through
each function.

## If something goes wrong

- **`tapa: command not found`** — [check your shell's path](installation.md#verify-installation).
- **Missing `vadd.h` or `main`** — check the working directory and pass
  both C++ files to `tapa g++`.
- **`FAIL!` or a hang** — [inspect the data in each stream](first-debug.md).

## Next step

[Trace a four-element run](first-debug.md) or
[compile the kernel to RTL](full-compilation.md).
