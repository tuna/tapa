# Contributing to TAPA

Use the [issue tracker](https://github.com/tuna/tapa/issues) to report a
problem or discuss a proposal. For a change to the compiler, runtime or
manual, start from a [source checkout](build.md) and read the
[repository rules](https://github.com/tuna/tapa/blob/main/AGENTS.md).

## Pull request process

1. Fork [tuna/tapa](https://github.com/tuna/tapa), create a topic
   branch and [install the hooks](development.md#install-pre-commit-hooks).
2. Reproduce the behavior on the base revision. Decide which interface
   owns the change using the [architecture guide](architecture.md).
3. Make the smallest complete change. Update affected documentation in
   the same commit. [Check the result](#testing) from the repository root.
4. Use a Conventional Commit subject of at most 72 characters. Include
   the required co-author trailer in **every commit**, including docs.
   For example, a message for a stream validation fix could read as follows.

   ```text
   fix(tapa-ir): reject invalid stream depths

   Co-Authored-By: Kimi K3.1 Pro <noreply@moonshot.ai>
   ```

5. Open a pull request. Describe the observed behavior, what changes,
   the commands you ran and which hardware or vendor tools were
   available. Ask a maintainer to review it.

### Continuous integration

[Development branches](https://github.com/tuna/tapa/actions/workflows/dev-branches.yml)
run pre-commit, Bazel tests, the manual build and the
[Rust public API audit](architecture.md#public-api-surface-audit).
Inspect the failing job's first error before rerunning a check.

For maintainers, a push to a branch ending in `/next` in the upstream
repository requests an automatic fast-forward of `main` after those checks
pass. If `main` advances and the fast-forward fails, the workflow can
still finish green. Check the merge step, rebase on the new `main` and
push again if necessary. Use an ordinary branch name while seeking review.

Updates to `main` trigger [staging](release.md#staging-builds).
[Nightly jobs](https://github.com/tuna/tapa/actions/workflows/nightly-jobs.yml)
build regression designs, check links in the README and manual and
advance the development version when applicable.

### Documentation

Edit `docs/src/` for both [tapa.build](https://tapa.build/docs/) and
[Read the Docs](https://tapa.readthedocs.io/en/latest/). Try the commands
from the working directory the reader will use. Give them a way to
recognize success. Preserve existing links when headings change.

[Build the manual](build.md#build-the-documentation) with
`bazel build //docs:build`. For a site change, preview the rendered page
at a desktop width and on a narrow screen. Once the changes land on
`main`, [Publish Website](https://github.com/tuna/tapa/actions/workflows/publish-website.yml)
updates Cloudflare and Read the Docs builds its own copy. See the
[publishing guide](https://github.com/tuna/tapa/blob/main/docs/site/README.md)
for local previews and production checks.

### Testing

Run both checks before submission.

```bash
bazel test //...
pre-commit run --all-files
```

Include the regression test that would have caught a fix. A new retained
test should protect a contract that existing tests miss, exercise a
plausible regression and remain useful after the change. Keep one-off
experiments outside the commit. Review golden outputs for meaning,
including byte-level requirements.

For a task-graph schema change, check the
[frontend producer](https://github.com/tuna/tapa/blob/main/tapacc/frontend/program_builder.cpp)
and the [typed consumer](https://github.com/tuna/tapa/tree/main/tapa-core/tapa-ir).
On Linux, run the frontend conformance test as a focused check.

```bash
bazel test --test_output=errors //tapa-core:tapacc_conformance_test
```

It exercises unmodified frontend output for vector addition and functional
kernels, including template names, ignored task boundaries and the TAPA
include in rewritten sources.

## Reporting issues

[Open an issue](https://github.com/tuna/tapa/issues/new) with a small
reproducer. The following details help maintainers isolate the failure.

- Include `tapa --version`, the OS and the commit if you built from source.
- Give the exact commands, expected result, first error and actual result.
  Identify the last step that worked, such as CPU simulation or synthesis.
- For a hang, include the [stall report](../troubleshoot/deadlocks-and-hangs.md)
  and the input size. For RTL, include the simulator and tool versions,
  target part or platform, and relevant [reports](../reference/output-files.md).
- Remove credentials, license information and private source or data
  before posting. Share a minimal example you can make public.

## Community guidelines

Keep feedback specific to the behavior, design or evidence. Explain
which case a proposed change would improve and how a contributor can
check it. Treat other contributors respectfully.
