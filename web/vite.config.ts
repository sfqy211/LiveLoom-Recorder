import react from '@vitejs/plugin-react';
import { defineConfig } from 'vite';

// 产物输出到 web/dist：Rust 侧用 rust-embed 把整个目录编进二进制，不要改 outDir。
export default defineConfig({
  plugins: [react()],
  build: {
    outDir: 'dist',
    emptyOutDir: true,
    sourcemap: false,
    target: 'es2022',
    assetsInlineLimit: 4096,
  },
  server: {
    port: 5173,
    // 开发时把 /api 转发给本地 `liveloom-recorder serve`（默认端口 19610）。
    proxy: {
      '/api': {
        target: 'http://127.0.0.1:19610',
        changeOrigin: false,
      },
    },
  },
});
