#!/usr/bin/env python3
"""Run dependency policy with the time-bounded Zally 0.3.0 SQLite exception.

ADR-0006 decision 10 records the exception and its removal condition.
"""

from datetime import datetime, timezone
import json
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
import tomllib

ADVISORY_ID = "RUSTSEC-2026-0459"
WORKSPACE_VERSION = "0.3.0"
EXPIRES_AT = datetime(2027, 1, 13, tzinfo=timezone.utc)
EXPIRY_UTC = EXPIRES_AT.strftime("%Y-%m-%d %H:%M UTC")
SQLITE_PACKAGE = {
    "name": "libsqlite3-sys",
    "version": "0.35.0",
    "source": "registry+https://github.com/rust-lang/crates.io-index",
    "checksum": "133c182a6a2c87864fe97778797e46c7e999672690dc9fa3ee8e241aa4a9c13f",
}
IGNORE_OPENING = "ignore = [\n"
IGNORE_ENTRY = (
    f'    {{ id = "{ADVISORY_ID}", reason = "Owner-approved for Zally '
    f'{WORKSPACE_VERSION} until {EXPIRY_UTC} under ADR-0006" }},\n'
)


class ExceptionRefused(Exception):
    """The SQLite exception does not apply to this checkout."""


def main():
    check = ["cargo", "deny", "--locked", "--all-features"]
    status = subprocess.run([*check, "check"], check=False).returncode
    if status == 0:
        return 0
    try:
        config = excepted_config(
            now=datetime.now(timezone.utc),
            is_shallow=is_shallow_checkout(),
            workspace_versions=read_workspace_versions(),
            lockfile=tomllib.loads(Path("Cargo.lock").read_text()),
            deny_config=Path("deny.toml").read_text(),
        )
    except ExceptionRefused as refusal:
        print(f"The {ADVISORY_ID} exception does not apply: {refusal}", file=sys.stderr)
        return status
    print(
        f"Rechecking all dependency policy with {ADVISORY_ID} excepted for Zally "
        f"{WORKSPACE_VERSION} until {EXPIRY_UTC}.",
        flush=True,
    )
    with TemporaryDirectory() as directory:
        path = Path(directory) / "deny.toml"
        path.write_text(config)
        return subprocess.run([*check, "--config", str(path), "check"], check=False).returncode


def is_shallow_checkout():
    return subprocess.check_output(
        ["git", "rev-parse", "--is-shallow-repository"], text=True
    ).strip() != "false"


def read_workspace_versions():
    workspace = json.loads(
        subprocess.check_output(
            ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"]
        )
    )
    return {crate["version"] for crate in workspace["packages"]}


def excepted_config(now, is_shallow, workspace_versions, lockfile, deny_config):
    """Return deny.toml text that ignores only the advisory, or raise ExceptionRefused."""
    if now >= EXPIRES_AT:
        raise ExceptionRefused(f"it expired at {EXPIRY_UTC}")
    if is_shallow:
        raise ExceptionRefused("the checkout is shallow; use a full checkout")
    if workspace_versions != {WORKSPACE_VERSION}:
        raise ExceptionRefused(
            f"workspace versions {sorted(workspace_versions)} are not only {WORKSPACE_VERSION}"
        )
    sqlite = [
        package
        for package in lockfile.get("package", [])
        if package.get("name") == SQLITE_PACKAGE["name"]
    ]
    if len(sqlite) != 1:
        raise ExceptionRefused(
            f"Cargo.lock has {len(sqlite)} {SQLITE_PACKAGE['name']} packages, not 1"
        )
    locked = {field: sqlite[0].get(field) for field in SQLITE_PACKAGE}
    if locked != SQLITE_PACKAGE:
        raise ExceptionRefused(
            f"the locked {SQLITE_PACKAGE['name']} is not version "
            f"{SQLITE_PACKAGE['version']} from crates.io with the approved checksum"
        )
    if deny_config.count(IGNORE_OPENING) != 1:
        raise ExceptionRefused("deny.toml does not have exactly one advisory ignore list")
    return deny_config.replace(IGNORE_OPENING, IGNORE_OPENING + IGNORE_ENTRY, 1)


if __name__ == "__main__":
    raise SystemExit(main())
