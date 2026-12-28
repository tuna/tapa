"""Use mdBook's navigation, links, heading IDs and rendered admonitions on both hosts."""

import re
from dataclasses import dataclass
from pathlib import Path
from urllib.parse import urljoin, urlsplit

from bs4 import BeautifulSoup
from markupsafe import Markup, escape
from pygments import highlight
from pygments.formatters import HtmlFormatter
from pygments.lexers import get_lexer_by_name
from pygments.util import ClassNotFound


@dataclass(frozen=True)
class Chapter:
    group: str
    title: str
    path: str

    @property
    def slug(self):
        return (
            "" if self.path == "index.html" else self.path.removesuffix(".html") + "/"
        )

    @property
    def source(self):
        return "README.md" if not self.slug else self.slug.rstrip("/") + ".md"


def chapters(book):
    toc = BeautifulSoup((book / "toc.html").read_text(), "html.parser")
    for node in toc.select(".part-title, .chapter-item > a"):
        if node.name == "li":
            group = node.get_text(strip=True)
        else:
            if node.strong:
                node.strong.decompose()
            yield Chapter(group, node.get_text(strip=True), node["href"])


def colorize(text, language):
    try:
        lexer = get_lexer_by_name(language, stripnl=False, ensurenl=False)
    except ClassNotFound:
        return escape(text)
    return Markup(highlight(text, lexer, HtmlFormatter(nowrap=True)).rstrip("\n"))


def public_link(source, href):
    """Resolve a relative mdBook link for the directory URLs on tapa.build."""
    target = urlsplit(urljoin("/docs/" + source.lstrip("/"), href))
    if target.path.endswith(".html"):
        path = target.path.removesuffix("index.html").removesuffix(".html")
        target = target._replace(path=path.rstrip("/") + "/")
    return target.geturl()


def read_chapter(book, chapter, rtd):
    body = BeautifulSoup((book / chapter.path).read_text(), "html.parser").main
    for tag in body.select(".admonition-anchor-link"):
        tag.decompose()
    for link in body.select("a[href]"):
        href = link["href"]
        if link.get("class") == ["header"]:
            link["class"] = ["permalink"]
        if rtd or urlsplit(href).scheme or href.startswith(("#", "/")):
            continue
        link["href"] = public_link(chapter.path, href)
    if not rtd:
        for img in body.select("img[src]"):
            img["src"] = urljoin("/docs/" + chapter.path, img["src"])
    return body


def format_code(body):
    for code in body.select("pre > code"):
        lang = next(
            (s[9:] for s in code.get("class", []) if s.startswith("language-")), ""
        )
        if lang and lang != "text":
            content = colorize(code.get_text(), lang)
            code.clear()
            code.append(BeautifulSoup(str(content), "html.parser"))


def table_labels(body):
    """Keep column names visible when a long row wraps into a mobile list."""
    for table in body.select(".table-wrapper table"):
        labels = [cell.get_text(strip=True) for cell in table.select("thead th")]
        for cell in table.select("thead th"):
            cell["scope"] = "col"
        if not labels or (len(labels) < 3 and labels[0] not in {"Flag", "Wrapper"}):
            continue
        table["class"] = "responsive"
        # Explicit roles retain table semantics when CSS changes the display type.
        table["role"] = "table"
        for group in table.select("thead, tbody"):
            group["role"] = "rowgroup"
        for cell in table.select("th"):
            cell["role"] = "columnheader"
        for row in table.select("tr"):
            row["role"] = "row"
            for label, cell in zip(labels, row.select("td"), strict=False):
                cell["role"] = "cell"
                cell["data-field"] = label


def reference_rows(table, chapter, section):
    """Give each reference entry a direct destination, even in long tables."""
    category = table.th.get_text(strip=True)
    if category not in {
        "Flag",
        "Host flag",
        "Variable",
        "Method",
        "Member",
        "Channel",
        "Wrapper",
        "Macro",
        "Attribute",
    }:
        return
    for row in table.select("tbody tr"):
        cells = row.find_all("td")
        title = cells[0].get_text(strip=True)
        if title == "—":
            title = cells[1].get_text(strip=True)
        key = re.sub("[^a-z0-9_]+", "-", title.lower()).strip("-")
        row["id"] = section["id"] + "-" + key
        yield {
            "page": section.get_text(strip=True),
            "group": chapter.title,
            "path": chapter.path + "#" + row["id"],
            "title": title,
            "text": " ".join(cell.get_text(" ", strip=True) for cell in cells[1:]),
        }


def sections(body, chapter, index):
    """Index sections and reference rows, keeping command and C++ punctuation."""
    current = section = None
    for item in body.find_all(recursive=False):
        if item.name in ("h1", "h2", "h3", "h4"):
            if item.name == "h2":
                section = item
            current = {
                "page": chapter.title,
                "group": chapter.group,
                "path": chapter.path
                if item.name == "h1"
                else chapter.path + "#" + item["id"],
                "title": item.get_text().strip(),
                "text": "",
            }
            index.append(current)
        elif current is not None:
            if section and item.table and chapter.group == "Reference":
                rows = list(reference_rows(item.table, chapter, section))
                if rows:
                    index.extend(rows)
                    continue
            text = item.get_text()
            if item.table:
                text = " ".join(cell.get_text() for cell in item.select("td, th"))
            current["text"] += " " + " ".join(text.split())


def render_manual(book: Path, site):
    rtd = site.rtd
    pages = list(chapters(book))
    if not pages or pages[0].path != "index.html":
        raise ValueError("Missing mdBook table of contents or landing page")
    index = []
    for i, chapter in enumerate(pages):
        body = read_chapter(book, chapter, rtd)
        if "```admonish" in body.get_text():
            raise ValueError(f"Unrendered admonition in {chapter.path}")
        sections(body, chapter, index)
        toc = [(h["id"], h.get_text().strip(), h.name) for h in body.select("h2, h3")]
        summary = next((p for p in body.select("p") if p.get_text(strip=True)), None)
        description = " ".join(summary.get_text().split()) if summary else chapter.title
        table_labels(body)
        format_code(body)
        site.page(
            "chapter",
            chapter.path if rtd else "docs/" + chapter.slug + "index.html",
            title=body.h1.get_text().strip(),
            description=description[:220],
            article=Markup(body.decode_contents()),
            chapter=chapter,
            pages=pages,
            toc=toc,
            prev=pages[i - 1] if i else None,
            next=pages[i + 1] if i + 1 < len(pages) else None,
            canonical="/docs/" + chapter.slug,
        )
    site.write_json("search.json" if rtd else "docs/search.json", index)
    return len(pages)
