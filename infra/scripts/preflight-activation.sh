#!/usr/bin/env bash
# Preflight checklist before enabling production SaaS activation (SAAS_ACTIVATION_ENABLED=true).
# Usage: infra/scripts/preflight-activation.sh <base_url>
set -euo pipefail
BASE="${1:?base_url e.g. https://cs.yourdomain.com}"
fail=0
check() {
  local name="$1" expected="$2" actual="$3"
  if [ "$actual" = "$expected" ]; then echo "  ok   $name ($actual)"; else echo "  FAIL $name expected $expected got $actual"; fail=1; fi
}
echo "Preflight for $BASE"
code=$(curl -s -o /dev/null -w '%{http_code}' "$BASE/api/health"); check "/api/health" 200 "$code"
code=$(curl -s -o /dev/null -w '%{http_code}' "$BASE/api/v1/public/platform-profile"); check "public platform-profile (new build)" 200 "$code"
code=$(curl -s -o /dev/null -w '%{http_code}' -X POST "$BASE/api/v1/cli/pair/start" -H 'Content-Type: application/json' -d '{}'); check "CLI pairing retired" 404 "$code"
code=$(curl -s -o /dev/null -w '%{http_code}' "$BASE/api/v1/releases"); check "releases API retired" 404 "$code"
code=$(curl -s -o /dev/null -w '%{http_code}' "$BASE/api/v1/system/status"); check "system release API retired" 404 "$code"
code=$(curl -s -o /dev/null -w '%{http_code}' -X POST "$BASE/api/v1/platform/customers/manual-activate" -H 'Content-Type: application/json' -d '{}'); check "platform module present (401/403)" 401 "$code"
code=$(curl -s -o /dev/null -w '%{http_code}' "$BASE/faq/site/sk_nonexistent_placeholder"); check "FAQ SSR alive" 404 "$code"
cat <<'NOTES'

Manual checklist (all must be true before setting SAAS_ACTIVATION_ENABLED=true on every API/WS/worker instance):
  [ ] 所有 API / WS / worker 实例运行同一新版本（多租户 + 账期 + 新授权），无旧单租户实例在跑
  [ ] 旧 CLI 设备已撤销（cli_devices status=revoked），旧令牌返回 401
  [ ] 平台设置已配置：收款码图片、收款账户名、默认免费次数/年费、承载申请表单的官网站点
  [ ] 已用管理员账号在「平台设置」看到「客户开通当前处于关闭状态」提示，确认开关默认关闭
  [ ] 制品发布与回滚演练通过（stage-artifacts / rollback-artifacts）
  [ ] CI 全绿：tenant isolation / permission matrix / billing gate / saas flow / contract snapshot
  [ ] 打开开关后仅对内部测试客户首次开通，验证登录、挂件对话、额度用尽暂停与续费恢复
NOTES
exit $fail
