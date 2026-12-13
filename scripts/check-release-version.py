#!/usr/bin/env python3
"""Check release metadata without modifying files or executing PKGBUILD."""

import re
import sys
import tomllib
from pathlib import Path


def check_versions(root):
    manifest = tomllib.loads((root / "Cargo.toml").read_text())
    lock = tomllib.loads((root / "Cargo.lock").read_text())
    pkgbuild = (root / "packaging/arch/PKGBUILD").read_text()

    package = manifest["package"]
    if package["name"] != "cvb":
        raise ValueError("Cargo.toml: expected package cvb")

    entries = [
        entry for entry in lock["package"]
        if entry["name"] == "cvb"
    ]
    if len(entries) != 1:
        raise ValueError("Cargo.lock: expected exactly one cvb package")

    declarations = re.findall(
        r"(?m)^[ \t]*pkgver[ \t]*=(.*)$", pkgbuild
    )
    if len(declarations) != 1:
        raise ValueError("PKGBUILD: expected exactly one pkgver declaration")

    versions = {
        "Cargo.toml": package["version"],
        "Cargo.lock": entries[0]["version"],
        "PKGBUILD": declarations[0].strip(),
    }

    for name, version in versions.items():
        if not isinstance(version, str) or not re.fullmatch(
            r"(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)",
            version,
        ):
            raise ValueError(f"{name}: invalid release version {version!r}")

    if len(set(versions.values())) != 1:
        details = ", ".join(f"{k}={v}" for k, v in versions.items())
        raise ValueError(f"release version mismatch: {details}")

    return package["version"]


def main():
    root = Path(__file__).resolve().parent.parent
    try:
        version = check_versions(root)
    except (OSError, ValueError, KeyError, TypeError) as error:
        print(f"FAIL: {error}", file=sys.stderr)
        return 1

    print(f"Release version consistency: {version} (OK)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
