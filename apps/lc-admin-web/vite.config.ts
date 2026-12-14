import { defineConfig } from 'vitest/config';
import preact from '@preact/preset-vite';

// The console is served by lc-server under /admin/, so every generated asset
// URL must carry that prefix. The API paths in src/api/client.ts are absolute
// (/admin/api/…) for the same reason.
export default defineConfig({
  base: '/admin/',
  plugins: [preact()],
  build: {
    outDir: 'dist',
    emptyOutDir: true,
    sourcemap: false,
  },
  test: {
    environment: 'jsdom',
    setupFiles: ['./src/test-setup.ts'],
    include: ['src/**/*.test.{ts,tsx}'],
    css: false,
    restoreMocks: true,
    // The Windows sandbox used by the agent cannot spawn the default forks
    // pool; worker threads run in-process and behave the same for this suite.
    pool: 'threads',
    maxWorkers: 1,
    minWorkers: 1,
    // `npm run test:coverage` (CI: job `admin-web` of rust.yml). Every source
    // file counts, loaded by a test or not, so an untested module shows at 0 %.
    coverage: {
      provider: 'v8',
      include: ['src/**/*.{ts,tsx}'],
      exclude: ['src/**/*.test.{ts,tsx}', 'src/test-setup.ts', 'src/**/*.d.ts'],
      reporter: ['text-summary', 'lcov', 'html'],
      reportsDirectory: 'coverage',
    },
  },
});
