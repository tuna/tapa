<a id="releasing-tapa-builds"></a>

# Release TAPA

This guide is for maintainers with write access to
[tuna/tapa](https://github.com/tuna/tapa). To use an existing build,
[install a release](../start/installation.md).

Three versions can differ. `VERSION` is compiled into the binary.
The Git tag identifies its source. The latest published GitHub release
is what [the installer](https://tapa.sh/) downloads by default.

## Automated release process

### Choose the revision

1. Check the [staging results](https://github.com/tuna/tapa/actions/workflows/staging-build.yml)
   for the intended `main` commit. Confirm the version in `VERSION` and
   check that `v<version>` is available for the release.
2. If a version change is needed, land it through the
   [normal checks](contributing.md#continuous-integration) before publishing.
   The nightly version job advances the date in UTC−10 when changes since
   the last bump include paths outside `docs/`, `tests/` and `README.md`.
   It pushes to `ci/next`. A version bump alone creates no download.

### Publish the archive

Run [Publish Release](https://github.com/tuna/tapa/actions/workflows/publish-release.yml)
with **Run workflow** on the intended branch. Leave the version input
empty to use `VERSION`. The optional input sets the release name and
tag after the build. It cannot change the version compiled into the
binary. Supply only the number if you use it.

The build job creates `tapa.tar.gz` on a self-hosted runner. The publish
job uses `v<version>`, attaches the archive to a full GitHub release and
generates release notes. The workflow allows updates to an existing
release, so verify the tag before running it.

### Verify and announce the version

1. Open the [published release](https://github.com/tuna/tapa/releases/latest).
   Compare the tag and the release commit. Confirm `tapa.tar.gz` is
   present and check its SHA-256 digest against the release metadata.
2. [Test the package](#installing-a-release) in a clean directory.
   Compare `tapa --version` to the tag and run [vector addition](../start/first-run.md).
3. Update the hand-maintained `TAPA_VERSION` examples in `README.md` and
   `docs/src/start/installation.md` to the published version. Check that
   the pinned download works. The nightly job deliberately leaves these
   pins alone.
4. Check [Publish Website](https://github.com/tuna/tapa/actions/workflows/publish-website.yml).
   A successful release triggers a rebuild from `main`. Compare the
   [download page](https://tapa.build/releases/) with the published tag
   and archive digest. If the archive was added later, run **Publish
   Website** on `main` again. The installer follows the latest release
   without a script change.

The [publishing guide](https://github.com/tuna/tapa/blob/main/docs/site/README.md)
covers recovery and verification. Read the Docs tracks changes to
`main` independently of the release.

## Staging builds

A push to `main` or a matching tag runs
[Staging](https://github.com/tuna/tapa/actions/workflows/staging-build.yml).
It builds the archive, stores it as a workflow artifact for seven days
and tests it across the OS and Vitis combinations in the workflow
matrix. A push of a tag whose name starts with a character other than
`v` also creates a prerelease named `Staging Build <commit>` after
the tests pass.

## Installing a release

Check the [installer source](https://github.com/tuna/tapa/blob/main/install.sh)
against the file served on `tapa.sh`. Run from the repository root as
an ordinary user. This test uses a fresh prefix and leaves profiles
unchanged.

```bash
prefix="$(mktemp -d)"
curl -fsSL https://tapa.sh -o "$prefix/install.sh"
cmp install.sh "$prefix/install.sh"
```

Continue only if `cmp` succeeds. From the checkout used for the
release, test the version recorded in `VERSION`.

```bash
TAPA_VERSION="$(cat VERSION)" sh "$prefix/install.sh" \
  --target "$prefix/tapa" --no-modify-path
export TAPA_HOME="$prefix/tapa"
export PATH="$TAPA_HOME/usr/bin:$PATH"
tapa --version
```

Omit `TAPA_VERSION` to test the default published version. To test a
local staging artifact before publication, set
`TAPA_LOCAL_PACKAGE=/path/to/tapa.tar.gz` instead. Keep those installs
in separate directories.
