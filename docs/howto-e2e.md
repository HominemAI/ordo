# How to run the notes end-to-end tests

The notes app is tested end to end against a throwaway stack (owner ruling,
2026-10-19). Each run boots a fresh deployment, runs every use case, and
throws the deployment away.

The tests live in `examples/notes/e2e/`. The workflow is
`.github/workflows/e2e.yml`.

## What a run does

The stack is `examples/notes/e2e/stack.sh`. It starts, in order:

1. **Postgres.** A cluster of its own, or the one `ORDO_PG_HOST` names (CI's
   service container). The deployment's database is made fresh each run.
2. **The stand-ins** (`stand-ins.mjs`, one Node process):
   - a stand-in Discord over https, with an authorize page that asks for a
     user name and has Allow and Deny;
   - the door's https callback address, which forwards to the door;
   - a mail catcher: SMTP in, and `GET /messages` to read what came.
3. **The real `ordo-host`**, set as `examples/notes/README.md` §6 says:
   passkey, emailed code, Discord and guest sign-in, auto-onboard, a tenant of
   one's own on sign-up, and CORS for the page.
4. **`ordo apply`** of `examples/notes`.
5. **The page**, built by Vite and served by `vite preview`.

Then Playwright runs five projects:

| Project | Browser | What it tests |
|---|---|---|
| `api` | none | The door at request level: the ways in it lists, CORS, an emailed code, the Discord stand-in round trip, and one person's notes kept from another |
| `browser` | Chromium | The page with a virtual passkey device (Chrome DevTools' WebAuthn domain): `tests/browser` (passkey, emailed code, Discord, guest) and `tests/ui` (write, edit, delete, tags, share, offline) |
| `phone` | Chromium as a Pixel 7 | `tests/phone`: sign up, write, edit, delete and share-accept on a narrow touch screen. Each step checks that the page does not scroll sideways and that the buttons are on screen |
| `firefox` | Firefox | `tests/ui` only |
| `webkit` | WebKit (Safari's engine) | `tests/ui` only |

Two more projects, `screenshots` and `screenshots-phone`, compare pictures of
key screens. They run in a separate, report-only step (see "Screenshots").

The virtual passkey device is Chromium only. Firefox and WebKit people sign in
with an emailed code (`join` in `tests/people.ts`, which reads the code from
the mail catcher). Passkey specs sit in `tests/browser`, which only the
`browser` project runs. Sharing a note asks for a reauth, so in
`tests/ui` the person who shares (`owner`) is always a Chromium person, and
the reader is the project's browser.

A Firefox gap, found and fixed on 2026-10-20. With a second tab open, or
while the reader held another live feed, a Firefox page's feed request
(`GET /op/myNotes?live=1&sync=1`) after a write stayed pending. The
space rides in a header, so both feeds had one URL, and Firefox made the
second wait on the HTTP cache entry that the first, endless, stream held. The
door now answers members with `Cache-Control: no-store` and the clients open
streams with `cache: 'no-store'`. The two tab cases and the shared note case
run in Firefox again.

A new person's tenant is made after the sign-up answers (owner, 2026-10-21).
The page shows "Setting up your account" until the door says it is ready.
`signedIn` in `tests/support.ts` waits that out for up to two minutes, the
SDK's own wait, so a slow sign-up under load is slow rather than failed. A
test runs for up to three minutes for the same reason. Each door log line
`tenant <id>: provisioned in N ms (...)` gives the steps of one sign-up.

`tests/ui` is the same use cases in three desktop browsers. A use case there
shows up three times in the job summary, once per project.

Each test is one use case, named in plain words. A failure says which use case
broke.

The door trusts the stand-in's test CA through `ORDO_AUTH_PROVIDER_CA_FILE`
(`docs/howto-sign-in.md` §8). Real Discord is checked by hand.

## Run it on your machine

You need Rust, Node 20 or later, and PostgreSQL 15 or later binaries
(`ORDO_PGBIN` if they are not at `/opt/homebrew/opt/postgresql@17/bin`). No
Docker.

One command, from the repository root:

```
bash examples/notes/e2e/run.sh
```

It builds `ordo-host`, `ordo` and `ordo-identity-service`, installs the page and the tests, installs
Chromium, Firefox and WebKit for Playwright, and runs every use case. It ends with a table of
the use cases, passed or failed.

Some variants:

```
bash examples/notes/e2e/run.sh --project=api        # no browser
bash examples/notes/e2e/run.sh --project=webkit     # one browser (browser, phone, firefox, webkit)
bash examples/notes/e2e/run.sh --project=phone -g "edits a note"
bash examples/notes/e2e/run.sh -g "shared note"     # one use case by name
E2E_SKIP_BUILD=1 bash examples/notes/e2e/run.sh     # binaries already built
```

For a quick loop, keep the stack up in one terminal and run the tests in
another. Playwright reuses a stack that is already running:

```
bash examples/notes/e2e/stack.sh                    # terminal 1
cd examples/notes/e2e && npx playwright test        # terminal 2
```

The stack prints its addresses. Open the page it names in a browser to look
around. Ctrl-C stops everything and removes its Postgres cluster.

On macOS the Firefox build Playwright ships may refuse to start ("Could not
find profile folder"). If it does, run `--project=firefox` on Linux or on
GitHub; the other projects do not need it.

The ports are 4640 (door), 5190 (page), 4643 (stand-in provider), 4625 and
4626 (mail). Each has an `E2E_*_PORT` variable in `stack.sh`. The stack
refuses to start while a port is in use.

### Groups

The projects are split into groups (`examples/notes/e2e/groups.mjs`, added
2026-12-02). Each group runs on a stack of its own: its own database,
door, identity service, stand-ins, page and ports. So groups run side by
side and never collide.

```
bash examples/notes/e2e/run.sh --groups             # every group at once
bash examples/notes/e2e/run.sh --groups seal merge  # the groups named
E2E_GROUP=seal npx playwright test                  # one group, from examples/notes/e2e
```

- Inside a group the projects run in order, each after the one before.
- A group's first project starts on a fresh stack serving notes v1 and
  sets up what it needs itself.
- Group `k` (from 0) uses the default ports plus `100 * k`, and
  `.stack-<group>/`, `report-<group>/` and `test-results-<group>/`.
- A flow that stores versions of its own takes its numbers from
  `nextVersion('0.3')` (`tests/support.ts`): one past the highest stored.
  A fixed number collides when flows run in another order.
- Without `E2E_GROUP`, every project runs on one stack in the old order.
- Measured 2026-12-02 on a Mac: the chained groups at once took under 3
  minutes; the same projects on one stack took about 30 minutes on CI.

`E2E_HUMAN_CHECK=1` turns on Turnstile with Cloudflare's public always-pass
test keys. It needs the internet, so it is off by default.

## Run it from GitHub

When CI runs (owner ruling, 2026-11-01):

- **A push to `bleeding`** runs what the change reaches.
  `scripts/ci-affected.mjs` works it out from the diff. A job it does not
  reach still runs, says "Not reached by this change" and passes.
- **A pull request to `main`** runs every job in full. Every job is a
  required check. `main` moves only through this pull request.
- **Nightly**, 09:00 UTC, every job runs in full on `main`.
- **A full run on `bleeding`**: put the line `ci: full` in a commit
  message, as a trailer. Or start the workflow by hand (below).

The notes e2e runs on a push when the change reaches ordo-host, ordo-cli
or a crate they build on, `examples/notes`, `examples/notes-v2`,
`clients/ordo-sdk` or `clients/ordo-react`.

Since 2026-12-02 (owner rulings, the tiers in `scripts/ci-affected.mjs`):

- A pull request into `bleeding` runs no e2e.
- A push to `bleeding` runs the evolution path alone (upgrade, v2, evolve,
  v3) in the `notes e2e` job, on one stack.
- A push to `bleeding` that touches peers also runs the federation e2e
  (owner, 2026-12-07). Touching peers means a changed path under
  `crates/` with `peer`, `federation` or `grantee_grants` in it, a path
  under `examples/note-viewer/`, or one of the named files a peer call
  runs through, such as `crates/ordo-host/src/engine.rs` (`PEER_PATHS` in
  `scripts/ci-affected.mjs`, widened 2026-12-08). A change elsewhere that
  breaks peers is still found on the release path.
- The release path (pull request to `main`, nightly, by hand, `ci: full`)
  runs every group. `notes e2e (build)` builds the binaries once. Each
  group then runs in a job of its own, `notes e2e (<group>)`, beside a
  `notes e2e (two-images)` job for the release-to-release case. `notes e2e`
  waits for them and fails when one did.
- A coverage run, or a manual run with **browser** off, runs every project
  on one stack in `notes e2e`, as before.

To run it by hand:

1. Open the repository on GitHub, then **Actions**.
2. Pick **Notes end-to-end** on the left.
3. Press **Run workflow**. Pick the branch.
4. **target**: `throwaway` builds a stack from that commit. `staging` is
   phase 2 and only says it is not built yet.
5. **browser**: on runs every project (Chromium, phone, Firefox, WebKit) and
   the request-level tests. Off runs the request-level tests alone.

A run takes about 10 to 15 minutes. Most of it is the Rust build. The job
installs the three browsers with their system libraries
(`npx playwright install --with-deps chromium webkit firefox`). Measured on
the self-hosted runner, 2026-10-20 (warm Rust cache): 2 minutes to install
the browsers, 1.7 minutes of tests, 4 minutes for the whole job. Every
project runs whenever the job runs.

## Where the results are

- **The job summary**, on the run's page: a table with each use case, passed
  or failed, and the first line of each failure.
- **The artifact `notes-e2e-report`**, at the bottom of the run's page
  (`notes-e2e-report-<group>` for each group on the release path). It
  holds:
  - `report/html/index.html`, Playwright's report;
  - `test-results/`, with a trace, a screenshot and a video of each failed
    test;
  - `.stack/*.log`, the door, the stand-ins, Postgres and the page.

To open a trace: `npx playwright show-trace <trace.zip>`, or drop the file on
<https://trace.playwright.dev>. A trace shows every step, the page at each
step, the network calls and the console.

Locally the same files are under `examples/notes/e2e/`.

## Screenshots

Seven screens are compared with a stored picture (owner ruling, 2026-10-21).
They block nothing yet. The owner's concern is false flags, so every measure
below exists to keep a picture from changing when the page did not.

### What they cover

Chromium, desktop window of 1280 by 720 (project `screenshots`):

1. the sign-in screen;
2. the notes list with three notes and their tags;
3. a note open in the editor;
4. the share panel with an invitation made;
5. "Shared with you" for a reader who accepted an invitation.

Chromium as a Pixel 7 (project `screenshots-phone`): the sign-in screen and
the notes list. The specs are in `examples/notes/e2e/tests/screenshots/`. The
pictures are in `examples/notes/e2e/screenshots/<project>/`.

### How false flags are kept out

- **One place makes the pictures.** The CI runner's container makes and checks
  them. Text drawing differs on a Mac, so the two screenshot projects exist only
  when `E2E_SCREENSHOTS=1` is set. No other run lists their specs as skipped.
  Pictures made on a Mac must not be committed.
- **One font.** The page asks for `system-ui`, which is a different font on a
  different runner image. `tests/screenshots/steady.ts` sets one font that
  travels with the tests (`@fontsource/dejavu-sans`) before each picture.
- **A fixed window.** Desktop is 1280 by 720 at scale 1. The phone is a Pixel 7.
  The locale is `en-US`, the time zone UTC, the colours light, and motion is
  reduced.
- **No motion, no caret.** `animations: 'disabled'` and `caret: 'hide'` are set
  for every picture, in `playwright.config.ts`.
- **A resting page.** Before each picture the mouse is moved off the page, the
  focused element loses focus, the page is scrolled to the top, and the fonts
  are loaded.
- **Fixed content.** Each test signs up its own person under a fixed name
  (`Ada`, `Bo`) and writes notes with fixed titles. The main content is not
  masked, it is the same every run.
- **Order that cannot tie.** A note is stamped to the second, so the notes are
  written 1.1 seconds apart. The list then has one order.
- **Masks.** Anything that changes per run is painted over with a solid colour:
  the footer (it holds the account id) in every picture, and the invitation
  link in the share panel. No date shows on these screens, so no fixed clock is
  needed. If a screen ever shows a time, mask it or set `page.clock.setFixedTime`.
- **A small tolerance.** `maxDiffPixelRatio` is 0.01: up to 1 pixel in 100 may
  differ.
- **No retry and no block.** A change never fails the job (next section).

### They block nothing yet

CI runs the screenshot projects in their own step, "Screenshots (report only)",
with `continue-on-error: true`. A change shows as a warning on the step, and the
job stays green. The step has its own stack, report and results, so it cannot
hide or overwrite the main run. When the owner decides they should block, remove
`continue-on-error` from that step.

### How to see a difference

- The job summary has a section "Screenshots (report only)". It lists each
  screen as matched or changed.
- For a change, the artifact `notes-e2e-screenshots` holds the expected, actual
  and diff pictures under `test-results-screenshots/`. The summary names each
  file.
- Open `report-screenshots/html/index.html` in the same artifact to flip
  between them.

### How to update the pictures

CI never commits. A person does.

1. Open **Actions**, then **Notes end-to-end**, then **Run workflow**.
2. Pick the branch and turn on **update-screenshots**.
3. When the run ends, open the job summary. It lists each picture written.
4. Download the artifact `notes-e2e-screenshots` and copy its `screenshots/`
   folder over `examples/notes/e2e/screenshots/`.
5. Look at the pictures. Commit them.

The run uses `--update-snapshots=changed`. It rewrites a picture that differs
and makes one that is missing. Pictures that match stay as they are.

To run the screens on a Mac anyway, to try a spec:
`E2E_SCREENSHOTS=1 bash examples/notes/e2e/run.sh --project=screenshots`.
Expect a mismatch with the CI pictures.

## Add a use case

1. Pick the folder. A use case that needs a passkey goes in
   `tests/browser/` (Chromium only). A use case any desktop browser must
   show goes in `tests/ui/` (Chromium, Firefox and WebKit). One for a narrow
   touch screen goes in `tests/phone/`. One the door alone answers goes in
   `tests/api/`.
2. Add a `test('...')` whose name says the use case in plain words, such as
   `a person shares a note with a link and a stranger reads it`.
3. Use the helpers in `tests/support.ts` and `tests/people.ts`. In
   `tests/ui/` use `join` (a new person by passkey or emailed code, whichever
   the browser can do), `joinByEmail` (two tabs of one person), `owner` (a
   Chromium person who shares) and `fitsWidth` / `reachable` (phone layout).
   The rest: `person` (a browser profile with a
   passkey device), `signUp`, `signIn`, `signOut`, `addNote`, `noteInList`,
   `codeFor` (a code from the mail catcher), and `unique` (a name no other
   test uses). The page has no timer and no focus handler: a change reaches it
   on its open feed, so a test waits for it with `expect(...)` and nudges
   nothing.
4. Each test signs up its own people. Never rely on another test's data:
   tests run side by side.
5. Find things the way a person does: by role and visible label
   (`getByRole`, `getByLabel`). If the page has no label to find, that is a
   finding about the page.
6. Run it locally with `-g "<name>"`, then the whole set, before you push.

A use case that needs a setting the stack does not set: add the setting to
`stack.sh`, in the door section, with a comment saying why.

## Notes v2 over a live v1

The upgrade check runs on the same stack. `examples/notes-v2` holds the v2
program and page. `stack.sh` builds the v2 page in its own step and serves it
under `/v2/` on the same server and origin as v1, so what a browser stored
under v1 is there under v2. `stack.json` names it as `pageV2` and the program
as `programV2`.

The `upgrade` project runs `tests/upgrade/v1-to-v2.spec.ts` in Chromium. Two
people sign up under v1, write notes with tags and share one. The spec then
applies v2 with `applyAndServe`, which waits until the door serves v2 and has
brought every tenant to it. Both people open the v2 page and find every note,
tag and the share, and write a new note. Then they use what v2 adds:

- every v1 note reads unpinned and not archived (the new defaults);
- a pinned note goes first, and an archived one waits behind a filter, both
  with the network off too;
- an image and a text file go on the shared note; the image shows and the
  file downloads with the bytes it was sent with;
- the v1 share shows no file, and the same note shared again under v2 shows
  them to the reader;
- "Download all my notes" gives a zip that holds every note and the image;
- a removed file leaves the owner's and the reader's view.

v2's schema changes are all additive, class A: a field with a constant
default, an optional field and a new entity. `ordo apply` makes them itself.

Files go to a blob store on disk under the stack's folder
(`ORDO_BLOB_STORE=fs:...` with `ORDO_DEV_UNSAFE_BLOB_STORE=1`, set in
`stack.sh`). It changes the program for the
whole stack, so it depends on every other project and runs last. To run it
alone, use `--project=upgrade --no-deps`. `E2E_PROGRAM` still starts the stack
on another program.

The `v2` project runs `tests/v2/` after `upgrade`, in Chromium. It covers
what v2 added later:

- search finds a person's own notes and the notes shared with them, by
  title, text and tag, and never a note that was not shared, with the
  network on and off;
- a share link with a password asks for it, refuses a wrong one, and opens
  with the right one, in a browser with no session.

Run alone with `--project=v2 --no-deps`: it applies v2 itself when the
stack still serves v1.

The `evolve` project runs `tests/evolve/v2-to-v3.spec.ts` after `v2`, and
`evolve-checks` runs `tests/evolve/prechecks.spec.ts` after `v3`. Both act
as the deployment's developer, signed in as a real one is: the stack runs
the identity service (`ordo-identity-service`, port `E2E_ID_PORT`, 4644),
the developer joins it by its first invite with a passkey, then runs `ordo
login` and approves the link it prints (`tests/developer.ts`). Every
command after that goes to the door with that session:

- `evolve`: `ordo apply notes-v3 --no-activate`, then `ordo evolve --from
  0.2.2 --to 0.3.0` prints the plan, its digest and clean pre-checks, and
  `--run` runs it, with the v2 page open and every note still shown;
- `evolve-checks`: a person writes 2 notes with one title; 0.3.1
  (`fixtures/notes-v3-1.ordo.fixture`, v3 with `title` unique) is stored,
  `ordo evolve --from 0.3.0 --to 0.3.1` lists the duplicate with its fix,
  `--run` is refused, the person renames one note, and `--run` passes.

- `orphans` (`tests/orphans/orphans.spec.ts`, after `evolve-checks`):
  Ada adds a file under v2, so its row holds a size; v3 is applied and
  names `attachments.size` as an orphan. Her export carries the size under
  `orphans/`, her erasure (`std.space.delete`) removes it, and `ordo evolve
  --prune attachments.size` prunes nothing on the first ask, is refused
  without `--confirm-deployment notes`, and removes the column when asked
  with both. The stack serves the exit ops (`ORDO_EXIT_BUNDLE_DIR`).
- `moves` (`tests/evolve/dual-writes.spec.ts`, after `rehearsal`, before `branch`):
  the version production serves with `notes.title` renamed to `heading`
  with `prev`, made from notes v3's file at run time (0.3.6 after
  `rehearsal`, 0.3.2 run alone). `ordo evolve --tenant <Ada> --budget 1
  --chunk-rows 2` stops the move in `backfilling`; Ada retitles a note and
  adds one; the move switches into its soak; she retitles another; `--revert`
  takes her back and, after a reload, every note holds its new title. The
  move switches again and `--close-soak` orphans `notes.title` (increment
  11a).

Each prints every command and its answer in the run's log. Run alone with
`--project=evolve --no-deps`, `--project=evolve-checks --no-deps`,
`--project=orphans --no-deps` or `--project=moves --no-deps`.

## The Playwright version

Every suite uses the same Playwright, 1.64.0 or later. Move them together. A
new version brings new browsers, so the notes pictures are checked, and
remade if they differ, in the same change (see "Screenshots").

Do not go back to 1.63. Its Firefox driver can lose the event that ends the
first `goto` of a new page, when that page sends
`Cross-Origin-Opener-Policy`, as the identity service and the console do.
The page is up and usable, and the test waits until it times out (CI run
52284624628). The driver names a page's message channel by its process
alone. The header replaces the page inside that process, so the message
numbers start again and the driver can take the new event for a repeat.
1.64 gives each page a channel name of its own.

## The console

The Ordo console has its own end-to-end tests, in
`clients/ordo-console-web/e2e/`. The workflow is
`.github/workflows/console-e2e.yml`. It runs on a push to `bleeding` when
the change reaches ordo-console, ordo-cli, ordo-identity-service,
ordo-supervisor or `clients/ordo-console-web`, and in full on a pull
request to `main` and nightly.

The stack (`stack.sh`) is smaller than the notes one:

1. **Postgres**: the console's own database, made fresh.
2. **The page**, built by Vite into the stack's folder.
3. **The real `ordo-supervisor`**, running `ordo-supervisor-fake-child` as
   the deployment, on `127.0.0.1:4681`. The fake child is a stand-in for
   `ordo-host`. Its settings say how to behave: `ORDO_FAKE_MODE` (healthy,
   unready, crash, hang) and `ORDO_FAKE_CHECK=refuse`. The identity service
   and console children are the same stand-in, idle on spare ports. The
   grace period is 1 second and the ready timeout 5, so a failed change
   rolls back in seconds. Each start adds a line to `.stack/starts`.
4. **The real `ordo-identity-service`** on `http://localhost:4686`, with
   its own database and the console listed as a client. People sign in
   here. A test invites its own admin with the service's host command.
5. **The deployment's door** on `127.0.0.1:4682`: `ordo-host`'s own
   sign-in routes and deploy ops, and stand-ins over memory for the tenant
   ops (`crates/ordo-console/examples/e2e_door.rs`, built by
   `cargo build -p ordo-console --example e2e_door`). It verifies the
   service's tokens.
6. **The real `ordo-console`** on `http://localhost:4680`, beside the
   supervisor rather than under it. It serves the page, reaches the
   supervisor's socket (`ORDO_CONSOLE_SUPERVISOR_SOCKET`) and calls the
   door (`ORDO_CONSOLE_DOOR_URL`) with the person's token. No console key
   is made and nothing is linked.

The stack clears every `ORDO_*` variable before the supervisor starts,
because the deployment's revision 1 is built from them.

Build first: `cargo build -p ordo-console -p ordo-cli
-p ordo-identity-service -p ordo-supervisor`, and `cargo build -p
ordo-console --example e2e_door`.

The Playwright projects, in Chromium:

| Project | What it tests |
|---|---|
| `signin` | In order: signed out, the console sends the browser to the identity service; a new admin lands on Health and stays signed in over a reload; sign out and in; a recovery code, a forced new passkey and new codes, the old codes refused |
| `runtime` | In order: Health and Runtime on revision 1; a good change; one the settings check refuses, with nothing running touched; one that crashes and rolls back; a roll back from the list; a managed secret whose value no page or API answer shows; a killed process started again while `/health/ready` keeps answering 200 |
| `phone` | A Pixel 7: sign-in, Health, Runtime and Deployment people, none scrolling sideways |
| `health` | The background jobs on Health, over `ordo-host`'s own supervisor in the stand-in door: a healthy deployment shows its jobs; a second replica shows, with the leader's jobs marked; a job made to fail shows with its cause and what has stopped; one that works again is no longer listed |
| `deploys` | The door's health, then preview, apply, a second version and a roll back of the app |
| `tenants`, `settings`, `usage`, `people`, `shares`, `grantees`, `windows`, `versions` | One screen each, against the door |
| `identity` | A stack of its own (`stack-identity.sh`), whose door has an 8 second touch window (`E2E_DOOR_TOUCH_SECS`). Sign up by the first invite, pause a tenant with a reauth, invite a second admin, end their access |

A test that needs a reauth calls `letTouchAge()`, which moves the person's
last touch back in the identity service's store. It then counts the
reauths the page takes there.

Firefox runs `signin`, `identity` and `health`:
`E2E_BROWSER=firefox npx playwright test`.

Every step also fails on a CSP refusal or a page error. The projects of
the main stack share one deployment, so they run in order in one worker.
`windows` and `versions` use the 2 versions `deploys` stores.

Run it:

```
bash clients/ordo-console-web/e2e/run.sh
E2E_SKIP_BUILD=1 bash clients/ordo-console-web/e2e/run.sh --project=phone
```

Ports in use elsewhere: set `E2E_CONSOLE_PORT`, `E2E_HOST_PORT`,
`E2E_DOOR_PORT` and `E2E_IDENTITY_PORT`; for the identity stack,
`E2E_ID_CONSOLE_PORT`, `E2E_ID_DOOR_PORT` and `E2E_ID_PORT` (4683, 4684,
4685). Playwright starts both stacks whichever project runs.

It needs Rust, Node 20 or later and PostgreSQL binaries, as above. The
artifact `console-e2e-report` holds the report, traces and
`.stack/console.log`.

## Two deployments: notes v2 and note_viewer

Notes v2 and note_viewer share sign-in and data. Their end-to-end tests
live in `examples/note-viewer/e2e/`. The workflow is
`.github/workflows/federation-e2e.yml`, a check of its own named
`federation e2e`, so the notes run stays short and a federation failure
shows under its own name (owner, 2026-11-17).

It runs on a push to `bleeding` when the change reaches either example,
the identity service, ordo-host or ordo-cli. It runs in full on a pull
request to `main` and nightly, after the console suite.

The stack is `examples/note-viewer/e2e/stack.sh`. It starts, in order:

1. **Postgres**: one database for both apps, plus one for the identity
   service. It makes two login roles, `notes_app` and `viewer_app`. Each
   owns one schema, `notes` and `viewer`, and nothing else.
2. **HTTPS in front** (`tls-front.mjs`). An OIDC issuer and an app's
   callback must be https. It serves the test certificate for `localhost`
   and forwards to the plain http servers below.
3. **The identity service** on `https://localhost:4791`. `notes` and
   `viewer` are registered before it starts, each with open sign-up and
   its callback as the return URL.
4. **notes v2** on `http://localhost:4740`, as `notes_app` in schema
   `notes`. People sign in through the service (connection `accounts`).
   The deployment's own space admits anyone who signs in, as an editor.
   `grant note_viewer as itself` opens `myNotes` and `publicNotes`
   to `viewer` (`ORDO_GRANTEE_NOTE_VIEWER_CLIENT=viewer`).
5. **note_viewer** on `http://localhost:4750`, as `viewer_app` in schema
   `viewer`. It reads notes v2 only through notes v2's door
   (`ORDO_PEER_NOTES_URL`); its role is granted nothing in `notes`. People
   sign in through the same service. Each door is its own deployment at the
   service (`ORDO_IDENTITY_DEPLOYMENT` `notes` and `viewer`). Its first
   apply is `--direct`, which checks its `peer notes` block against notes
   v2's grant and registers no key. So the stack prints the viewer's
   grantee key with `ordo peers key --direct` and registers it with
   `ordo-identity-service deployment grantee-key viewer <key>` first, as
   the service's admin does.
6. **The two pages**: notes v2 on `http://localhost:5290`, built with
   `VITE_ORDO_SPACE=system`, and note_viewer on `http://localhost:5291`.

The Playwright projects:

| Project | What it tests |
|---|---|
| `door` | The viewer's door shows the key `ordo peers key --direct` printed. The service's admin removes it, and a `--direct` apply is refused, naming `std.peer.registerKey` and `ordo peers key --direct`. The developer registers it with `std.peer.registerKey`, and an apply through the door then checks the `peer notes` block against notes' grant and shows the version notes serves |
| `api` | Postgres refuses `viewer_app` every `notes` table, and `notes_app` the viewer's schema. The viewer's door, with no token, answers only notes tagged `public` (notes' `publicNotes`, called as the viewer itself) and refuses `myNotes`. The viewer's release check names notes and its release, as it came through the door; notes' check names no grantee (G10) |
| `browser` | In order: Ada signs up openly from notes v2 and writes a public and a private note. Signed out, note_viewer shows the public one only. She signs in to note_viewer with the same passkey and sees both, and a reload keeps her signed in. Bo signs up from notes v2 and sees his own note and the public one, never Ada's private one. Cy signs up from note_viewer, holds nothing in notes v2, and sees no private note |
| `spaces` | notes v2's developer makes 3 tenants (`ordo space create`): Ada owns red and blue, someone else gray. On note_viewer's page Ada sees her spaces listed (`std.person.tenants` through `peer notes`), picks red and sees red's note, picks blue and sees blue's, and a reload keeps the choice. A link naming gray shows notes v2's refusal by name, with the space, the peer and the fix (G11). Tia signs up at note_viewer only, so she holds no seat in notes v2's own space; the developer makes her a tenant, and the picker lists it and reads it (ask 37). Each tenant is a database of its own, so `stack.sh` gives notes v2's role `CREATEDB` and drops the last run's tenant databases |
| `service` | A routine reads notes v2 as note_viewer itself (`plan-federation-service-spaces.md` I7). Ada owns 2 tenants at notes v2, green and plum, each with a public note, and a team at note_viewer; the developers make them. On note_viewer's page she lets her team in at green (`std.peer.setGrantee`) and pins its note; the routine `readPins` reads it and "Pinned notes" shows its title. She pins plum's note and never lets the team in there: plum's row stays unread while green's is read on later runs. She turns green off: its pin is not read again, and a new title at notes v2 never shows. It waits for the routine's clock (`every 10s`). `stack.sh` gives `viewer_app` `CREATEDB` too, for the team |
| `v3` | notes v3 applied over v2 with both pages open: the viewer reads every note through the move |
| `rename` | notes renames `title` to `heading` (0.3.1). Both ops the viewer reads keep answering `title`, so both lists read through the rename with no change to the viewer |
| `orphans` | notes stops declaring `tags` (0.3.3) and opens only `myNotes`. Each list shows its refusal by name, the field or the op; the viewer stops reading `tags` and calling `publicNotes`, as its apply's grant check asks, and the person's list shows again |
| `seal` | notes seals `body` (0.3.4, `std sealed`) through its door: the plan is not refused, the table holds no plaintext, and the viewer shows the body |
| `narrowed` | notes takes `myNotes` off its grant (0.3.5): its apply names the grantee it breaks, and the viewer's page shows the door's refusal naming the op and the grant. With no apply of its own, the viewer's door (`std.deployment.versions`, `linked`) shows notes serving 0.3.5 and `myNotes` as a break, through its live read of notes' grant (G10) |

Chromium refuses a passkey on a page with a certificate error. The
`browser` project tells Chromium to trust the test leaf's key, by its SPKI
hash, and nothing else (`playwright.config.ts`).

Run it:

```
cargo build -p ordo-host -p ordo-cli -p ordo-identity-service
(cd examples/notes-v2/web && npm ci)
(cd examples/note-viewer/web && npm ci)
cd examples/note-viewer/e2e && npm ci && npx playwright test
```

Without `ORDO_PG_HOST` the stack starts and destroys its own Postgres.
With it (and `_PORT`, `_USER`, `_PASSWORD`), it uses that server, and the
user must be able to create roles and databases. Ports in use elsewhere:
set `E2E_IDENTITY_PORT`, `E2E_NOTES_PORT` and `E2E_VIEWER_PORT` (each
https front is the next port up), `E2E_NOTES_PAGE_PORT` and
`E2E_VIEWER_PAGE_PORT`. `E2E_NO_PAGES=1 bash stack.sh` starts everything
but the pages, for poking at the doors with curl. The artifact
`federation-e2e-report` holds the traces and `.stack/*.log`.

## Marketing site

`examples/marketing-site/e2e` runs the real public site against a throwaway
database. Install the web and e2e packages with `npm ci`, then run
`npm test` from the e2e directory. That is 2 runs, each on its own stack:
`api` and `browser` (Chromium), then `firefox` with `E2E_BROWSER=firefox`.
The stack's passkey owner is enrolled by the browser under test, and the real
console takes its first owner once, so the browsers cannot share a stack. See
the example README for ports, PostgreSQL and binary overrides.

Passkeys come from `examples/e2e-shared/passkeys.ts`: Chromium's DevTools test
authenticator, and in Firefox Playwright's stand-in for `navigator.credentials`.

The stack applies `site.ordo`, creates an owner through guest sign-in,
restarts with that owner and runs `dev/seed`. Its private product sentinel
must stay out of all public responses. Shutdown sends TERM and waits for
each host so instrumented binaries can write their profiles.

`examples-e2e.yml` runs the marketing site. Its `coverage` input builds with
LLVM instrumentation and uploads `lcov-marketing-site`. The coverage helper
is shared with increment 0. Merging that report into the overall ratchet
requires the increment 0 coverage workflow integration.

The marketing stack now starts 2 host replicas, A on 4850 and B on 4851.
`E2E_DOOR_B_PORT` overrides B. The cache tests use the stack's `psql` path
and database settings to lock an entity's table (`e2e/tests/reads.ts`). An
answer that comes while the table is locked did not read it, and a read is
seen waiting for the lock. Scan counters cannot show this: `usage.rollup`
counts each entity's rows too, once a minute on this stack. Both hosts must
flush coverage profiles. The identity service listens on 4852
(`E2E_IDENTITY_PORT`), where the stack's deployment owner, a machine key,
signs in.

The marketing suite also exercises `/studio`. Its throwaway stack enables the
local blob store and registers a virtual passkey owner, whom the deployment owner admits. The browser tests use real passkey sign-in, live enquiries, campaign
assets and reminders, editorial approval, and invitations. Test credentials
are kept only under the ignored stack directory. The bootstrap origin is
separate so Playwright cannot mistake early startup for a ready test stack.

### The shopfront suite

`examples/shopfront/e2e` drives the login page, the shop and the staff console
in Chromium and Firefox, in the job `shopfront e2e` of `examples-e2e.yml`. Its
stack is one door on 4860, the identity service on 4864 and the pages on 5400
to 5402. It runs `dev/seed.mjs`, so every order the seed places covers
`placeOrder` with a list. A test makes a member staff with
`seed.mjs make-staff`. The coverage run leaves this suite out.

### Routine runs on 2 replicas

`e2e/tests/api/routine-runs.spec.ts` guards change-triggered routine runs.
Its fixture is `stampPageEdits` in `site.ordo`, which adds 1 to a page edit
each time it runs for it: 1 is right, 2 is a change run twice, 0 a change
lost. Each test boots its own stack with its own trigger timings, and makes a
tenant, because routines do not run in `system`. The after-a-prune case sets
`ORDO_LOG_UNDO_HORIZON_SECS` to 60 and waits that long.

- Alone, with no browser: `npx playwright test -c playwright.runs.config.ts`.
  `E2E_NO_BROWSER=1` is how the stack skips the passkey owner.
- The whole suite runs the same file in its `api` project.
- A push to `bleeding` that reaches the marketing suite runs it in its own job,
  `marketing-site routine runs e2e`.
- Repeat it on CI: `gh workflow run examples-e2e.yml --ref <branch> -f runs_repeat=5`.
- Both marketing jobs run 2 replicas, and end with `scripts/ci-pg-deadlocks.sh`,
  which fails the job if the Postgres log holds `deadlock detected`. Any other
  job that runs 2 or more replicas ends with the same script.

### Marketing lifecycle profile

The marketing suite also runs the real console against its real host, with a
real supervisor owning the identity service and a third host. People sign in at
the service. Build `ordo-host`, `ordo-cli`, `ordo-console`, `ordo-supervisor`
and `ordo-identity-service`, and run `npm ci` in
`clients/ordo-console-web` before starting this profile. This is distinct from
the console suite's stand-in door fixtures described above.

The default ports are 5392 (console), 5393 (supervised host), 5394
(supervisor health) and 5395 (identity service). `console-stack.sh` reads the private host configuration
written by `stack.sh`; neither configuration file is an uploaded artifact.
Only the supervised fixture host is restarted by the Runtime journey.
Coverage launchers exec the real child binaries and retain their process IDs
across restarts so missing LLVM profiles fail reporting.

The coverage artifacts now include raw LLVM JSON, toolchain details and source
provenance. They remain setup-inclusive. See `coverage/web-outcomes.md` for the
implemented journeys, executed evidence and outstanding outcomes.

Full marketing CI also starts the disposable SeaweedFS profile through
`examples/marketing-site/e2e/s3-fixture.sh`. `E2E_S3_ENDPOINT` enables the host's
supported attached-bucket configuration with a private credential directory.
The default store remains local, allowing one journey to verify both stores
and retention across attachment changes. The test controls only the container
named `ordo-marketing-s3`; production services are never fault-injected.
