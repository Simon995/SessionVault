"""List the registry crates required by a verified candidate Cargo.lock (no Cargo execution)."""

import json
import re
import sys
import tomllib


def locked_crates(lock, project):
    root = project["package"]
    if lock.get("version") != 4 or "workspace" in project or "workspace" in root:
        raise ValueError("unsupported lock or workspace")
    local = []
    crates = {}
    for package in lock["package"]:
        name, version = package["name"], package["version"]
        if "source" not in package:
            local.append((name, version))
            continue
        if package["source"] != "registry+https://github.com/rust-lang/crates.io-index":
            raise ValueError("unsupported locked source")
        if not re.fullmatch(r"[A-Za-z0-9_-]+", name) or not re.fullmatch(
            r"[0-9]+\.[0-9]+\.[0-9]+(?:-[A-Za-z0-9.-]+)?(?:\+[A-Za-z0-9.-]+)?", version
        ):
            raise ValueError("unsupported crate identity")
        checksum = package["checksum"]
        archive = f"{name}-{version}.crate"
        if archive in crates or not re.fullmatch(r"[a-f0-9]{64}", checksum):
            raise ValueError("duplicate crate or invalid checksum")
        crates[archive] = checksum
    if local != [(root["name"], root["version"])] or not crates:
        raise ValueError("unsupported local packages or empty registry lock")
    return crates


def main():
    try:
        with open(sys.argv[1], "rb") as lock, open(sys.argv[2], "rb") as project:
            print(json.dumps(locked_crates(tomllib.load(lock), tomllib.load(project))))
    except (OSError, ValueError, KeyError, TypeError, IndexError):
        # Do not print TOML, paths, or errors originating from supplied files.
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
