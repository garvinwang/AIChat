import React, { useEffect, useRef, useState } from 'react';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { apiFetch } from '../lib/api';
import { Layout } from '../components/Layout';

interface SettingsShape {
  serviceName: string;
  servicePhone: string;
  alipayAccountName: string;
  defaultTrialQuota: number;
  defaultAnnualPriceCents: number;
  defaultTrialDays: number | null;
  applySiteId: string | null;
  applyConfirmText: string;
  suspendedNoticeText: string;
  suspendedNoticeTextPlatform: string;
  leadCaptureWhenSuspended: boolean;
  blockBackendAiWhenSuspended: boolean;
  maxAiTurnsWhenSuspended: number;
  renewalGuideText: string;
  activationEnabled?: boolean;
}

interface SiteRow {
  id: string;
  name: string;
  siteKey: string;
}

export function PlatformSettingsPage() {
  const qc = useQueryClient();
  const { data } = useQuery({
    queryKey: ['platform-settings'],
    queryFn: () => apiFetch<{ item: SettingsShape }>('/api/v1/platform/settings'),
  });
  const { data: sitesData } = useQuery({
    queryKey: ['platform-settings-sites'],
    queryFn: () => apiFetch<{ items: SiteRow[] }>('/api/v1/sites'),
  });
  const [form, setForm] = useState<SettingsShape | null>(null);
  const [priceYuan, setPriceYuan] = useState('9800');
  const [applySiteId, setApplySiteId] = useState('');
  const [msg, setMsg] = useState('');
  const [qrVersion, setQrVersion] = useState(Date.now());
  const fileRef = useRef<HTMLInputElement | null>(null);

  useEffect(() => {
    if (!data?.item || form) return;
    setForm(data.item);
    setPriceYuan(String((data.item.defaultAnnualPriceCents || 0) / 100));
    setApplySiteId(data.item.applySiteId || '');
  }, [data, form]);

  const save = useMutation({
    mutationFn: (payload: Record<string, unknown>) =>
      apiFetch('/api/v1/platform/settings', { method: 'PATCH', body: JSON.stringify(payload) }),
    onSuccess: () => {
      setMsg('已保存');
      qc.invalidateQueries({ queryKey: ['platform-settings'] });
    },
    onError: (e) => setMsg((e as Error).message),
  });

  const uploadQr = useMutation({
    mutationFn: async (file: File) => {
      const dataUrl = await new Promise<string>((resolve, reject) => {
        const reader = new FileReader();
        reader.onload = () => resolve(String(reader.result || ''));
        reader.onerror = () => reject(new Error('读取文件失败'));
        reader.readAsDataURL(file);
      });
      return apiFetch('/api/v1/platform/settings/alipay-qr', {
        method: 'POST',
        body: JSON.stringify({ imageBase64: dataUrl }),
      });
    },
    onSuccess: () => {
      setMsg('收款码已更新');
      setQrVersion(Date.now());
      qc.invalidateQueries({ queryKey: ['platform-settings'] });
    },
    onError: (e) => setMsg((e as Error).message),
  });

  const applyForm = useMutation({
    mutationFn: () =>
      apiFetch('/api/v1/platform/settings/apply-lead-form', {
        method: 'POST',
        body: JSON.stringify({ siteId: applySiteId }),
      }),
    onSuccess: () => {
      setMsg('已把申请开通表单写入所选官网站点');
      qc.invalidateQueries({ queryKey: ['platform-settings'] });
    },
    onError: (e) => setMsg((e as Error).message),
  });

  if (!form) return <div style={{ padding: 24, color: 'var(--color-faint)' }}>加载中…</div>;

  const submit = () => {
    save.mutate({
      serviceName: form.serviceName,
      servicePhone: form.servicePhone,
      alipayAccountName: form.alipayAccountName,
      defaultTrialQuota: Number(form.defaultTrialQuota || 0),
      defaultAnnualPriceCents: Math.round(Number(priceYuan || '0') * 100),
      defaultTrialDays: form.defaultTrialDays === null ? null : Number(form.defaultTrialDays),
      applyConfirmText: form.applyConfirmText,
      suspendedNoticeText: form.suspendedNoticeText,
      suspendedNoticeTextPlatform: form.suspendedNoticeTextPlatform,
      leadCaptureWhenSuspended: form.leadCaptureWhenSuspended,
      blockBackendAiWhenSuspended: form.blockBackendAiWhenSuspended,
      maxAiTurnsWhenSuspended: Number(form.maxAiTurnsWhenSuspended || 50),
      renewalGuideText: form.renewalGuideText,
    });
  };

  const field = (label: string, key: keyof SettingsShape) => (
    <div>
      <label className="field-label">{label}</label>
      <input
        className="input"
        value={String(form[key] ?? '')}
        onChange={(e) => setForm({ ...form, [key]: e.target.value })}
      />
    </div>
  );

  return (
    <Layout>
      <div style={{ display: 'flex', flexDirection: 'column', gap: 14, maxWidth: 860 }}>
      {msg && (
        <div className="panel" style={{ padding: 10, fontSize: 13 }}>
          {msg}
        </div>
      )}
      <div className="panel">
        <div className="panel-head">基础设置</div>
        <div className="panel-body" style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: 12 }}>
          {field('平台服务名（客户侧品牌）', 'serviceName')}
          {field('客服电话（登录页展示）', 'servicePhone')}
          {field('支付宝收款账户名', 'alipayAccountName')}
          {field('默认免费次数', 'defaultTrialQuota')}
          <div>
            <label className="field-label">默认年费（元）</label>
            <input className="input" value={priceYuan} onChange={(e) => setPriceYuan(e.target.value)} />
          </div>
          <div>
            <label className="field-label">默认试用有效期（天，空=不限）</label>
            <input
              className="input"
              value={form.defaultTrialDays === null ? '' : String(form.defaultTrialDays)}
              onChange={(e) =>
                setForm({ ...form, defaultTrialDays: e.target.value.trim() === '' ? null : Number(e.target.value) })
              }
            />
          </div>
        </div>
      </div>

      <div className="panel">
        <div className="panel-head">收款码</div>
        <div className="panel-body" style={{ display: 'flex', gap: 16, alignItems: 'center' }}>
          <img
            key={qrVersion}
            src={`/api/v1/billing/alipay-qr?t=${qrVersion}`}
            alt="当前收款码"
            style={{ width: 150, height: 150, objectFit: 'contain', border: '1px solid #E2E8F0', borderRadius: 10 }}
            onError={(e) => {
              (e.currentTarget as HTMLImageElement).style.display = 'none';
            }}
          />
          <div>
            <input
              ref={fileRef}
              type="file"
              accept="image/png,image/jpeg"
              style={{ display: 'none' }}
              onChange={(e) => {
                const f = e.target.files?.[0];
                if (f) uploadQr.mutate(f);
                e.target.value = '';
              }}
            />
            <button type="button" className="btn" onClick={() => fileRef.current?.click()} disabled={uploadQr.isPending}>
              上传 PNG / JPEG 收款码
            </button>
            <div style={{ fontSize: 12, color: 'var(--color-faint)', marginTop: 6 }}>
              仅支持 PNG / JPEG，最大 2MB；不含 SVG。
            </div>
          </div>
        </div>
      </div>

      <div className="panel">
        <div className="panel-head">官网申请表单</div>
        <div className="panel-body" style={{ display: 'flex', gap: 10, alignItems: 'flex-end', flexWrap: 'wrap' }}>
          <div>
            <label className="field-label">承载申请表单的官网站点</label>
            <select className="input" style={{ minWidth: 260 }} value={applySiteId} onChange={(e) => setApplySiteId(e.target.value)}>
              <option value="">请选择</option>
              {(sitesData?.items || []).map((s) => (
                <option key={s.id} value={s.id}>
                  {s.name} ({s.siteKey})
                </option>
              ))}
            </select>
          </div>
          <button
            type="button"
            className="btn btn-primary"
            disabled={!applySiteId || applyForm.isPending}
            onClick={() => applyForm.mutate()}
          >
            应用推荐表单配置
          </button>
          <a className="btn" href="/apply" target="_blank" rel="noreferrer" style={{ textDecoration: 'none' }}>
            打开平台申请页 /apply
          </a>
          {form.activationEnabled === false && (
            <span style={{ fontSize: 12, color: '#B45309' }}>客户开通当前处于关闭状态（需服务端开启 SAAS_ACTIVATION_ENABLED）</span>
          )}
          <div style={{ width: '100%', fontSize: 12, color: 'var(--color-faint)', lineHeight: 1.6 }}>
            平台内置公开申请页 <code>/apply</code> 无需额外官网即可提交开通申请；也可把所选官网站点的聊天窗（如
            <code>/chat/&lt;siteKey&gt;</code>）作为申请入口。
          </div>
        </div>
      </div>

      <div className="panel">
        <div className="panel-head">暂停策略与文案</div>
        <div className="panel-body" style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: 12 }}>
          <div style={{ gridColumn: '1 / -1' }}>
            <label className="field-label">申请确认文案</label>
            <textarea className="input" rows={2} value={form.applyConfirmText} onChange={(e) => setForm({ ...form, applyConfirmText: e.target.value })} />
          </div>
          <div>
            <label className="field-label">计费暂停访客提示</label>
            <textarea className="input" rows={2} value={form.suspendedNoticeText} onChange={(e) => setForm({ ...form, suspendedNoticeText: e.target.value })} />
          </div>
          <div>
            <label className="field-label">平台暂停访客提示</label>
            <textarea className="input" rows={2} value={form.suspendedNoticeTextPlatform} onChange={(e) => setForm({ ...form, suspendedNoticeTextPlatform: e.target.value })} />
          </div>
          <div>
            <label className="field-label">续费页说明</label>
            <textarea className="input" rows={2} value={form.renewalGuideText} onChange={(e) => setForm({ ...form, renewalGuideText: e.target.value })} />
          </div>
          <div>
            <label className="field-label">旧会话 AI 回复上限（暂停期间）</label>
            <input className="input" value={String(form.maxAiTurnsWhenSuspended)} onChange={(e) => setForm({ ...form, maxAiTurnsWhenSuspended: Number(e.target.value) || 50 })} />
          </div>
          <label style={{ display: 'flex', alignItems: 'center', gap: 8, fontSize: 13 }}>
            <input type="checkbox" checked={form.leadCaptureWhenSuspended} onChange={(e) => setForm({ ...form, leadCaptureWhenSuspended: e.target.checked })} />
            暂停期保留留言留电
          </label>
          <label style={{ display: 'flex', alignItems: 'center', gap: 8, fontSize: 13 }}>
            <input type="checkbox" checked={form.blockBackendAiWhenSuspended} onChange={(e) => setForm({ ...form, blockBackendAiWhenSuspended: e.target.checked })} />
            计费暂停时拦截后台 AI 功能（向量化 / FAQ 生成 / 线索清洗 / 副驾 / 质检）
          </label>
        </div>
      </div>

      <div>
        <button type="button" className="btn btn-primary" onClick={submit} disabled={save.isPending}>
          保存全部设置
        </button>
      </div>
      </div>
    </Layout>
  );
}
