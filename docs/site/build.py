"""Build tapa.build, the installer origin and the Read the Docs edition."""

import argparse
import gzip
import hashlib
import json
import os
import re
import shutil
import subprocess
import tarfile
import tempfile
import tomllib
from datetime import date
from pathlib import Path
from urllib.request import Request, urlopen

from bs4 import BeautifulSoup
from jinja2 import Environment, FileSystemLoader, StrictUndefined
from manual import colorize, public_link, render_manual

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
GITHUB = "https://github.com/tuna/tapa"
ORIGIN = "https://tapa.build"


class Site:
    def __init__(self, output, rtd=False):
        self.output = output
        self.rtd = rtd
        self.pages = []
        self.env = Environment(
            loader=FileSystemLoader(HERE / "templates"),
            autoescape=True,
            undefined=StrictUndefined,
            trim_blocks=True,
            lstrip_blocks=True,
        )
        self.env.globals.update(github=GITHUB, origin=ORIGIN, rtd=rtd)
        self.env.filters["colorize"] = colorize
        shutil.copytree(HERE / "static", output / "assets", dirs_exist_ok=True)

    def write(self, path, content):
        target = self.output / path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(content)

    def write_json(self, path, data):
        self.write(path, json.dumps(data, ensure_ascii=False, separators=(",", ":")))

    def page(self, template, path, *, canonical, **kwargs):
        if template != "404":
            self.pages.append(ORIGIN + canonical)
        base = "../" * path.count("/") or "./"
        if self.rtd and template == "404":
            # An unknown path can be any number of directories deep.
            base = f"/en/{os.environ.get('READTHEDOCS_VERSION', 'latest')}/"
        html = self.env.get_template(template + ".html").render(
            canonical=canonical,
            page=template,
            assets=(base if self.rtd else "/") + "assets/",
            home=ORIGIN + "/" if self.rtd else "/",
            docs=base if self.rtd else "/docs/",
            **kwargs,
        )
        self.write(path, html)


def releases():
    # VERSION also changes on nights without a release. Only advertise published binaries.
    def fetch(path):
        request = Request("https://api.github.com/repos/tuna/tapa/releases" + path)
        if token := os.environ.get("GH_TOKEN"):
            request.add_header("Authorization", f"Bearer {token}")
        with urlopen(request, timeout=30) as f:
            return json.load(f)

    latest = fetch("/latest")
    result = []
    for item in [latest, *fetch("?per_page=100")]:
        tag = item["tag_name"]
        if (
            item["draft"]
            or item["prerelease"]
            or not re.fullmatch(r"v\d+\.\d+\.\d+", tag)
        ):
            continue
        if any(r["tag"] == tag for r in result):
            continue
        binary = next((a for a in item["assets"] if a["name"] == "tapa.tar.gz"), None)
        if not binary:
            continue
        digest = binary.get("digest") or ""
        if not re.fullmatch("sha256:[0-9a-f]{64}", digest):
            raise ValueError(f"Missing SHA-256 for {tag}")
        digest = digest.removeprefix("sha256:")
        result.append(
            {
                "tag": tag,
                "date": date.fromisoformat(item["published_at"][:10]),
                "size": f"{binary['size'] / 1024**2:.1f} MiB",
                "bytes": binary["size"],
                "digest": digest,
                "url": f"{GITHUB}/releases/download/{tag}/tapa.tar.gz",
            }
        )
    if not result or result[0]["tag"] != latest["tag_name"]:
        raise ValueError("No installable GitHub release")
    return result


def examples(book, output):
    """Bundle the same small designs used by the repository's simulation tests."""
    output.mkdir(parents=True, exist_ok=True)
    catalog = BeautifulSoup(
        (book / "tutorials/examples-catalog.html").read_text(), "html.parser"
    )
    for row in catalog.table.tbody.find_all("tr"):
        name, title, detail, run = (c.get_text() for c in row.find_all("td"))
        if not re.fullmatch(r"[a-z0-9-]+", name):
            raise ValueError(f"Unknown example name {name!r}")
        folder = ROOT / "tests/apps" / name
        # Do not ship a developer's scratch files from tests/apps.
        extra = {
            "vadd": ["v80.cfg"],
            "bandwidth": ["lfsr.h"],
            "graph": ["graph.txt", "nxgraph.hpp"],
        }
        files = [f"{name}.cpp", f"{name}-host.cpp", f"{name}.h", *extra.get(name, [])]
        target = output / (name + ".tar.gz")
        with (
            gzip.GzipFile(target, mode="wb", mtime=0) as packed,
            tarfile.open(fileobj=packed, mode="w") as archive,
        ):
            for source in [ROOT / "LICENSE", *(folder / f for f in sorted(files))]:
                info = tarfile.TarInfo(f"{name}/{source.name}")
                info.size = source.stat().st_size
                with source.open("rb") as data:
                    archive.addfile(info, data)
        yield {"name": name, "title": title, "detail": detail, "run": run}


def build_installer():
    origin = ROOT / "build/installer"
    if origin.exists():
        shutil.rmtree(origin)
    origin.mkdir(parents=True)
    shutil.copyfile(ROOT / "install.sh", origin / "index.html")
    shutil.copyfile(HERE / "installer-headers", origin / "_headers")


def build_site(site, book):
    versions = releases()
    latest = versions[0]
    revision = "main"
    if (ROOT / ".git").exists():
        revision = subprocess.check_output(
            ["git", "rev-parse", "HEAD"], cwd=ROOT, text=True
        ).strip()
    designs = list(examples(book, site.output / "examples"))
    kernel = (ROOT / "tests/apps/vadd/vadd.cpp").read_text()
    samples = {}
    for match in re.finditer(r"^void (\w+)\(.*?^}", kernel, re.MULTILINE | re.DOTALL):
        samples[match[1]] = {
            "line": kernel.count("\n", 0, match.start()) + 1,
            "text": match[0],
        }
    if set(samples) != {"VecAdd", "Mmap2Stream", "Stream2Mmap", "Add"}:
        raise ValueError("The task graph no longer matches tests/apps/vadd/vadd.cpp")
    site.env.globals.update(latest=latest, revision=revision)
    site.page(
        "index",
        "index.html",
        canonical="/",
        title="TAPA · Task-parallel C++ for FPGAs",
        description="Compile C++ dataflow programs into Verilog RTL for AMD Xilinx FPGAs. "
        "Run a software simulation on Linux without a board or vendor tools.",
        sources=samples,
        vadd=next(design for design in designs if design["name"] == "vadd"),
    )
    installer = (ROOT / "install.sh").read_bytes()
    downloads = [
        ("tapa.tar.gz", latest["url"], latest["bytes"], latest["digest"]),
        (
            "install.sh",
            "https://tapa.sh/",
            len(installer),
            hashlib.sha256(installer).hexdigest(),
        ),
    ]
    site.write(
        "releases/SHA256SUMS",
        "".join(f"{digest}  {name}\n" for name, _, _, digest in downloads),
    )
    site.page(
        "releases",
        "releases/index.html",
        canonical="/releases/",
        title="Releases",
        description="Download a TAPA compiler release for Linux x86-64, inspect the installer "
        "and verify the SHA-256 checksum before installation.",
        versions=versions,
        downloads=downloads,
    )
    site.page(
        "examples",
        "examples/index.html",
        canonical="/examples/",
        title="Examples",
        designs=designs,
        description="Download and run TAPA programs on a Linux CPU, from vector "
        "addition to packet switching, FFTs and matrix multiplication.",
    )
    site.page(
        "research",
        "research/index.html",
        canonical="/research/",
        title="Research",
        description="Read the papers behind TAPA and explore published FPGA designs, "
        "benchmarks and their original source code.",
    )
    for name in ("_headers", "robots.txt"):
        shutil.copy(HERE / name, site.output / name)


def redirects(site):
    """Apply mdBook's legacy chapter mappings before the catch-all rules."""
    config = tomllib.loads((ROOT / "docs/book.toml").read_text())
    rules = []
    for old, target in config["output"]["html"]["redirect"].items():
        dest = public_link(old, target)
        if ORIGIN + dest.split("#")[0] not in site.pages:
            raise ValueError(f"Missing redirect destination for {old}: {dest}")
        for prefix in ("/docs", "/en/latest", "/en/main"):
            rules.append(f"{prefix}{old} {dest} 301\n")
    site.write("_redirects", "".join(rules) + (HERE / "_redirects").read_text())


def sitemap(site):
    urls = "".join(f"<url><loc>{url}</loc></url>\n" for url in site.pages)
    site.write(
        "sitemap.xml",
        '<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/1.0">\n'
        + urls
        + "</urlset>\n",
    )


def build(book, rtd):
    output = rtd or ROOT / "build/website"
    if rtd:
        # Retain mdBook's printable edition and its supporting files on Read the Docs.
        shutil.copytree(book, output, dirs_exist_ok=True)
    elif output.exists():
        shutil.rmtree(output)
    site = Site(output, rtd=bool(rtd))
    if not rtd:
        build_site(site, book)
        for folder in ("figures", "tutorials/code"):
            shutil.copytree(book / folder, output / "docs" / folder)
    count = render_manual(book, site)
    site.page(
        "404",
        "404.html",
        canonical="/404",
        title="Page not found",
        description="Find a TAPA manual page, example or release.",
    )
    if not rtd:
        redirects(site)
        sitemap(site)
    print(f"Built {count} chapters in {output}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--book", type=Path, help="mdBook HTML folder instead of //docs:build"
    )
    edition = parser.add_mutually_exclusive_group()
    edition.add_argument(
        "--rtd", type=Path, help="Build only the manual with relative .html links"
    )
    edition.add_argument(
        "--installer-only",
        action="store_true",
        help="Build tapa.sh without mdBook or GitHub",
    )
    args = parser.parse_args()
    if not args.rtd:
        build_installer()
    if args.installer_only:
        return
    if args.book:
        build(args.book, args.rtd)
    else:
        with tempfile.TemporaryDirectory() as tmp:
            with tarfile.open(ROOT / "bazel-bin/docs/book.tar.gz") as archive:
                archive.extractall(tmp, filter="data")
            build(Path(tmp) / "book", args.rtd)


if __name__ == "__main__":
    main()
