import React, { useEffect, useState } from 'react';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Link, useParams } from 'react-router-dom';
import { apiFetch } from '../lib/api';
import { Layout } from '../components/Layout';

interface PeriodItem {
  id: string;
  kind: string;
  startsAt?: string | null;
  endsAt?: string | null;
  quotaTotal: number | null;
  used: number;
}
interface OrderItem {
  id: string;
  orderNo: string;
  kind: string;
  amountCents: number;
  status: string;
  payerNote?: string;
  createdAt?: string;
}
interface CustomerDetail {
  id: string;
  name: string;
  companyName?: string | null;
  contactName?: string | null;
  contactPhone?: string | null;
  tenantStatus: string;
  notes: string;
  suspendNoticeText: string;
  serviceStatus: string;
  status: string;
  summary: {
    period?: { kind: string; quotaTotal: number | null; used: number; endsAt?: string | null };
    serviceStatus?: string;
    warningLevel?: string;
    todayConversations?: number;
    last7dConversations?: number;
    totalConversations?: number;
    todayTokens?: number;
  };
  terms: { renewalPriceCents: number; includedConversationsPerPeriod: number | null; dailyConversationLimit: number | null };
  periods: PeriodItem[];
  orders: OrderItem[];
  users: Array<{ id: string; username: string; name: string; role: string; status: string; mustChangePassword: boolean }>;
  sites: Array<{ id: string; siteKey: string; name: string; status: string; serviceStatus: string; allowedDomains: string[]; lastSeenAt?: string | null; lastOrigin?: string | null }>;
  audits: Array<{ action: string; summary: string; actorLabel: string; createdAt?: string | null }>;
}

export function CustomerDetailPage() {
  const { tenantId = '' } = useParams();
  const qc = useQueryClient();
  const { data } = useQuery({
    queryKey: ['platform-customer', tenantId],
    queryFn: () => apiFetch<{ item: CustomerDetail }>(`/api/v1/platform/customers/${tenantId}`),
  });
  const item = data?.item;
  const [priceYuan, setPriceYuan] = useState('');
  const [included, setIncluded] = useState('');
  const [dailyLimit, setDailyLimit] = useState('');
  const [notes, setNotes] = useState('');
  const [adjustDelta, setAdjustDelta] = useState('');
  const [adjustReason, setAdjustReason] = useState('');
  const [msg, setMsg] = useState('');
  const [resetResult, setResetResult] = useState<{ username: string; temporaryPassword: string } | null>(null);

  useEffect(() => {
    if (!item) return;
    setPriceYuan(String((item.terms.renewalPriceCents || 0) / 100));
    setIncluded(item.terms.includedConversationsPerPeriod === null ? '' : String(item.terms.includedConversationsPerPeriod));
    setDailyLimit(item.terms.dailyConversationLimit === null ? '' : String(item.terms.dailyConversationLimit));
    setNotes(item.notes || '');
  }, [item?.id]); // eslint-disable-line react-hooks/exhaustive-deps

  const refresh = () => {
    qc.invalidateQueries({ queryKey: ['platform-customer', tenantId] });
    qc.invalidateQueries({ queryKey: ['platform-customers'] });
  };

  const action = useMutation({
    mutationFn: (payload: { path: string; body?: unknown; method?: string }) =>
      apiFetch(payload.path, { method: payload.method || 'POST', body: JSON.stringify(payload.body || {}) }),
    onSuccess: () => {
      setMsg('');
      refresh();
    },
    onError: (e) => setMsg((e as Error).message),
  });

  const resetPw = useMutation({
    mutationFn: (userId: string) =>
      apiFetch<{ username: string; temporaryPassword: string }>(
        `/api/v1/platform/customers/${tenantId}/users/${userId}/reset-password`,
        { method: 'POST', body: JSON.stringify({}) },
      ),
    onSuccess: (res) => {
      setResetResult(res);
      refresh();
    },
    onError: (e) => setMsg((e as Error).message),
  });

  if (!item) {
    return <div style={{ padding: 24, color: 'var(--color-faint)' }}>加载中…</div>;
  }

  const saveTerms = () => {
    const payload: Record<string, unknown> = {
      renewalPriceCents: Math.round(Number(priceYuan || '0') * 100),
      includedConversationsPerPeriod: included.trim() === '' ? null : Number(included),
      dailyConversationLimit: dailyLimit.trim() === '' ? null : Number(dailyLimit),
      notes,
    };
    action.mutate({ path: `/api/v1/platform/customers/${tenantId}`, method: 'PATCH', body: payload });
  };

  const pendingOrders = item.orders.filter((o) => o.status === 'pending_payment' || o.status === 'paid_reported');

  return (
    <Layout>
      <div style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
      <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', flexWrap: 'wrap', gap: 8 }}>
        <div>
          <Link to="/customers" className="btn btn-sm">← 返回客户列表</Link>
          <h2 style={{ margin: '8px 0 0', fontSize: 18 }}>
            {item.companyName || item.name}{' '}
            <span style={{ fontSize: 13, fontWeight: 400, color: 'var(--color-faint)' }}>
              {item.contactName} · {item.contactPhone} · 状态 {item.status} / {item.serviceStatus}
            </span>
          </h2>
        </div>
        <div style={{ display: 'flex', gap: 8 }}>
          {item.tenantStatus === 'active' ? (
            <button
              type="button"
              className="btn btn-sm btn-danger"
              onClick={() => action.mutate({ path: `/api/v1/platform/customers/${tenantId}/suspend` })}
            >
              暂停客户
            </button>
          ) : (
            <button
              type="button"
              className="btn btn-sm btn-primary"
              onClick={() => action.mutate({ path: `/api/v1/platform/customers/${tenantId}/resume` })}
            >
              恢复客户
            </button>
          )}
          <button
            type="button"
            className="btn btn-sm"
            onClick={() => action.mutate({ path: `/api/v1/platform/customers/${tenantId}/reconcile` })}
          >
            按流水对账
          </button>
        </div>
      </div>
      {msg && <div className="panel" style={{ padding: 10, color: '#DC2626', fontSize: 13 }}>{msg}</div>}
      {resetResult && (
        <div className="panel" style={{ padding: 12, borderLeft: '4px solid #16A34A', fontSize: 13 }}>
          成员 <strong>{resetResult.username}</strong> 的临时密码：<strong>{resetResult.temporaryPassword}</strong>（仅显示一次）
          <button type="button" className="btn btn-sm" style={{ marginLeft: 8 }} onClick={() => setResetResult(null)}>关闭</button>
        </div>
      )}

      <div style={{ display: 'grid', gridTemplateColumns: 'repeat(auto-fit, minmax(180px, 1fr))', gap: 10 }}>
        {[
          ['本期用量', item.summary.period ? `${item.summary.period.used}/${item.summary.period.quotaTotal === null ? '不限' : item.summary.period.quotaTotal}` : '—'],
          ['今日会话', String(item.summary.todayConversations ?? 0)],
          ['近 7 日', String(item.summary.last7dConversations ?? 0)],
          ['累计会话', String(item.summary.totalConversations ?? 0)],
          ['今日 Token', String(item.summary.todayTokens ?? 0)],
          ['预警', String(item.summary.warningLevel ?? 'none')],
        ].map(([k, v]) => (
          <div key={k} className="metric-card">
            <div className="metric-top">{k}</div>
            <div className="metric-val num">{v}</div>
          </div>
        ))}
      </div>

      <div className="panel">
        <div className="panel-head">续费条款与备注（只影响之后创建的订单）</div>
        <div className="panel-body" style={{ display: 'flex', gap: 10, flexWrap: 'wrap', alignItems: 'flex-end' }}>
          <div>
            <label className="field-label">年费（元）</label>
            <input className="input" value={priceYuan} onChange={(e) => setPriceYuan(e.target.value)} />
          </div>
          <div>
            <label className="field-label">每年包含会话量（空=不限）</label>
            <input className="input" value={included} onChange={(e) => setIncluded(e.target.value)} />
          </div>
          <div>
            <label className="field-label">每日会话上限（空=不限）</label>
            <input className="input" value={dailyLimit} onChange={(e) => setDailyLimit(e.target.value)} />
          </div>
          <div style={{ flex: 1, minWidth: 200 }}>
            <label className="field-label">备注</label>
            <input className="input" value={notes} onChange={(e) => setNotes(e.target.value)} />
          </div>
          <button type="button" className="btn btn-primary" onClick={saveTerms} disabled={action.isPending}>
            保存
          </button>
        </div>
      </div>

      <div className="panel">
        <div className="panel-head">调整当前账期额度</div>
        <div className="panel-body" style={{ display: 'flex', gap: 10, alignItems: 'flex-end', flexWrap: 'wrap' }}>
          <div>
            <label className="field-label">增减次数（负数减少）</label>
            <input className="input" value={adjustDelta} onChange={(e) => setAdjustDelta(e.target.value)} placeholder="例如 100" />
          </div>
          <div style={{ flex: 1, minWidth: 200 }}>
            <label className="field-label">原因（必填）</label>
            <input className="input" value={adjustReason} onChange={(e) => setAdjustReason(e.target.value)} />
          </div>
          <button
            type="button"
            className="btn btn-primary"
            disabled={!adjustDelta || !adjustReason.trim() || action.isPending}
            onClick={() =>
              action.mutate({
                path: `/api/v1/platform/customers/${tenantId}/quota-adjust`,
                body: { delta: Number(adjustDelta), reason: adjustReason.trim() },
              })
            }
          >
            确认调整
          </button>
        </div>
      </div>

      <div className="panel">
        <div className="panel-head">账期</div>
        <div className="panel-body" style={{ padding: 0 }}>
          <table className="data-table">
            <thead>
              <tr><th>类型</th><th>开始</th><th>结束</th><th>用量 / 额度</th><th>来源订单</th></tr>
            </thead>
            <tbody>
              {item.periods.map((p) => (
                <tr key={p.id}>
                  <td>{p.kind === 'trial' ? '试用' : '正式'}</td>
                  <td>{p.startsAt ? new Date(p.startsAt).toLocaleString() : '—'}</td>
                  <td>{p.endsAt ? new Date(p.endsAt).toLocaleString() : '不限期'}</td>
                  <td className="num">{p.used} / {p.quotaTotal === null ? '不限' : p.quotaTotal}</td>
                  <td>{p.id}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      </div>

      <div className="panel">
        <div className="panel-head">
          订单 {pendingOrders.length > 0 ? `· 待处理 ${pendingOrders.length}` : ''}
        </div>
        <div className="panel-body" style={{ padding: 0 }}>
          <table className="data-table">
            <thead>
              <tr><th>订单号</th><th>类型</th><th>金额</th><th>状态</th><th>付款备注</th><th>操作</th></tr>
            </thead>
            <tbody>
              {item.orders.map((o) => (
                <tr key={o.id}>
                  <td>{o.orderNo}</td>
                  <td>{o.kind}</td>
                  <td className="num">¥{(o.amountCents / 100).toLocaleString('zh-CN')}</td>
                  <td>{o.status}</td>
                  <td>{o.payerNote}</td>
                  <td style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
                    {o.status === 'pending_payment' && (
                      <button
                        type="button"
                        className="btn btn-sm"
                        onClick={() => action.mutate({ path: `/api/v1/platform/orders/${o.id}/report-paid`, body: {} })}
                      >
                        代登记付款
                      </button>
                    )}
                    {o.status === 'paid_reported' && (
                      <button
                        type="button"
                        className="btn btn-sm btn-primary"
                        onClick={() => action.mutate({ path: `/api/v1/platform/orders/${o.id}/confirm`, body: { note: '平台核对到账' } })}
                      >
                        确认到账
                      </button>
                    )}
                    {(o.status === 'pending_payment' || o.status === 'paid_reported') && (
                      <button
                        type="button"
                        className="btn btn-sm btn-danger"
                        onClick={() => action.mutate({ path: `/api/v1/platform/orders/${o.id}/cancel`, body: { reason: '平台取消' } })}
                      >
                        取消
                      </button>
                    )}
                  </td>
                </tr>
              ))}
              {item.orders.length === 0 && (
                <tr><td colSpan={6} style={{ textAlign: 'center', padding: 16, color: 'var(--color-faint)' }}>暂无订单</td></tr>
              )}
            </tbody>
          </table>
        </div>
      </div>

      <div style={{ display: 'grid', gridTemplateColumns: 'repeat(auto-fit, minmax(320px, 1fr))', gap: 14 }}>
        <div className="panel">
          <div className="panel-head">站点</div>
          <div className="panel-body" style={{ padding: 0 }}>
            <table className="data-table">
              <thead><tr><th>站点</th><th>service_status</th><th>域名</th><th>最近接入</th></tr></thead>
              <tbody>
                {item.sites.map((s) => (
                  <tr key={s.id}>
                    <td>{s.name}<div style={{ fontSize: 11, color: 'var(--color-faint)' }}>{s.siteKey}</div></td>
                    <td>{s.serviceStatus}</td>
                    <td>{(s.allowedDomains || []).join(', ') || '未配置'}</td>
                    <td>{s.lastSeenAt ? new Date(s.lastSeenAt).toLocaleString() : '未接入'}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        </div>
        <div className="panel">
          <div className="panel-head">成员</div>
          <div className="panel-body" style={{ padding: 0 }}>
            <table className="data-table">
              <thead><tr><th>用户名</th><th>姓名</th><th>角色</th><th>操作</th></tr></thead>
              <tbody>
                {item.users.map((u) => (
                  <tr key={u.id}>
                    <td>{u.username}</td>
                    <td>{u.name}</td>
                    <td>{u.role}</td>
                    <td>
                      <button type="button" className="btn btn-sm" onClick={() => resetPw.mutate(u.id)}>
                        重置密码
                      </button>
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        </div>
      </div>

      <div className="panel">
        <div className="panel-head">最近审计</div>
        <div className="panel-body" style={{ maxHeight: 220, overflow: 'auto', fontSize: 12, lineHeight: 1.8 }}>
          {item.audits.map((a, idx) => (
            <div key={idx}>
              <span style={{ color: 'var(--color-faint)' }}>{a.createdAt ? new Date(a.createdAt).toLocaleString() : ''}</span>{' '}
              [{a.actorLabel}] {a.summary} <span style={{ color: 'var(--color-faint)' }}>({a.action})</span>
            </div>
          ))}
        </div>
      </div>
      </div>
    </Layout>
  );
}
