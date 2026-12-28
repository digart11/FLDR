"""Regression checks for license evidence collection (no external services)."""
import importlib.util
import tempfile
import unittest
from unittest.mock import patch
from pathlib import Path

spec = importlib.util.spec_from_file_location("notices", Path(__file__).with_name("generate-third-party.py"))
notices = importlib.util.module_from_spec(spec)
spec.loader.exec_module(notices)


class NoticeCollectionTests(unittest.TestCase):
    def test_workspace_named_src_supplies_notices_to_its_crates(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary) / "src"
            package = root / "crates" / "example"
            package.mkdir(parents=True)
            (root.parent / "NOTICE").write_text("Outside the checkout", encoding="utf-8")
            with patch.object(notices, "ROOT", root):
                metadata = {"manifest_path": str(package / "Cargo.toml")}
                self.assertEqual(notices.cargo_notices(metadata), [])
                (root / "LICENSE").write_text("Workspace license", encoding="utf-8")
                self.assertEqual(notices.cargo_notices(metadata), [root / "LICENSE"])

    def test_does_not_ingest_its_own_generated_notices(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            (root / "LICENSE").write_text("Upstream license", encoding="utf-8")
            (root / "legal").mkdir()
            (root / "legal/THIRD-PARTY-NOTICES.txt").write_text("Previous generated output", encoding="utf-8")
            self.assertEqual([path.relative_to(root).as_posix() for path in notices.own_notices(root)], ["LICENSE"])

    def test_keeps_upstream_notice_and_nested_license_texts(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            (root / "NOTICE").write_text("Author notice", encoding="utf-8")
            (root / "licenses").mkdir()
            (root / "licenses/MIT.txt").write_text("License body", encoding="utf-8")
            self.assertEqual({path.relative_to(root).as_posix() for path in notices.own_notices(root)}, {"NOTICE", "licenses/MIT.txt"})


if __name__ == "__main__":
    unittest.main()
