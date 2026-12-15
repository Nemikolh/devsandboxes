/// <reference types="vitest/config" />
// `pnpm dev`: the page with hot reload, on localhost only, `/api` (the terminal WebSocket
// included) proxied to a running `devsandbox serve-web` (`DEVSANDBOX_WEB_URL`, default
// http://127.0.0.1:7690). serve-web refuses writes and terminal upgrades whose `Origin` isn't
// `http://<Host>`, so the proxy rewrites `Origin` to the target's along with `Host`, but only
// for this page's own: any other localhost page is the same site, so it carries the device
// cookie, and its `Origin` passes through for serve-web to refuse.
import type { IncomingMessage } from 'node:http';
import { defineConfig } from 'vite';

const target = process.env.DEVSANDBOX_WEB_URL ?? 'http://127.0.0.1:7690';
const origin = new URL(target).origin;

function ownOrigin(proxyReq: { setHeader(name: string, value: string): void }, req: IncomingMessage) {
  if (req.headers.origin !== undefined && req.headers.origin === `http://${req.headers.host}`) {
    proxyReq.setHeader('origin', origin);
  }
}

export default defineConfig({
  build: { outDir: 'dist', emptyOutDir: true },
  server: {
    proxy: {
      '/api': {
        target,
        ws: true,
        changeOrigin: true,
        configure: (proxy) => {
          proxy.on('proxyReq', ownOrigin);
          proxy.on('proxyReqWs', ownOrigin);
        },
      },
    },
  },
  test: { include: ['shared/**/*.test.ts', 'src/**/*.test.ts'] },
});
