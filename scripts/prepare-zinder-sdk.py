#!/usr/bin/env python3
"""Select a local Zinder SDK for the unreleased ChainIndex integration."""

import argparse
import json
from pathlib import Path
import tomllib


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("checkout", type=Path, help="Zinder checkout with history proofs")
    args = parser.parse_args()
    crates = args.checkout.resolve() / "crates"
    lines = ["[patch.crates-io]"]
    for name in ("zinder-client", "zinder-core", "zinder-proto"):
        path = crates / name
        manifest = path / "Cargo.toml"
        if not manifest.is_file():
            parser.error(f"missing {manifest}")
        with manifest.open("rb") as source:
            package = tomllib.load(source)
        if package["package"]["name"] != name:
            parser.error(f"expected {name} in {manifest}")
        if name == "zinder-client" and "history-proofs" not in package.get("features", {}):
            parser.error("this Zinder checkout lacks the history-proofs SDK feature")
        lines.append(f"{name} = {{ path = {json.dumps(str(path), ensure_ascii=False)} }}")

    root = Path(__file__).resolve().parents[1]
    config = root / ".tmp/zinder-sdk.toml"
    config.parent.mkdir(parents=True, exist_ok=True)
    config.write_text("\n".join(lines) + "\n", encoding="utf-8")
    print("Zally will use this SDK on this checkout. Run Cargo from the Zally root.")


if __name__ == "__main__":
    main()
