import { lazy, Suspense, type ReactNode } from 'react';
import { createBrowserRouter, Navigate, RouterProvider } from 'react-router-dom';
import { Shell } from '@/components/shell/Shell';
import { PageLoadFailed, PageNotFound, Skeleton } from '@/components/ui/primitives';
import { reloadOnChunkFailure } from '@/lib/chunks';
import { DashboardPage } from '@/pages/DashboardPage';
import { GuardrailsPage } from '@/pages/GuardrailsPage';
import { KeysPage } from '@/pages/KeysPage';
import { MeterPage } from '@/pages/MeterPage';
import { QuotaPage } from '@/pages/QuotaPage';
import { RequestsPage } from '@/pages/RequestsPage';
import { RoutingLogPage } from '@/pages/RoutingLogPage';
import { SessionsPage } from '@/pages/SessionsPage';
import { SettingsPage } from '@/pages/SettingsPage';
import { SessionProvider } from './session';
import { AppSettingsProvider } from './settings';

// The three pages that draw Recharts charts load as their own chunks, keeping the chart library out of the entry.
const AccountsPage = lazy(reloadOnChunkFailure(() => import('@/pages/AccountsPage').then((m) => ({ default: m.AccountsPage }))));
const AnalyticsPage = lazy(reloadOnChunkFailure(() => import('@/pages/AnalyticsPage').then((m) => ({ default: m.AnalyticsPage }))));
const PoolsPage = lazy(reloadOnChunkFailure(() => import('@/pages/PoolsPage').then((m) => ({ default: m.PoolsPage }))));
const PageFallback = () => (<div className="stack"><Skeleton height={36} /><Skeleton height={120} /><Skeleton height={120} /></div>);
const lazily = (page: ReactNode) => <Suspense fallback={<PageFallback />}>{page}</Suspense>;

export const routes = [
  {
    path: '/',
    element: <Shell />,
    children: [
      {
        // A layout with no path: its element catches a render error of each page, a chunk that fails again after the
        // reload among them, and draws it in the shell's outlet. On the shell's own route it would replace the shell.
        errorElement: <PageLoadFailed />,
        children: [
          { index: true, element: <DashboardPage /> },
          { path: 'accounts', element: lazily(<AccountsPage />) },
          { path: 'accounts/:accountId', element: lazily(<AccountsPage />) },
          { path: 'analytics', element: lazily(<AnalyticsPage />) },
          { path: 'guardrails', element: <GuardrailsPage /> },
          // Bookmarks and links out there still point at the old path.
          { path: 'keepalive', element: <Navigate to="/sessions" replace /> },
          { path: 'models', element: <Navigate to="/keys" replace /> },
          { path: 'keys', element: <KeysPage /> },
          { path: 'pools', element: lazily(<PoolsPage />) },
          { path: 'quota', element: <QuotaPage /> },
          { path: 'requests', element: <RequestsPage /> },
          { path: 'requests/:requestId', element: <RequestsPage /> },
          { path: 'routing-log', element: <RoutingLogPage /> },
          { path: 'meter', element: <MeterPage /> },
          { path: 'sessions', element: <SessionsPage /> },
          { path: 'settings', element: <SettingsPage /> },
          { path: '*', element: <PageNotFound /> },
        ],
      },
    ],
  },
];

const router = createBrowserRouter(routes);

export function App() {
  return (
    <SessionProvider>
      <AppSettingsProvider>
        <RouterProvider router={router} />
      </AppSettingsProvider>
    </SessionProvider>
  );
}
