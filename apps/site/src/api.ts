export interface ApplyConfig {
  serviceName: string;
  servicePhone: string;
  activationEnabled: boolean;
  applySiteKey: string | null;
  applySitePaused: boolean;
  available: boolean;
  applyConfirmText: string;
  trialQuota: number;
  annualPriceCents: number;
  trialDays: number | null;
}

export interface ApplicationInput {
  siteKey: string;
  company: string;
  siteName: string;
  contactName: string;
  phone: string;
  sourceUrl: string;
}

export const DEFAULT_CONFIG: ApplyConfig = {
  serviceName: '小海智能客服',
  servicePhone: '',
  activationEnabled: false,
  applySiteKey: null,
  applySitePaused: false,
  available: false,
  applyConfirmText: '',
  trialQuota: 0,
  annualPriceCents: 0,
  trialDays: null,
};

export const FALLBACK_CONFIRM_TEXT = '申请已提交，我们将尽快与您联系。';

export function normalizePhone(raw: string): string {
  return raw
    .replace(/[\s\-+]/g, '')
    .replace(/^86/, '');
}

export function isValidChinaPhone(phone: string): boolean {
  return /^1[3-9]\d{9}$/.test(phone);
}

export async function loadApplyConfig(): Promise<ApplyConfig> {
  const res = await fetch('/api/v1/public/saas/apply-config', {
    headers: { Accept: 'application/json' },
  });
  if (!res.ok) {
    throw new Error(`HTTP ${res.status}`);
  }
  const data = (await res.json()) as Partial<ApplyConfig>;
  return {
    ...DEFAULT_CONFIG,
    ...data,
    trialQuota: Number(data.trialQuota ?? 0),
    annualPriceCents: Number(data.annualPriceCents ?? 0),
    trialDays: data.trialDays === null || data.trialDays === undefined ? null : Number(data.trialDays),
  };
}

export async function submitApplication(input: ApplicationInput): Promise<{ confirmText: string }> {
  const company = input.company.trim();
  const siteName = input.siteName.trim();
  const contactName = input.contactName.trim();
  if (!company || !siteName || !contactName) {
    throw new Error('请完整填写企业名称、站点名称与联系人');
  }
  const phone = normalizePhone(input.phone);
  if (!isValidChinaPhone(phone)) {
    throw new Error('请输入正确的 11 位中国大陆手机号');
  }

  let res: Response;
  try {
    res = await fetch('/api/v1/widget/lead', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', Accept: 'application/json' },
      body: JSON.stringify({
        siteKey: input.siteKey,
        phone,
        name: contactName,
        company,
        customFields: { company, siteName },
        captureChannel: 'saas_apply',
        entryChannel: 'standalone_direct',
        sourceUrl: input.sourceUrl,
      }),
    });
  } catch {
    throw new Error('网络异常，请检查网络连接后重试');
  }

  const body = (await res.json().catch(() => ({}))) as {
    message?: string | string[];
    confirmText?: string;
  };
  if (!res.ok) {
    const message = Array.isArray(body.message) ? body.message.join('; ') : body.message;
    throw new Error(message || `提交失败（HTTP ${res.status}）`);
  }
  return { confirmText: body.confirmText || FALLBACK_CONFIRM_TEXT };
}
