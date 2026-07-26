#!/usr/bin/env python3
"""Require a lockstep release bump when canonical porter sources change."""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
from pathlib import Path
from typing import Any

PLUGIN_NAMES = ("codex-to-claude", "claude-to-codex")
SEMVER_RE = re.compile(r"^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$")


def is_porter_change(path: str) -> bool:
    """Return whether a changed path belongs to the canonical porter."""
    return path == "porter" or path.startswith("porter/")


def parse_semver(version: str) -> tuple[int, int, int]:
    match = SEMVER_RE.fullmatch(version)
    if not match:
        raise ValueError(f"not a stable semantic version: {version!r}")
    return tuple(int(part) for part in match.groups())


def parse_porter_version(cargo_toml: str) -> str:
    """Read package.version without requiring a TOML dependency."""
    in_package = False
    for raw_line in cargo_toml.splitlines():
        line = raw_line.strip()
        if line == "[package]":
            in_package = True
            continue
        if in_package and line.startswith("["):
            break
        if in_package:
            match = re.fullmatch(r'version\s*=\s*"([^"]+)"', line)
            if match:
                return match.group(1)
    raise ValueError("porter/Cargo.toml is missing [package].version")


def release_versions(
    registry: dict[str, Any], porter_version: str
) -> dict[str, str]:
    plugins = {plugin["name"]: plugin["version"] for plugin in registry["plugins"]}
    return {
        "marketplace": registry["marketplace"]["version"],
        **{name: plugins[name] for name in PLUGIN_NAMES},
        "agent-porter": porter_version,
    }


def validate_release_bump(
    changed_paths: list[str],
    base_registry: dict[str, Any],
    current_registry: dict[str, Any],
    base_porter_version: str,
    current_porter_version: str,
) -> list[str]:
    """Return policy violations; an unrelated PR has no release requirement."""
    if not any(is_porter_change(path) for path in changed_paths):
        return []

    try:
        before = release_versions(base_registry, base_porter_version)
        after = release_versions(current_registry, current_porter_version)
    except (KeyError, TypeError) as exc:
        return [f"registry is missing a required release version: {exc}"]

    errors: list[str] = []
    if len(set(after.values())) != 1:
        rendered = ", ".join(f"{name}={version}" for name, version in after.items())
        errors.append(f"release versions must stay in lockstep; found {rendered}")

    for name in after:
        try:
            old = parse_semver(before[name])
            new = parse_semver(after[name])
        except ValueError as exc:
            errors.append(f"{name}: {exc}")
            continue
        if new <= old:
            errors.append(
                f"{name} must advance when porter/ changes "
                f"({before[name]} -> {after[name]})"
            )
    return errors


def git(repo: Path, *args: str) -> str:
    completed = subprocess.run(
        ["git", "-C", str(repo), *args],
        check=False,
        capture_output=True,
        text=True,
    )
    if completed.returncode != 0:
        detail = completed.stderr.strip() or completed.stdout.strip()
        raise RuntimeError(f"git {' '.join(args)} failed: {detail}")
    return completed.stdout


def load_base_registry(repo: Path, base_ref: str) -> dict[str, Any]:
    return json.loads(git(repo, "show", f"{base_ref}:registry/plugins.json"))


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Require marketplace and porter plugin version bumps for porter/ changes."
    )
    parser.add_argument("base_ref", help="PR base commit/ref used for merge-base comparison")
    parser.add_argument(
        "--repo-root",
        type=Path,
        default=Path(__file__).resolve().parent.parent,
        help=argparse.SUPPRESS,
    )
    args = parser.parse_args()
    repo = args.repo_root.resolve()

    try:
        changed_paths = git(
            repo,
            "diff",
            "--name-only",
            "--no-renames",
            f"{args.base_ref}...HEAD",
            "--",
        ).splitlines()
        base_registry = load_base_registry(repo, args.base_ref)
        current_registry = json.loads(
            (repo / "registry" / "plugins.json").read_text()
        )
        base_porter_version = parse_porter_version(
            git(repo, "show", f"{args.base_ref}:porter/Cargo.toml")
        )
        current_porter_version = parse_porter_version(
            (repo / "porter" / "Cargo.toml").read_text()
        )
        errors = validate_release_bump(
            changed_paths,
            base_registry,
            current_registry,
            base_porter_version,
            current_porter_version,
        )
    except (OSError, ValueError, json.JSONDecodeError, RuntimeError) as exc:
        print(f"::error::Unable to check porter release version: {exc}", file=sys.stderr)
        return 2

    if not any(is_porter_change(path) for path in changed_paths):
        print("Porter release check: porter/ unchanged; no version bump required.")
        return 0
    if errors:
        for error in errors:
            print(f"::error::Porter release check: {error}", file=sys.stderr)
        print(
            "::error::Bump marketplace.version and both porter plugin versions "
            "in registry/plugins.json plus package.version in "
            "porter/Cargo.toml, then run "
            "./scripts/sync-porter.sh and "
            "python3 scripts/generate-manifests.py.",
            file=sys.stderr,
        )
        return 1

    before = release_versions(base_registry, base_porter_version)["marketplace"]
    after = release_versions(current_registry, current_porter_version)["marketplace"]
    print(f"Porter release check: OK ({before} -> {after}).")
    return 0


if __name__ == "__main__":
    sys.exit(main())
