#!/usr/bin/env bash
# Roll back console / widget / faq-portal `current` directories to `previous`
# (the copy taken by stage-artifacts.sh activate). No SaaS HTTP API involved.
set -euo pipefail
RELEASES="${1:?releases_dir}"
swap() {
  local base="$1"
  if [ ! -d "$base/previous" ]; then echo "no previous artifact in $base" >&2; return 1; fi
  rm -rf "$base/.current.tmp" && cp -R "$base/current" "$base/.current.tmp"
  rm -rf "$base/current" && mv "$base/previous" "$base/current"
  mv "$base/.current.tmp" "$base/previous"
  echo "rolled back $base"
}
swap "$RELEASES/console"
swap "$RELEASES/widget"
if [ -d "$RELEASES/site" ]; then swap "$RELEASES/site"; fi
swap "$RELEASES/faq-portal/default"
