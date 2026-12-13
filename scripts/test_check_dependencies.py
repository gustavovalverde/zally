#!/usr/bin/env python3
"""Offline tests for scripts/check-dependencies.py.

Run with `python3 scripts/test_check_dependencies.py`.
"""

from datetime import datetime, timedelta, timezone
import importlib.util
import os
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory
import unittest
from unittest import mock

SCRIPT = Path(__file__).with_name("check-dependencies.py")
spec = importlib.util.spec_from_file_location("check_dependencies", SCRIPT)
check_dependencies = importlib.util.module_from_spec(spec)
spec.loader.exec_module(check_dependencies)

BEFORE_EXPIRY = datetime(2026, 12, 13, tzinfo=timezone.utc)
DENY_CONFIG = """[advisories]
ignore = [
    "RUSTSEC-2024-0370",
]

[licenses]
allow = ["MIT"]
"""
LOCKED_SQLITE = """[[package]]
name = "libsqlite3-sys"
version = "0.35.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "133c182a6a2c87864fe97778797e46c7e999672690dc9fa3ee8e241aa4a9c13f"
"""


def sqlite_package(**overrides):
    package = dict(check_dependencies.SQLITE_PACKAGE)
    package.update(overrides)
    return {key: field for key, field in package.items() if field is not None}


def evaluate(**overrides):
    inputs = {
        "now": BEFORE_EXPIRY,
        "is_shallow": False,
        "workspace_versions": {"0.3.0"},
        "lockfile": {"package": [{"name": "zally-core", "version": "0.3.0"}, sqlite_package()]},
        "deny_config": DENY_CONFIG,
    }
    inputs.update(overrides)
    return check_dependencies.excepted_config(**inputs)


class ExceptedConfigTest(unittest.TestCase):
    def assert_refused(self, **overrides):
        with self.assertRaises(check_dependencies.ExceptionRefused):
            evaluate(**overrides)

    def test_adds_only_the_sqlite_advisory(self):
        config = evaluate()
        self.assertEqual(config.count("RUSTSEC-2026-0459"), 1)
        self.assertEqual(
            config.replace(check_dependencies.IGNORE_ENTRY, "", 1), DENY_CONFIG
        )

    def test_applies_until_the_last_second_before_expiry(self):
        evaluate(now=check_dependencies.EXPIRES_AT - timedelta(seconds=1))

    def test_refuses_at_and_after_expiry(self):
        self.assertEqual(
            check_dependencies.EXPIRES_AT,
            datetime(2027, 1, 13, 0, 0, tzinfo=timezone.utc),
        )
        self.assert_refused(now=check_dependencies.EXPIRES_AT)
        self.assert_refused(now=check_dependencies.EXPIRES_AT + timedelta(days=1))

    def test_refuses_shallow_checkout(self):
        self.assert_refused(is_shallow=True)

    def test_refuses_changed_workspace_version(self):
        self.assert_refused(workspace_versions={"0.3.1"})
        self.assert_refused(workspace_versions={"0.3.0", "0.3.1"})
        self.assert_refused(workspace_versions=set())

    def test_refuses_other_sqlite_version(self):
        self.assert_refused(lockfile={"package": [sqlite_package(version="0.35.1")]})
        self.assert_refused(lockfile={"package": [sqlite_package(version="0.34.0")]})

    def test_refuses_other_sqlite_source(self):
        for source in (
            "git+https://github.com/rusqlite/rusqlite?rev=0#0",
            "registry+https://example.com/index",
            None,
        ):
            with self.subTest(source=source):
                self.assert_refused(lockfile={"package": [sqlite_package(source=source)]})

    def test_refuses_other_sqlite_checksum(self):
        self.assert_refused(lockfile={"package": [sqlite_package(checksum="0" * 64)]})
        self.assert_refused(lockfile={"package": [sqlite_package(checksum=None)]})

    def test_refuses_missing_or_duplicate_sqlite(self):
        self.assert_refused(lockfile={"package": []})
        self.assert_refused(
            lockfile={"package": [sqlite_package(), sqlite_package(version="0.36.0")]}
        )

    def test_refuses_ambiguous_ignore_list(self):
        self.assert_refused(deny_config="[advisories]\n")
        self.assert_refused(deny_config=DENY_CONFIG + DENY_CONFIG)


class MainTest(unittest.TestCase):
    def setUp(self):
        directory = TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        previous = Path.cwd()
        os.chdir(directory.name)
        self.addCleanup(os.chdir, previous)
        Path("Cargo.lock").write_text(LOCKED_SQLITE)
        Path("deny.toml").write_text(DENY_CONFIG)
        self.calls = []
        for name, replacement in (
            ("is_shallow_checkout", lambda: False),
            ("read_workspace_versions", lambda: {"0.3.0"}),
        ):
            patcher = mock.patch.object(check_dependencies, name, replacement)
            patcher.start()
            self.addCleanup(patcher.stop)
        expiry = mock.patch.object(
            check_dependencies, "EXPIRES_AT", datetime(9999, 1, 1, tzinfo=timezone.utc)
        )
        expiry.start()
        self.addCleanup(expiry.stop)

    def run_main(self, standard_status, recheck_status=0):
        def fake_run(command, check):
            config = None
            if "--config" in command:
                config = Path(command[command.index("--config") + 1]).read_text()
            self.calls.append((command, config))
            status = recheck_status if config is not None else standard_status
            return subprocess.CompletedProcess(command, status)

        with mock.patch.object(check_dependencies.subprocess, "run", fake_run):
            return check_dependencies.main()

    def test_standard_pass_skips_the_exception(self):
        self.assertEqual(self.run_main(standard_status=0), 0)
        self.assertEqual(len(self.calls), 1)
        self.assertIsNone(self.calls[0][1])

    def test_recheck_passes_when_only_the_advisory_failed(self):
        self.assertEqual(self.run_main(standard_status=1, recheck_status=0), 0)
        self.assertEqual(len(self.calls), 2)
        self.assertIn(check_dependencies.IGNORE_ENTRY, self.calls[1][1])

    def test_unrelated_failure_still_fails(self):
        self.assertEqual(self.run_main(standard_status=1, recheck_status=1), 1)
        self.assertEqual(len(self.calls), 2)

    def test_refused_exception_keeps_the_standard_failure(self):
        Path("Cargo.lock").write_text(LOCKED_SQLITE.replace("0.35.0", "0.35.1"))
        with mock.patch("sys.stderr"):
            self.assertEqual(self.run_main(standard_status=2), 2)
        self.assertEqual(len(self.calls), 1)

    def test_expired_exception_keeps_the_standard_failure(self):
        with (
            mock.patch.object(
                check_dependencies, "EXPIRES_AT", datetime(2000, 1, 1, tzinfo=timezone.utc)
            ),
            mock.patch("sys.stderr"),
        ):
            self.assertEqual(self.run_main(standard_status=1), 1)
        self.assertEqual(len(self.calls), 1)


if __name__ == "__main__":
    unittest.main()
