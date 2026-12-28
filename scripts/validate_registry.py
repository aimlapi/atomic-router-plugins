#!/usr/bin/env python3
"""Validate registry.json against registry.schema.json (JSON Schema 2020-12) and the
cross-entry rules JSON Schema cannot express (unique ids, dependency ids present in the
index, asset name matches id, every plugin version is its own release tag `<id>-v<X.Y.Z>`,
a legacy plain `vX.Y.Z` is still accepted).

Usage: validate_registry.py [--require-jsonschema] registry.json registry.schema.json

The Python `jsonschema` package is used when installed; `--require-jsonschema` fails if it
is missing (used in CI). `registry-gen --validate` is the dependency-free canonical
validator for the same rules (it mirrors the router's Rust validator).
"""

from __future__ import annotations

import json
import re
import sys
from pathlib import Path


def main(argv: list[str]) -> int:
    require = "--require-jsonschema" in argv
    args = [a for a in argv if not a.startswith("--")]
    if len(args) != 2:
        print(__doc__.strip(), file=sys.stderr)
        return 2
    registry_path, schema_path = Path(args[0]), Path(args[1])
    registry = json.loads(registry_path.read_text())
    schema = json.loads(schema_path.read_text())

    try:
        from jsonschema import Draft202012Validator
    except ImportError:
        if require:
            print("error: python package `jsonschema` is required (pip install jsonschema)", file=sys.stderr)
            return 1
        print("note: `jsonschema` is not installed; running cross-entry checks only "
              "(use registry-gen --validate for full validation)", file=sys.stderr)
    else:
        errors = sorted(
            Draft202012Validator(schema).iter_errors(registry),
            key=lambda e: list(e.absolute_path),
        )
        for error in errors:
            print(f"schema error at {'/'.join(map(str, error.absolute_path)) or '<root>'}: {error.message}", file=sys.stderr)
        if errors:
            return 1

    plugins = registry.get("plugins", [])
    ids = [plugin.get("id") for plugin in plugins]
    problems: list[str] = []
    if len(ids) != len(set(ids)):
        problems.append("duplicate plugin ids")
    version_pattern = re.compile(r"^(?:[a-z0-9][a-z0-9_]{0,31}-)?v\d+\.\d+\.\d+(-[0-9A-Za-z.-]+)?$")
    for plugin in plugins:
        pid = plugin.get("id")
        version = str(plugin.get("version"))
        if not version_pattern.fullmatch(version):
            problems.append(f"{pid}: bad version {version!r}")
        elif not version.startswith("v") and not version.startswith(f"{pid}-v"):
            problems.append(f"{pid}: version {version!r} must be {pid}-vX.Y.Z")
        if plugin.get("asset") != f"atomic_router_provider_{pid}.wasm":
            problems.append(f"{pid}: asset does not match id")
        for dependency in plugin.get("dependencies") or []:
            if dependency not in ids:
                problems.append(f"{pid}: dependency {dependency!r} is not in the index")
    if problems:
        for problem in problems:
            print(f"error: {problem}", file=sys.stderr)
        return 1
    print(f"{registry_path}: valid schema 1 registry ({len(plugins)} plugins)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
