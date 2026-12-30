import React, { useState } from 'react';
import { useQuery } from '@tanstack/react-query';
import { Link } from 'react-router-dom';
import { apiFetch } from '../lib/api';
import { Layout } from '../components/Layout';

interface CustomerRow {
  id: string;
  name: string;
  companyName?: string | null;
  contactName?: string | null;
  contactPhone?: string | null;
  status: string;
  warningLevel: string;
  pendingPaymentReported: boolean;
  period: { kind: string; quotaTotal: number | null; used: number } | null;
  renewalPriceCents: number;
  todayConversations: number;
  last7dConversations: number;
  totalConversations: number;
  todayTokens: number;
  sites: number;
  members: number;
  lastActiveAt?: string | null;
}

function statusLabel(s: string) {
  switch (s) {
    case 'trial':
      return '● 试用中';
    case 'active':
      return '● 正式中';
    case 'quota_exhausted':
      return '⚠ 额度用尽';
    case 'expired':
      return '⚠ 已到期';
    case 'suspended':
      return '⛔ 已暂停';
    default:
      return s;
  }
}

export function CustomersPage() {
  const [status, setStatus] = useState('all');
  const [warning, setWarning] = useState('all');
  const [q, setQ] = useState('');
  const { data } = useQuery({
    queryKey: ['platform-customers', status, warning, q],
    queryFn: () =>
      apiFetch<{ items: CustomerRow[] }>(
        `/api/v1/platform/customers?status=${encodeURIComponent(status)}&warning=${encodeURIComponent(warning)}&q=${encodeURIComponent(q)}`,
      ),
    refetchInterval: 15000,
  });
  const rows = data?.items || [];
  const warningCount = rows.filter((r) => r.status !== 'trial' && r.status !== 'active' || r.warningLevel === 'soon' || r.pendingPaymentReported).length;

  return (
    <Layout>
      <div style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
      <div style={{ display: 'flex', gap: 8, flexWrap: 'wrap', alignItems: 'center' }}>
        {[
          ['all', '全部'],
          ['trial', '试用中'],
          ['active', '正式中'],
          ['suspended', '预警/暂停'],
        ].map(([key, label]) => (
          <button
            key={key}
            type="button"
            className={`btn btn-sm ${status === key ? 'btn-primary' : ''}`}
            onClick={() => setStatus(key)}
          >
            {label}
          </button>
        ))}
        <select className="input" style={{ width: 160 }} value={warning} onChange={(e) => setWarning(e.target.value)}>
          <option value="all">全部预警</option>
          <option value="critical">已暂停/到期</option>
          <option value="soon">即将用尽/到期</option>
          <option value="paid_reported">待确认到账</option>
        </select>
        <input
          className="input"
          style={{ width: 220 }}
          placeholder="搜索企业 / 联系人 / 手机号"
          value={q}
          onChange={(e) => setQ(e.target.value)}
        />
        <span style={{ fontSize: 12, color: 'var(--color-faint)' }}>
          共 {rows.length} 家 · 预警 {warningCount} 家 · 每 15 秒刷新
        </span>
      </div>

      <div className="panel">
        <div className="panel-body" style={{ padding: 0, overflowX: 'auto' }}>
          <table className="data-table">
            <thead>
              <tr>
                <th>企业</th>
                <th>状态</th>
                <th>本期用量</th>
                <th>今日 / 7日 / 累计</th>
                <th>今日Token</th>
                <th>年费</th>
                <th>最近活跃</th>
                <th>操作</th>
              </tr>
            </thead>
            <tbody>
              {rows.map((r) => (
                <tr key={r.id}>
                  <td>
                    <div style={{ fontWeight: 600 }}>{r.companyName || r.name}</div>
                    <div style={{ fontSize: 12, color: 'var(--color-faint)' }}>
                      {r.contactName || ''} {r.contactPhone || ''}
                    </div>
                  </td>
                  <td>
                    {statusLabel(r.status)}
                    {r.pendingPaymentReported && (
                      <div style={{ fontSize: 11, color: '#B45309' }}>待确认到账</div>
                    )}
                  </td>
                  <td className="num">
                    {r.period
                      ? `${r.period.used}/${r.period.quotaTotal === null ? '不限' : r.period.quotaTotal}`
                      : '—'}
                  </td>
                  <td className="num">
                    {r.todayConversations} / {r.last7dConversations} / {r.totalConversations}
                  </td>
                  <td className="num">{r.todayTokens}</td>
                  <td className="num">¥{(r.renewalPriceCents / 100).toLocaleString('zh-CN')}</td>
                  <td>{r.lastActiveAt ? new Date(r.lastActiveAt).toLocaleString() : '从未'}</td>
                  <td>
                    <Link className="btn btn-sm" to={`/customers/${r.id}`}>
                      详情
                    </Link>
                  </td>
                </tr>
              ))}
              {rows.length === 0 && (
                <tr>
                  <td colSpan={8} style={{ textAlign: 'center', color: 'var(--color-faint)', padding: 20 }}>
                    暂无客户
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
