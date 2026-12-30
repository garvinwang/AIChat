import { defineConfig } from 'vite';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const root = path.dirname(fileURLToPath(import.meta.url));
const proxyTarget = process.env.SITE_API_PROXY_TARGET || 'http://127.0.0.1:8788';

export default defineConfig({
  root,
  base: '/',
  build: {
    outDir: 'dist',
    emptyOutDir: true,
    assetsDir: 'site-assets',
  },
  server: {
    port: 5179,
    allowedHosts: ["ics.mychat.online"],
    proxy: {
      '/api': { target: proxyTarget, changeOrigin: false },
      '/widget': { target: proxyTarget, changeOrigin: false },
    },
  },
});
