# Publishing TAPA

The two [Cloudflare Workers](https://developers.cloudflare.com/workers/static-assets/)
serve static files. The installer is a separate deployment.
[Read the Docs](https://tapa.readthedocs.io/en/latest/) builds the manual
from the same source as [tapa.build](https://tapa.build/).

| Address | Source | Output |
|---|---|---|
| `tapa.build` | Templates here, `docs/src/`, GitHub releases and `tests/apps/` | `build/website/` for `tapa-build` |
| `tapa.sh` | The repository's `install.sh`, served as plain text | `build/installer/` for `tapa-sh` |
| `tapa.readthedocs.io/en/latest/` and `/en/main/` | `.readthedocs.yaml` on `main` | `$READTHEDOCS_OUTPUT/html` |

## Build both editions

Run from a clean checkout at the revision you intend to publish.
Use [Bazel](https://bazel.build/install) and Python 3.13. Keep personal
files outside the generated directories. A public build replaces
`build/website/` and `build/installer/`.

```bash
bazel build //docs:build
python3.13 -m venv build/site-env
build/site-env/bin/python -m pip install -r docs/site/requirements.txt
build/site-env/bin/python docs/site/build.py
build/site-env/bin/python docs/site/build.py --rtd build/preview/en/latest
cmp install.sh build/installer/index.html
```

`build.py` extracts the Bazel manual into a temporary directory.
To use a prebuilt mdBook folder instead, pass `--book PATH`. Read the
Docs uses this option with `--rtd` and does not need the GitHub API.

The public build fetches [release metadata](https://api.github.com/repos/tuna/tapa/releases)
and checks for the latest published archive and SHA-256 digests. It
does not embed tokens or fetch a release in the reader's browser.
If GitHub rate-limits requests, retry after the reset time. Do not
substitute the nightly `VERSION` for a published release.

### Inspect locally

Start each server in a separate terminal from the repository root.

```bash
build/site-env/bin/python -m http.server 8080 --bind 127.0.0.1 --directory build/website
```

```bash
build/site-env/bin/python -m http.server 8081 --bind 127.0.0.1 --directory build/preview
```

- Check [the public site](http://localhost:8080/) and
  [the versioned manual](http://localhost:8081/en/latest/). Open a nested
  page and follow a chapter link. Read the Docs links should stay inside
  the same version and use `.html`. Public chapters use `/docs/…/`.
- Test the homepage fallback in Chromium with JavaScript and caching
  disabled. Block `/assets/fpga.avif` in DevTools and reload. The orange
  vector chip and TAPA mark should remain visible without a broken-image
  icon. Unblock the file and reload. The detailed chip should appear in
  the same position with a single image request.
- Search for `--clock-period` and `tapa::async_mmap`. Navigate with arrow
  keys, Enter and Escape. On a narrow screen, open **All chapters**,
  choose **C++ API**, then use **On this page** to jump to **Streams**.
  Check light and dark themes and the command copy buttons.
- Open each task in the diagram. Download an example, unpack it into a
  fresh directory and follow the instructions with the published compiler.
- Check the tag, archive size, source, installer hash and release checksum
  on the releases page. Python's preview server does not apply the
  Cloudflare `_headers` or `_redirects` rules.

### Edit the manual and examples

Keep chapter content in `docs/src/` and chapter order in `SUMMARY.md`.
[mdBook](https://rust-lang.github.io/mdBook/) resolves Markdown links
and generates heading IDs. `manual.py` reads the resulting HTML, highlights
code and builds the local search index. Preserve established chapter paths
and heading IDs when editing pages. Use a separate anchor for a retired
heading if the new heading generates a different ID.

The `[output.html.redirect]` table in `docs/book.toml` maps old Sphinx
addresses to the current chapters. Use a relative target so the link
stays in the same Read the Docs version. The public build converts the
same mappings to Cloudflare redirects. Check both the old
[installation page](https://tapa.rtfd.io/en/latest/user/installation.html)
and a [reference page](https://tapa.build/en/main/ref/api.html).

The first table in `docs/src/tutorials/examples-catalog.md` supplies the
small design names, descriptions and commands. The public build includes
each kernel, host, header, license and the extra files listed in
`examples()`. Update that list when adding a helper header or data file.
The interactive graph shows functions and source line numbers extracted
from the vector adder. Check that each task highlights the matching
`.invoke()` and that **Run locally** agrees with the examples page. Git
builds link downloads to the source revision used to produce them.

The release page publishes `releases/SHA256SUMS` for the latest
`tapa.tar.gz` and current `install.sh`. Check both files with
`sha256sum -c SHA256SUMS`. The browser verification control uses Web
Crypto on HTTPS and localhost. Test a matching file and an altered copy.
The browser should make no requests when a file is selected.

## Publish

[Publish Website](https://github.com/tuna/tapa/actions/workflows/publish-website.yml)
runs on every push to `main`. It also refreshes the download page after
[Publish Release](https://github.com/tuna/tapa/actions/workflows/publish-release.yml)
succeeds and when maintainers publish, edit, unpublish or delete a
release on GitHub. A release made with `GITHUB_TOKEN`
[doesn't start another release workflow](https://docs.github.com/en/actions/how-tos/write-workflows/choose-when-workflows-run/trigger-a-workflow).
The completion trigger covers that case. A release event on a tag
requests a new run on `main` without accessing the Cloudflare secret.

Deployments run one at a time. Each checks out the current `main` after
it gets the lock, even on a rerun. The job compares the live installer
with `install.sh` and `installer-headers`. It deploys a changed installer
and verifies the response before building the website. A manual run can
force a fresh installer deployment. The website build reads the release
API with a read-only GitHub token. A missing archive or checksum on the
latest release stops the website update.

Check the Actions summary for the source commit. For a missing asset,
finish the release on GitHub and use **Run workflow** on `main`. If the
installer changed and the site failed, rerun promptly so the public
checksum matches the new script. Read the Docs builds both tracking
versions independently. Check its
[build dashboard](https://app.readthedocs.org/projects/tapa/builds/).

### Configure Cloudflare access

Use a GitHub environment named `cloudflare` with a deployment rule for
the `main` branch only. Set the environment variable
`CLOUDFLARE_ACCOUNT_ID` to the hosting account ID. Set the environment
secret `CLOUDFLARE_API_TOKEN` to an
[account token](https://developers.cloudflare.com/fundamentals/api/get-started/account-owned-tokens/)
with **Workers Scripts Write** for that account. Keep DNS, routes and
token management out of the token. The custom domains must already
point at the Workers in the table above. Only the two deploy steps
receive the secret. Rotate it by replacing the environment secret,
running the workflow on `main` and revoking the old token after success.

### Check the upload locally

Use Node.js 24 with the locked [Cloudflare CLI](https://developers.cloudflare.com/cf/projects/).
These dry runs require no credentials.

```bash
cd docs/site
npm ci --ignore-scripts
node_modules/.bin/cf deploy ../../build/website --dry-run
node_modules/.bin/cf deploy ../../build/installer --mode installer --dry-run
```

### Verify the public routes

From the repository root, use the same checks as the workflow. These
compare the live installer and its headers, homepage, releases, checksum
file, manual, search index and vector addition archive with the local build.

```bash
build/site-env/bin/python docs/site/verify.py installer
build/site-env/bin/python docs/site/verify.py website
curl -fsSI https://tapa.build/
curl -fsSI 'https://www.tapa.build/docs/?source=check'
curl -fsSI https://tapa.build/docs/start/first-run/
curl -fsSI https://tapa.readthedocs.io/en/latest/start/first-run.html
curl -fsSI https://tapa.sh/
```

Expect HTTPS on both domains. The `www` redirect should preserve the path
and query on the apex. Verify that a missing page returns 404 and
`tapa.sh` returns `text/plain` with `no-store`. Compare the live script
with `install.sh` even if only the main site changed. Test the
[installation](https://tapa.build/docs/start/installation/) and
[first run](https://tapa.build/docs/start/first-run/) with a fresh user
directory.

On Read the Docs, open the [version menu](https://docs.readthedocs.com/platform/stable/flyout-menu.html)
on a chapter and check both tracking versions. The host loads this menu
only on the published pages. Its header belongs inside the **Read the
Docs** landmark so screen readers find one page banner. Check that
copying code shows TAPA's confirmation independently of host notifications.

### Roll back

If a faulty revision is still on `main`, disable **Publish Website**
and stop any active publish before restoring an older deployment.
Use **Workers & Pages → Worker → Deployments** to restore the last
known good version of the affected Worker. If the script changed, check
the installer hash on the matching website version as well. Custom
domains, the `www` redirect and zone HTTPS settings are separate from
asset deployments. Correct the source through the checked repository
workflow. Re-enable publishing, run it on `main` and verify both
documentation hosts again.
