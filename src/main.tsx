import { StrictMode } from 'react';
import { createRoot } from 'react-dom/client';
import App from './App';
import './styles/tokens.css';
import './styles/base.css';
import './styles/ui.css';
import './styles/layout.css';
import './styles/dashboard.css';
import './styles/shared.css';
import './styles/accounts.css';
import './styles/markets.css';
import './styles/strategies.css';
import './styles/bots.css';
import './styles/risk.css';
import './styles/agent.css';
import './styles/login.css';

createRoot(document.getElementById('root')!).render(
  <StrictMode>
    <App />
  </StrictMode>,
);

/**
 * 网页字体（Inter / Geist Mono）在界面渲染**之后**再加载，不阻塞首屏：连不上 Google 字体（网络不通、被墙）时页面照常用系统字体显示，
 * 加载成功后 `display=swap` 再换上。以前这是 index.html 里的一个阻塞样式表，字体服务器慢的时候整页空白到超时。
 */
function loadWebFonts() {
  const link = document.createElement('link');
  link.rel = 'stylesheet';
  link.href = 'https://fonts.googleapis.com/css2?family=Geist+Mono:wght@400;500;600&family=Inter:wght@400;450;500;600&display=swap';
  document.head.appendChild(link);
}
if (document.readyState === 'complete') loadWebFonts();
else window.addEventListener('load', loadWebFonts, { once: true });
