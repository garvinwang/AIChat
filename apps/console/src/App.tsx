import React from 'react';
import { Navigate, Route, Routes, useLocation } from 'react-router-dom';
import { useQuery } from '@tanstack/react-query';
import { ActorInfo, apiFetch } from './lib/api';
import { SiteProvider } from './context/SiteContext';
import { OverviewPage } from './pages/OverviewPage';
import { InboxPage } from './pages/InboxPage';
import { LeadsPage } from './pages/LeadsPage';
import { AnalyticsPage } from './pages/AnalyticsPage';
import { SitesPage } from './pages/SitesPage';
import { SandboxPage } from './pages/SandboxPage';
import { AiProvidersPage } from './pages/AiProvidersPage';
import { PromptsPage } from './pages/PromptsPage';
import { AiOpsPage } from './pages/AiOpsPage';
import { KnowledgePage } from './pages/KnowledgePage';
import { FaqsPage } from './pages/FaqsPage';
import { KeywordsPage } from './pages/KeywordsPage';
import { UsersPage } from './pages/UsersPage';
import { LoginPage } from './pages/LoginPage';
import { ApplyPage } from './pages/ApplyPage';
import { CustomersPage } from './pages/CustomersPage';
import { CustomerDetailPage } from './pages/CustomerDetailPage';
import { ApplicationsPage } from './pages/ApplicationsPage';
import { PlatformSettingsPage } from './pages/PlatformSettingsPage';
import { BillingPage } from './pages/BillingPage';
import { TeamPage } from './pages/TeamPage';

function RequireRole({
  allow,
  children,
}: {
  allow: 'platform' | 'platform_ops' | 'tenant_owner' | 'customer';
  children: React.ReactNode;
}) {
  const location = useLocation();
  const { data, isLoading } = useQuery({
    queryKey: ['auth-me'],
    queryFn: () => apiFetch<{ actor: ActorInfo | null }>('/api/v1/auth/me'),
    staleTime: 10_000,
  });
  if (isLoading) return null;
  const actor = data?.actor;
  if (!actor) return <Navigate to={`/login?next=${encodeURIComponent(location.pathname)}`} replace />;
  const isPlatformTenant = actor.tenant?.kind === 'platform';
  const isOps = isPlatformTenant && (actor.role === 'super_admin' || actor.role === 'ops');
  const ok =
    allow === 'platform'
      ? isPlatformTenant
      : allow === 'platform_ops'
        ? isOps
        : allow === 'tenant_owner'
          ? !isPlatformTenant && actor.role === 'tenant_owner'
          : !isPlatformTenant;
  if (!ok) return <Navigate to="/" replace />;
  return <>{children}</>;
}

export function App() {
  return (
    <SiteProvider>
      <Routes>
        <Route path="/login" element={<LoginPage />} />
        <Route path="/apply" element={<ApplyPage />} />
        <Route path="/" element={<OverviewPage />} />
        <Route path="/inbox" element={<InboxPage />} />
        <Route path="/leads" element={<LeadsPage />} />
        <Route path="/analytics" element={<AnalyticsPage />} />
        <Route path="/sites" element={<SitesPage />} />
        <Route path="/sandbox" element={<SandboxPage />} />
        <Route path="/ai-providers" element={<AiProvidersPage />} />
        <Route path="/prompts" element={<PromptsPage />} />
        <Route path="/ai" element={<AiOpsPage />} />
        <Route path="/knowledge" element={<KnowledgePage />} />
        <Route path="/faqs" element={<FaqsPage />} />
        <Route path="/keywords" element={<KeywordsPage />} />
        <Route path="/users" element={<UsersPage />} />
        <Route path="/customers" element={<RequireRole allow="platform_ops"><CustomersPage /></RequireRole>} />
        <Route path="/customers/:tenantId" element={<RequireRole allow="platform_ops"><CustomerDetailPage /></RequireRole>} />
        <Route path="/applications" element={<RequireRole allow="platform_ops"><ApplicationsPage /></RequireRole>} />
        <Route path="/platform-settings" element={<RequireRole allow="platform_ops"><PlatformSettingsPage /></RequireRole>} />
        <Route path="/billing" element={<RequireRole allow="tenant_owner"><BillingPage /></RequireRole>} />
        <Route path="/team" element={<RequireRole allow="tenant_owner"><TeamPage /></RequireRole>} />
        <Route path="*" element={<Navigate to="/" replace />} />
      </Routes>
    </SiteProvider>
  );
}
