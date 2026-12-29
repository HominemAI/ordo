import { defineConfig, devices, type Project } from '@playwright/test';

// The two-deployment stack (stack.sh) is Playwright's web server: the
// identity service, notes v2 and note_viewer, each with its own database
// role and schema. note_viewer reads notes v2 through notes v2's door.
// The flows share the stack's people, so they run in order in one worker.
// Chromium runs every project. `E2E_BROWSER=firefox` runs the browser flows
// in Firefox on a fresh stack, after `door`, which stays Chromium: in one run
// they would follow `narrowed`, which leaves the grant narrowed. The passkey
// device is examples/e2e-shared/passkeys.ts.
//
// The identity service is reached over https with the test fixture's
// `localhost` certificate (tls-front.mjs). Chromium refuses a passkey on a
// page with a certificate error, so the browser is told to trust that one
// key, by its SPKI hash, and nothing else.
//
// Run: `cargo build -p ordo-cli -p ordo-host -p ordo-identity-service`,
// `npm ci` here, in examples/notes-v2/web and in examples/note-viewer/web,
// then `npx playwright test`. Set ORDO_PG_HOST (and _PORT, _USER,
// _PASSWORD) to use a running cluster; without it stack.sh starts and
// destroys its own. CI: .github/workflows/federation-e2e.yml.
// Playwright 1.64 or later: docs/howto-e2e.md, "The Playwright version".
const viewerPage = `http://localhost:${process.env['E2E_VIEWER_PAGE_PORT'] ?? '5291'}`;
const ci = !!process.env['CI'];
const firefox = process.env['E2E_BROWSER'] === 'firefox';

/** `openssl x509 -pubkey -noout | openssl pkey -pubin -outform der | openssl dgst -sha256 -binary | base64` of the fixture leaf. */
const FIXTURE_LEAF_SPKI = 'dmjOrASrxqt8nLqNAaxP7LuJUpdPzc/F+u3D3xlxBMs=';

/** The projects of this run: all of Chromium's, or `door` and Firefox. */
function only(chromium: Project[]): Project[] {
  if (!firefox) return chromium;
  return [
    ...chromium.filter((p) => p.name === 'door'),
    { name: 'firefox', testMatch: /browser\/.*\.spec\.ts/, dependencies: ['door'], use: { ...devices['Desktop Firefox'] } },
  ];
}

export default defineConfig({
  testDir: 'tests',
  fullyParallel: false,
  workers: 1,
  forbidOnly: ci,
  retries: 0,
  timeout: 120_000,
  expect: { timeout: 15_000 },
  reporter: [['list']],
  outputDir: firefox ? 'test-results/firefox' : 'test-results',
  use: {
    trace: 'retain-on-failure',
    screenshot: 'only-on-failure',
  },
  projects: only([
    // note_viewer's grantee key, registered by stack.sh from `ordo peers
    // key --direct`, is the one its door shows; its key is registered again
    // with `std.peer.registerKey`, and its apply through its door is checked
    // against notes v2's grant (plan-federation-grants.md §7). Every project
    // after it reads through notes v2's door.
    {
      name: 'door',
      testMatch: /door\/.*\.spec\.ts/,
      use: {
        ...devices['Desktop Chrome'],
        launchOptions: { args: [`--ignore-certificate-errors-spki-list=${FIXTURE_LEAF_SPKI}`] },
      },
    },
    {
      name: 'api',
      testMatch: /api\/.*\.spec\.ts/,
      dependencies: ['door'],
    },
    {
      name: 'browser',
      testMatch: /browser\/.*\.spec\.ts/,
      dependencies: ['door'],
      use: {
        ...devices['Desktop Chrome'],
        launchOptions: { args: [`--ignore-certificate-errors-spki-list=${FIXTURE_LEAF_SPKI}`] },
      },
    },
    // A call names the space at notes v2 (plan-federation-grants.md §8,
    // G11): the person's spaces listed, one picked, one refused. It makes
    // tenants at notes v2 and changes no program, so it runs before v3.
    {
      name: 'spaces',
      testMatch: /spaces\/.*\.spec\.ts/,
      dependencies: ['door'],
      use: {
        ...devices['Desktop Chrome'],
        launchOptions: { args: [`--ignore-certificate-errors-spki-list=${FIXTURE_LEAF_SPKI}`] },
      },
    },
    // A routine reads notes v2 as note_viewer itself, from a team's space,
    // in the tenant each row names (plan-federation-service-spaces.md, I7):
    // let in, a tenant that never let the team in, turned off. It makes
    // tenants in both and changes no program, so it runs before v3.
    {
      name: 'service',
      testMatch: /service\/.*\.spec\.ts/,
      dependencies: ['door'],
      use: {
        ...devices['Desktop Chrome'],
        launchOptions: { args: [`--ignore-certificate-errors-spki-list=${FIXTURE_LEAF_SPKI}`] },
      },
    },
    // Notes v3 applied over the running notes v2 (plan-versions.md, increment
    // 7a). It changes notes' program for the whole stack, so it runs after.
    {
      name: 'v3',
      testMatch: /v3\/.*\.spec\.ts/,
      dependencies: ['api', 'browser', 'spaces', 'service'],
      use: {
        ...devices['Desktop Chrome'],
        launchOptions: { args: [`--ignore-certificate-errors-spki-list=${FIXTURE_LEAF_SPKI}`] },
      },
    },
    // notes renames a field the viewer reads (plan-versions.md, increment
    // 7b). It changes notes' program again, so it runs after v3.
    {
      name: 'rename',
      testMatch: /rename\/.*\.spec\.ts/,
      dependencies: ['v3'],
      use: {
        ...devices['Desktop Chrome'],
        launchOptions: { args: [`--ignore-certificate-errors-spki-list=${FIXTURE_LEAF_SPKI}`] },
      },
    },
    // notes stops declaring a field the viewer reads (increment 14). Its
    // fixture keeps the rename, so it runs after it.
    {
      name: 'orphans',
      testMatch: /orphans\/.*\.spec\.ts/,
      dependencies: ['rename'],
      use: {
        ...devices['Desktop Chrome'],
        launchOptions: { args: [`--ignore-certificate-errors-spki-list=${FIXTURE_LEAF_SPKI}`] },
      },
    },
    // notes seals a field the viewer reads; the viewer shows it, opened by
    // notes' door (plan-federation-grants.md §6).
    {
      name: 'seal',
      testMatch: /seal\/.*\.spec\.ts/,
      dependencies: ['orphans'],
      use: {
        ...devices['Desktop Chrome'],
        launchOptions: { args: [`--ignore-certificate-errors-spki-list=${FIXTURE_LEAF_SPKI}`] },
      },
    },
    // notes takes an op the viewer calls off its grant. The viewer's page
    // names the refusal. It narrows the grant for the whole stack, so it
    // runs last.
    {
      name: 'narrowed',
      testMatch: /narrowed\/.*\.spec\.ts/,
      dependencies: ['seal'],
      use: {
        ...devices['Desktop Chrome'],
        launchOptions: { args: [`--ignore-certificate-errors-spki-list=${FIXTURE_LEAF_SPKI}`] },
      },
    },
  ]),
  webServer: {
    command: 'bash stack.sh',
    url: viewerPage,
    reuseExistingServer: false,
    timeout: 300_000,
    stdout: 'pipe',
    stderr: 'pipe',
    gracefulShutdown: { signal: 'SIGTERM', timeout: 15_000 },
  },
});
