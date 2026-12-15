/// <reference types="vitest/config" />
import { defineConfig } from 'vite';

export default defineConfig({
  build: { outDir: 'dist', emptyOutDir: true },
  test: { include: ['server/**/*.test.ts', 'shared/**/*.test.ts', 'src/**/*.test.ts'] },
});
