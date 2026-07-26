"""Tests for the porter release-version CI policy."""

from __future__ import annotations

import importlib.util
from pathlib import Path

import pytest

_HERE = Path(__file__).resolve().parent
_TARGET = _HERE.parent / "check-porter-version-bump.py"

spec = importlib.util.spec_from_file_location("check_porter_version_bump", _TARGET)
assert spec and spec.loader
_mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(_mod)

parse_semver = _mod.parse_semver
parse_porter_version = _mod.parse_porter_version
validate_release_bump = _mod.validate_release_bump


def _registry(version: str, **overrides: str) -> dict:
    versions = {
        "marketplace": version,
        "codex-to-claude": version,
        "claude-to-codex": version,
        **overrides,
    }
    return {
        "marketplace": {"version": versions["marketplace"]},
        "plugins": [
            {
                "name": "codex-to-claude",
                "version": versions["codex-to-claude"],
            },
            {
                "name": "claude-to-codex",
                "version": versions["claude-to-codex"],
            },
        ],
    }


def test_unrelated_change_does_not_require_release_bump() -> None:
    errors = validate_release_bump(
        ["README.md", "scripts/test.sh"],
        _registry("0.3.0"),
        _registry("0.3.0"),
        "0.3.0",
        "0.3.0",
    )
    assert errors == []


@pytest.mark.parametrize(
    "path",
    ["porter/src/main.rs", "porter/wrappers/session-start.sh", "porter/Cargo.lock"],
)
def test_canonical_porter_change_accepts_lockstep_bump(path: str) -> None:
    errors = validate_release_bump(
        [path],
        _registry("0.3.0"),
        _registry("0.4.0"),
        "0.3.0",
        "0.4.0",
    )
    assert errors == []


def test_porter_change_rejects_missing_bump() -> None:
    errors = validate_release_bump(
        ["porter/src/main.rs"],
        _registry("0.3.0"),
        _registry("0.3.0"),
        "0.3.0",
        "0.3.0",
    )
    assert len(errors) == 4
    assert all("must advance" in error for error in errors)


def test_unrelated_version_churn_cannot_satisfy_lockstep_policy() -> None:
    errors = validate_release_bump(
        ["porter/src/main.rs"],
        _registry("0.3.0"),
        _registry("0.4.0", **{"claude-to-codex": "0.3.1"}),
        "0.3.0",
        "0.4.0",
    )
    assert any("lockstep" in error for error in errors)


def test_porter_change_rejects_downgrade() -> None:
    errors = validate_release_bump(
        ["porter/src/main.rs"],
        _registry("1.0.0"),
        _registry("0.9.0"),
        "1.0.0",
        "0.9.0",
    )
    assert len(errors) == 4
    assert all("must advance" in error for error in errors)


@pytest.mark.parametrize("version", ["1.2", "v1.2.3", "1.2.3-rc1", "01.2.3"])
def test_parse_semver_rejects_non_stable_versions(version: str) -> None:
    with pytest.raises(ValueError):
        parse_semver(version)


def test_parse_porter_version_reads_package_not_dependency_version() -> None:
    cargo = """\
[package]
name = "agent-porter"
version = "0.4.0"

[dependencies]
serde = { version = "1" }
"""
    assert parse_porter_version(cargo) == "0.4.0"


def test_porter_crate_version_must_join_lockstep_bump() -> None:
    errors = validate_release_bump(
        ["porter/src/main.rs"],
        _registry("0.3.0"),
        _registry("0.4.0"),
        "0.3.0",
        "0.3.0",
    )
    assert any("lockstep" in error for error in errors)
    assert any("agent-porter must advance" in error for error in errors)
