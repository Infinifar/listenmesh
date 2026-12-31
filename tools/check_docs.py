"""Check local inline Markdown links and section headings without network access."""

import os
from pathlib import Path
import re
from urllib.parse import unquote, urlsplit


ROOT = Path(__file__).resolve().parents[1]
LINK = re.compile(r"\]\(([^\s)]+)\)")
HEADING = re.compile(r"^#{1,6}\s+(.+)")


def documents(root):
    # Source archives have no Git index. Prune generated trees before walking them.
    skip = {"target", "build", "node_modules"}
    for folder, dirs, files in os.walk(root):
        dirs[:] = [name for name in dirs if name not in skip and
                   (not name.startswith(".") or name == ".github")]
        for name in files:
            if name.endswith(".md"):
                yield Path(folder) / name


def scan(path):
    headings = set()
    links = []
    fence = None
    for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
        if fence:
            if line.strip() == fence:
                fence = None
        elif match := re.match(r"^\s*(`{3,}|~{3,})", line):
            fence = match[1]
        else:
            if heading := HEADING.match(line):
                slug = re.sub(r"[^\w -]", "", heading[1].strip().lower()).replace(" ", "-")
                anchor = slug
                suffix = 0
                while anchor in headings:
                    suffix += 1
                    anchor = f"{slug}-{suffix}"
                headings.add(anchor)
            prose = re.sub(r"(`+).*?\1", "", line)
            links.extend((number, link) for link in LINK.findall(prose))
    return headings, links


def check(root):
    docs = {path: scan(path) for path in sorted(documents(root)) if not path.is_symlink()}
    count = 0
    errors = []
    for source, (_, links) in docs.items():
        for line, link in links:
            url = urlsplit(link)
            if url.scheme or url.netloc:
                continue
            count += 1
            target = (source.parent / unquote(url.path)).resolve() if url.path else source
            if not target.is_relative_to(root) or not target.exists():
                errors.append(f"{source.relative_to(root)}:{line}: missing local target {link}")
            elif url.fragment and target.suffix == ".md":
                if target not in docs or unquote(url.fragment) not in docs[target][0]:
                    errors.append(f"{source.relative_to(root)}:{line}: missing heading {link}")
    if errors:
        raise SystemExit("\n".join(errors))
    print(f"Checked {count} local links in {len(docs)} Markdown files")


if __name__ == "__main__":
    check(ROOT)
