<a id="building-from-source"></a>

# Build from source

Use this path to work on TAPA itself or try a change on `main`. To build
an accelerator with a published compiler, [install a release](../start/installation.md).
For a documentation change, go straight to
[the manual build](#build-the-documentation) after cloning.

## System prerequisites

For a Linux x86-64 build, install [Bazel](https://bazel.build/install)
9.1.0 or later, Git, Python 3, Binutils 2.30 or later, and your
system's C and C++ development files. Include the C startup objects
and the libstdc++ headers and libraries for your newest installed GCC.

On Ubuntu, install the host tools and [CBC](../start/installation.md#install-cbc)
with the following commands. Follow [Bazel's Ubuntu instructions](https://bazel.build/install/ubuntu)
to install Bazel, then check that `bazel --version` works.

```bash
sudo apt-get update
sudo apt-get install g++ binutils git python3 coinor-cbc pre-commit
```

For direct Cargo builds and the formatting and Clippy hooks, install
[rustup](https://rustup.rs/). In the checkout, `rust-toolchain.toml`
selects Rust 1.99.1 with `rustfmt` and `clippy`. Keep that version in
sync with the Rust toolchain in `MODULE.bazel`.

See the [CI build image](https://github.com/tuna/tapa/blob/main/.github/docker/build-env/Dockerfile.binary)
for the full set of system packages. Which [vendor tools](../start/installation.md)
you need depends on the tests you plan to run.

## Clone the repository

```bash
git clone https://github.com/tuna/tapa.git
cd tapa
```

Use your fork's URL if you plan to submit a pull request. Run the
remaining commands from the repository root, in a shell where `bazel`
is on `PATH`.

## Modify the build configuration

Bazel reads shared defaults from [`VARS.bzl`](https://github.com/tuna/tapa/blob/main/VARS.bzl).
Put machine-specific values in **`VARS.local.bzl`** at the root. Git
ignores this file. For example, this configuration uses a unified AMD
installation on a machine without XRT.

```python
XILINX_TOOL_PATH = "/opt/AMDDesignTools"
XILINX_TOOL_VERSION = "2025.2"
HAS_XRT = False
```

- Defaults point to `/opt/tools/xilinx/Vivado/2024.2` and
  `/opt/tools/xilinx/Vitis/2024.2`. Bazel probes both
  `<root>/<Tool>/<version>` and `<root>/<version>/<Tool>`.
- On a host without an XRT installation, set `HAS_XRT = False` even if
  you leave the tool paths at their defaults.
- Bazel probes the HLS headers, HLS runner and Vivado. Targets that
  require missing tools become incompatible and drop out of wildcard
  builds. CPU, unit and frontend analysis checks remain available.
  [Remote configurations](../howto/remote-execution.md) stay enabled.

The [override mechanism](https://github.com/tuna/tapa/blob/main/bazel/vars.bzl)
defines which settings each build rule receives.

## Build TAPA from source

Start with the compiler and its runtime files. The first build compiles
LLVM and Clang for the C++ frontend. Subsequent builds reuse those outputs.

```bash
bazel build //tapa-core:tapa
bazel-bin/tapa-core/tapa --version
```

Use the wrapper under `bazel-bin` so the compiler can locate `tapacc`,
its headers and the runtime libraries. Rebuild the target after editing
those components.

| Goal | Command |
|---|---|
| List targets in this checkout | `bazel query //...` |
| Build compatible targets | `bazel build //...` |
| Omit the `tests/` tree | `bazel build -- //... -//tests/...` |

### Which compiler builds the tools?

On Linux x86-64, Bazel's compiler, linker and binary utilities come from
the published static LLVM 23.1.2 toolchain. Its headers and compiler-rt
libraries come from the official archive of the same version. The main
action tools can run without shared host copies of libxml2, zlib or
libstdc++. Auxiliary programs retain their upstream runtime requirements.
Generated binaries still use the system's C and C++ headers and libraries.

Other execution platforms use the distributions selected by
`toolchains_llvm`. The LLVM source dependency for `tapacc` is pinned
separately in `MODULE.bazel`. See the
[LLVM toolchain guide](https://github.com/tuna/tapa/tree/main/tools/llvm-toolchain)
for archive provenance and source builds.

For the VCK190 Arm processor, `--config=vck190` uses the aarch64 sysroot
in the configured Vitis installation. Hardware emulation uses XSIM's
bundled Clang for generated simulation code and AMD's bundled GCC and
libraries for SystemC.

## Use the built TAPA

Analyze the vector adder in this checkout. This checks the frontend and
its include paths without running Vitis.

```bash
bazel-bin/tapa-core/tapa -w build/vecadd analyze \
  --top VecAdd -f tests/apps/vadd/vadd.cpp
test -s build/vecadd/tapa.json
```

Inspect the [task graph](../start/first-run.md) in `build/vecadd/`.
To go further, source the matching Vitis `settings64.sh` and check the
platform with `platforminfo -l`. This example targets a U55C.

```bash
bazel-bin/tapa-core/tapa -w build/vecadd compile \
  --top VecAdd -f tests/apps/vadd/vadd.cpp \
  --platform xilinx_u55c_gen3x16_xdma_3_202210_1 \
  --clock-period 3.33 -o build/vecadd.xo
```

The resulting [XO](../reference/output-files.md) can be simulated or linked.

## Build the documentation

Edit Markdown in `docs/src/`. [`SUMMARY.md`](https://github.com/tuna/tapa/blob/main/docs/src/SUMMARY.md)
defines the chapter order and navigation. For a local preview with
live reload, run the following target and open
[localhost:3000](http://localhost:3000).

```bash
bazel run //docs:serve
```

The preview uses mdBook's own theme. Bazel supplies mdBook and
mdbook-admonish on Linux x86-64 and macOS x86-64 or arm64. The targets
handle admonition setup. Build the HTML archive separately with
`bazel build //docs:build`. Its output is `bazel-bin/docs/book.tar.gz`.

### Preview the public site

Use Python 3.13 and an internet connection for the package install and
GitHub release metadata. This renders the manual inside the public
layout and creates the release, example and research pages.

```bash
bazel build //docs:build
python3.13 -m venv build/site-env
build/site-env/bin/python -m pip install -r docs/site/requirements.txt
build/site-env/bin/python docs/site/build.py
build/site-env/bin/python -m http.server 8080 --bind 127.0.0.1 --directory build/website
```

Open [localhost:8080](http://localhost:8080) and follow a link into the
manual. For the Read the Docs layout, URL checks and deployment, see the
[site guide](https://github.com/tuna/tapa/blob/main/docs/site/README.md).

## Run TAPA tests

Choose the smallest check that exercises your change. These labels all
use the vector adder.

| Test | What it runs |
|---|---|
| `//tests/apps/vadd:vadd` | C++ simulation |
| `//tests/apps/vadd:vadd-fixture-zipsim` | Analysis, fixture-based synthesis, ZIP packaging and Verilator |
| `//tests/apps/vadd:vadd-xosim` | HLS and fast RTL cosimulation with xsim |
| `//tests/apps/vadd:vadd-hw-emu` | Vitis hardware emulation with XRT |

```bash
bazel test --test_output=errors //tests/apps/vadd:vadd-fixture-zipsim
```

The [fixtures](https://github.com/tuna/tapa/blob/main/tests/apps/vadd/hls-fixtures/PROVENANCE.md)
supply HLS outputs, so this test can run through TAPA's code generator
and cosimulator without Xilinx tools. To check new HLS output, use
a test that invokes the vendor compiler.

Before submitting a change, [run the full checks](contributing.md#testing).

## Build binary distribution

Build a portable archive with the same Bazel configuration used for
[releases](release.md). Inspect its layout before installing.

```bash
bazel build --config=release //:tapa-pkg-tar
tar -tf bazel-bin/tapa-pkg-tar.tar | head
```

## Install the binary distribution

Extract into a new directory so you can compare the local build with
an existing release. These exports apply to the current shell.

```bash
export TAPA_HOME="$(mktemp -d)"
tar -xf bazel-bin/tapa-pkg-tar.tar -C "$TAPA_HOME"
export PATH="$TAPA_HOME/usr/bin:$PATH"
tapa --version
```

For a compressed archive compatible with the installer, run
`gzip -c bazel-bin/tapa-pkg-tar.tar > build/tapa.tar.gz` after creating
`build/`. See [installing a binary distribution](#installing-the-binary-distribution).

<a id="containerized-build-advanced"></a>

## Reproduce the CI build locally

### Prerequisites

Use this path to investigate a difference between your local build
and the CI environment. Install Docker and [act](https://nektosact.com).
Run it on a dedicated Docker host. The
[container action](https://github.com/tuna/tapa/blob/main/.github/actions/run-docker/action.yml)
stops other containers with the `tapa-github-runner` label before a run.

### Configuration

`.actrc` reads a Git-ignored `.ci-secrets` file in the repository root.
Set `UBUNTU_PRO_TOKEN` for the build image and `MAC_ADDRESS` for your
Vivado license. Keep credentials and license files out of commits and logs.

| Host setting | Default | Container mount |
|---|---|---|
| `TAPA_LICENSE_DIR` | `/share/software/licenses` | `/opt/licenses` |
| `TAPA_TOOLS_DIR` | `/share/software/tools` | `/opt/tools` |
| `TAPA_PLATFORMS_DIR` | `/share/software/xilinx/platforms` | `/opt/xilinx/platforms` |

The license file inside the container is `/opt/licenses/xilinx-ci.lic`.
Use `act --env NAME=value` to pass an alternative host directory to the job.

### Running containerized tests

```bash
act -W .github/workflows/dev-branches.yml -j test
```

The container shares a Bazel cache between runs. To debug using binaries
in the checkout's own `bazel-bin`, build the target locally.

### Creating a binary distribution

```bash
act workflow_dispatch -W .github/workflows/staging-build.yml -j build
```

Find `tapa.tar.gz` under `artifacts.out/`. The workflow log gives its
exact path.

### Installing the binary distribution

Pass the compressed local archive to the installer. Adjust the file path
to the archive you built. Check the proposed installation directory before
confirming replacement.

```bash
TAPA_LOCAL_PACKAGE=./build/tapa.tar.gz sh install.sh
```
