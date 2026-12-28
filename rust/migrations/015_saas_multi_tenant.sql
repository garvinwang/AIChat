-- Smart AI 增量迁移 015: SaaS 多租户平台化（一次完整交付，登记后不再追加）
-- 内容：租户/角色/站点/会话扩展、订阅与账期/流水账本、订单、开通申请、平台设置、CLI 设备撤销。

-- 1. 租户表升级
ALTER TABLE tenants
  ADD COLUMN IF NOT EXISTS kind TEXT NOT NULL DEFAULT 'platform'
    CHECK (kind IN ('platform', 'customer')),
  ADD COLUMN IF NOT EXISTS status TEXT NOT NULL DEFAULT 'active'
    CHECK (status IN ('active', 'suspended', 'closed')),
  ADD COLUMN IF NOT EXISTS company_name TEXT,
  ADD COLUMN IF NOT EXISTS contact_name TEXT,
  ADD COLUMN IF NOT EXISTS contact_phone TEXT,
  ADD COLUMN IF NOT EXISTS suspend_notice_text TEXT NOT NULL DEFAULT '',
  ADD COLUMN IF NOT EXISTS notes TEXT NOT NULL DEFAULT '',
  ADD COLUMN IF NOT EXISTS activated_at TIMESTAMPTZ,
  ADD COLUMN IF NOT EXISTS closed_at TIMESTAMPTZ,
  ADD COLUMN IF NOT EXISTS source_application_id UUID;
CREATE INDEX IF NOT EXISTS idx_tenants_kind_status ON tenants(kind, status);

-- 2. 角色放宽 + 首次登录强制改密
ALTER TABLE admin_users DROP CONSTRAINT IF EXISTS admin_users_role_check;
ALTER TABLE admin_users
  ADD CONSTRAINT admin_users_role_check
    CHECK (role IN ('super_admin', 'ops', 'agent', 'tenant_owner', 'tenant_agent'));
ALTER TABLE admin_users
  ADD COLUMN IF NOT EXISTS must_change_password BOOLEAN NOT NULL DEFAULT FALSE;

-- 3. 站点服务状态（计费 / 平台侧投影，区别于客户自己操作的 sites.status）
ALTER TABLE sites
  ADD COLUMN IF NOT EXISTS service_status TEXT NOT NULL DEFAULT 'ok'
    CHECK (service_status IN ('ok', 'quota_exhausted', 'expired', 'suspended'));

-- 4. 会话计费标记（续聊标记，不是账本）
ALTER TABLE conversations
  ADD COLUMN IF NOT EXISTS billed_at TIMESTAMPTZ,
  ADD COLUMN IF NOT EXISTS subscription_id UUID,
  ADD COLUMN IF NOT EXISTS is_sandbox BOOLEAN NOT NULL DEFAULT FALSE;
CREATE INDEX IF NOT EXISTS idx_conversations_subscription_billed
  ON conversations(subscription_id, billed_at) WHERE subscription_id IS NOT NULL;

-- 5. 订阅：每客户一行。条款用于报价，当前用量与状态字段仅为投影。
CREATE TABLE IF NOT EXISTS subscriptions (
  id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
  tenant_id UUID NOT NULL REFERENCES tenants(id) ON DELETE CASCADE,
  status TEXT NOT NULL DEFAULT 'trial'
    CHECK (status IN ('trial', 'active', 'suspended', 'expired')),
  suspension_reason TEXT NOT NULL DEFAULT ''
    CHECK (suspension_reason IN ('', 'quota_exhausted', 'trial_expired', 'period_ended')),
  trial_quota_total INTEGER NOT NULL DEFAULT 0,
  trial_quota_used INTEGER NOT NULL DEFAULT 0,
  trial_expires_at TIMESTAMPTZ,
  included_conversations_per_period INTEGER,
  included_conversations INTEGER,
  included_used INTEGER NOT NULL DEFAULT 0,
  period_start TIMESTAMPTZ,
  period_end TIMESTAMPTZ,
  renewal_price_cents INTEGER NOT NULL DEFAULT 0,
  currency TEXT NOT NULL DEFAULT 'CNY',
  daily_conversation_limit INTEGER,
  notes TEXT NOT NULL DEFAULT '',
  created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
  updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
CREATE UNIQUE INDEX IF NOT EXISTS uq_subscriptions_tenant ON subscriptions(tenant_id);
CREATE INDEX IF NOT EXISTS idx_subscriptions_status ON subscriptions(status, updated_at DESC);

-- 6. 订单（静态码 v1；预留 provider 对接当面付）
CREATE TABLE IF NOT EXISTS payment_orders (
  id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
  tenant_id UUID NOT NULL REFERENCES tenants(id) ON DELETE CASCADE,
  order_no TEXT NOT NULL UNIQUE,
  kind TEXT NOT NULL DEFAULT 'renewal'
    CHECK (kind IN ('renewal', 'quota_pack', 'trial_extension')),
  amount_cents INTEGER NOT NULL CHECK (amount_cents >= 0),
  currency TEXT NOT NULL DEFAULT 'CNY',
  period_months INTEGER,
  included_conversations INTEGER,
  extend_days INTEGER,
  status TEXT NOT NULL DEFAULT 'pending_payment'
    CHECK (status IN ('pending_payment', 'paid_reported', 'paid', 'cancelled')),
  payment_method TEXT NOT NULL DEFAULT 'alipay_qr_static',
  provider TEXT NOT NULL DEFAULT 'static',
  provider_trade_no TEXT,
  notify_payload_json JSONB NOT NULL DEFAULT '{}'::jsonb,
  payer_note TEXT NOT NULL DEFAULT '',
  paid_reported_at TIMESTAMPTZ,
  confirmed_at TIMESTAMPTZ,
  confirmed_by UUID REFERENCES admin_users(id) ON DELETE SET NULL,
  confirm_note TEXT NOT NULL DEFAULT '',
  created_by_type TEXT NOT NULL DEFAULT 'customer',
  created_by_id TEXT NOT NULL DEFAULT '',
  created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
  updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
CREATE INDEX IF NOT EXISTS idx_payment_orders_tenant_created
  ON payment_orders(tenant_id, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_payment_orders_status_reported
  ON payment_orders(status, paid_reported_at DESC);
CREATE UNIQUE INDEX IF NOT EXISTS uq_open_renewal ON payment_orders(tenant_id)
  WHERE kind = 'renewal' AND status IN ('pending_payment', 'paid_reported');

-- 7. 账期与流水账本（权威来源）
CREATE TABLE IF NOT EXISTS billing_periods (
  id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
  tenant_id UUID NOT NULL REFERENCES subscriptions(tenant_id),
  kind TEXT NOT NULL CHECK (kind IN ('trial', 'annual')),
  starts_at TIMESTAMPTZ NOT NULL,
  ends_at TIMESTAMPTZ,
  quota_total INTEGER CHECK (quota_total >= 0),
  source_order_id UUID UNIQUE REFERENCES payment_orders(id),
  UNIQUE (tenant_id, id),
  CHECK (ends_at IS NULL OR ends_at > starts_at),
  CHECK ((kind = 'trial' AND source_order_id IS NULL) OR
         (kind = 'annual' AND ends_at IS NOT NULL AND source_order_id IS NOT NULL))
);
CREATE UNIQUE INDEX IF NOT EXISTS uq_initial_trial ON billing_periods(tenant_id) WHERE kind = 'trial';
CREATE INDEX IF NOT EXISTS idx_period_start ON billing_periods(tenant_id, starts_at);

ALTER TABLE payment_orders ADD COLUMN IF NOT EXISTS target_period_id UUID;
DO $$
BEGIN
  IF NOT EXISTS (
    SELECT 1 FROM pg_constraint WHERE conname = 'fk_payment_orders_target_period'
  ) THEN
    ALTER TABLE payment_orders
      ADD CONSTRAINT fk_payment_orders_target_period
      FOREIGN KEY (tenant_id, target_period_id)
      REFERENCES billing_periods(tenant_id, id);
  END IF;
END $$;

CREATE TABLE IF NOT EXISTS billing_usage (
  conversation_id UUID PRIMARY KEY,
  tenant_id UUID NOT NULL,
  period_id UUID NOT NULL,
  billed_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
  FOREIGN KEY (tenant_id, period_id) REFERENCES billing_periods(tenant_id, id)
);
CREATE INDEX IF NOT EXISTS idx_billing_usage_period ON billing_usage(tenant_id, period_id, billed_at);

-- 8. 开通申请
CREATE TABLE IF NOT EXISTS saas_applications (
  id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
  company_name TEXT NOT NULL,
  site_name TEXT NOT NULL,
  contact_name TEXT NOT NULL,
  phone TEXT NOT NULL,
  source_url TEXT NOT NULL DEFAULT '',
  source_site_id UUID REFERENCES sites(id) ON DELETE SET NULL,
  lead_id UUID,
  conversation_id UUID,
  status TEXT NOT NULL DEFAULT 'pending'
    CHECK (status IN ('pending', 'contacted', 'activated', 'rejected')),
  submit_count INTEGER NOT NULL DEFAULT 1,
  contact_notes TEXT NOT NULL DEFAULT '',
  reject_reason TEXT NOT NULL DEFAULT '',
  free_quota INTEGER,
  annual_price_cents INTEGER,
  included_conversations INTEGER,
  trial_days INTEGER,
  site_domain TEXT NOT NULL DEFAULT '',
  activated_tenant_id UUID REFERENCES tenants(id) ON DELETE SET NULL,
  activated_username TEXT NOT NULL DEFAULT '',
  handled_by UUID REFERENCES admin_users(id) ON DELETE SET NULL,
  contacted_at TIMESTAMPTZ,
  activated_at TIMESTAMPTZ,
  rejected_at TIMESTAMPTZ,
  created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
  updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
CREATE UNIQUE INDEX IF NOT EXISTS uq_saas_applications_open_phone
  ON saas_applications(phone) WHERE status IN ('pending', 'contacted');
CREATE INDEX IF NOT EXISTS idx_saas_applications_status_created
  ON saas_applications(status, created_at DESC);

-- 9. 平台设置（平台租户一行）
CREATE TABLE IF NOT EXISTS platform_settings (
  tenant_id UUID PRIMARY KEY REFERENCES tenants(id) ON DELETE CASCADE,
  settings_json JSONB NOT NULL DEFAULT '{}'::jsonb,
  updated_by UUID REFERENCES admin_users(id) ON DELETE SET NULL,
  updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

-- 10. CLI 退役：统一撤销既有设备、使待配对记录失效（表与历史审计保留）
UPDATE cli_devices
SET status = 'revoked', revoked_at = COALESCE(revoked_at, NOW())
WHERE status = 'active';
UPDATE cli_pairing_codes
SET status = 'expired', updated_at = NOW()
WHERE status IN ('pending', 'approved');
