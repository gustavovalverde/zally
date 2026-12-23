#!/usr/bin/env python3
"""Compare the public API of every published crate with a base revision.

`cargo semver-checks --baseline-rev` builds the base without its lockfile, so it fails once the
base depends on a yanked version. This script builds both sides with their own lockfiles instead.
"""

import json
import os
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory

TARGET = Path("target/public-api").resolve()


def main(base_revision):
    comparisons = [(name, ["--all-features"]) for name in published_libraries(Path("."))]
    comparisons.append(("zally-chain", []))
    # Both sides need one toolchain, because the rustdoc JSON format changes between versions.
    active = subprocess.check_output(["rustup", "show", "active-toolchain"], text=True)
    env = {**os.environ, "RUSTUP_TOOLCHAIN": active.split()[0], "RUSTC_BOOTSTRAP": "1"}
    failed = []
    with TemporaryDirectory() as directory:
        base = Path(directory) / "base"
        subprocess.run(["git", "worktree", "add", "--detach", base, base_revision], check=True)
        try:
            base_libraries = published_libraries(base)
            for name, features in comparisons:
                label = " ".join([name, *(features or ["with default features"])])
                if name not in base_libraries:
                    print(f"\n{label}: new since the base revision", flush=True)
                    continue
                print(f"\n{label}", flush=True)
                baseline = document(base, name, features, env, TARGET / "base")
                current = document(".", name, features, env, TARGET / "current")
                if not is_compatible(baseline, current):
                    failed.append(label)
        finally:
            subprocess.run(["git", "worktree", "remove", "--force", base], check=True)
    if failed:
        print(f"\nBreaking API changes in: {', '.join(failed)}", file=sys.stderr)
    return 1 if failed else 0


def published_libraries(workspace):
    metadata = subprocess.check_output(
        ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"], cwd=workspace
    )
    return [
        package["name"]
        for package in json.loads(metadata)["packages"]
        if package["publish"] != []
        and any("lib" in target["kind"] for target in package["targets"])
    ]


def document(workspace, name, features, env, target):
    subprocess.run(
        ["cargo", "rustdoc", "--quiet", "--locked", "-p", name, "--lib", *features, "--"]
        + ["-Zunstable-options", "--output-format=json", "--cap-lints=allow"]
        + ["--document-private-items", "--document-hidden-items"],
        cwd=workspace,
        env={**env, "CARGO_TARGET_DIR": str(target)},
        check=True,
    )
    return target / "doc" / f"{name.replace('-', '_')}.json"


def is_compatible(baseline, current):
    check = ["cargo", "semver-checks", "--baseline-rustdoc", baseline, "--current-rustdoc", current]
    return subprocess.run(check, check=False).returncode == 0


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit("usage: check-public-api.py BASE_REVISION")
    sys.exit(main(sys.argv[1]))
