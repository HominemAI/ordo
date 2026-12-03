// The notes e2e's groups (owner ask 2026-12-02: the full notes e2e under
// about 10 minutes). Each group runs on a stack of its own: its own
// Postgres database, door, identity service, stand-ins and page. So groups
// never share state and run side by side, one CI matrix job each
// (.github/workflows/e2e.yml).
//
// Inside a group the projects run in the order listed, each after the one
// before, on that group's one stack: a project that changes the program
// for the whole stack waits for the one before it. Every group is a run of
// neighbours in the order the projects ran when they shared one stack, so
// the versions each stores still rise. A flow that stores versions of its
// own takes its numbers from `nextVersion` (tests/support.ts).
//
// The first project of each group starts on a fresh stack serving notes
// v1 and sets up what it needs itself (its `--no-deps` path).
//
// `parallel: true`: the group's projects wait for nothing and share the
// workers (the browser projects, which each sign up their own people).
//
// ci-affected.test.mjs checks that e2e.yml's matrix lists exactly these.
export const GROUPS = [
  { name: 'browsers', parallel: true, projects: ['api', 'browser', 'phone', 'firefox', 'webkit'] },
  { name: 'upgrade', projects: ['upgrade', 'v2'] },
  { name: 'evolve', projects: ['evolve', 'v3', 'restore', 'evolve-checks'] },
  { name: 'orphans', projects: ['orphans', 'clone'] },
  { name: 'seal', projects: ['seal', 'rehearsal', 'moves'] },
  { name: 'rollout', projects: ['rollout-moves', 'fill', 'split', 'entity-split'] },
  { name: 'merge', projects: ['entity-merge', 'fill-fn', 'split-acl', 'branch'] },
  { name: 'tenant-build', projects: ['tenant-build'] },
  // Alone: after `tenant-build` on one stack it reads 0.6.1 as the sealed
  // notes the whole chain leaves, which `tenant-build` alone is not.
  { name: 'public-drop', projects: ['public-drop'] },
];

/** Every chained project, in the order they ran on one stack. */
export const CHAIN = GROUPS.filter((g) => !g.parallel).flatMap((g) => g.projects);

/**
 * Ports for group `name`: each group's ports are 100 above the one
 * before, so groups run side by side on one machine. The first group keeps
 * stack.sh's defaults. Every port here is distinct across groups (the
 * defaults differ by less than 100 and none by a multiple of it).
 */
export function groupPorts(name) {
  const i = GROUPS.findIndex((g) => g.name === name);
  if (i < 0) throw new Error(`E2E_GROUP=${name} is not a group. The groups: ${GROUPS.map((g) => g.name).join(', ')}`);
  const at = (base) => String(base + 100 * i);
  return {
    E2E_DOOR_PORT: at(4640),
    E2E_PAGE_PORT: at(5190),
    E2E_PROVIDER_PORT: at(4643),
    E2E_MAIL_SMTP_PORT: at(4625),
    E2E_MAIL_HTTP_PORT: at(4626),
    E2E_ID_PORT: at(4644),
    E2E_STAGING_PORT: at(4645),
    // stack.sh's own Postgres, when CI gives none: one cluster per group.
    E2E_PG_PORT: String(55452 + i),
  };
}
