import React, { useState } from 'react';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { apiFetch } from '../lib/api';
import { Layout } from '../components/Layout';

interface UserItem {
  id: string;
  username: string;
  name: string;
  role: string;
  roleLabel: string;
  status: string;
  lastLoginAt?: string | null;
}

function randomPassword() {
  const chars = 'ABCDEFGHJKMNPQRSTUVWXYZabcdefghjkmnpqrstuvwxyz23456789';
  let out = '';
  for (let i = 0; i < 12; i++) out += chars[Math.floor(Math.random() * chars.length)];
  return out;
}

export function TeamPage() {
  const qc = useQueryClient();
  const { data } = useQuery({
    queryKey: ['team-users'],
    queryFn: () => apiFetch<{ items: UserItem[] }>('/api/v1/users'),
  });
  const [form, setForm] = useState({ username: '', name: '', password: randomPassword(), role: 'tenant_agent' });
  const [created, setCreated] = useState<{ username: string; password: string } | null>(null);
  const [message, setMessage] = useState('');

  const refresh = () => qc.invalidateQueries({ queryKey: ['team-users'] });

  const create = useMutation({
    mutationFn: () =>
      apiFetch('/api/v1/users', {
        method: 'POST',
        body: JSON.stringify({ username: form.username, name: form.name, password: form.password, role: form.role }),
      }),
    onSuccess: () => {
      setCreated({ username: form.username, password: form.password });
      setForm({ username: '', name: '', password: randomPassword(), role: 'tenant_agent' });
      setMessage('');
      refresh();
    },
  });

  const update = useMutation({
    mutationFn: (payload: { id: string; status?: string; role?: string }) =>
      apiFetch(`/api/v1/users/${payload.id}`, {
        method: 'PATCH',
        body: JSON.stringify({ status: payload.status, role: payload.role }),
      }),
    onSuccess: refresh,
    onError: (err) => setMessage((err as Error).message),
  });

  const resetPw = useMutation({
    mutationFn: (id: string) => {
      const newPassword = randomPassword();
      return apiFetch<{ ok: boolean }>(`/api/v1/users/${id}/reset-password`, {
        method: 'POST',
        body: JSON.stringify({ newPassword }),
      }).then((res) => ({ res, newPassword }));
    },
    onSuccess: ({ newPassword }) => {
      setCreated({ username: '（已重置的成员）', password: newPassword });
      setMessage('密码已重置，请将新密码告知该成员（仅显示一次）');
      refresh();
    },
    onError: (err) => setMessage((err as Error).message),
  });

  return (
    <Layout>
      <div style={{ display: 'flex', flexDirection: 'column', gap: 16 }}>
      {created && (
        <div className="panel" style={{ padding: 14, borderLeft: '4px solid #16A34A' }}>
          <div style={{ fontWeight: 700, marginBottom: 6 }}>请立即保存以下登录信息（只显示一次）</div>
          <div>用户名：<strong>{created.username}</strong></div>
          <div>初始密码：<strong>{created.password}</strong></div>
          <button type="button" className="btn btn-sm" style={{ marginTop: 8 }} onClick={() => setCreated(null)}>
            我已保存
          </button>
        </div>
      )}
      {message && (
        <div className="panel" style={{ padding: 12, borderLeft: '4px solid #D97706', fontSize: 13 }}>{message}</div>
      )}

      <div className="panel">
        <div className="panel-head">添加成员</div>
        <div className="panel-body" style={{ display: 'flex', gap: 10, flexWrap: 'wrap', alignItems: 'flex-end' }}>
          <div>
            <label className="field-label">登录用户名</label>
            <input className="input" value={form.username} onChange={(e) => setForm({ ...form, username: e.target.value })} />
          </div>
          <div>
            <label className="field-label">姓名</label>
            <input className="input" value={form.name} onChange={(e) => setForm({ ...form, name: e.target.value })} />
          </div>
          <div>
            <label className="field-label">初始密码</label>
            <div style={{ display: 'flex', gap: 6 }}>
              <input className="input" value={form.password} onChange={(e) => setForm({ ...form, password: e.target.value })} />
              <button type="button" className="btn btn-sm" onClick={() => setForm({ ...form, password: randomPassword() })}>
                随机
              </button>
            </div>
          </div>
          <div>
            <label className="field-label">角色</label>
            <select className="input" value={form.role} onChange={(e) => setForm({ ...form, role: e.target.value })}>
              <option value="tenant_agent">坐席</option>
              <option value="tenant_owner">客户管理员</option>
            </select>
          </div>
          <button
            type="button"
            className="btn btn-primary"
            disabled={create.isPending || !form.username.trim() || !form.name.trim() || form.password.length < 8}
            onClick={() => create.mutate()}
          >
            添加成员
          </button>
          {create.isError && (
            <span style={{ color: '#DC2626', fontSize: 12 }}>{(create.error as Error).message}</span>
          )}
        </div>
      </div>

      <div className="panel">
        <div className="panel-head">团队成员</div>
        <div className="panel-body" style={{ padding: 0 }}>
          <table className="data-table">
            <thead>
              <tr>
                <th>用户名</th>
                <th>姓名</th>
                <th>角色</th>
                <th>状态</th>
                <th>最近登录</th>
                <th>操作</th>
              </tr>
            </thead>
            <tbody>
              {(data?.items || []).map((u) => (
                <tr key={u.id}>
                  <td>{u.username}</td>
                  <td>{u.name}</td>
                  <td>{u.role === 'tenant_owner' ? '客户管理员' : u.role === 'tenant_agent' ? '坐席' : u.roleLabel || u.role}</td>
                  <td>{u.status === 'active' ? '启用' : '停用'}</td>
                  <td>{u.lastLoginAt ? new Date(u.lastLoginAt).toLocaleString() : '—'}</td>
                  <td style={{ display: 'flex', gap: 6 }}>
                    <button
                      type="button"
                      className="btn btn-sm"
                      onClick={() => update.mutate({ id: u.id, status: u.status === 'active' ? 'disabled' : 'active' })}
                    >
                      {u.status === 'active' ? '停用' : '启用'}
                    </button>
                    <button type="button" className="btn btn-sm" onClick={() => resetPw.mutate(u.id)}>
                      重置密码
                    </button>
                  </td>
                </tr>
              ))}
              {(data?.items || []).length === 0 && (
                <tr>
                  <td colSpan={6} style={{ textAlign: 'center', color: 'var(--color-faint)', padding: 16 }}>
                    暂无成员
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
