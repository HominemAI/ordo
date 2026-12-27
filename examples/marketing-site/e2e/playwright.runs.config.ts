import { defineConfig } from '@playwright/test';
/**
 * The routine-run tests alone, as a push to `bleeding` runs them. Each test
 * boots its own 2-replica stack, so there is no shared one here, and no
 * browser. The full suite runs the same file in its `api` project.
 */
export default defineConfig({
  testDir: 'tests/api', testMatch: /routine-runs\.spec\.ts/,
  workers: 1, retries: 0, forbidOnly: !!process.env['CI'],
  timeout: 300_000, expect: { timeout: 20_000 },
  reporter: [['list'], ['json', { outputFile: 'report/results-runs.json' }]],
  outputDir: 'test-results/runs',
  projects: [{ name: 'api' }],
});
