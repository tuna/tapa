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
The interactive graph shows functions extracted from the vector adder.

## Publish

The repository's checked branch workflow can advance `main`. Read the
Docs then builds both tracking versions. Check the
[build dashboard](https://app.readthedocs.org/projects/tapa/builds/).
Publish the Cloudflare assets separately after checking the local output.
Rebuild the public site when the manual, templates, examples, installer
or published release changes.

Use the [Cloudflare CLI](https://developers.cloudflare.com/cf/projects/)
with Node.js 22.19 or later. These commands use `cf` 1.4.0. The dry runs
need no account credentials. Review the Worker name and domain for
each configuration.

```bash
cd docs/site
npx cf@1.4.0 deploy ../../build/website --dry-run
npx cf@1.4.0 deploy ../../build/installer --mode installer --dry-run
```

Authenticate with `npx cf@1.4.0 auth login` using an account with access
to the two Workers and zones. First publish the installer if its bytes
or headers changed. Confirm that its response matches the reviewed script
before advertising the checksum on the public site.

```bash
npx cf@1.4.0 deploy ../../build/installer --mode installer
curl -fsSL https://tapa.sh -o ../../build/served-install.sh
cmp ../../install.sh ../../build/served-install.sh
```

Publish the website from the same `docs/site/` directory.

```bash
npx cf@1.4.0 deploy ../../build/website
```

### Verify the public routes

```bash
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

Use **Workers & Pages → Worker → Deployments** to restore the last
known good version of the affected Worker. If the script changed, check
the installer hash on the matching website version as well. Custom
domains, the `www` redirect and zone HTTPS settings are separate from
asset deployments. Correct any source issue through the checked
repository workflow and verify both documentation hosts again.
