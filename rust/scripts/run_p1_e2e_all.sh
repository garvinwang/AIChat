#!/usr/bin/env bash
# Runs all P1 E2E / parity suites sequentially (C-end full regression for task 2.10).
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT"

SUITES=(
  "rust/scripts/parity_prepare_session_check.py|session parity"
  "rust/scripts/test_widget_stream.py|widget chat stream"
  "rust/scripts/test_handoff_sync.py|handoff ticket + sync"
  "rust/scripts/test_widget_lead.py|widget lead + AI clean"
  "rust/scripts/test_knowledge_search.py|knowledge RAG search"
  "rust/scripts/test_faq_portal.py|FAQ portal SSR"
  "rust/scripts/test_chat_page.py|standalone chat page SSR"
  "rust/scripts/test_nginx_gray.py|nginx gray routing + rollback"
)
failed=0
for entry in "${SUITES[@]}"; do
  script="${entry%%|*}"
  name="${entry##*|}"
  echo "=============================================================="
  echo ">>> $name ($script)"
  if python3 "$script" > "/tmp/p1-e2e-$(basename "$script").log" 2>&1; then
    echo "PASS $name"
  else
    echo "FAIL $name (see /tmp/p1-e2e-$(basename "$script").log)"
    tail -20 "/tmp/p1-e2e-$(basename "$script").log"
    failed=1
  fi
done
if [ "$failed" -ne 0 ]; then
  echo "P1 E2E: SOME SUITES FAILED"
  exit 1
fi
echo "P1 E2E: ALL SUITES PASS"
