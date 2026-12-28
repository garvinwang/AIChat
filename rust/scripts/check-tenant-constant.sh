#!/usr/bin/env bash
# CI gate: the default-tenant constant must not be used for business queries.
# It is only allowed in the migrator/seeds and in the tenant helper module.
#
# Allowed locations (relative to rust/crates/smart-server/src):
#   - migrate/            (platform tenant bootstrap, seeds, demo data)
#   - tenant.rs           (platform_tenant_id() helper)
#   - tests/ / *_test.rs  (test-only helpers)
# Everything else must use tenant::platform_tenant_id() or actor/site tenant ids.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
SRC="$ROOT/rust/crates/smart-server/src"
CONST="${TENANT_CONST:-DEFAULT_TENANT_ID}"

cd "$SRC"

# Collect matches, then filter out the allowed locations.
bad=0
while IFS= read -r hit; do
  [ -z "$hit" ] && continue
  file="${hit%%:*}"
  file="${file#./}"
  case "$file" in
    migrate/*|tenant.rs|tests/*|*_test.rs) continue ;;
  esac
  echo "FORBIDDEN: $hit" >&2
  bad=$((bad + 1))
done < <(grep -rn --include='*.rs' -E "\b${CONST}\b" . || true)

if [ "$bad" -gt 0 ]; then
  echo "" >&2
  echo "check-tenant-constant: $bad forbidden reference(s) to ${CONST}." >&2
  echo "Use crate::tenant::platform_tenant_id() or the actor/site tenant instead." >&2
  exit 1
fi

echo "check-tenant-constant: OK (no forbidden ${CONST} references)"
