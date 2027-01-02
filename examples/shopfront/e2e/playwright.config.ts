import { defineConfig, devices } from '@playwright/test';
// Playwright 1.64 or later: docs/howto-e2e.md, "The Playwright version".
const shop = `http://localhost:${process.env['E2E_SHOP_PORT'] ?? '5401'}`;
export default defineConfig({
  testDir: 'tests', workers: 1, retries: 0, forbidOnly: !!process.env['CI'],
  timeout: 180_000, expect: { timeout: 20_000 }, reporter: [['list']],
  use: { baseURL: shop, trace: 'retain-on-failure', screenshot: 'only-on-failure' },
  projects: [
    { name: 'browser', testMatch: /browser\/.*\.spec\.ts/, use: { ...devices['Desktop Chrome'] } },
    { name: 'firefox', testMatch: /browser\/.*\.spec\.ts/, use: { ...devices['Desktop Firefox'] } },
    // Last: it applies another version of the shop.
    { name: 'api', testMatch: /api\/.*\.spec\.ts/, use: { ...devices['Desktop Chrome'] } },
  ],
  webServer: {
    command: 'bash stack.sh', url: shop, reuseExistingServer: false, timeout: 300_000,
    stdout: 'pipe', stderr: 'pipe', gracefulShutdown: { signal: 'SIGTERM', timeout: 15_000 },
  },
});
