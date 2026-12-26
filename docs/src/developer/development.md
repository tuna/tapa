<a id="developing-tapa"></a>

# Development workflow

After [building the compiler](build.md), identify the component that
owns the behavior. Work from a focused reproducer to the
[full submission checks](contributing.md#testing).

## Development environment

Run `bazel --version` and `rustup show active-toolchain` at the repository
root. Direct Cargo commands use `rust-toolchain.toml`. Machine-specific
settings such as the location of Vitis go in
[`VARS.local.bzl`](build.md#modify-the-build-configuration).

### Install pre-commit hooks

Install `pre-commit` with your package manager, then run these commands.

```bash
pre-commit --version
pre-commit install
pre-commit run --all-files
```

The hooks check staged files when you commit. Running all hooks also
checks untouched files. Inspect `git diff` after any formatter runs.
The repository configuration already excludes byte-sensitive golden files.

## Code structure

| Change | Start here | Follow the result to |
|---|---|---|
| C++ extraction | `tapacc/` | Graph JSON, rewritten sources and `tapa-ir` |
| Headers visible to the frontend | `tapa-system-include/` | The compiler's staged include tree |
| Commands and compiler passes | `tapa-core/` | [Rust crate boundaries](architecture.md#crate-responsibilities-and-layer-rule) |
| Shared Verilog templates | `tapa-core/tapa-codegen/assets/` | The emitted modules in `work.out/rtl/` |
| Tasks, streams and memory maps | `tapa-lib/` | C++ simulation queues and hardware interfaces |
| Host execution | `fpga-runtime/` | [Runtime backends and DPI](architecture.md#runtime-boundaries) |
| Build rules | `bazel/` | Bazel actions, tools and test targets |
| User documentation | `docs/src/` | Both [published editions](build.md#preview-the-public-site) |
| Navigation, search or layout | `docs/site/` | The public site and Read the Docs theme |

Use the [applications](https://github.com/tuna/tapa/tree/main/tests/apps)
for small examples, [functional tests](https://github.com/tuna/tapa/tree/main/tests/functional)
for end-to-end behavior, and [regression designs](https://github.com/tuna/tapa/tree/main/tests/regression)
for larger workloads.

### Trace a change through the compiler

For a frontend change, run the built wrapper on the
[vector adder](build.md#use-the-built-tapa) and compare `tapacc.json`
with `tapa.json` in the work directory. The first is the frontend's
output, the second is the compiler's typed state. If the graph is correct
but the hardware differs, inspect the [generated RTL](../reference/output-files.md)
and test with [fast cosimulation](../howto/fast-cosim.md).

For an interface change, start with the producer and consumer in the
[architecture guide](architecture.md). Check affected C++, Rust and RTL
representations together. A software simulation alone cannot verify a
generated pin name or wire width.

## Test coverage

Use [cargo-llvm-cov](https://github.com/taiki-e/cargo-llvm-cov) to
investigate paths in either Rust workspace. These commands run in separate
subshells so both start from the repository root.

```bash
(cd tapa-core && cargo llvm-cov --locked --workspace)
(cd fpga-runtime && cargo llvm-cov --locked --workspace -- --skip open_cosim_verilator)
```

The second command leaves out the `open_cosim_verilator` integration
tests. Those build `libfrt_dpi_verilator` and call `VERILATOR_BIN` or the
Verilator on `PATH`. With a [supported Verilator](../howto/fast-cosim.md),
remove the filter for coverage. Use `bazel test //fpga-runtime:cargo_test`
to exercise the workspace through Bazel.

Coverage helps locate gaps. CI has no percentage target. Remote and XRT
paths can require an SSH host or a board. State which environments the
tests actually exercised.

## Update dependencies

### General version bump process

Identify the component and the lock data that resolve the dependency.
Update the declaration, regenerate the affected data and inspect the
diff. Preserve unrelated pins. For Rust toolchain changes, update both
`MODULE.bazel` and `rust-toolchain.toml`.

### Bazel dependencies

Check the module in the [Bazel Central Registry](https://registry.bazel.build/).
Change its `bazel_dep` entry in `MODULE.bazel` and build a consumer.
Bazel refreshes the local `MODULE.bazel.lock` as needed.

### LLVM version updates

TAPA has two independent LLVM configurations.

| Purpose | Where to change it | What to check |
|---|---|---|
| Clang frontend for `tapacc` | `LLVM_VERSION_MAJOR`, `LLVM_VERSION_MINOR`, `LLVM_VERSION_PATCH` and `LLVM_SHA256` in `MODULE.bazel` | Verify the source archive hash and review patches in `bazel/patches/tapa-llvm-project/`. |
| C and C++ Bazel actions | Toolchain archives and `toolchains_llvm` settings in `MODULE.bazel` | Follow the [toolchain guide](https://github.com/tuna/tapa/tree/main/tools/llvm-toolchain) and check the selected distribution. |

Both currently use 23.1.2. An update to one can leave the other unchanged.

### Docker images

Edit the affected Dockerfile under `.github/docker/`. To refresh system
packages, advance its `Installing system dependencies as of` date so the
layer rebuilds. Check the changed image with the corresponding
[containerized job](build.md#running-containerized-tests).

### Pre-commit hooks

Run `pre-commit autoupdate` when updating hook revisions. Review changes
in `.pre-commit-config.yaml` and inspect formatting differences before
including them.

### Verifying updates

Build the consumer, inspect the resolved versions and run
[the full checks](contributing.md#testing). Commit the dependency change
with its corresponding documentation. Use the
[required commit format](contributing.md#pull-request-process).
