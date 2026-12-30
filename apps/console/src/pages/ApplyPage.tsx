import React, { useEffect, useState } from 'react';
import { Link } from 'react-router-dom';
import { Bot, CheckCircle2, Phone, ShieldCheck, Sparkles } from 'lucide-react';

interface ApplyConfig {
  serviceName: string;
  servicePhone: string;
  activationEnabled: boolean;
  applySiteKey: string | null;
  applySitePaused: boolean;
  available: boolean;
  applyConfirmText: string;
}

const DEFAULT_CONFIG: ApplyConfig = {
  serviceName: 'AIChat 智能客服',
  servicePhone: '',
  activationEnabled: false,
  applySiteKey: null,
  applySitePaused: false,
  available: false,
  applyConfirmText: '',
};

export function ApplyPage() {
  const [config, setConfig] = useState<ApplyConfig | null>(null);
  const [loadError, setLoadError] = useState('');
  const [company, setCompany] = useState('');
  const [siteName, setSiteName] = useState('');
  const [contactName, setContactName] = useState('');
  const [phone, setPhone] = useState('');
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState('');
  const [result, setResult] = useState<{ confirmText: string; phone: string } | null>(null);

  useEffect(() => {
    fetch('/api/v1/public/saas/apply-config')
      .then(async (r) => {
        if (!r.ok) throw new Error(`HTTP ${r.status}`);
        return (await r.json()) as Partial<ApplyConfig>;
      })
      .then((d) => setConfig({ ...DEFAULT_CONFIG, ...d }))
      .catch(() => setLoadError('申请通道配置加载失败，请稍后重试'));
  }, []);

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!config?.available || !config.applySiteKey) return;
    setError('');
    const cleanPhone = phone.replace(/[\s\-+]/g, '').replace(/^86/, '');
    if (!/^1[3-9]\d{9}$/.test(cleanPhone)) {
      setError('请输入正确的 11 位中国大陆手机号');
      return;
    }
    if (!company.trim() || !siteName.trim() || !contactName.trim()) {
      setError('请完整填写企业名称、站点名称与联系人');
      return;
    }
    setSubmitting(true);
    try {
      const res = await fetch('/api/v1/widget/lead', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          siteKey: config.applySiteKey,
          phone: cleanPhone,
          name: contactName.trim(),
          company: company.trim(),
          customFields: { company: company.trim(), siteName: siteName.trim() },
          captureChannel: 'saas_apply',
          entryChannel: 'standalone_direct',
          sourceUrl: window.location.href,
        }),
      });
      const body = (await res.json().catch(() => ({}))) as { message?: string; confirmText?: string };
      if (!res.ok) {
        throw new Error(body.message || `提交失败（HTTP ${res.status}）`);
      }
      setResult({
        confirmText:
          body.confirmText ||
          config.applyConfirmText ||
          '已收到您的开通申请！我们将在 1 个工作日内电话联系您确认免费使用次数与年费，请保持手机畅通。',
        phone: cleanPhone,
      });
    } catch (err) {
      setError(err instanceof Error ? err.message : '提交失败，请稍后重试');
    } finally {
      setSubmitting(false);
    }
  };

  const unavailableReason = loadError
    ? loadError
    : !config
      ? ''
      : !config.activationEnabled
        ? '客户开通通道当前尚未开放，请联系平台客服了解详情。'
        : !config.applySiteKey
          ? '平台尚未配置承载申请表单的官网站点，请联系平台管理员在「客户运营 → 平台设置」中完成配置。'
          : config.applySitePaused
            ? '申请服务当前已暂停，请稍后再试或联系平台客服。'
            : '';

  return (
    <div
      style={{
        minHeight: '100vh',
        background: 'linear-gradient(160deg, #F5F8FF 0%, #EEF4FF 42%, #F8FAFC 100%)',
        padding: '32px 20px 48px',
      }}
    >
      <div style={{ maxWidth: 1040, margin: '0 auto', display: 'flex', flexDirection: 'column', gap: 24 }}>
        <header style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 16, flexWrap: 'wrap' }}>
          <div style={{ display: 'flex', alignItems: 'center', gap: 12 }}>
            <div className="brand-icon">
              <Bot size={20} />
            </div>
            <div>
              <div style={{ fontWeight: 700, fontSize: 18 }}>{config?.serviceName || DEFAULT_CONFIG.serviceName}</div>
              <div style={{ fontSize: 12, color: 'var(--color-faint)' }}>多站点 AI 客服 · 营销留资 · 人机协同</div>
            </div>
          </div>
          <Link to="/login" className="btn btn-sm" style={{ textDecoration: 'none' }}>
            平台管理登录
          </Link>
        </header>

        <div style={{ display: 'grid', gridTemplateColumns: 'minmax(0, 1.05fr) minmax(0, 0.95fr)', gap: 24, alignItems: 'start' }}>
          <section style={{ display: 'flex', flexDirection: 'column', gap: 18, paddingTop: 12 }}>
            <div>
              <div
                style={{
                  display: 'inline-flex',
                  alignItems: 'center',
                  gap: 6,
                  padding: '5px 10px',
                  borderRadius: 999,
                  background: '#E0EAFF',
                  color: '#1D4ED8',
                  fontSize: 12,
                  fontWeight: 600,
                  marginBottom: 14,
                }}
              >
                <Sparkles size={13} /> 申请开通智能客服
              </div>
              <h1 style={{ margin: '0 0 12px', fontSize: 34, lineHeight: 1.25, letterSpacing: '-0.02em' }}>
                为你的官网装上
                <br />
                AI 智能客服与获客助手
              </h1>
              <p style={{ margin: 0, fontSize: 15, lineHeight: 1.75, color: 'var(--color-sub)' }}>
                提交开通申请后，平台顾问将电话联系您确认免费使用次数与年费方案，并为您开通独立租户、站点与管理员账号，开箱即用。
              </p>
            </div>

            <div style={{ display: 'flex', flexDirection: 'column', gap: 10 }}>
              {[
                ['网页悬浮挂件 / 独立对话页 / FAQ 帮助中心', '一套系统覆盖全渠道访客触点'],
                ['Hybrid RAG 知识库 + 双模式 AI 接待', '客服答疑与营销留电自然衔接'],
                ['实时人机协同 + 线索池 + 自动质检', '平台按会话计次，成本清晰可控'],
              ].map(([title, desc]) => (
                <div
                  key={title}
                  style={{
                    display: 'flex',
                    gap: 10,
                    alignItems: 'flex-start',
                    background: 'rgba(255,255,255,0.72)',
                    border: '1px solid var(--color-line)',
                    borderRadius: 12,
                    padding: '12px 14px',
                  }}
                >
                  <CheckCircle2 size={18} color="#2563EB" style={{ flexShrink: 0, marginTop: 1 }} />
                  <div>
                    <div style={{ fontWeight: 600, fontSize: 13.5 }}>{title}</div>
                    <div style={{ fontSize: 12.5, color: 'var(--color-faint)', marginTop: 2 }}>{desc}</div>
                  </div>
                </div>
              ))}
            </div>

            <div style={{ display: 'flex', gap: 8, alignItems: 'center', fontSize: 12.5, color: 'var(--color-faint)' }}>
              <ShieldCheck size={15} />
              信息仅用于开通申请回访，严格保密
              {config?.servicePhone ? (
                <>
                  <span>·</span>
                  <Phone size={14} />
                  客服电话：{config.servicePhone}
                </>
              ) : null}
            </div>
          </section>

          <section className="panel" style={{ padding: 26 }}>
            {result ? (
              <div style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
                <div style={{ display: 'flex', alignItems: 'center', gap: 10 }}>
                  <CheckCircle2 size={24} color="#16A34A" />
                  <h2 style={{ margin: 0, fontSize: 20 }}>申请已提交</h2>
                </div>
                <div
                  style={{
                    background: '#F0FDF4',
                    border: '1px solid #BBF7D0',
                    color: '#166534',
                    borderRadius: 10,
                    padding: 14,
                    fontSize: 13.5,
                    lineHeight: 1.7,
                  }}
                >
                  {result.confirmText}
                </div>
                <div style={{ fontSize: 12.5, color: 'var(--color-faint)' }}>
                  提交手机号：{result.phone.slice(0, 3)}****{result.phone.slice(-4)}
                </div>
                <div style={{ display: 'flex', gap: 8, marginTop: 4 }}>
                  <button
                    type="button"
                    className="btn"
                    onClick={() => {
                      setResult(null);
                      setCompany('');
                      setSiteName('');
                      setContactName('');
                      setPhone('');
                    }}
                  >
                    再提交一份
                  </button>
                  <Link to="/login" className="btn btn-primary" style={{ textDecoration: 'none' }}>
                    已有账号？前往登录
                  </Link>
                </div>
              </div>
            ) : sectionDisabled(unavailableReason, config) ? (
              <div style={{ display: 'flex', flexDirection: 'column', gap: 12 }}>
                <h2 style={{ margin: 0, fontSize: 19 }}>申请开通账号</h2>
                <div
                  style={{
                    background: '#FFFBEB',
                    border: '1px solid #FDE68A',
                    color: '#92400E',
                    borderRadius: 10,
                    padding: 14,
                    fontSize: 13.5,
                    lineHeight: 1.7,
                  }}
                >
                  {unavailableReason || '正在加载申请通道…'}
                </div>
              </div>
            ) : (
              <form onSubmit={handleSubmit} style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
                <div>
                  <h2 style={{ margin: '0 0 4px', fontSize: 19 }}>申请开通账号</h2>
                  <div style={{ fontSize: 12.5, color: 'var(--color-faint)' }}>
                    填写以下信息，我们将尽快与您电话确认开通方案
                  </div>
                </div>
                <div>
                  <label className="field-label">企业名称 *</label>
                  <input
                    className="input"
                    value={company}
                    onChange={(e) => setCompany(e.target.value)}
                    placeholder="如：智云科技有限公司"
                    maxLength={60}
                    required
                  />
                </div>
                <div>
                  <label className="field-label">站点名称 *</label>
                  <input
                    className="input"
                    value={siteName}
                    onChange={(e) => setSiteName(e.target.value)}
                    placeholder="如：智云官网"
                    maxLength={60}
                    required
                  />
                </div>
                <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: 12 }}>
                  <div>
                    <label className="field-label">联系人 *</label>
                    <input
                      className="input"
                      value={contactName}
                      onChange={(e) => setContactName(e.target.value)}
                      placeholder="如：王经理"
                      maxLength={40}
                      required
                    />
                  </div>
                  <div>
                    <label className="field-label">手机号 *</label>
                    <input
                      className="input"
                      type="tel"
                      inputMode="numeric"
                      value={phone}
                      onChange={(e) => setPhone(e.target.value)}
                      placeholder="11 位手机号"
                      maxLength={18}
                      required
                    />
                  </div>
                </div>
                {error && (
                  <div
                    style={{
                      background: '#FFF1F0',
                      border: '1px solid #FFCCC7',
                      color: '#CF1322',
                      padding: '8px 10px',
                      borderRadius: 8,
                      fontSize: 12.5,
                    }}
                  >
                    {error}
                  </div>
                )}
                <button
                  type="submit"
                  className="btn btn-primary"
                  disabled={submitting}
                  style={{ justifyContent: 'center', height: 40, marginTop: 4 }}
                >
                  {submitting ? '正在提交…' : '提交申请'}
                </button>
                <div style={{ fontSize: 12, color: 'var(--color-faint)', lineHeight: 1.6 }}>
                  同一手机号 10 分钟内仅可提交一次；提交即表示同意平台顾问通过该手机号与您联系开通事宜。
                </div>
              </form>
            )}
          </section>
        </div>
      </div>
    </div>
  );
}

function sectionDisabled(reason: string, config: ApplyConfig | null): boolean {
  return Boolean(reason) || !config || !config.available;
}
