import { defineConfig, devices } from '@playwright/test';
const page = `http://localhost:${process.env['E2E_PAGE_PORT'] ?? '5391'}`;
export default defineConfig({
  testDir: 'tests', workers: 1, retries: 0, forbidOnly: !!process.env['CI'],
  timeout: 180_000, expect: { timeout: 20_000 }, reporter: [['list'], ['json', { outputFile: 'report/results.json' }]],
  use: { baseURL: page, trace: 'retain-on-failure', screenshot: 'only-on-failure' },
  projects: [
    { name: 'api', testMatch: /api\/.*\.spec\.ts/ },
    { name: 'browser', testMatch: /browser\/.*\.spec\.ts/, use: { ...devices['Desktop Chrome'] } },
    { name: 'firefox', testMatch: /browser\/.*\.spec\.ts/, dependencies: ['browser'], use: { ...devices['Desktop Firefox'] } },
  ],
  webServer: [{
    command: 'bash stack.sh', url: page, reuseExistingServer: false, timeout: 300_000,
    stdout: 'pipe', stderr: 'pipe', gracefulShutdown: { signal: 'SIGTERM', timeout: 15_000 },
  }, {
    command: 'bash console-stack.sh',
    url: `http://localhost:${process.env['E2E_REAL_CONSOLE_PORT'] ?? '5392'}/health/ready`,
    reuseExistingServer: false, timeout: 180_000, stdout: 'pipe', stderr: 'pipe',
    gracefulShutdown: { signal: 'SIGTERM', timeout: 15_000 },
  }],
});
