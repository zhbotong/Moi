import { defineConfig } from 'vite';
import react from '@vitejs/plugin-react';

// 后端 moid 默认监听 127.0.0.1:8787（server/config/moi.toml）。开发 / 预览时把 /api 代理过去，页面和接口保持同源。
const api = { '/api': { target: 'http://127.0.0.1:8787', changeOrigin: false } };

export default defineConfig({
  plugins: [react()],
  server: { host: '127.0.0.1', port: 5173, strictPort: true, proxy: api },
  preview: { host: '127.0.0.1', port: 4173, proxy: api },
});
