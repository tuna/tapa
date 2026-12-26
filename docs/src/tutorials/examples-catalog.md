# Examples catalog

Start with a [small design](#small-examples) to learn one interface. Use a
[full-scale benchmark](#full-scale-benchmarks) to investigate hardware
resource use, routing or timing. The [examples page](https://tapa.build/examples/)
packages each small design with its host, headers and data.

## Small examples

You can run every design in this table with [TAPA and g++](../start/installation.md).
From the repository root, open the linked directory under `tests/apps/`.
For example, the graph design includes its own input file.

```bash
cd tests/apps/graph
tapa g++ -- graph.cpp graph-host.cpp -o graph
./graph graph.txt
```

For the other designs, replace `graph` in both source names and the executable
name, then run the command in the last column. The host checks the result
and prints `PASS!` on success.

| Directory | Design | What to look for | Run |
|---|---|---|---|
| [vadd](https://github.com/tuna/tapa/tree/main/tests/apps/vadd) | Vector addition | Two memory readers feed an adder through typed streams. A fourth task stores the sums. | `./vadd 1000` |
| [bandwidth](https://github.com/tuna/tapa/tree/main/tests/apps/bandwidth) | Memory bandwidth | Four copies of a task use `async_mmap` to overlap requests across memory banks. | `./bandwidth 1000` |
| [cannon](https://github.com/tuna/tapa/tree/main/tests/apps/cannon) | Matrix multiplication | Cannon's algorithm passes blocks through a two-dimensional array of processing elements. | `./cannon` |
| [fft2d](https://github.com/tuna/tapa/tree/main/tests/apps/fft2d) | Two-dimensional FFT | Frame ports carry 32 × 32 complex matrices. Explore the optional AI Engine path after simulation. | `./fft2d` |
| [gemv](https://github.com/tuna/tapa/tree/main/tests/apps/gemv) | Matrix-vector multiplication | Replicated processing elements access high-bandwidth memory through `hmap`. | `./gemv` |
| [graph](https://github.com/tuna/tapa/tree/main/tests/apps/graph) | Graph traversal | Partition the supplied edge list and process it with task-local buffers. | `./graph graph.txt` |
| [jacobi](https://github.com/tuna/tapa/tree/main/tests/apps/jacobi) | Jacobi stencil | See how `close()` marks the end of a transaction between stencil stages. | `TAPA_CONCURRENCY=1 ./jacobi` |
| [network](https://github.com/tuna/tapa/tree/main/tests/apps/network) | Packet switching | Detached tasks inspect packets with `peek` before forwarding them through a switch. | `./network` |

Jacobi exchanges many small messages. Using [one Linux worker](../howto/software-simulation.md#reproduce-an-ordering-problem)
can reduce scheduling overhead on a busy host. The tasks still run
concurrently and block on their streams.

The `bandwidth` host prints a rate in software simulation. Measure on
the target board for hardware bandwidth.

### Find a single interface

`tests/functional/` holds smaller single-feature designs used as regression
tests — `async-mmap` (`async_mmap` request/response channels), `custom-rtl`
(`[[tapa::target("ignore")]]`), `template-tasks` (templated leaf tasks),
`shared-mmap`, `detached`, `eot`, `peek`, `multi-file`, `parallel-emulation`,
and others. They are the shortest working reference for one specific
feature.

If you copy `async-mmap`, `invoke-streams`, `mixed-task-func`, `mmaps-streams`,
`nested` or `singleton` out of the repository, also copy
`tests/functional/eot/vadd-host.h` to `../eot/vadd-host.h` relative to the
copied directory. From that directory, build with
`tapa g++ -- vadd.cpp vadd-host.cpp -o vadd`.

## Full-scale benchmarks

These live under [`tests/regression/`](https://github.com/tuna/tapa/tree/main/tests/regression).
Most are full-scale artifacts from published papers; the repository-only
benchmarks are described below the table.

| Example | Problem type | Key feature | Published in |
|---------|-------------|-------------|-------------|
| [autosa](https://github.com/tuna/tapa/tree/main/tests/regression/autosa) | Matrix multiplication | AutoSA-generated systolic array for U250 and U55C | [FPGA'21](https://par.nsf.gov/servlets/purl/10250371) |
| [callipepla](https://github.com/tuna/tapa/tree/main/tests/regression/callipepla) | Conjugate gradient | Mixed-precision solver over 26 HBM channels | [FPGA'23](https://arxiv.org/pdf/2209.14350) |
| [cnn](https://github.com/tuna/tapa/tree/main/tests/regression/cnn) | CNN systolic array | Multi-SLR AutoSA design | [FPGA'21](https://par.nsf.gov/servlets/purl/10250371) |
| [lu_decompose](https://github.com/tuna/tapa/tree/main/tests/regression/lu_decompose) | LU decomposition | Multi-SLR AutoSA design | [FPGA'21](https://par.nsf.gov/servlets/purl/10250371) |
| [knn](https://github.com/tuna/tapa/tree/main/tests/regression/knn) | K-nearest neighbors | 18-way HBM search | [FPT'20](https://zhenman.github.io/files/C19-FPT2020-CHIP-KNN.pdf) |
| [page_rank](https://github.com/tuna/tapa/tree/main/tests/regression/page_rank) | PageRank | HBM graph processing with replicated tasks | [FCCM'21](https://about.blaok.me/pub/fccm21-tapa.pdf) |
| [serpens-16ch](https://github.com/tuna/tapa/tree/main/tests/regression/serpens-16ch), [24ch](https://github.com/tuna/tapa/tree/main/tests/regression/serpens-24ch), [32ch](https://github.com/tuna/tapa/tree/main/tests/regression/serpens-32ch) | Sparse SpMV | Same Serpens architecture at three HBM parallelism levels | [DAC'22](https://arxiv.org/pdf/2111.12555) |
| [Sextans U55C](https://github.com/tuna/tapa/tree/main/tests/regression/spmm/sextans-u55c-3x3floorplan), [split BRAM/URAM](https://github.com/tuna/tapa/tree/main/tests/regression/spmm/sextans-u280-split-bram-uram) | Sparse SpMM | Streaming HBM architecture with fixed and runtime dimensions | [FPGA'22](https://par.nsf.gov/servlets/purl/10350115) |
| [spmv-hisparse-mmap](https://github.com/tuna/tapa/tree/main/tests/regression/spmv-hisparse-mmap) | Sparse SpMV | HiSparse mmap-based data path | [FPGA'22](https://www.csl.cornell.edu/~zhiruz/pdfs/spmv-fpga2022.pdf) |
| [hbm-bandwidth](https://github.com/tuna/tapa/tree/main/tests/regression/hbm-bandwidth) | HBM bandwidth | `async_mmap` over all 32 HBM channels, or one | Repository-only |
| [stencil-dilate](https://github.com/tuna/tapa/tree/main/tests/regression/stencil-dilate) | Image dilation | 15 parallel 512-bit, 13-point stencil pipelines | Repository-only |

### Repository-only benchmarks

- **hbm-bandwidth** drives independent asynchronous readers and writers on all
  32 HBM channels to stress aggregate memory bandwidth.
  The `hbm-bandwidth-1-ch` test builds the same source with one channel, a
  baseline that isolates the `async_mmap` protocol without the full
  replicated design.
- **stencil-dilate** partitions a fixed 4096 × 4096 grid over 15 memory-channel
  pipelines and computes a 13-point maximum (morphological dilation) stencil.

```admonish note
These are large designs: they need Vitis HLS and are meant for evaluating
frequency and resource usage, not for learning the API. Start with
`tests/apps/` for that. Designs with TAPA hosts expose manual `-xosim` targets.
KNN fast cosimulation uses one tile per processing element while its canonical
XO retains 64; the full-size stencil workload can run for hours under xsim, so
use an appropriate `--test_timeout` override.
```

---

**Next step:** [Common Errors](../troubleshoot/common-errors.md)
