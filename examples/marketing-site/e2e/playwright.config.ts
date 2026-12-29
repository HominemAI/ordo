import { fileURLToPath } from 'node:url';
import { defineConfig, devices } from '@playwright/test';
// Playwright 1.64 or later: docs/howto-e2e.md, "The Playwright version".
/**
 * One run is one browser on a stack of its own: the deployment's passkey owner
 * is enrolled by that browser (bootstrap-owner.mjs), and the real console takes
 * its first owner once. `npm test` runs Chromium, then Firefox.
 */
const firefox = process.env['E2E_BROWSER'] === 'firefox';
if (firefox) process.env['E2E_STATE'] ??= fileURLToPath(new URL('.stack-firefox', import.meta.url));
const browser = firefox ? 'firefox' : 'chromium';
const page = `http://localhost:${process.env['E2E_PAGE_PORT'] ?? '5391'}`;
const gracefulShutdown = { signal: 'SIGTERM' as const, timeout: 15_000 };
export default defineConfig({
  testDir: 'tests', workers: 1, retries: 0, forbidOnly: !!process.env['CI'],
  timeout: 180_000, expect: { timeout: 20_000 }, reporter: [['list'], ['json', { outputFile: `report/results-${browser}.json` }]],
  outputDir: `test-results/${browser}`,
  use: { baseURL: page, trace: 'retain-on-failure', screenshot: 'only-on-failure' },
  projects: firefox
    ? [{ name: 'firefox', testMatch: /browser\/.*\.spec\.ts/, use: { ...devices['Desktop Firefox'] } }]
    : [
        { name: 'api', testMatch: /api\/.*\.spec\.ts/ },
        { name: 'browser', testMatch: /browser\/.*\.spec\.ts/, use: { ...devices['Desktop Chrome'] } },
      ],
  webServer: [
    { command: 'bash stack.sh', url: page, reuseExistingServer: false, timeout: 300_000, stdout: 'pipe', stderr: 'pipe', gracefulShutdown },
    {
      command: 'bash console-stack.sh', url: `http://localhost:${process.env['E2E_REAL_CONSOLE_PORT'] ?? '5392'}/health/ready`,
      reuseExistingServer: false, timeout: 180_000, stdout: 'pipe', stderr: 'pipe', gracefulShutdown,
    },
  ],
});
