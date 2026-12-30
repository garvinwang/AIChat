#!/usr/bin/env bash
# Stage versioned static artifacts (console / widget / faq-portal theme) into a releases dir,
# verify them, and atomically switch the `current` directory. Rollback via rollback-artifacts.sh.
#
# Usage:
#   stage-artifacts.sh stage    <releases_dir> <version>
#   stage-artifacts.sh verify   <releases_dir> <version>
#   stage-artifacts.sh activate <releases_dir> <version>
#   stage-artifacts.sh rollback <releases_dir> [target] [theme_key]
#
# `stage` copies the built outputs from the repository (apps/console/dist, apps/widget/dist,
# apps/faq-portal/dist/themes/default or apps/faq-portal/themes/default) under
#   <releases_dir>/<target>/staging/<version>/           (console, widget)
#   <releases_dir>/faq-portal/<theme_key>/staging/<version>/
# and writes release-meta.json + SHA256SUMS. `verify` checks required entries and checksums.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
CMD="${1:-}"; shift || true

sha256_of_dir() {
  local dir="$1"
  (cd "$dir" && find . -type f ! -name SHA256SUMS -print0 | sort -z | xargs -0 shasum -a 256) > "$dir/SHA256SUMS"
}

write_meta() {
  local dir="$1" target="$2" theme="$3" version="$4" note="${5:-CI artifact}"
  cat > "$dir/release-meta.json" <<JSON
{
  "target": "$target",
  "themeKey": "$theme",
  "releaseNo": "$version",
  "note": "$note",
  "deployedAt": "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
}
JSON
}

stage_one() {
  local releases="$1" target="$2" theme="$3" src="$4" version="$5"
  local base
  if [ "$target" = "faq-portal" ]; then
    base="$releases/faq-portal/$theme"
  else
    base="$releases/$target"
  fi
  local dest="$base/staging/$version"
  rm -rf "$dest"; mkdir -p "$dest"
  cp -R "$src"/. "$dest"/
  write_meta "$dest" "$target" "$theme" "$version"
  sha256_of_dir "$dest"
  echo "staged $target ($theme) $version -> $dest"
}

verify_one() {
  local releases="$1" target="$2" theme="$3" version="$4"
  local base
  if [ "$target" = "faq-portal" ]; then base="$releases/faq-portal/$theme"; else base="$releases/$target"; fi
  local dir="$base/staging/$version"
  local required
  case "$target" in
    console) required="index.html" ;;
    widget) required="smart.js" ;;
    site) required="index.html" ;;
    faq-portal) required="layout.hbs" ;;
    *) echo "unknown target $target" >&2; return 1 ;;
  esac
  [ -f "$dir/$required" ] || { echo "missing $target/$required in $dir" >&2; return 1; }
  [ -f "$dir/SHA256SUMS" ] || { echo "missing SHA256SUMS in $dir" >&2; return 1; }
  (cd "$dir" && shasum -a 256 -c SHA256SUMS >/dev/null)
  echo "verified $target ($theme) $version"
}

activate_one() {
  local releases="$1" target="$2" theme="$3" version="$4"
  local base
  if [ "$target" = "faq-portal" ]; then base="$releases/faq-portal/$theme"; else base="$releases/$target"; fi
  local dir="$base/staging/$version"
  local cur="$base/current"
  rm -rf "$base/previous"
  if [ -e "$cur" ]; then cp -R "$cur" "$base/previous"; fi
  local tmp="$base/.current.tmp.$$"
  rm -rf "$tmp"; cp -R "$dir" "$tmp"
  rm -rf "$cur"; mv "$tmp" "$cur"
  echo "activated $target ($theme) $version"
}

case "$CMD" in
  stage)
    RELEASES="${1:?releases_dir}"; VERSION="${2:?version}"
    stage_one "$RELEASES" console default "$ROOT/apps/console/dist" "$VERSION"
    stage_one "$RELEASES" widget default "$ROOT/apps/widget/dist" "$VERSION"
    stage_one "$RELEASES" site default "$ROOT/apps/site/dist" "$VERSION"
    FAQ_SRC="$ROOT/apps/faq-portal/dist/themes/default"
    [ -d "$FAQ_SRC" ] || FAQ_SRC="$ROOT/apps/faq-portal/themes/default"
    stage_one "$RELEASES" faq-portal default "$FAQ_SRC" "$VERSION"
    ;;
  verify)
    RELEASES="${1:?releases_dir}"; VERSION="${2:?version}"
    verify_one "$RELEASES" console default "$VERSION"
    verify_one "$RELEASES" widget default "$VERSION"
    verify_one "$RELEASES" site default "$VERSION"
    verify_one "$RELEASES" faq-portal default "$VERSION"
    ;;
  activate)
    RELEASES="${1:?releases_dir}"; VERSION="${2:?version}"
    activate_one "$RELEASES" console default "$VERSION"
    activate_one "$RELEASES" widget default "$VERSION"
    activate_one "$RELEASES" site default "$VERSION"
    activate_one "$RELEASES" faq-portal default "$VERSION"
    ;;
  *)
    echo "usage: $0 stage|verify|activate <releases_dir> <version>" >&2
    exit 2
    ;;
esac
