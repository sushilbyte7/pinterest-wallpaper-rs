#!/bin/bash
# Privacy grep gate (Step 10): the public tree must contain no
# personal feed/feedback values, keys, emails or local paths.
# Run locally and in CI before any push/release. Exit 1 on a hit.
#
# Allowed on purpose: the credit line "Created with ❤ by Sushil",
# publisher "Sushil", blank placeholders in config.example.json,
# example.invalid / example.com fixture URLs, and the updater
# PUBLIC key in tauri.conf.json.
set -u
cd "$(dirname "$0")/.."

fail=0
# Tracked + untracked-but-not-ignored files, minus this script
# (it contains the patterns) and binary assets.
files=$(git ls-files -co --exclude-standard | grep -v '^scripts/privacy-grep\.sh$' | grep -vE '\.(png|ico|woff2|jpg|jpeg)$')

check() {
  local label="$1" pattern="$2"
  local hits
  hits=$(printf '%s\n' "$files" | xargs grep -nEi "$pattern" 2>/dev/null || true)
  if [ -n "$hits" ]; then
    echo "PRIVACY GATE FAILED: $label"
    echo "$hits"
    fail=1
  fi
}

check "personal email / gmail" '[a-z0-9._%+-]+@(gmail|yahoo|hotmail|outlook)\.'
check "private key material" 'BEGIN (RSA |EC |OPENSSH )?PRIVATE KEY|rsign encrypted secret|untrusted comment: rsign|TAURI_SIGNING_PRIVATE_KEY=[^$[:space:]]'
check "dev VM home path" '/home/hatch'
# Real pin ids are long digit strings; short ids in tests are fake.
check "real pin / image CDN URL" 'pinterest\.[a-z.]+/pin/[0-9]{10,}|i\.pinimg\.com'
# Windows user paths other than the test fixtures (C:\\Users\\test).
hits=$(printf '%s\n' "$files" | xargs grep -nE 'C:\\Users\\[A-Za-z]' 2>/dev/null | grep -vE 'C:\\Users\\(test|user)(\\|"|$)' || true)
if [ -n "$hits" ]; then echo "PRIVACY GATE FAILED: local Windows user path"; echo "$hits"; fail=1; fi
# Feed/feedback URLs other than example.* placeholders.
hits=$(printf '%s\n' "$files" | xargs grep -nE '"(feed_url|feedback_url)"[[:space:]]*:[[:space:]]*"https?://' 2>/dev/null | grep -v 'example\.' || true)
if [ -n "$hits" ]; then echo "PRIVACY GATE FAILED: non-placeholder feed/feedback URL"; echo "$hits"; fail=1; fi
check "non-empty feedback key" '"feedback_key"[[:space:]]*:[[:space:]]*"[^"]+"'
check "bearer / api key assignment" '(api[_-]?key|access[_-]?token|bearer)[[:space:]]*[:=][[:space:]]*["'"'"'][A-Za-z0-9._-]{16,}'

# config.example.json must stay blank bring-your-own-feed.
if ! grep -q '"feed_url": ""' config.example.json \
   || ! grep -q '"feedback_url": ""' config.example.json \
   || ! grep -q '"feedback_key": ""' config.example.json; then
  echo "PRIVACY GATE FAILED: config.example.json placeholders are not blank"
  fail=1
fi

# The private updater key must never be tracked.
if git ls-files | grep -qE '(^|/)updater\.key$|pinterest-wallpaper-rs-keys/'; then
  echo "PRIVACY GATE FAILED: updater private key is tracked in git"
  fail=1
fi

if [ "$fail" -eq 0 ]; then
  echo "privacy-grep: OK (no personal feed/key/path values in the public tree)"
fi
exit "$fail"
