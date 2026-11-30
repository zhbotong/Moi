import { HashRouter, Route, Routes } from 'react-router-dom';
import { AuthProvider, useAuth } from './lib/auth';
import { ErrorBoundary } from './ui/ErrorBoundary';
import AdminLayout from './layout/AdminLayout';
import Accounts from './pages/Accounts';
import Agent from './pages/Agent';
import Bots from './pages/Bots';
import Dashboard from './pages/Dashboard';
import Login, { AuthWaiting } from './pages/Login';
import Markets from './pages/Markets';
import NotFound from './pages/NotFound';
import Risk from './pages/Risk';
import Strategies from './pages/Strategies';

/** HashRouter：静态托管免服务端回退。菜单里的每个页面（总览、Bot 管理、策略管理、全局风控、市场目录、账户管理）都接真实后端；其它地址一律「页面未找到」 */
export default function App() {
  return (
    <ErrorBoundary scope="app">
      <AuthProvider>
        <AuthGate />
      </AuthProvider>
    </ErrorBoundary>
  );
}

/** 没登录就只显示登录页；会话过期（任何接口回 401）也会回到这里，登录后停在原来的页面 */
function AuthGate() {
  const { phase, retry } = useAuth();
  if (phase === 'loading' || phase === 'down') return <AuthWaiting down={phase === 'down'} onRetry={retry} />;
  if (phase === 'out') return <Login />;
  return <Routing />;
}

function Routing() {
  return (
    <HashRouter>
      <Routes>
        <Route element={<AdminLayout />}>
          <Route index element={<Dashboard />} />
          <Route path="/accounts" element={<Accounts />} />
          <Route path="/markets" element={<Markets />} />
          <Route path="/strategies" element={<Strategies />} />
          <Route path="/bots" element={<Bots />} />
          <Route path="/risk" element={<Risk />} />
          <Route path="/agent" element={<Agent />} />
          <Route path="*" element={<NotFound />} />
        </Route>
      </Routes>
    </HashRouter>
  );
}
