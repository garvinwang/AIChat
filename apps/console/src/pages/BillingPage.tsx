import React, { useState } from 'react';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { apiFetch } from '../lib/api';
import { Layout } from '../components/Layout';

interface OrderItem {
  id: string;
  orderNo: string;
  kind: string;
  amountCents: number;
  status: string;
  payerNote?: string;
  createdAt?: string;
}

interface Summary {
  serviceStatus: string;
  reason: string;
  period: {
    kind: string;
    quotaTotal: number | null;
    used: number;
    remaining: number | null;
    startsAt: string | null;
    endsAt: string | null;
  };
  renewalPriceCents: number;
  includedConversationsPerPeriod: number | null;
  warningLevel: string;
  todayConversations: number;
  last7dConversations: number;
  totalConversations: number;
  todayTokens: number;
  pendingOrder: OrderItem | null;
  renewalGuideText: string;
}

const yuan = (cents: number) => (cents / 100).toLocaleString('zh-CN');

export function BillingPage() {
  const qc = useQueryClient();
  const [payerNote, setPayerNote] = useState('');
  const { data: summary } = useQuery({
    queryKey: ['billing-summary'],
    queryFn: () => apiFetch<Summary>('/api/v1/billing/summary'),
    refetchInterval: 15000,
  });
  const { data: ordersData } = useQuery({
    queryKey: ['billing-orders'],
    queryFn: () => apiFetch<{ items: OrderItem[] }>('/api/v1/billing/orders'),
  });

  const refresh = () => {
    qc.invalidateQueries({ queryKey: ['billing-summary'] });
    qc.invalidateQueries({ queryKey: ['billing-orders'] });
    qc.invalidateQueries({ queryKey: ['auth-me'] });
  };

  const createOrder = useMutation({
    mutationFn: () => apiFetch('/api/v1/billing/orders', { method: 'POST', body: JSON.stringify({}) }),
    onSuccess: refresh,
  });
  const reportPaid = useMutation({
    mutationFn: (orderId: string) =>
      apiFetch(`/api/v1/billing/orders/${orderId}/report-paid`, {
        method: 'POST',
        body: JSON.stringify({ payerNote }),
      }),
    onSuccess: refresh,
  });

  const s = summary;
  const isSuspended = Boolean(s && s.serviceStatus !== 'ok');
  const pending = s?.pendingOrder;

  return (
    <Layout>
      <div style={{ display: 'flex', flexDirection: 'column', gap: 16 }}>
      {s && (
        <div
          className="panel"
          style={{
            padding: 16,
            borderLeft: `4px solid ${isSuspended ? '#DC2626' : s.warningLevel === 'soon' ? '#D97706' : '#16A34A'}`,
          }}
        >
          <div style={{ fontWeight: 700, fontSize: 15, marginBottom: 6 }}>
            {isSuspended
              ? s.serviceStatus === 'suspended'
                ? '服务已被平台暂停'
                : s.serviceStatus === 'quota_exhausted'
                  ? 'AI 客服已暂停：本期对话次数已用完'
                  : 'AI 客服已暂停：服务已到期'
              : s.warningLevel === 'soon'
                ? '服务即将到期或额度即将用尽，请及时续费'
                : '服务正常'}
          </div>
          <div style={{ fontSize: 13, color: 'var(--color-faint)', lineHeight: 1.7 }}>
            {isSuspended && '访客仍可留言留电，线索会进入「线索管理」。'}
            {s.period.kind === 'trial' ? '试用期' : '正式期'}已用 {s.period.used} 次
            {s.period.quotaTotal !== null ? ` / 共 ${s.period.quotaTotal} 次` : '（不限量）'}
            {s.period.endsAt ? ` · 到期时间 ${new Date(s.period.endsAt).toLocaleString()}` : ' · 不限期'}
            {` · 今日会话 ${s.todayConversations} · 近 7 日 ${s.last7dConversations} · 累计 ${s.totalConversations} · 今日 Token ${s.todayTokens}`}
          </div>
        </div>
      )}

      {s && (
        <div className="panel">
          <div className="panel-head">续费</div>
          <div className="panel-body" style={{ display: 'flex', flexDirection: 'column', gap: 12 }}>
            <div style={{ fontSize: 14 }}>
              年费 <strong>¥{yuan(s.renewalPriceCents)}</strong> / 12 个月
              {s.includedConversationsPerPeriod !== null
                ? `（每年包含 ${s.includedConversationsPerPeriod} 次会话）`
                : '（不限会话量）'}
            </div>
            {!pending && (
              <div>
                <button
                  type="button"
                  className="btn btn-primary"
                  disabled={createOrder.isPending}
                  onClick={() => createOrder.mutate()}
                >
                  {createOrder.isPending ? '正在创建订单…' : '申请续费'}
                </button>
              </div>
            )}
            {pending && (
              <div style={{ display: 'flex', gap: 20, flexWrap: 'wrap', alignItems: 'flex-start' }}>
                <div style={{ textAlign: 'center' }}>
                  <img
                    src="/api/v1/billing/alipay-qr"
                    alt="支付宝收款码"
                    style={{ width: 180, height: 180, objectFit: 'contain', border: '1px solid #E2E8F0', borderRadius: 10 }}
                    onError={(e) => {
                      (e.currentTarget as HTMLImageElement).style.display = 'none';
                    }}
                  />
                  <div style={{ fontSize: 12, color: 'var(--color-faint)', marginTop: 4 }}>支付宝扫码支付</div>
                </div>
                <div style={{ flex: 1, minWidth: 260, display: 'flex', flexDirection: 'column', gap: 8 }}>
                  <div>订单号：<strong>{pending.orderNo}</strong></div>
                  <div>
                    应付金额：<strong style={{ fontSize: 18 }}>¥{yuan(pending.amountCents)}</strong>
                  </div>
                  <div style={{ fontSize: 13, color: 'var(--color-faint)' }}>{s.renewalGuideText}</div>
                  {pending.status === 'pending_payment' ? (
                    <>
                      <label className="field-label">付款备注（选填）</label>
                      <input
                        className="input"
                        value={payerNote}
                        onChange={(e) => setPayerNote(e.target.value)}
                        placeholder="例如：支付宝尾号 1234 / 公司名"
                      />
                      <div>
                        <button
                          type="button"
                          className="btn btn-primary"
                          disabled={reportPaid.isPending}
                          onClick={() => reportPaid.mutate(pending.id)}
                        >
                          我已完成付款
                        </button>
                        {reportPaid.isError && (
                          <span style={{ color: '#DC2626', fontSize: 12, marginLeft: 8 }}>
                            {(reportPaid.error as Error).message}
                          </span>
                        )}
                      </div>
                    </>
                  ) : (
                    <div style={{ color: '#B45309', fontWeight: 600 }}>
                      已报告付款，等待平台核对到账后自动恢复服务。
                    </div>
                  )}
                </div>
              </div>
            )}
          </div>
        </div>
      )}

      <div className="panel">
        <div className="panel-head">订单记录</div>
        <div className="panel-body" style={{ padding: 0 }}>
          <table className="data-table">
            <thead>
              <tr>
                <th>订单号</th>
                <th>类型</th>
                <th>金额</th>
                <th>状态</th>
                <th>时间</th>
              </tr>
            </thead>
            <tbody>
              {(ordersData?.items || []).map((o) => (
                <tr key={o.id}>
                  <td>{o.orderNo}</td>
                  <td>{o.kind === 'renewal' ? '年费续费' : o.kind === 'quota_pack' ? '加购会话' : '延长试用'}</td>
                  <td className="num">¥{yuan(o.amountCents)}</td>
                  <td>
                    {o.status === 'paid'
                      ? '已支付'
                      : o.status === 'paid_reported'
                        ? '已报告付款'
                        : o.status === 'cancelled'
                          ? '已取消'
                          : '待付款'}
                  </td>
                  <td>{o.createdAt ? new Date(o.createdAt).toLocaleString() : ''}</td>
                </tr>
              ))}
              {(ordersData?.items || []).length === 0 && (
                <tr>
                  <td colSpan={5} style={{ textAlign: 'center', color: 'var(--color-faint)', padding: 16 }}>
                    暂无订单
                  </td>
                </tr>
              )}
            </tbody>
          </table>
        </div>
      </div>
      </div>
    </Layout>
  );
}
