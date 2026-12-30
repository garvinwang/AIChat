import { defineConfig } from 'vite';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const root = path.dirname(fileURLToPath(import.meta.url));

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
    proxy: {
      '/api': 'http://127.0.0.1:3100',
      '/widget': 'http://127.0.0.1:3100',
    },
  },
});
