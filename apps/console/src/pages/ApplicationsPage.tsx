import React, { useEffect, useState } from 'react';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { apiFetch } from '../lib/api';
import { Layout } from '../components/Layout';

interface ApplicationItem {
  id: string;
  companyName: string;
  siteName: string;
  contactName: string;
  phone: string;
  sourceUrl: string;
  status: string;
  submitCount: number;
  contactNotes: string;
  rejectReason: string;
  freeQuota: number | null;
  annualPriceCents: number | null;
  includedConversations: number | null;
  trialDays: number | null;
  siteDomain: string;
  activatedTenantId: string | null;
  activatedUsername: string;
  createdAt?: string;
}

interface SettingsItem {
  defaultTrialQuota?: number;
  defaultAnnualPriceCents?: number;
}

export function ApplicationsPage() {
  const qc = useQueryClient();
  const [status, setStatus] = useState('all');
  const { data } = useQuery({
    queryKey: ['platform-applications', status],
    queryFn: () =>
      apiFetch<{ items: ApplicationItem[]; counts: { pending: number; contacted: number; activated: number; rejected: number } }>(
        `/api/v1/platform/applications?status=${status}`,
      ),
    refetchInterval: 15000,
  });
  const { data: settingsData } = useQuery({
    queryKey: ['platform-settings'],
    queryFn: () => apiFetch<{ item: SettingsItem }>('/api/v1/platform/settings'),
  });
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const selected = (data?.items || []).find((a) => a.id === selectedId) || null;

  const [notes, setNotes] = useState('');
  const [rejectReason, setRejectReason] = useState('');

  const formDefaults = {
    freeQuota: settingsData?.item?.defaultTrialQuota ?? 200,
    annualPriceYuan: String((settingsData?.item?.defaultAnnualPriceCents ?? 980000) / 100),
  };
  const [act, setAct] = useState({
    companyName: '',
    siteName: '',
    contactName: '',
    phone: '',
    freeQuota: String(formDefaults.freeQuota),
    annualPriceYuan: formDefaults.annualPriceYuan,
    includedConversations: '',
    trialDays: '',
    siteDomain: '',
  });
  const [result, setResult] = useState<{
    username: string;
    initialPassword: string;
    loginUrl: string;
    phoneScript: string;
  } | null>(null);

  useEffect(() => {
    if (!selected) return;
    setNotes(selected.contactNotes || '');
    setRejectReason('');
    setAct({
      companyName: selected.companyName,
      siteName: selected.siteName,
      contactName: selected.contactName,
      phone: selected.phone,
      freeQuota: String(act.freeQuota || formDefaults.freeQuota),
      annualPriceYuan: act.annualPriceYuan || formDefaults.annualPriceYuan,
      includedConversations: selected.includedConversations === null ? '' : String(selected.includedConversations),
      trialDays: selected.trialDays === null ? '' : String(selected.trialDays),
      siteDomain: selected.siteDomain || '',
    });
  }, [selectedId]); // eslint-disable-line react-hooks/exhaustive-deps

  const refresh = () => {
    qc.invalidateQueries({ queryKey: ['platform-applications'] });
    qc.invalidateQueries({ queryKey: ['platform-customers'] });
  };
  const mutate = useMutation({
    mutationFn: (p: { path: string; method?: string; body?: unknown }) =>
      apiFetch<Record<string, unknown>>(p.path, { method: p.method || 'POST', body: JSON.stringify(p.body || {}) }),
    onError: (e) => alert((e as Error).message),
  });

  const markContacted = async () => {
    if (!selected) return;
    await mutate.mutateAsync({
      path: `/api/v1/platform/applications/${selected.id}`,
      method: 'PATCH',
      body: { contactNotes: notes, status: 'contacted' },
    });
    refresh();
  };

  const reject = async () => {
    if (!selected || !rejectReason.trim()) return;
    await mutate.mutateAsync({
      path: `/api/v1/platform/applications/${selected.id}/reject`,
      body: { reason: rejectReason.trim() },
    });
    refresh();
  };

  const activate = async () => {
    if (!selected) return;
    const body = {
      companyName: act.companyName,
      siteName: act.siteName,
      contactName: act.contactName,
      phone: act.phone,
      freeQuota: Number(act.freeQuota || '0'),
      annualPriceCents: Math.round(Number(act.annualPriceYuan || '0') * 100),
      includedConversations: act.includedConversations.trim() === '' ? null : Number(act.includedConversations),
      trialDays: act.trialDays.trim() === '' ? null : Number(act.trialDays),
      siteDomain: act.siteDomain,
    };
    try {
      const res = (await mutate.mutateAsync({
        path: `/api/v1/platform/applications/${selected.id}/activate`,
        body,
      })) as { item: { username: string; initialPassword: string; loginUrl: string; phoneScript: string } };
      setResult(res.item);
      refresh();
    } catch {
      /* alert already shown */
    }
  };

  return (
    <Layout>
      <div style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
      {result && (
        <div className="panel" style={{ padding: 14, borderLeft: '4px solid #16A34A' }}>
          <div style={{ fontWeight: 700, marginBottom: 8 }}>✓ 账号已开通（密码只显示一次，请立即保存）</div>
          <div>登录地址：<strong>{result.loginUrl}</strong></div>
          <div>登录名：<strong>{result.username}</strong></div>
          <div>初始密码：<strong>{result.initialPassword}</strong></div>
          <pre style={{ whiteSpace: 'pre-wrap', background: '#F8FAFC', padding: 10, borderRadius: 8, marginTop: 8 }}>
            {result.phoneScript}
          </pre>
          <div style={{ display: 'flex', gap: 8, marginTop: 8 }}>
            <button
              type="button"
              className="btn btn-sm"
              onClick={() => navigator.clipboard?.writeText(result.phoneScript)}
            >
              复制开通话术
            </button>
            <button type="button" className="btn btn-sm btn-primary" onClick={() => setResult(null)}>
              我已保存
            </button>
          </div>
        </div>
      )}

      <div style={{ display: 'flex', gap: 8, flexWrap: 'wrap', alignItems: 'center' }}>
        {[
          ['all', '全部'],
          ['pending', '待联系'],
          ['contacted', '已联系'],
          ['activated', '已开通'],
          ['rejected', '已拒绝'],
        ].map(([key, label]) => (
          <button
            key={key}
            type="button"
            className={`btn btn-sm ${status === key ? 'btn-primary' : ''}`}
            onClick={() => setStatus(key)}
          >
            {label}
            {data?.counts && key !== 'all'
              ? ` (${(data.counts as unknown as Record<string, number>)[key] ?? 0})`
              : ''}
          </button>
        ))}
      </div>

      <div style={{ display: 'grid', gridTemplateColumns: selected ? '1fr 420px' : '1fr', gap: 14, alignItems: 'start' }}>
        <div className="panel">
          <div className="panel-body" style={{ padding: 0 }}>
            <table className="data-table">
              <thead>
                <tr>
                  <th>企业 / 站点</th>
                  <th>联系人 / 手机号</th>
                  <th>状态</th>
                  <th>提交</th>
                  <th>时间</th>
                </tr>
              </thead>
              <tbody>
                {(data?.items || []).map((a) => (
                  <tr
                    key={a.id}
                    onClick={() => setSelectedId(a.id)}
                    style={{ cursor: 'pointer', background: a.id === selectedId ? '#F1F5F9' : undefined }}
                  >
                    <td>
                      <div style={{ fontWeight: 600 }}>{a.companyName}</div>
                      <div style={{ fontSize: 12, color: 'var(--color-faint)' }}>{a.siteName}</div>
                    </td>
                    <td>
                      {a.contactName}
                      <div style={{ fontSize: 12, color: 'var(--color-faint)' }}>{a.phone}</div>
                    </td>
                    <td>{a.status}</td>
                    <td className="num">{a.submitCount}</td>
                    <td>{a.createdAt ? new Date(a.createdAt).toLocaleString() : ''}</td>
                  </tr>
                ))}
                {(data?.items || []).length === 0 && (
                  <tr>
                    <td colSpan={5} style={{ textAlign: 'center', padding: 20, color: 'var(--color-faint)' }}>
                      暂无申请
                    </td>
                  </tr>
                )}
              </tbody>
            </table>
          </div>
        </div>

        {selected && (
          <div className="panel">
            <div className="panel-head" style={{ display: 'flex', justifyContent: 'space-between' }}>
              <span>申请详情 · {selected.companyName}</span>
              <button type="button" className="btn btn-sm" onClick={() => setSelectedId(null)}>
                关闭
              </button>
            </div>
            <div className="panel-body" style={{ display: 'flex', flexDirection: 'column', gap: 8, fontSize: 13 }}>
              <div>站点名称：{selected.siteName}</div>
              <div>联系人：{selected.contactName} · {selected.phone}</div>
              <div>来源：{selected.sourceUrl || '—'}</div>
              <div>状态：{selected.status}{selected.activatedUsername ? ` · 登录名 ${selected.activatedUsername}` : ''}</div>

              {selected.status === 'pending' && (
                <>
                  <label className="field-label">电话沟通记录</label>
                  <textarea className="input" rows={2} value={notes} onChange={(e) => setNotes(e.target.value)} />
                  <div>
                    <button type="button" className="btn btn-sm" onClick={markContacted}>标记已联系</button>
                  </div>
                </>
              )}

              {(selected.status === 'pending' || selected.status === 'contacted') && (
                <>
                  <div style={{ borderTop: '1px solid #E2E8F0', margin: '6px 0' }} />
                  <div style={{ fontWeight: 600 }}>填写开通信息</div>
                  {[
                    ['companyName', '企业名称'],
                    ['siteName', '站点名称'],
                    ['contactName', '联系人'],
                    ['phone', '手机号'],
                    ['freeQuota', '免费使用次数'],
                    ['annualPriceYuan', '年费（元）'],
                  ].map(([key, label]) => (
                    <div key={key}>
                      <label className="field-label">{label}</label>
                      <input
                        className="input"
                        value={(act as unknown as Record<string, string>)[key]}
                        onChange={(e) => setAct({ ...act, [key]: e.target.value })}
                      />
                    </div>
                  ))}
                  <div>
                    <label className="field-label">年费每年包含会话量（空=不限）</label>
                    <input
                      className="input"
                      value={act.includedConversations}
                      onChange={(e) => setAct({ ...act, includedConversations: e.target.value })}
                    />
                  </div>
                  <div>
                    <label className="field-label">试用有效期（天，空=不限）</label>
                    <input
                      className="input"
                      value={act.trialDays}
                      onChange={(e) => setAct({ ...act, trialDays: e.target.value })}
                    />
                  </div>
                  <div>
                    <label className="field-label">站点域名（选填）</label>
                    <input
                      className="input"
                      value={act.siteDomain}
                      onChange={(e) => setAct({ ...act, siteDomain: e.target.value })}
                    />
                  </div>
                  <button type="button" className="btn btn-primary" onClick={activate} disabled={mutate.isPending}>
                    确认开通
                  </button>
                  <div style={{ borderTop: '1px solid #E2E8F0', margin: '6px 0' }} />
                  <label className="field-label">拒绝原因</label>
                  <input className="input" value={rejectReason} onChange={(e) => setRejectReason(e.target.value)} />
                  <button type="button" className="btn btn-sm btn-danger" onClick={reject} disabled={!rejectReason.trim()}>
                    拒绝申请
                  </button>
                </>
              )}
              {selected.status === 'rejected' && <div>拒绝原因：{selected.rejectReason}</div>}
            </div>
          </div>
        )}
      </div>
      </div>
    </Layout>
  );
}
