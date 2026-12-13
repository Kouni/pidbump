#!/bin/sh
# Release notes for one version: its CHANGELOG.md section plus the download hint.
#   .github/notes.sh 0.3.1
set -eu
awk -v h="## [$1]" 'index($0, h) == 1 { on = 1; next } /^## \[/ { on = 0 } on' CHANGELOG.md | sed -e '/./,$!d' > notes.tmp
[ -s notes.tmp ] || { echo "CHANGELOG.md has no section for $1" >&2; rm -f notes.tmp; exit 1; }
cat notes.tmp; rm -f notes.tmp
cat <<'HINT'

---
macOS arm64 (Apple Silicon) binary, built and tested on GitHub's macos-latest runner. Usage, exit codes and measured speed are in the README inside the archive.

If you download it with a browser, macOS quarantines it; clear that with: `xattr -d com.apple.quarantine pidbump`
HINT
