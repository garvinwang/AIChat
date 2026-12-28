import React, { useEffect, useMemo, useState } from 'react';
import { NavLink, useLocation, useNavigate } from 'react-router-dom';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import {
  LayoutDashboard,
  MessageSquare,
  UserPlus,
  Globe,
  BookOpen,
  Sparkles,
  Settings,
  LogOut,
  Menu,
  X,
  Building2,
  Wallet,
  Users,
  ExternalLink,
} from 'lucide-react';
import {
  ActorInfo,
  apiFetch,
  HealthStatus,
  OverviewResponse,
  setStoredToken,
} from '../lib/api';
import { createRealtimeClient } from '../lib/realtime';
import { useSiteContext } from '../context/SiteContext';

interface SubTabItem {
  path: string;
  label: string;
  badge?: number | string;
  badgeWarn?: boolean;
}

interface NavSectionGroup {
  key: string;
  title: string;
  defaultPath: string;
  matchPaths: string[];
  isGlobal?: boolean;
  tabs: SubTabItem[];
  extraLink?: { label: string; href: string };
}

interface LayoutProps {
  children: React.ReactNode;
  toolbarActions?: React.ReactNode;
  fullHeight?: boolean;
}

function ForcedPasswordChange({ actor }: { actor: ActorInfo }) {
  const [oldPassword, setOldPassword] = useState('');
  const [newPassword, setNewPassword] = useState('');
  const [confirm, setConfirm] = useState('');
  const [error, setError] = useState('');
  const [loading, setLoading] = useState(false);
  const qc = useQueryClient();

  const submit = async (e: React.FormEvent) => {
    e.preventDefault();
    setError('');
    if (newPassword.length < 8) {
      setError('新密码长度至少 8 位');
      return;
    }
    if (newPassword !== confirm) {
      setError('两次输入的新密码不一致');
      return;
    }
    setLoading(true);
    try {
      const res = await apiFetch<{ ok: boolean; token?: string }>('/api/v1/auth/password', {
        method: 'PATCH',
        body: JSON.stringify({ oldPassword, newPassword }),
      });
      if (res.token) setStoredToken(res.token);
      else if (actor.username) {
        const login = await apiFetch<{ token: string }>('/api/v1/auth/login', {
          method: 'POST',
          body: JSON.stringify({ username: actor.username, password: newPassword }),
        });
        setStoredToken(login.token);
      }
      await qc.invalidateQueries({ queryKey: ['auth-me'] });
    } catch (err) {
      setError(err instanceof Error ? err.message : '修改密码失败');
    } finally {
      setLoading(false);
    }
  };

  return (
    <div style={{ minHeight: '100vh', display: 'grid', placeItems: 'center', background: 'var(--color-wash)', padding: 20 }}>
      <form
        onSubmit={submit}
        className="panel"
        style={{ width: '100%', maxWidth: 420, padding: 28, display: 'flex', flexDirection: 'column', gap: 14 }}
      >
        <h1 style={{ margin: 0, fontSize: 18 }}>首次登录请修改初始密码</h1>
        <div style={{ fontSize: 12, color: 'var(--color-faint)' }}>
          为了账号安全，修改初始密码后才能使用管理后台。
        </div>
        <div>
          <label className="field-label">当前（初始）密码</label>
          <input className="input" type="password" value={oldPassword} onChange={(e) => setOldPassword(e.target.value)} required />
        </div>
        <div>
          <label className="field-label">新密码（至少 8 位）</label>
          <input className="input" type="password" value={newPassword} onChange={(e) => setNewPassword(e.target.value)} required />
        </div>
        <div>
          <label className="field-label">确认新密码</label>
          <input className="input" type="password" value={confirm} onChange={(e) => setConfirm(e.target.value)} required />
        </div>
        {error && <div style={{ color: '#DC2626', fontSize: 13 }}>{error}</div>}
        <button type="submit" className="btn btn-primary" disabled={loading}>
          {loading ? '正在提交…' : '修改密码并进入工作台'}
        </button>
      </form>
    </div>
  );
}

export function Layout({ children, toolbarActions, fullHeight }: LayoutProps) {
  const { pathname } = useLocation();
  const navigate = useNavigate();
  const qc = useQueryClient();
  const { sites, selectedSiteId, selectedSite, setSelectedSiteId } = useSiteContext();
  const [mobileNavOpen, setMobileNavOpen] = useState(false);

  useEffect(() => {
    setMobileNavOpen(false);
  }, [pathname]);

  useEffect(() => {
    if (!mobileNavOpen) return;
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === 'Escape') setMobileNavOpen(false);
    };
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  }, [mobileNavOpen]);

  const { data: meData } = useQuery({
    queryKey: ['auth-me'],
    queryFn: () => apiFetch<{ actor: ActorInfo | null }>('/api/v1/auth/me'),
    staleTime: 5_000,
    refetchInterval: 15_000,
  });
  const actor = meData?.actor;

  useEffect(() => {
    if (!actor) return;
    const socket = createRealtimeClient();
    const invalidate = () => {
      qc.invalidateQueries({ queryKey: ['auth-me'] });
      qc.invalidateQueries({ queryKey: ['billing-summary'] });
      qc.invalidateQueries({ queryKey: ['overview-counts'] });
    };
    socket.on('billing:updated', invalidate);
    socket.on('platform:event', () => {
      qc.invalidateQueries({ queryKey: ['platform-applications'] });
      qc.invalidateQueries({ queryKey: ['platform-customers'] });
    });
    return () => socket.disconnect();
  }, [actor?.id, qc]); // eslint-disable-line react-hooks/exhaustive-deps

  const { data: overview } = useQuery({
    queryKey: ['overview-counts', selectedSiteId],
    queryFn: () =>
      apiFetch<OverviewResponse>(
        `/api/v1/dashboard/overview?range=7d${
          selectedSiteId !== 'all' ? `&siteId=${encodeURIComponent(selectedSiteId)}` : ''
        }`,
      ),
    refetchInterval: 15_000,
  });

  const { data: health } = useQuery({
    queryKey: ['system-health'],
    queryFn: () => apiFetch<HealthStatus>('/api/health'),
    refetchInterval: 20_000,
  });

  const isPlatformTenant = actor?.tenant?.kind === 'platform';
  const isPlatformTenantKnown = Boolean(actor?.tenant?.kind);
  const isCustomer = isPlatformTenantKnown && !isPlatformTenant;
  const isOps = isPlatformTenant && (actor?.role === 'super_admin' || actor?.role === 'ops');
  const isTenantOwner = isCustomer && actor?.role === 'tenant_owner';
  const isTenantAgent = isCustomer && actor?.role === 'tenant_agent';

  const { data: platformProfile } = useQuery({
    queryKey: ['public-platform-profile'],
    queryFn: () => apiFetch<{ serviceName?: string; servicePhone?: string }>('/api/v1/public/platform-profile'),
    enabled: isCustomer,
    staleTime: 60_000,
  });

  const { data: appCounts } = useQuery({
    queryKey: ['platform-applications', 'badge'],
    queryFn: () =>
      apiFetch<{ counts: { pending: number; contacted: number } }>('/api/v1/platform/applications?status=all'),
    enabled: isOps,
    refetchInterval: 15_000,
  });
  const { data: pagedCustomers } = useQuery({
    queryKey: ['platform-customers', 'badge'],
    queryFn: () =>
      apiFetch<{ items: Array<{ pendingPaymentReported: boolean }> }>(
        '/api/v1/platform/customers?status=all&warning=paid_reported&q=',
      ),
    enabled: isOps,
    refetchInterval: 15_000,
  });

  const counts = overview?.summaryCounts;
  const moduleFlags = overview?.moduleFlags;
  const faqModuleEnabled = moduleFlags?.faqModuleEnabled !== false;
  const hideFaqMenu = !faqModuleEnabled && Boolean(moduleFlags?.faqHideMenuWhenDisabled);
  const allHealthy = health?.status === 'ok' && health?.dependencies?.aiEngine === 'ok';
  const actorName = actor?.name || '管理员';
  const isGlobalPlatformPage = pathname === '/users' || pathname.startsWith('/customers') || pathname === '/applications' || pathname === '/platform-settings';
  const pendingAppBadge = (appCounts?.counts?.pending ?? 0) + (appCounts?.counts?.contacted ?? 0);
  const pendingPaymentBadge = pagedCustomers?.items?.length || 0;

  const buildScopedPath = (targetPath: string, isGlobal = false) => {
    if (isGlobal || selectedSiteId === 'all') return targetPath;
    return `${targetPath}?siteId=${encodeURIComponent(selectedSiteId)}`;
  };

  const navGroups: NavSectionGroup[] = useMemo(() => {
    const overviewTabs: SubTabItem[] = isTenantAgent
      ? []
      : [
          { path: '/', label: '运营总览' },
          {
            path: '/analytics',
            label: '质检分析',
            badge: (counts?.knowledgeGaps ?? 0) > 0 ? counts!.knowledgeGaps : undefined,
            badgeWarn: (counts?.knowledgeGaps ?? 0) > 0,
          },
        ];
    const groups: NavSectionGroup[] = [
      {
        key: 'overview',
        title: '总览看板',
        defaultPath: '/',
        matchPaths: isTenantAgent ? ['/'] : ['/', '/analytics'],
        tabs: overviewTabs,
      },
      {
        key: 'inbox',
        title: '会话协同',
        defaultPath: '/inbox',
        matchPaths: ['/inbox'],
        tabs: [],
      },
      {
        key: 'leads',
        title: '线索管理',
        defaultPath: '/leads',
        matchPaths: ['/leads'],
        tabs: [],
      },
    ];
    if (!isTenantAgent) {
      groups.push({
        key: 'sites',
        title: '站点接入',
        defaultPath: '/sites',
        matchPaths: ['/sites', '/sandbox'],
        tabs: [
          { path: '/sites', label: '站点配置', badge: counts?.totalSites },
          { path: '/sandbox', label: '嵌入沙盒' },
        ],
      });
      groups.push({
        key: 'knowledge',
        title: '知识中心',
        defaultPath: '/knowledge',
        matchPaths: ['/knowledge', '/faqs', '/keywords'],
        tabs: [
          { path: '/knowledge', label: '知识管理', badge: counts?.totalKnowledgeSources },
          ...(!hideFaqMenu || pathname === '/faqs'
            ? [
                {
                  path: '/faqs',
                  label: 'FAQ 中心',
                  badge: !faqModuleEnabled
                    ? '已停用'
                    : (counts?.pendingFaqReviews ?? 0) > 0
                      ? counts!.pendingFaqReviews
                      : counts?.totalFaqs,
                  badgeWarn: faqModuleEnabled && (counts?.pendingFaqReviews ?? 0) > 0,
                },
              ]
            : []),
          { path: '/keywords', label: '关键词库', badge: counts?.totalKeywords },
        ],
      });
      if (isPlatformTenant) {
        const aiTabs: SubTabItem[] = [
          ...(isOps ? [{ path: '/ai-providers', label: '模型配置', badge: counts ? counts.aiProviders ?? 0 : undefined }] : []),
          {
            path: '/prompts',
            label: '提示词管理',
            badge:
              (counts?.pendingPromptProposals ?? 0) > 0
                ? counts!.pendingPromptProposals
                : counts?.totalPrompts,
            badgeWarn: (counts?.pendingPromptProposals ?? 0) > 0,
          },
          { path: '/ai', label: '流程护栏', badge: counts?.activeProcedures },
        ];
        groups.push({
          key: 'ai',
          title: '智能配置',
          defaultPath: aiTabs[0]?.path || '/prompts',
          matchPaths: ['/ai-providers', '/prompts', '/ai'],
          tabs: aiTabs,
        });
        groups.push({
          key: 'system',
          title: '系统运维',
          defaultPath: '/users',
          matchPaths: ['/users'],
          isGlobal: true,
          tabs: [
            {
              path: '/users',
              label: '用户管理',
              badge: (counts?.totalUsers ?? 0) > 0 ? counts!.totalUsers : undefined,
            },
          ],
          extraLink: { label: '接口文档', href: '/api/docs' },
        });
        if (isOps) {
          groups.push({
            key: 'customer-ops',
            title: '客户运营',
            defaultPath: '/customers',
            matchPaths: ['/customers', '/applications', '/platform-settings'],
            isGlobal: true,
            tabs: [
              {
                path: '/customers',
                label: '客户列表',
                badge: pendingPaymentBadge > 0 ? pendingPaymentBadge : undefined,
                badgeWarn: pendingPaymentBadge > 0,
              },
              {
                path: '/applications',
                label: '开通申请',
                badge: pendingAppBadge > 0 ? pendingAppBadge : undefined,
                badgeWarn: pendingAppBadge > 0,
              },
              { path: '/platform-settings', label: '平台设置' },
            ],
          });
        }
      } else {
        groups.push({
          key: 'ai',
          title: '智能配置',
          defaultPath: '/prompts',
          matchPaths: ['/prompts', '/ai'],
          tabs: [
            {
              path: '/prompts',
              label: '提示词管理',
              badge:
                (counts?.pendingPromptProposals ?? 0) > 0
                  ? counts!.pendingPromptProposals
                  : counts?.totalPrompts,
              badgeWarn: (counts?.pendingPromptProposals ?? 0) > 0,
            },
            { path: '/ai', label: '流程护栏', badge: counts?.activeProcedures },
          ],
        });
        if (isTenantOwner) {
          groups.push({
            key: 'billing',
            title: '用量与续费',
            defaultPath: '/billing',
            matchPaths: ['/billing'],
            tabs: [],
          });
          groups.push({
            key: 'team',
            title: '团队成员',
            defaultPath: '/team',
            matchPaths: ['/team'],
            tabs: [],
          });
        }
      }
    }
    return groups;
  }, [
    counts,
    hideFaqMenu,
    faqModuleEnabled,
    isOps,
    isPlatformTenant,
    isTenantAgent,
    isTenantOwner,
    pathname,
    pendingAppBadge,
    pendingPaymentBadge,
  ]);

  if (actor && actor.mustChangePassword) {
    return <ForcedPasswordChange actor={actor} />;
  }

  const activeGroup = navGroups.find((g) => g.matchPaths.includes(pathname));
  const toolbarTitle = activeGroup?.title || '客服系统';
  const showSubNav = Boolean(activeGroup && activeGroup.tabs.length > 1);

  const handleLogout = async () => {
    try {
      await apiFetch('/api/v1/auth/logout', { method: 'POST', body: '{}' });
    } catch {
      // ignore
    }
    setStoredToken(null);
    navigate('/login', { replace: true });
  };

  const billingStatus = actor?.billingStatus || 'ok';
  const billingWarning = actor?.billingWarning || 'none';
  const showBanner = isCustomer && (billingStatus !== 'ok' || billingWarning === 'soon');
  const bannerText =
    billingStatus === 'suspended'
      ? 'AI 客服已被平台暂停，访客仍可留言留电。'
      : billingStatus === 'quota_exhausted'
        ? 'AI 客服已暂停：本期对话次数已用完，访客仍可留言留电。'
        : billingStatus === 'expired'
          ? 'AI 客服已暂停：服务已到期，访客仍可留言留电。'
          : '用量即将用尽或服务即将到期，请及时续费。';
  const showOnboarding =
    isTenantOwner &&
    Boolean(counts) &&
    (sites.length === 0 ||
      (counts?.totalKnowledgeSources ?? 0) === 0 ||
      sites.some((s) => !s.allowedDomains || s.allowedDomains.length === 0));

  const brandName = isCustomer ? platformProfile?.serviceName || '智能客服' : '客服系统';

  return (
    <div className={`shell ${mobileNavOpen ? 'nav-open' : ''}`}>
      {mobileNavOpen && (
        <div className="sidebar-backdrop" aria-hidden="true" onClick={() => setMobileNavOpen(false)} />
      )}
      <aside className={`sidebar ${mobileNavOpen ? 'is-open' : ''}`}>
        <div className="brand-header">
          <div className="brand-icon">
            <Building2 size={18} />
          </div>
          <div className="brand-title">
            <strong>{brandName}</strong>
            <small>{isCustomer ? '客户后台' : 'AIChat'}</small>
          </div>
          <button
            type="button"
            className="sidebar-close-btn"
            aria-label="关闭导航菜单"
            onClick={() => setMobileNavOpen(false)}
          >
            <X size={16} />
          </button>
        </div>

        <div className="site-switcher-wrap" title="切换全局站点视角">
          <span
            className="site-switcher-dot"
            style={{ background: selectedSite ? selectedSite.themeColor : '#64748B' }}
          />
          <select
            className="site-switcher-select"
            aria-label="切换全局站点视角"
            value={selectedSiteId}
            onChange={(e) => setSelectedSiteId(e.target.value)}
          >
            {!isTenantOwner && !isTenantAgent && <option value="all">全部站点（{sites.length}）</option>}
            {sites.length !== 1 && isCustomer && <option value="all">全部站点（{sites.length}）</option>}
            {sites.map((s) => (
              <option key={s.id} value={s.id}>
                {s.shortName || s.name}
                {s.isDemo ? ' [示例]' : ''}
              </option>
            ))}
          </select>
        </div>

        <nav className="nav-wrap">
          <div className="nav-group">{isCustomer ? '我的客服' : '运营协同'}</div>
          {navGroups
            .filter((g) => g.key !== 'system' && g.key !== 'customer-ops')
            .map((g) => {
              const info = g.tabs.find((t) => t.path === g.defaultPath) || g.tabs[0];
              const badge = info?.badge;
              return (
                <NavLink
                  key={g.key}
                  to={buildScopedPath(g.defaultPath)}
                  className={() => `nav-link ${activeGroup?.key === g.key ? 'active' : ''}`}
                >
                  {g.key === 'overview' && <LayoutDashboard size={16} />}
                  {g.key === 'inbox' && <MessageSquare size={16} />}
                  {g.key === 'leads' && <UserPlus size={16} />}
                  {g.key === 'sites' && <Globe size={16} />}
                  {g.key === 'knowledge' && <BookOpen size={16} />}
                  {g.key === 'ai' && <Sparkles size={16} />}
                  {g.key === 'billing' && <Wallet size={16} />}
                  {g.key === 'team' && <Users size={16} />}
                  <span>{g.title}</span>
                  {badge !== undefined && (
                    <span className={`nav-badge num ${info?.badgeWarn ? 'warn' : ''}`}>{badge}</span>
                  )}
                </NavLink>
              );
            })}

          {isPlatformTenant && (
            <>
              <div className="nav-group">系统管理</div>
              {navGroups
                .filter((g) => g.key === 'system' || g.key === 'customer-ops')
                .map((g) => {
                  const first = g.tabs[0];
                  return (
                    <NavLink
                      key={g.key}
                      to={g.defaultPath}
                      className={() => `nav-link ${activeGroup?.key === g.key ? 'active' : ''}`}
                    >
                      {g.key === 'system' ? <Settings size={16} /> : <Building2 size={16} />}
                      <span>{g.title}</span>
                      {first?.badge !== undefined && (
                        <span className={`nav-badge num ${first.badgeWarn ? 'warn' : ''}`}>{first.badge}</span>
                      )}
                    </NavLink>
                  );
                })}
            </>
          )}
        </nav>

        <div className="sidebar-footer">
          <div className="health-strip" title="PostgreSQL / Redis / 本地存储 / AI Engine 实时连通状态">
            <span>
              <i className={`dot ${allHealthy ? 'dot-green' : 'dot-amber'}`} />
              {allHealthy ? '全栈服务在线' : '检测服务中'}
            </span>
            <span className="num" style={{ color: 'var(--color-faint)' }}>
              {health?.dependencies?.aiEngineMode?.includes('llm') ? 'LLM' : 'RAG'}
            </span>
          </div>
          <div className="account-row" style={{ justifyContent: 'space-between' }}>
            <button
              type="button"
              onClick={() => navigate(isCustomer ? '/billing' : '/users')}
              title="前往账号与个人设置"
              style={{
                display: 'flex',
                alignItems: 'center',
                gap: 8,
                border: 'none',
                background: 'transparent',
                padding: 0,
                cursor: 'pointer',
                textAlign: 'left',
              }}
            >
              <div className="avatar">{actorName.slice(0, 2)}</div>
              <div style={{ lineHeight: 1.25 }}>
                <div style={{ fontWeight: 600, fontSize: 12.5, color: 'var(--color-ink)' }}>{actorName}</div>
                <div style={{ fontSize: 11, color: 'var(--status-green)' }}>在线</div>
              </div>
            </button>
            <button type="button" className="btn btn-sm" title="退出登录" onClick={handleLogout} style={{ padding: '4px 6px' }}>
              <LogOut size={13} />
            </button>
          </div>
        </div>
      </aside>

      <div className="workspace">
        {showBanner && (
          <div
            style={{
              display: 'flex',
              alignItems: 'center',
              justifyContent: 'space-between',
              gap: 12,
              padding: '8px 16px',
              fontSize: 13,
              background: billingStatus !== 'ok' ? '#FEE2E2' : '#FEF3C7',
              color: billingStatus !== 'ok' ? '#991B1B' : '#92400E',
            }}
          >
            <span>{bannerText}</span>
            <button type="button" className="btn btn-sm btn-primary" onClick={() => navigate('/billing')}>
              去续费
            </button>
          </div>
        )}
        <header className={`toolbar ${showSubNav ? 'has-subnav' : ''}`}>
          <div className="toolbar-head-row">
            <div className="toolbar-left">
              <button
                type="button"
                className="mobile-menu-btn"
                aria-label="打开导航菜单"
                aria-expanded={mobileNavOpen}
                onClick={() => setMobileNavOpen(true)}
              >
                <Menu size={18} />
              </button>
              <h1>{toolbarTitle}</h1>
              {isGlobalPlatformPage ? (
                <span className="site-context-pill global">平台全局运维</span>
              ) : selectedSite ? (
                <span className="site-context-pill">
                  <i className="dot" style={{ background: selectedSite.themeColor, marginRight: 0 }} />
                  <span className="site-context-name">{selectedSite.name}</span>
                  {selectedSite.isDemo && <em className="demo-mini-tag">示例</em>}
                  {sites.length > 1 && (
                    <button
                      type="button"
                      className="site-context-clear"
                      title="切回全部站点视角"
                      onClick={() => setSelectedSiteId('all')}
                    >
                      <X size={12} />
                    </button>
                  )}
                </span>
              ) : null}
            </div>
            {showSubNav && activeGroup?.extraLink && (
              <a
                className="subnav-extra-link mobile-only-extra"
                href={activeGroup.extraLink.href}
                target="_blank"
                rel="noreferrer"
              >
                <ExternalLink size={13} />
                <span>{activeGroup.extraLink.label}</span>
              </a>
            )}
          </div>
          {showSubNav && activeGroup ? (
            <div className="toolbar-subnav-zone">
              <nav className="subnav-tabs" aria-label={`${activeGroup.title}二级导航`}>
                {activeGroup.tabs.map((t) => {
                  const isTabActive = pathname === t.path;
                  return (
                    <NavLink
                      key={t.path}
                      to={buildScopedPath(t.path, activeGroup.isGlobal)}
                      className={() => `subnav-tab ${isTabActive ? 'active' : ''}`}
                    >
                      <span>{t.label}</span>
                      {t.badge !== undefined && (
                        <span className={`subnav-badge num ${t.badgeWarn ? 'warn' : ''}`}>{t.badge}</span>
                      )}
                    </NavLink>
                  );
                })}
              </nav>
              {activeGroup.extraLink && (
                <a className="subnav-extra-link desktop-only-extra" href={activeGroup.extraLink.href} target="_blank" rel="noreferrer">
                  <ExternalLink size={13} />
                  <span>{activeGroup.extraLink.label}</span>
                </a>
              )}
            </div>
          ) : (
            toolbarActions && <div className="toolbar-actions">{toolbarActions}</div>
          )}
        </header>
        {showSubNav && toolbarActions && (
          <div className="subtoolbar">
            <div className="toolbar-actions">{toolbarActions}</div>
          </div>
        )}
        <main className={`main-scroll ${fullHeight ? 'is-full' : ''}`}>
          <div className={`main-container ${fullHeight ? 'full' : ''}`}>
            {showOnboarding && (
              <div
                className="panel"
                style={{ padding: 14, marginBottom: 14, borderLeft: '4px solid #2563EB', display: 'flex', gap: 12, flexWrap: 'wrap', alignItems: 'center' }}
              >
                <div style={{ flex: 1, minWidth: 260 }}>
                  <div style={{ fontWeight: 700, marginBottom: 4 }}>三步上线：让 AI 客服在你的官网接待访客</div>
                  <div style={{ fontSize: 13, color: 'var(--color-faint)', lineHeight: 1.7 }}>
                    ① 在「站点接入」填写网站域名白名单 → ② 上传知识库或编写 FAQ → ③ 复制脚本代码嵌入网站。
                  </div>
                </div>
                <button type="button" className="btn btn-sm btn-primary" onClick={() => navigate('/sites')}>
                  前往站点接入
                </button>
                <button type="button" className="btn btn-sm" onClick={() => navigate('/knowledge')}>
                  上传知识库
                </button>
              </div>
            )}
            {children}
          </div>
        </main>
      </div>
    </div>
  );
}
