<!--
Copyright (c) 2024 RapidStream Design Automation, Inc. and contributors.
All rights reserved. The contributor(s) of this file has/have agreed to the
RapidStream Contributor License Agreement.
-->

# <img src="docs/site/static/mark.svg" width="32" alt=""> TAPA

[![Staging](https://github.com/tuna/tapa/actions/workflows/staging-build.yml/badge.svg)](https://github.com/tuna/tapa/actions/workflows/staging-build.yml)
[![Documentation](https://readthedocs.org/projects/tapa/badge/?version=latest)](https://tapa.readthedocs.io/en/latest/)

**[tapa.build](https://tapa.build/)** · [Documentation](https://tapa.build/docs/) ·
[Examples](https://tapa.build/examples/) · [Releases](https://tapa.build/releases/) ·
[Research](https://tapa.build/research/)

TAPA is an open-source high-level synthesis compiler for AMD Xilinx FPGAs.
Write a graph of concurrent C++ tasks, test it on a CPU, then compile
the kernel to Verilog RTL. Software simulation needs no FPGA or vendor tools.

## Quick start

### Install

Start on Linux x86-64 with `g++` 7.5.0 or newer, `curl`, `tar` and
`gzip`. Run the installer as your normal user.

```bash
curl -fsSL https://tapa.sh | sh -s -- -q
```

This installs the latest published release in `~/.tapa` and updates
existing shell profiles. **`-q` replaces an existing install without
prompting.** Root installs go to `/opt/tapa`. You can
[inspect the script](install.sh), [verify the download](https://tapa.build/releases/#verify)
or [choose an installation directory](https://tapa.build/docs/start/installation/).

Open a new terminal or set the environment for the current shell.

```bash
export TAPA_HOME="$HOME/.tapa"
export PATH="$TAPA_HOME/usr/bin:$PATH"
tapa --version
```

<details>
<summary>Install a specific release</summary>

```bash
curl -fsSL https://tapa.sh | TAPA_VERSION=0.1.20261212 sh -s -- -q
```

Use a [published version](https://github.com/tuna/tapa/releases).
The development version on `main` can be newer.

</details>

### Software simulation (no FPGA required)

Download the [vector adder](tests/apps/vadd) into a fresh directory.
If you already cloned this repository, start in `tests/apps/vadd` and
skip the download.

```bash
curl -fsSLO https://tapa.build/examples/vadd.tar.gz
tar -xzf vadd.tar.gz
cd vadd
```

```bash
tapa g++ -- vadd.cpp vadd-host.cpp -o vadd
./vadd 1000
tapa analyze --top VecAdd -f vadd.cpp
```

The host checks 1,000 sums and prints `PASS!`. The analyzer records the
graph in `work.out/tapa.json`. [Inspect the graph](https://tapa.build/docs/start/first-run/)
or [trace four values through the FIFOs](https://tapa.build/docs/start/first-debug/).

### Compile to hardware

Source Vitis 2022.2 or newer with Vivado available. The example below
uses the U55C platform. Use `platforminfo -l` to find installed platforms.

```bash
tapa compile --top VecAdd -f vadd.cpp \
  --platform xilinx_u55c_gen3x16_xdma_3_202210_1 \
  --clock-period 3.33 -o vecadd.xo
./vadd --bitstream=vecadd.xo 1000
```

This runs [fast RTL cosimulation](https://tapa.build/docs/howto/fast-cosim/)
with xsim. Continue to [hardware emulation](https://tapa.build/docs/howto/vitis-cosim/)
or [a board](https://tapa.build/docs/howto/build-and-run/) with XRT.
For Alveo V80, follow the [SLASH guide](https://tapa.build/docs/howto/v80/).

## Programming model

The upper task declares three streams and launches four child tasks.
Two independent readers run the same function. The adder waits for a
value from each, and the writer stores the sums. A full FIFO makes
a blocking write wait until space becomes available.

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

[Explore the tasks](https://tapa.build/#vector-addition) or read
[the host](tests/apps/vadd/vadd-host.cpp) and
[the kernel](tests/apps/vadd/vadd.cpp).

## Documentation

Read the manual on **[tapa.build](https://tapa.build/docs/)** or
**[Read the Docs](https://tapa.readthedocs.io/en/latest/)**.
Both follow the development branch. For a specific binary, use the
manual linked from its [release](https://tapa.build/releases/).

| I want to… | Start here |
|---|---|
| Learn the programming model | [Five labs](https://tapa.build/docs/tutorials/learning-path/) · [Tasks](https://tapa.build/docs/concepts/tasks/) · [Streams](https://tapa.build/docs/concepts/streams/) |
| Work with device memory | [Memory maps](https://tapa.build/docs/concepts/mmap/) · [Asynchronous requests](https://tapa.build/docs/concepts/async-mmap/) |
| Check a command or type | [CLI](https://tapa.build/docs/reference/cli/) · [Runtime flags](https://tapa.build/docs/reference/runtime-flags/) · [C++ API](https://tapa.build/docs/reference/api/) |
| Debug a kernel | [Common errors](https://tapa.build/docs/troubleshoot/common-errors/) · [Deadlocks](https://tapa.build/docs/troubleshoot/deadlocks-and-hangs/) · [Cosimulation](https://tapa.build/docs/troubleshoot/cosim-issues/) |
| Improve a design | [Performance tuning](https://tapa.build/docs/howto/performance-tuning/) · [Floorplanning with CBC](https://tapa.build/docs/howto/floorplan/) · [AI Engine tasks](https://tapa.build/docs/howto/aie/) |

## Building from source

With [the build prerequisites](https://tapa.build/docs/developer/build/)
installed, run from the checkout root.

```bash
bazel build //tapa-core:tapa
bazel-bin/tapa-core/tapa --version
bazel test //tests/apps/vadd:vadd-fixture-zipsim
```

The test uses checked-in HLS output and Verilator to exercise the
compiler and runtime without Xilinx tools. See
[contributing](https://tapa.build/docs/developer/contributing/),
[architecture](https://tapa.build/docs/developer/architecture/) and
[site maintenance](docs/site/README.md).

## Published results

The [2023 study](https://arxiv.org/pdf/2209.02663#page=19) evaluated
43 design configurations. The 27 that completed in both flows averaged
234 MHz in the baseline and 311 MHz with TAPA and AutoBridge. The
remaining 16 failed placement or routing in the baseline and averaged
274 MHz with AutoBridge. Results depend on the design, device and tools.

Explore [Serpens](tests/regression/serpens-24ch),
[Sextans](tests/regression/spmm/sextans-u55c-3x3floorplan),
[Callipepla](tests/regression/callipepla) or the
[full benchmark catalog](https://tapa.build/docs/tutorials/examples-catalog/).

## Publications

- Chi et al., [Extending High-Level Synthesis for Task-Parallel Programs](https://arxiv.org/abs/2009.11389), IEEE FCCM 2021.
- Guo et al., [AutoBridge](https://www.csl.cornell.edu/~zhiruz/pdfs/autobridge-fpga2021.pdf), ACM/SIGDA FPGA 2021.
- Guo et al., [TAPA and co-optimization of HLS and physical design](https://doi.org/10.1145/3609335), ACM TRETS 2023.

[Copy the citation](https://tapa.build/research/#cite) or browse
[compiler and application papers](https://tapa.build/docs/reference/publications/).

## Sponsors

| | Sponsor | Contribution |
| :---: | --- | --- |
| <img src="https://vast.cs.ucla.edu/wp-content/uploads/2026/12/vast-logo.png" alt="UCLA VAST Laboratory" width="96"> | [UCLA VAST Laboratory](https://vast.cs.ucla.edu/) | Original research, development and FPGA board access |
| <img src="https://tuna.moe/assets/img/logo-small-dark@2x.png" alt="TUNA" width="96"> | [Tsinghua University TUNA Association](https://tuna.moe/) | Compute infrastructure and community maintenance |
| <img src="https://upload.wikimedia.org/wikipedia/en/8/87/Kimi-logo-2025.png" alt="Moonshot Kimi" width="96"> | [Moonshot AI — Kimi](https://www.moonshot.ai/) | AI model tokens for development |

## License

TAPA is available under the [MIT license](LICENSE).

---

Copyright (c) 2026 TAPA community maintainers and contributors.<br/>
Copyright (c) 2024 RapidStream Design Automation, Inc. and contributors.<br/>
Copyright (c) 2020 Yuze Chi and contributors.<br/>
