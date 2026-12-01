import { defineConfig } from 'vitest/config';

export default defineConfig({
  define: { __DEVSANDBOX_VERSION__: JSON.stringify('0.0.0-test') },
});
