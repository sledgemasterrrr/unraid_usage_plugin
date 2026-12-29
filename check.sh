#!/bin/bash
# Every check that must pass before a commit. CI runs this same file.
# A missing tool is skipped with a warning here, and is a failure in CI.
# shellcheck disable=SC2317,SC2329 # the functions are called through run
set -uo pipefail
cd "$(dirname "$0")" || exit 1
web=package/usr/local/emhttp/plugins/usagelens
out=$(mktemp -d)
trap 'rm -rf "$out"' EXIT
names=()

need() {
  command -v "$1" >/dev/null && return
  [[ ${CI:-} == true ]] && { echo "$1 is missing"; exit 1; }
  echo "SKIPPED, $1 is not installed"
  exit 0
}
run() { # name, function: in the background, output kept apart
  names+=("$1")
  ( "$2" ) >"$out/$1" 2>&1 &
  pids+=($!)
}

rust() {
  set -e
  cargo fmt --check
  cargo clippy --locked --all-targets -- -D warnings
  cargo test --locked --quiet
}
rust_linux() {
  # Its own folder: cargo lets only one build at a time use the same one.
  CARGO_TARGET_DIR=target/check cargo clippy --locked --all-targets --target x86_64-unknown-linux-musl -- -D warnings
}
shell() {
  bash -n check.sh || exit 1
  need shellcheck
  shellcheck ./*.sh tests/*.sh "$web"/{scripts,event}/*
}
javascript() {
  need node
  set -e
  for f in "$web"/*.js; do node --check "$f"; done
  node --test tests/web.test.js
}
php_pages() {
  need php
  set -e
  find package -name '*.php' -print0 | xargs -0 -n1 php -l
  for f in "$web"/*.page; do sed '1,/^---$/d' "$f" | php -l; done
  mkdir "$out/pages"
  php tests/pages.php "$web" "$out/pages"
}
forbidden() {
  # File names are untrusted: script injection in the Unraid web page would run as root.
  if grep -rnE 'innerHTML|outerHTML|insertAdjacentHTML|document\.write|\beval\(' package; then exit 1; fi
  if grep -rnE 'shell_exec|\bexec\(|system\(|passthru|popen|proc_open|unlink|file_put_contents|fopen' package --include='*.php' --include='*.page'; then exit 1; fi
  local unsafe
  unsafe=$(grep -rlE 'allow\(unsafe_code\)' daemon/src | sort | tr '\n' ' ')
  if [[ $unsafe != "daemon/src/sandbox.rs daemon/src/sys.rs " ]]; then echo "unsafe code in: $unsafe"; exit 1; fi
}
store_files() { # what Community Applications reads
  need python3
  python3 - <<'PY'
import os
import re
import xml.etree.ElementTree as xml
app, profile = xml.parse("plugins/usagelens.xml").getroot(), xml.parse("ca_profile.xml").getroot()
manifest = open("usagelens.plg.in").read()
for name, value in re.findall(r'<!ENTITY (\w+)\s+"([^"]*)">', manifest)[::-1]:
    manifest = manifest.replace(f"&{name};", value)
plugin = xml.fromstring(manifest[manifest.index("<PLUGIN"):])
assert app.findtext("PluginURL") == plugin.get("pluginURL"), "PluginURL differs from the .plg"
assert plugin.get("support"), "the .plg has no support link"
assert profile.findtext("Profile").strip() and app.findtext("Overview").strip()
raw = "https://raw.githubusercontent.com/sledgemasterrrr/unraid_usage_plugin/main/"
for link in [e.text for e in [*app.iter(), *profile.iter()] if (e.text or "").startswith(raw)]:
    assert os.path.exists(link.removeprefix(raw)), link + " does not exist"
PY
}
stories() {
  need python3
  python3 - <<'PY'
import json
prd = json.load(open("prd.json"))
seen = set()
for s in prd["userStories"]:
    assert s["id"] not in seen, s["id"] + " appears twice"
    seen.add(s["id"])
    assert isinstance(s["passes"], bool) and s["acceptanceCriteria"], s["id"] + " is incomplete"
    assert not s["passes"] or s["notes"], s["id"] + " passes without saying how that was checked"
PY
}

pids=()
# On a fresh machine both builds would create these at the same moment, and one could fail.
mkdir -p target/check
run rust rust
run rust-linux rust_linux
run shell shell
run javascript javascript
run php php_pages
run forbidden forbidden
run store-files store_files
run stories stories

failed=0
for i in "${!names[@]}"; do
  if wait "${pids[$i]}"; then
    echo "ok    ${names[$i]}$(grep -h '^SKIPPED' "$out/${names[$i]}" | sed 's/^/  /')"
  else
    failed=1
    echo "FAIL  ${names[$i]}"
    sed 's/^/      /' "$out/${names[$i]}"
  fi
done
exit $failed
