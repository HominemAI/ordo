import { fileURLToPath } from 'node:url';
import { defineConfig, devices, type PlaywrightTestConfig } from '@playwright/test';
import { CHAIN, GROUPS, groupPorts } from './groups.mjs';
// Playwright 1.64 or later: docs/howto-e2e.md, "The Playwright version".

// The throwaway stack (stack.sh) is Playwright's web server: it starts before
// the first test and is stopped after the last. Locally, a stack already
// running on the same ports is reused, so `bash stack.sh` in one terminal and
// `npx playwright test` in another works for a quick loop.
//
// Six projects:
// - `api`: the door at request level, no browser. Ways in, CORS, the mail
//   catcher, the stand-in provider, writes through /op.
// - `browser`: the page in Chromium, with a virtual passkey (CDP WebAuthn).
//   Runs tests/browser (passkey, other ways in) and tests/ui (notes flows).
// - `phone`: tests/phone in Chromium as a Pixel 7.
// - `firefox`, `webkit`: tests/ui only. No virtual passkey outside Chromium,
//   so people come in by emailed code (tests/people.ts).
//
// - `upgrade`: v2 over a live v1 (tests/upgrade). Last and alone, Chromium only.
//
// E2E_TARGET picks the target. `throwaway` (the default) is the stack above.
// `staging` is phase 2 and refused for now (tests/support.ts).
// E2E_GROUP names one group of groups.mjs: only its projects, chained
// inside the group alone, on a stack of its own (its own ports, database,
// state folder, report and results). CI runs each group as a matrix job.
// Without it every project runs on one stack, chained in the old order.
const group = process.env['E2E_GROUP'] ? GROUPS.find((g) => g.name === process.env['E2E_GROUP']) : undefined;
if (process.env['E2E_GROUP']) {
  // groupPorts throws, naming the groups, when the name is not one.
  const ports = groupPorts(process.env['E2E_GROUP']);
  // Set here, so stack.sh and the test workers (which inherit this
  // process's environment) see the same values. A value already set wins.
  const here = fileURLToPath(new URL('.', import.meta.url));
  const own: Record<string, string> = {
    ...ports,
    E2E_STATE: `${here}.stack-${group!.name}`,
    E2E_PG_DB: `notes_e2e_${group!.name.replace(/-/g, '_')}`,
    E2E_REPORT: `report-${group!.name}`,
    E2E_OUTPUT: `test-results-${group!.name}`,
  };
  for (const [k, v] of Object.entries(own)) process.env[k] ??= v;
}
const page = `http://localhost:${process.env['E2E_PAGE_PORT'] ?? '5190'}`;
const ci = !!process.env['CI'];
const evolutionOnly = process.env['E2E_PATH'] === 'evolution';
// The screenshot projects run in their own CI step, with their own report and
// results, so they cannot overwrite or hide the main run's (docs/howto-e2e.md).
const reportDir = process.env['E2E_REPORT'] ?? 'report';
const outputDir = process.env['E2E_OUTPUT'] ?? 'test-results';

/**
 * What `name` waits for. In a group, the project before it in the group;
 * a group's first project waits for nothing. With no group, the project
 * before it in the whole chain, and `upgrade` waits for the browser
 * projects (unless E2E_PATH=evolution).
 */
function after(name: string): string[] {
  if (group) {
    const i = group.projects.indexOf(name);
    return group.parallel || i <= 0 ? [] : [group.projects[i - 1]!];
  }
  if (name === 'upgrade') return evolutionOnly ? [] : ['api', 'browser', 'phone', 'firefox', 'webkit'];
  const i = CHAIN.indexOf(name);
  return i <= 0 ? [] : [CHAIN[i - 1]!];
}

type Projects = NonNullable<PlaywrightTestConfig['projects']>;

/**
 * The projects this run collects: a group's own, or all. The screenshot
 * projects (their own CI step) only when E2E_SCREENSHOTS is set, so no other
 * run lists their specs as skipped.
 */
function collected(all: Projects): Projects {
  const pictures = !!process.env['E2E_SCREENSHOTS'];
  return all.filter((p) =>
    p.name!.startsWith('screenshots') ? pictures : !group || group.projects.includes(p.name!),
  );
}

export default defineConfig({
  testDir: 'tests',
  // Each flow signs up its own people, so flows can run side by side.
  fullyParallel: true,
  workers: ci ? 3 : 4,
  forbidOnly: ci,
  // No retries: a flow that passes on the second try is a finding, not a pass.
  retries: 0,
  // A flow signs up one to three people, and each new person's tenant may take
  // up to the SDK's two-minute wait (tests/support.ts, SETTING_UP_MS). A sign-up
  // is quick when the door is not loaded; the bound is for when it is.
  timeout: 180_000,
  // Pictures for toHaveScreenshot. Steady by construction: no animation, no
  // caret, a small tolerance for the odd anti-aliased pixel. The pictures are
  // made in the CI runner only; without E2E_SCREENSHOTS there are no
  // screenshot projects.
  expect: {
    timeout: 15_000,
    toHaveScreenshot: { animations: 'disabled', caret: 'hide', scale: 'css', maxDiffPixelRatio: 0.01 },
  },
  snapshotDir: 'screenshots',
  // One folder per project, with no platform in the name: one environment makes them.
  snapshotPathTemplate: '{snapshotDir}/{projectName}/{arg}{ext}',
  reporter: [
    ['list'],
    ['html', { outputFolder: `${reportDir}/html`, open: 'never' }],
    ['json', { outputFile: `${reportDir}/results.json` }],
  ],
  outputDir,
  use: {
    baseURL: page,
    // The stand-in provider's certificate is signed by a test CA.
    ignoreHTTPSErrors: true,
    trace: 'retain-on-failure',
    screenshot: 'only-on-failure',
    video: 'retain-on-failure',
  },
  projects: collected([
    { name: 'api', testMatch: /api\/.*\.spec\.ts/ },
    // Chromium: the passkey flows (browser/) and the notes flows (ui/).
    { name: 'browser', testMatch: /(browser|ui)\/.*\.spec\.ts/, use: { ...devices['Desktop Chrome'] } },
    // A Pixel 7 in Chromium: a narrow touch screen, and the virtual passkey still works.
    { name: 'phone', testMatch: /phone\/.*\.spec\.ts/, use: { ...devices['Pixel 7'] } },
    // Firefox and Safari (WebKit). The virtual authenticator is Chromium only,
    // so these run the notes flows (ui/) with an emailed code for sign-in.
    // Passkey specs (browser/) never run here.
    //
    // Firefox keeps form history for the whole browser, not per context, and
    // records a field at submit even when the page cancels the submit. So a
    // second context typing the same address got the first context's
    // autocomplete list, and the click on "Email me a code" only closed it
    // (`notes-page-catch-up-flake`: every failure was the second sign-in of
    // "after the network returns"). Two contexts stand for two devices,
    // which share no history, so form history is off.
    {
      name: 'firefox',
      testMatch: /ui\/.*\.spec\.ts/,
      use: {
        ...devices['Desktop Firefox'],
        launchOptions: { firefoxUserPrefs: { 'browser.formfill.enable': false } },
      },
    },
    { name: 'webkit', testMatch: /ui\/.*\.spec\.ts/, use: { ...devices['Desktop Safari'] } },
    // The upgrade check: v2 applied over a live v1. It changes the program for
    // the whole stack, so it depends on every other test project and runs last,
    // alone. Locally, `--project=upgrade --no-deps` runs it by itself.
    // E2E_PATH=evolution (a push to bleeding, owner ruling 2026-12-02):
    // it waits for nothing, so `--project=v3` runs the evolution path alone,
    // upgrade then v2, evolve and v3, in order.
    {
      name: 'upgrade',
      testMatch: /upgrade\/.*\.spec\.ts/,
      dependencies: after('upgrade'),
      use: { ...devices['Desktop Chrome'] },
    },
    // What notes v2 adds after the upgrade: search, password links. It needs
    // v2 served, so it runs after `upgrade`. Locally, `--project=v2 --no-deps`
    // applies v2 itself and runs alone.
    {
      name: 'v2',
      testMatch: /v2\/.*\.spec\.ts/,
      dependencies: after('v2'),
      use: { ...devices['Desktop Chrome'] },
    },
    // `ordo evolve` from v2 to v3 through the door, as a developer signed in
    // with `ordo login` (plan-versions.md, increment 8). It stores v3 beside
    // v2 and runs the step on the deployment's own database, so it runs
    // after `v2` and before `v3`. Locally, `--project=evolve --no-deps`.
    {
      name: 'evolve',
      testMatch: /evolve\/v2-to-v3\.spec\.ts/,
      dependencies: after('evolve'),
      use: { ...devices['Desktop Chrome'] },
    },
    // Notes v3 over the running notes v2, with the page open (plan-versions.md,
    // increment 7a). It moves the stack to v3, so it runs after `evolve`.
    // Locally, `--project=v3 --no-deps` applies v2 itself and runs alone.
    {
      name: 'v3',
      testMatch: /v3\/.*\.spec\.ts/,
      dependencies: after('v3'),
      use: { ...devices['Desktop Chrome'] },
    },
    // The pre-checks of `ordo evolve` over bad data in a tenant (increment 9),
    // from v3 to 0.3.1 (fixtures/notes-v3-1). It needs v3 serving, so it runs
    // after `v3`, last. Locally, `--project=evolve-checks --no-deps`.
    // Restore across versions (plan-versions.md increment 17): a tenant's
    // database restored from a snapshot taken on v2 while v3 serves; its pin
    // follows the data, then it moves again. It needs v3 active, so it runs
    // after `v3`. Locally, `--project=restore --no-deps`.
    {
      name: 'restore',
      testMatch: /restore\/.*\.spec\.ts/,
      dependencies: after('restore'),
      use: { ...devices['Desktop Chrome'] },
    },
    {
      name: 'evolve-checks',
      testMatch: /evolve\/prechecks\.spec\.ts/,
      dependencies: after('evolve-checks'),
      use: { ...devices['Desktop Chrome'] },
    },
    // attachments.size, orphaned by v3: exported, erased, then pruned
    // (plan-versions.md, increment 14). It prunes a column, so it runs last.
    {
      name: 'orphans',
      testMatch: /orphans\/.*\.spec\.ts/,
      dependencies: after('orphans'),
      use: { ...devices['Desktop Chrome'] },
    },
    // A staging clone of a production tenant (plan-versions.md increment 12),
    // into the stack's second deployment. It puts staging in production's
    // chain while it runs, and `ordo apply` goes to a chain's first step, so
    // it runs after `orphans`, last. Locally, `--project=clone --no-deps`.
    {
      name: 'clone',
      testMatch: /clone\/.*\.spec\.ts/,
      dependencies: after('clone'),
      use: { ...devices['Desktop Chrome'] },
    },
    // notes.body sealed on live data (plan-versions.md increment 13), from
    // v3 to 0.3.4 (versions written by the spec). It seals a field for the whole
    // stack, so it runs after `clone`. Locally, `--project=seal --no-deps`.
    {
      name: 'seal',
      testMatch: /seal\/.*\.spec\.ts/,
      dependencies: after('seal'),
      use: { ...devices['Desktop Chrome'] },
    },
    // The signed rehearsal (plan-versions.md increment 12b): staging
    // rehearses 0.3.4 to 0.3.5 on a clone and signs it; production refuses
    // the step until it accepts that. Version numbers only rise, so it runs
    // after `seal`, last. Locally, `--project=rehearsal --no-deps`.
    {
      name: 'rehearsal',
      testMatch: /rehearsal\/.*\.spec\.ts/,
      dependencies: after('rehearsal'),
      use: { ...devices['Desktop Chrome'] },
    },
    // A rename on one tenant under live writes (plan-versions.md, increment
    // 11a): the move with dual writes, the soak, a revert and the close, with
    // the page open. It stores 0.3.6, above
    // `rehearsal`'s 0.3.5 and below `branch`'s 0.5.x, and version numbers only
    // rise, so it runs between them. Locally, `--project=moves --no-deps`.
    {
      name: 'moves',
      testMatch: /evolve\/dual-writes\.spec\.ts/,
      dependencies: after('moves'),
      use: { ...devices['Desktop Chrome'] },
    },
    // A rename on 3 tenants moved by a rollout, and a rollback in the soak
    // (plan-versions.md, increment 11b). It stores 0.3.7, above `moves`'
    // 0.3.6 and below `branch`'s 0.5.x, so it runs between them. Locally,
    // `--project=rollout-moves --no-deps`.
    {
      name: 'rollout-moves',
      testMatch: /evolve\/every-tenant\.spec\.ts/,
      dependencies: after('rollout-moves'),
      use: { ...devices['Desktop Chrome'] },
    },
    // A `--fill` backfill on one tenant under live writes (plan-versions.md
    // increment 10b): the person types while the fill runs, and every row
    // ends filled. It stores 0.3.8, above `rollout-moves`' 0.3.7 and below
    // `branch`'s 0.5.x, so it runs between them. Locally,
    // `--project=fill --no-deps`.
    {
      name: 'fill',
      testMatch: /evolve\/fill\.spec\.ts/,
      dependencies: after('fill'),
      use: { ...devices['Desktop Chrome'] },
    },
    // Notes v3 splits a field (plan-versions.md, increment 15b): the
    // mapping asked for, the move, a revert in the soak and the close. It
    // stores 0.3.9, above `fill`'s 0.3.8 and below `branch`'s 0.5.x, so it
    // runs between them. Locally, `--project=split --no-deps`.
    {
      name: 'split',
      testMatch: /evolve\/split\.spec\.ts/,
      dependencies: after('split'),
      use: { ...devices['Desktop Chrome'] },
    },
    // Notes v3 splits an entity (plan-versions.md, increment 15c): the
    // rule asked for, the move, a revert in the soak and the close. It
    // stores 0.3.10, above `split`'s 0.3.9 and below `branch`'s 0.5.x, so
    // it runs between them. Locally, `--project=entity-split --no-deps`.
    {
      name: 'entity-split',
      testMatch: /evolve\/entity-split\.spec\.ts/,
      dependencies: after('entity-split'),
      use: { ...devices['Desktop Chrome'] },
    },
    // Notes v3 merges an entity (plan-versions.md, increment 15d): labels
    // added beside notes, then merged back with the rule asked for, the
    // move, a revert in the soak and the close; then a mark moved through a
    // link that is not unique by a named rule (15e). It stores 0.3.11 to
    // 0.3.14, above `entity-split`'s 0.3.10 and below `branch`'s 0.5.x, so
    // it runs between them. Locally, `--project=entity-merge --no-deps`.
    {
      name: 'entity-merge',
      testMatch: /evolve\/entity-merge\.spec\.ts/,
      dependencies: after('entity-merge'),
      use: { ...devices['Desktop Chrome'] },
    },
    // A backfill function that fails on one row (owner ruling 2026-11-30):
    // the row listed, the step refused until it is fixed, then a run again
    // finishes. It stores 0.3.16, above `entity-merge`'s 0.3.15 and below
    // `branch`'s 0.5.x, so it runs between them. Locally,
    // `--project=fill-fn --no-deps`.
    {
      name: 'fill-fn',
      testMatch: /evolve\/fill-fn\.spec\.ts/,
      dependencies: after('fill-fn'),
      use: { ...devices['Desktop Chrome'] },
    },
    // A split part with `acl` of its own starts with the grants of its
    // whole (plan-versions.md, increment 15c), and a ladder that differs
    // is refused. It takes its 3 versions from `nextVersion`, so it runs after
    // `fill-fn` in the `merge` group. Locally,
    // `--project=split-acl --no-deps`.
    {
      name: 'split-acl',
      testMatch: /split-acl\/.*\.spec\.ts/,
      dependencies: after('split-acl'),
      use: { ...devices['Desktop Chrome'] },
    },
    // Dev branches as tenants on their own version (plan-versions.md
    // increment 5): 2 branches served side by side while the stack serves
    // its own. It applies programs, so it runs after `fill-fn`.
    // Locally, `--project=branch --no-deps`.
    {
      name: 'branch',
      testMatch: /branch\/.*\.spec\.ts/,
      dependencies: after('branch'),
      use: { ...devices['Desktop Chrome'] },
    },
    // Tenant builds (plan-versions.md increment 16): a beta tenant serves the
    // branch while the rest serve main. It stores 0.6.0 and activates 0.6.1,
    // above `branch`'s 0.5.x, and version numbers only rise, so it runs after
    // `branch`, last.
    // Locally, `--project=tenant-build --no-deps`.
    {
      name: 'tenant-build',
      testMatch: /tenant-build\/.*\.spec\.ts/,
      dependencies: after('tenant-build'),
      use: { ...devices['Desktop Chrome'] },
    },
    // A version that drops a `public` field (plan-versions.md §2.7): the public
    // path stops serving it straight after the apply. It stores 0.7.x, above
    // `tenant-build`'s 0.6.x, so it runs after it, last.
    // Locally, `--project=public-drop --no-deps`.
    {
      name: 'public-drop',
      testMatch: /public-drop\/.*\.spec\.ts/,
      dependencies: after('public-drop'),
      use: { ...devices['Desktop Chrome'] },
    },
    // Pictures of key screens, report only. Chromium, a fixed desktop window,
    // one locale, one time zone, light, no motion. Collected only when
    // E2E_SCREENSHOTS is set (`collected`, above).
    {
      name: 'screenshots',
      testMatch: /screenshots\/screens\.spec\.ts/,
      use: {
        ...devices['Desktop Chrome'],
        viewport: { width: 1280, height: 720 },
        deviceScaleFactor: 1,
        locale: 'en-US',
        timezoneId: 'UTC',
        colorScheme: 'light',
        reducedMotion: 'reduce',
      },
    },
    {
      name: 'screenshots-phone',
      testMatch: /screenshots\/phone\.spec\.ts/,
      use: { ...devices['Pixel 7'], locale: 'en-US', timezoneId: 'UTC', colorScheme: 'light', reducedMotion: 'reduce' },
    },
  ]),
  webServer:
    (process.env['E2E_TARGET'] ?? 'throwaway') === 'throwaway'
      ? {
          command: 'bash stack.sh',
          url: `${page}/`,
          reuseExistingServer: !ci,
          // A cold Postgres, the door's first boot and a Vite build.
          timeout: 180_000,
          stdout: 'pipe',
          stderr: 'pipe',
          gracefulShutdown: { signal: 'SIGTERM', timeout: 10_000 },
        }
      : undefined,
});
