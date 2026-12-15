import { defineConfig } from 'vitest/config';

export default defineConfig({
  test: {
    environment: 'node',
    include: ['src/**/*.test.ts'],
    // `npm run test:coverage` (CI: job `build` of extension.yml). Every source
    // file counts, loaded by a test or not, so an untested module shows at 0 %.
    coverage: {
      provider: 'v8',
      include: ['src/**/*.ts'],
      exclude: ['src/**/*.test.ts', 'src/**/*.d.ts'],
      reporter: ['text-summary', 'lcov', 'html'],
      reportsDirectory: 'coverage'
    }
  }
});
