#!/usr/bin/env python3
"""Generate the Tauri updater static manifest (latest.json).

Prepared in Step 10, unverified against a real release (no GitHub
repo/release exists yet). The release workflow runs this after the
Windows NSIS build produces the signed installer + .sig, then
uploads latest.json next to them. The app's updater endpoint must
point at that latest.json URL (currently an example.invalid
placeholder in src-tauri/tauri.conf.json).

Usage:
  make-latest-json.py --version 0.1.0 \
      --url https://github.com/OWNER/REPO/releases/download/v0.1.0/APP_0.1.0_x64-setup.exe \
      --signature-file APP_0.1.0_x64-setup.exe.sig \
      --notes "Release notes" --out latest.json
"""
import argparse
import base64
import datetime
import json
import re
import sys


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--version", required=True, help="e.g. 0.1.0 (no v prefix)")
    parser.add_argument("--url", required=True, help="HTTPS URL of the NSIS setup exe")
    parser.add_argument("--signature-file", required=True, help="path to the .sig file")
    parser.add_argument("--notes", default="", help="release notes shown in the app")
    parser.add_argument("--out", default="latest.json")
    args = parser.parse_args()

    version = args.version.strip().lstrip("vV")
    if not re.fullmatch(r"\d+\.\d+\.\d+([-.+][0-9A-Za-z.-]+)?", version):
        print(f"error: version {args.version!r} is not semver-like", file=sys.stderr)
        return 2
    if not args.url.startswith("https://"):
        print("error: --url must be https:// (updater endpoint rule)", file=sys.stderr)
        return 2
    try:
        signature = open(args.signature_file, encoding="utf-8").read().strip()
    except OSError as exc:
        print(f"error: could not read signature file: {exc}", file=sys.stderr)
        return 2
    if not signature:
        print("error: signature file is empty", file=sys.stderr)
        return 2
    try:
        # The .sig contents are base64 of the minisign signature text.
        base64.b64decode(signature, validate=True)
    except Exception:
        print("error: signature is not valid base64 (.sig contents expected)",
              file=sys.stderr)
        return 2

    platform = {"signature": signature, "url": args.url}
    manifest = {
        "version": version,
        "notes": args.notes,
        "pub_date": datetime.datetime.now(datetime.timezone.utc)
        .strftime("%Y-%m-%dT%H:%M:%SZ"),
        "platforms": {
            # Plugin lookup tries windows-x86_64-nsis, then windows-x86_64.
            "windows-x86_64-nsis": platform,
            "windows-x86_64": platform,
        },
    }
    with open(args.out, "w", encoding="utf-8") as fh:
        json.dump(manifest, fh, indent=2)
        fh.write("\n")
    print(f"wrote {args.out} for v{version}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
