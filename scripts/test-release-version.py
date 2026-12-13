#!/usr/bin/env python3
"""Regression tests for release version consistency."""

import runpy
import tempfile
import unittest
from pathlib import Path


check_versions = runpy.run_path(
    str(Path(__file__).with_name("check-release-version.py"))
)["check_versions"]


class ReleaseVersionTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.manifest = self.root / "Cargo.toml"
        self.lock = self.root / "Cargo.lock"
        self.pkgbuild = self.root / "packaging/arch/PKGBUILD"
        self.pkgbuild.parent.mkdir(parents=True)
        self.manifest.write_text(
            '[package]\nname = "cvb"\nversion = "0.9.7"\n'
        )
        self.lock.write_text(
            '[[package]]\nname = "cvb"\nversion = "0.9.7"\n'
            '[[package]]\nname = "other"\nversion = "1.2.3"\n'
        )
        self.pkgbuild.write_text("pkgname=cvb\npkgver=0.9.7\npkgrel=1\n")

    def test_matching_versions(self):
        self.assertEqual(check_versions(self.root), "0.9.7")

    def test_stale_pkgbuild(self):
        self.pkgbuild.write_text("pkgver=0.9.3\n")
        with self.assertRaisesRegex(ValueError, "version mismatch"):
            check_versions(self.root)

    def test_stale_lock(self):
        self.lock.write_text(self.lock.read_text().replace("0.9.7", "0.9.6"))
        with self.assertRaisesRegex(ValueError, "version mismatch"):
            check_versions(self.root)

    def test_missing_manifest_version(self):
        self.manifest.write_text('[package]\nname = "cvb"\n')
        with self.assertRaises(KeyError):
            check_versions(self.root)

    def test_missing_lock_entry(self):
        self.lock.write_text('[[package]]\nname = "other"\nversion = "1.2.3"\n')
        with self.assertRaisesRegex(ValueError, "exactly one cvb"):
            check_versions(self.root)

    def test_duplicate_lock_entry(self):
        with self.lock.open("a") as stream:
            stream.write('[[package]]\nname = "cvb"\nversion = "0.9.7"\n')
        with self.assertRaisesRegex(ValueError, "exactly one cvb"):
            check_versions(self.root)

    def test_missing_pkgver(self):
        self.pkgbuild.write_text("pkgname=cvb\n")
        with self.assertRaisesRegex(ValueError, "exactly one pkgver"):
            check_versions(self.root)

    def test_duplicate_pkgver(self):
        self.pkgbuild.write_text("pkgver=0.9.7\npkgver=0.9.7\n")
        with self.assertRaisesRegex(ValueError, "exactly one pkgver"):
            check_versions(self.root)

    def test_malformed_version(self):
        self.pkgbuild.write_text("pkgver=0.9\n")
        with self.assertRaisesRegex(ValueError, "invalid release version"):
            check_versions(self.root)

    def test_dynamic_pkgver_is_rejected(self):
        self.pkgbuild.write_text("pkgver=$(printf 0.9.7)\n")
        with self.assertRaisesRegex(ValueError, "invalid release version"):
            check_versions(self.root)


if __name__ == "__main__":
    unittest.main()
