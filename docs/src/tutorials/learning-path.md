# Learning path

Choose a lab by the problem you want to solve. The first two run on a
CPU. The last two use your machine's High-Level Synthesis (HLS) and RTL
simulation tools.

## Labs

| Goal | Start here | A successful run |
|---|---|---|
| Understand the connections in a kernel | [1. Vector addition](lab-01-vadd.md) | You can predict a failing test, change the host's reference calculation and pass it again. |
| Overlap reads and writes | [2. High-bandwidth memory](lab-02-async-mmap.md) | You can account for every request and every completed element in a four-bank trace. |
| Bring existing Vitis HLS code to TAPA | [3. Migrate a kernel](lab-03-vitis-hls.md) | The analyzer extracts the task graph from the ported code. |
| Put an RTL block in a C++ design | [4. Integrate custom RTL](lab-04-custom-rtl.md) | The host agrees with both the software model and the repacked RTL. |
| Test part of a larger system in RTL | [5. Parallel RTL emulation](lab-05-parallel-cosim.md) | The matrix check passes with one kernel in RTL and the rest in software. |

## Where to start

- **New to TAPA** — [install the compiler](../start/installation.md),
  then [run vector addition](../start/first-run.md). Keep the directory.
  Lab 1 changes just one line in the kernel.
- **Migrating an existing design** — start with the
  [translation tables](lab-03-vitis-hls.md#translate-the-interfaces).
  Locate the loops that produce and consume each stream before moving them.
- **Already have a working kernel** — go straight to the relevant lab.
  For labs 4 and 5, get the [repository](https://github.com/tuna/tapa)
  and set up the [vendor tools](../start/full-compilation.md#what-you-need).
  Keep the checkout layout so the examples can share headers and hosts.

## Background reading

The [programming model](../concepts/programming-model.md) explains why
tasks run concurrently. The [examples catalog](examples-catalog.md)
lists complete designs with inputs, build commands and expected results.
