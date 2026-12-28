import { defineConfig, devices } from '@playwright/test';

// People sign in at the real identity service. The throwaway stack (stack.sh) is Playwright's web
// server. Locally a stack already running on the same port is reused.
//
// Chromium runs every project. Firefox runs the sign-in flows, on fresh
// stacks: `E2E_BROWSER=firefox npx playwright test`. Every console screen
// needs a passkey (examples/e2e-shared/passkeys.ts).
//
// Playwright 1.64 or later: in 1.63 its Firefox driver could lose the event
// that ends the first `goto` of a new page, when the page it opens sends
// Cross-Origin-Opener-Policy, as the identity service and console do. The
// page was up and the test waited until it timed out (CI run 52284624628).
//
// The projects run in order in one worker, because they share one deployment:
// `phone` shows the revisions `runtime` made, `windows` and `versions` use
// the versions `deploys` stored. Each signs in a new admin of its own.
const ci = !!process.env['CI'];
const firefox = process.env['E2E_BROWSER'] === 'firefox';
const consoleUrl = `http://localhost:${process.env['E2E_CONSOLE_PORT'] ?? '4680'}`;
// The console with a short touch window at the door (stack-identity.sh).
const identityConsoleUrl = `http://localhost:${process.env['E2E_ID_CONSOLE_PORT'] ?? '4683'}`;
const chrome = devices['Desktop Chrome'];

const server = (command: string, url: string) => ({
  command,
  url: `${url}/health/ready`,
  reuseExistingServer: !ci,
  timeout: 180_000,
  stdout: 'pipe' as const,
  stderr: 'pipe' as const,
  gracefulShutdown: { signal: 'SIGTERM' as const, timeout: 10_000 },
});

/** The projects on the main stack, each after the one before it. */
const chain = [
  // Sign-in at the identity service, reload, sign out and in, a recovery code.
  'signin',
  // The supervisor's screens. The stack's deployment is the fake host, so a
  // change, a refusal and a crash take seconds.
  'runtime',
  // The same console as a Pixel 7: no page scrolls sideways.
  'phone',
  // The Deploys screen: preview, apply, roll the app back.
  'deploys',
  // A tenant's own actions, offered to an admin who is no member of it.
  'tenant-actions',
  // The Tenants screen (step 5).
  'tenants',
  // The Sign-in and Every setting screens (step 6).
  'settings',
  // The Usage screen (step 7).
  'usage',
  // The People screen (step 8).
  'people',
  // The Shares and security screen (step 9).
  'shares',
  // The Grantees screen (federation I8).
  'grantees',
  // The Maintenance windows screen and the Deploys screen's revoke (versions 2b).
  'windows',
  // The Rollouts, Moves and Tenant builds screens (versions increments 7, 10, 11a and 16).
  'versions',
].map((name, i, all) => ({
  name,
  testMatch: new RegExp(`tests/${name}\\.spec\\.ts`),
  dependencies: i > 0 ? [all[i - 1]!] : [],
  use: name === 'phone' ? { ...devices['Pixel 7'] } : { ...chrome },
}));

export default defineConfig({
  testDir: 'tests',
  fullyParallel: false,
  workers: 1,
  forbidOnly: ci,
  retries: 0,
  timeout: 60_000,
  expect: { timeout: 10_000 },
  reporter: [
    ['list'],
    ['html', { outputFolder: firefox ? 'report/firefox-html' : 'report/html', open: 'never' }],
    ['json', { outputFile: firefox ? 'report/firefox-results.json' : 'report/results.json' }],
  ],
  outputDir: firefox ? 'test-results/firefox' : 'test-results',
  use: {
    baseURL: consoleUrl,
    trace: 'retain-on-failure',
    screenshot: 'only-on-failure',
    video: 'retain-on-failure',
  },
  projects: [
    ...(firefox
      ? [{ name: 'firefox', testMatch: /tests\/(signin|identity)\.spec\.ts/, use: { ...devices['Desktop Firefox'] } }]
      : [
          ...chain,
          // The console against a door with an 8 second touch window
          // (stack-identity.sh): a reauth, an admin invited and ended.
          { name: 'identity', testMatch: /tests\/identity\.spec\.ts/, use: { ...chrome } },
        ]),
  ],
  webServer: [
    server('bash stack.sh', consoleUrl),
    server('bash stack-identity.sh', identityConsoleUrl),
  ],
});
