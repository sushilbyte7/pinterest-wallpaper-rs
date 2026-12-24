#!/usr/bin/env python3
"""Restore binary assets (icon, fonts) from base64 copies.

The GitHub connector snapshot push used to publish this repo carries
UTF-8 text only, so the four binary assets are also committed as
base64 under assets-binary/. CI runs this before building; a normal
git clone already has the real binaries and this is a no-op rewrite
with identical bytes.
"""
import base64
import hashlib
import pathlib
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
ASSETS = [
    "src-tauri/icons/app-icon.ico",
    "src-tauri/icons/app-icon.png",
    "ui/fonts/space-grotesk-variable.woff2",
    "ui/fonts/inter-variable.woff2",
]


def main() -> int:
    for rel in ASSETS:
        src = ROOT / "assets-binary" / (rel + ".b64")
        dst = ROOT / rel
        data = base64.b64decode(src.read_text(encoding="ascii"))
        dst.parent.mkdir(parents=True, exist_ok=True)
        if dst.exists() and dst.read_bytes() == data:
            print(f"ok (unchanged) {rel} sha256={hashlib.sha256(data).hexdigest()[:12]}")
            continue
        dst.write_bytes(data)
        print(f"restored {rel} {len(data)} bytes sha256={hashlib.sha256(data).hexdigest()[:12]}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
