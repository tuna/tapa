"""Compare Cloudflare responses with the static build without running the installer."""

import argparse
import sys
import time
from pathlib import Path
from urllib.error import URLError
from urllib.request import Request, urlopen

ROOT = Path(__file__).resolve().parents[2]


def check(url, file, headers=None):
    expected = file.read_bytes()
    request = Request(
        url, headers={"User-Agent": "TAPA deployment check (+https://github.com/tuna/tapa)"}
    )
    with urlopen(request, timeout=15) as response:
        if response.status != 200 or response.geturl() != url:
            return f"{url} did not return a direct HTTP 200"
        if response.read(len(expected) + 1) != expected:
            return f"{url} differs from {file.name}"
        for name, value in (headers or {}).items():
            if response.headers.get(name) != value:
                return f"{url} has a different {name} header"
    return None


def installer():
    rules = (ROOT / "docs/site/installer-headers").read_text().splitlines()
    headers = dict(rule.strip().split(": ", 1) for rule in rules[1:])
    return check("https://tapa.sh/", ROOT / "install.sh", headers)


def website():
    for path in (
        "",
        "releases/",
        "releases/SHA256SUMS",
        "docs/",
        "docs/search.json",
        "examples/vadd.tar.gz",
    ):
        file = ROOT / "build/website" / path
        if file.is_dir():
            file /= "index.html"
        if error := check("https://tapa.build/" + path, file):
            return error
    return None


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("target", choices=("installer", "website"))
    parser.add_argument(
        "--compare", action="store_true", help="Report changed=true or changed=false"
    )
    args = parser.parse_args()
    verify = installer if args.target == "installer" else website
    # Allow for edge propagation. A failed request is not evidence of a change.
    for delay in (0, 3, 6, 12, 24):
        time.sleep(delay)
        try:
            error = verify()
        except (URLError, TimeoutError) as exc:
            print(exc, file=sys.stderr)
            continue
        if args.compare:
            print("changed=true" if error else "changed=false")
            return
        if not error:
            print(f"Verified {args.target}")
            return
        print(error, file=sys.stderr)
    sys.exit(f"Could not verify {args.target}")


if __name__ == "__main__":
    main()
