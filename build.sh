#!/usr/bin/env bash
# Tests anytap and builds bin/anytap, what the npm package ships. Needs cargo (Rust 1.89+).
set -euo pipefail
cd "$(dirname "$0")"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"
# No path of this Mac ends up in the binary.
export RUSTFLAGS="--remap-path-prefix=$HOME=/build --remap-path-prefix=$PWD=/src"
cargo test --release --locked
python3 -B -m unittest discover -s engines/scripts -p 'test_*.py'
cargo build --release --locked --target aarch64-apple-darwin
mkdir -p bin
# A new file: macOS kills a program written over one it has run.
rm -f bin/anytap
cp "$CARGO_TARGET_DIR/aarch64-apple-darwin/release/anytap" bin/
# The notices of the libraries inside.
cargo metadata --format-version 1 --locked --filter-platform aarch64-apple-darwin | python3 -c '
import json, sys
from pathlib import Path
texts = {}
for p in json.load(sys.stdin)["packages"]:
    if p["source"] is None:
        continue
    name = p["name"] + " " + p["version"] + " (" + (p["license"] or "see below") + ")"
    files = [f for f in sorted(Path(p["manifest_path"]).parent.iterdir())
             if f.is_file() and f.name.upper().startswith(("LICENSE", "LICENCE", "COPYING", "NOTICE"))]
    texts.setdefault("\n\n".join(f.read_text(errors="replace").strip() for f in files), []).append(name)
for text, names in texts.items():
    print("\n".join(names) + "\n\n" + text + "\n\n" + "-" * 78)
' > bin/THIRD-PARTY.txt
bin/anytap --version
