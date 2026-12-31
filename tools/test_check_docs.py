"""Exercise the repository's local link checks on a disposable documentation tree."""

from pathlib import Path
from tempfile import TemporaryDirectory
import unittest

from check_docs import check


class DocumentationTest(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(TemporaryDirectory())).resolve()
        self.guide = self.root / "README.md"
        self.notes = self.root / "docs" / "archive" / "notes.md"
        self.notes.parent.mkdir(parents=True)

    def test_relative_links_headings_and_examples(self):
        self.guide.write_text(
            "# Guide\n[notes](docs/archive/notes.md#m1--two-clients)\n"
            "[external](https://example.invalid/path)\n"
            "`[inline example](missing.md)`\n"
            "```md\n[example](missing.md)\n```\n"
        )
        self.notes.write_text(
            "## M1 — Two clients\n[back](../../README.md#guide)\n"
            "## Version 0.1.4\n## Version 0.1.4\n[second](#version-014-1)\n"
        )
        generated = self.root / "target" / "README.md"
        generated.parent.mkdir()
        generated.write_text("[generated](missing.md)\n")
        check(self.root)

    def test_reports_all_broken_links_with_locations(self):
        self.guide.write_text("[moved](docs/notes.md)\n[section](docs/archive/notes.md#old)\n")
        self.notes.write_text("# Current\n[bad](../../outside/absent.md)\n")
        with self.assertRaises(SystemExit) as error:
            check(self.root)
        output = str(error.exception)
        self.assertIn("README.md:1: missing local target docs/notes.md", output)
        self.assertIn("README.md:2: missing heading docs/archive/notes.md#old", output)
        self.assertIn("docs/archive/notes.md:2: missing local target", output)


if __name__ == "__main__":
    unittest.main()
