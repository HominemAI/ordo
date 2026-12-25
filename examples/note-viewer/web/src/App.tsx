/**
 * note_viewer's page: the notes notes v2 holds, read through a peer.
 *
 * - Everyone sees the public list: `publicNotes`, a public op, called with
 *   no token.
 * - "Sign in" goes through the identity service, the OIDC connection
 *   `VITE_ORDO_CONNECTION` (`accounts` by default). The service sends the
 *   person back here with `?handoff=`, and `/auth/complete` swaps it for a
 *   session. The sign-in arrives at the deployment's own space, where the
 *   deployment admits people (`VITE_ORDO_SPACE`, `system` by default).
 * - Signed in, `myNotes` lists every note the person may read in notes v2,
 *   read through notes v2's door for that person: notes v2's acl decides.
 * - Signed in, `mySpaces` lists the person's spaces in notes v2: its own
 *   space and each tenant they are in. Picking one reads "Your notes" in
 *   that space (`withPeerSpace('notes', id)`, the header
 *   `X-Ordo-Peer-Space`). The choice is kept in the address as
 *   `?notesSpace=`, so a reload or a link keeps it. notes v2 decides
 *   whether the person may read the space named, and refuses one they are
 *   not in by name.
 * - Signed in, the person's teams here are their tenants of note_viewer
 *   (`GET /auth/spaces`). In a tenant of notes v2 they own, an owner of a
 *   team lets that team in (`std.peer.setGrantee`) or turns it off, and
 *   pins public notes for the team (`pinNote`). "Pinned notes" shows the
 *   team's copy, which the routine `readPins` keeps from notes v2 with
 *   nobody signed in. The page reads it again every 5 seconds.
 * - A list notes v2 refuses shows the refusal in its own section.
 * - A reload resumes the sign-in through the door's renewal cookie.
 *
 * The token stays in memory. Only the binder waits in `sessionStorage` while
 * the browser is at the service.
 */

import { useEffect, useRef, useState, type ReactNode } from 'react';
import { call, type PasskeyEndpoint, type PasskeySession } from '@hominemai/ordo-sdk/auth/passkey.js';
import { result } from '@hominemai/ordo-sdk/auth/second-step.js';
import { resumeSession } from '@hominemai/ordo-sdk/auth/resume.js';
import { signOut } from '@hominemai/ordo-sdk/auth/session.js';
import { listSpaces, type ListedSpace } from '@hominemai/ordo-sdk/auth/share.js';
import { OrdoClient } from '@hominemai/ordo-sdk/core/client.js';
import {
  myNotes,
  mySpaces,
  pinNote,
  pinned,
  publicNotes,
  publicNotesIn,
  type MyNotesRow,
  type MySpacesRow,
  type PinNoteParams,
  type PinnedRow,
  type PublicNotesInRow,
  type PublicNotesRow,
} from './generated/ops.js';
import { CONNECTION, DOOR, SPACE } from './config.js';
import { setGrantee } from './team.js';

const BINDER_KEY = 'ordo-note-viewer.binder';
const endpoint: PasskeyEndpoint = { baseUrl: DOOR };

/** A token held in memory, renewed through the cookie when it is old. */
interface Held {
  token: string;
  expiresAt: number;
}

function keep(done: PasskeySession): Held {
  return { token: done.token, expiresAt: done.expiresAt };
}

const SPACE_KEY = 'ordo-note-viewer.notesSpace';

function stored(key = BINDER_KEY): string | null {
  try {
    return sessionStorage.getItem(key);
  } catch {
    return null;
  }
}

function store(value: string | null, key = BINDER_KEY): void {
  try {
    if (value === null) sessionStorage.removeItem(key);
    else sessionStorage.setItem(key, value);
  } catch {
    // Nothing kept: the person signs in again.
  }
}

/** The space in notes v2 the page reads "Your notes" in, from the address. */
const NOTES_SPACE = 'notesSpace';

function chosenSpace(): string | null {
  return new URLSearchParams(window.location.search).get(NOTES_SPACE);
}

/** Keep the chosen space in the address, without a new history entry. */
function keepSpace(space: string | null): void {
  const url = new URL(window.location.href);
  if (space === null) url.searchParams.delete(NOTES_SPACE);
  else url.searchParams.set(NOTES_SPACE, space);
  window.history.replaceState(null, '', url);
}

/** This page's address with no query, where the service sends people back. */
function here(): string {
  return `${window.location.origin}${window.location.pathname}`;
}

/** Back from the identity service: the session, or null when this is not a return. */
async function returned(): Promise<PasskeySession | null> {
  const q = new URLSearchParams(window.location.search);
  const handoff = q.get('handoff');
  const error = q.get('error');
  if (handoff === null && error === null) return null;
  const binder = stored();
  store(null);
  window.history.replaceState(null, '', here());
  keepSpace(stored(SPACE_KEY));
  store(null, SPACE_KEY);
  if (error !== null) throw new Error(`Sign-in did not finish: ${error}.`);
  if (binder === null) throw new Error('Sign-in did not start in this tab. Press Sign in again.');
  const r = result(
    await call(endpoint, '/auth/complete', { method: CONNECTION, kind: 'handoff', handoff, binder, space: SPACE }),
  );
  if (r.kind !== 'session') throw new Error('This deployment asks for a second step, which this page does not offer.');
  const admitted = r.session.admission?.outcome;
  if (admitted !== 'admitted' && admitted !== 'already-member') {
    throw new Error('You are signed in, but this deployment did not let you in.');
  }
  return r.session;
}

export function App() {
  const [held, setHeld] = useState<Held | null>(null);
  const [checked, setChecked] = useState(false);
  const [open, setOpen] = useState<readonly PublicNotesRow[] | null>(null);
  const [mine, setMine] = useState<readonly MyNotesRow[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  // Each list's own refusal, shown in its section: notes v2 may refuse one
  // list and answer the other (its grant, a field it no longer has).
  const [openError, setOpenError] = useState<string | null>(null);
  const [mineError, setMineError] = useState<string | null>(null);
  const [spaces, setSpaces] = useState<readonly MySpacesRow[] | null>(null);
  const [spacesError, setSpacesError] = useState<string | null>(null);
  // The space in notes v2 "Your notes" is read in; null is notes v2's
  // default space (the setting ORDO_PEER_NOTES_SPACE).
  const [notesSpace, setNotesSpace] = useState<string | null>(chosenSpace);
  // The person's teams here: their tenants of note_viewer. The first one is
  // the team the page pins for.
  const [teams, setTeams] = useState<readonly ListedSpace[] | null>(null);
  const [pins, setPins] = useState<readonly PinnedRow[] | null>(null);
  const [pinsError, setPinsError] = useState<string | null>(null);
  // What the last let-in, turn-off or pin answered, for the status line.
  const [said, setSaid] = useState<string | null>(null);
  const [tick, setTick] = useState(0);
  const [pinnable, setPinnable] = useState<readonly PublicNotesInRow[] | null>(null);
  const [pinnableError, setPinnableError] = useState<string | null>(null);

  // The public list, with no token.
  useEffect(() => {
    publicNotes(new OrdoClient({ baseUrl: DOOR, space: SPACE }))
      .rows()
      .then(setOpen, (e: unknown) => setOpenError(String(e)));
  }, []);

  // A return from the service, or a sign-in this browser still holds.
  useEffect(() => {
    let alive = true;
    (async () => {
      const done = (await returned()) ?? (await resumeSession(endpoint));
      // A return from the service puts the chosen space back in the address.
      if (alive) setNotesSpace(chosenSpace());
      if (alive && done) setHeld(keep(done));
    })()
      .catch((e: unknown) => alive && setError(e instanceof Error ? e.message : String(e)))
      .finally(() => alive && setChecked(true));
    return () => {
      alive = false;
    };
  }, []);

  // The token as last renewed, for calls made after this render.
  const latest = useRef<Held | null>(null);
  latest.current = held;
  async function token(): Promise<string> {
    const now = latest.current;
    if (!now) throw new Error('Not signed in.');
    if (now.expiresAt - Date.now() / 1000 > 30) return now.token;
    const done = await resumeSession(endpoint);
    if (!done) throw new Error('Your sign-in ended. Sign in again.');
    latest.current = keep(done);
    return done.token;
  }

  // Signed in: the person's spaces in notes v2, read once per sign-in.
  const signedIn = held !== null;
  useEffect(() => {
    if (!signedIn) {
      setSpaces(null);
      return;
    }
    mySpaces(new OrdoClient({ baseUrl: DOOR, space: SPACE, token }))
      .rows()
      .then(setSpaces, (e: unknown) => setSpacesError(String(e)));
  }, [signedIn]);

  // Signed in: the person's teams here, read once per sign-in.
  useEffect(() => {
    if (!signedIn) {
      setTeams(null);
      return;
    }
    token()
      .then((t) => listSpaces(endpoint, t))
      .then(
        (rows) => setTeams(rows.filter((r) => r.via === 'member')),
        (e: unknown) => setPinsError(String(e)),
      );
  }, [signedIn]);

  const team = teams?.[0] ?? null;
  const teamClient = (space: string) => new OrdoClient({ baseUrl: DOOR, space, token });

  // The team's pinned notes, read again every 5 seconds: the routine
  // writes them with nobody watching.
  useEffect(() => {
    if (!team) {
      setPins(null);
      return;
    }
    let alive = true;
    pinned(teamClient(team.space))
      .rows()
      .then(
        (rows) => {
          if (!alive) return;
          setPins(rows);
          setPinsError(null);
        },
        (e: unknown) => alive && setPinsError(String(e)),
      );
    const again = window.setTimeout(() => setTick((n) => n + 1), 5_000);
    return () => {
      alive = false;
      window.clearTimeout(again);
    };
  }, [team?.space, tick]);

  async function letIn(on: boolean) {
    if (!team || !notesSpace) return;
    setSaid(null);
    try {
      await setGrantee(teamClient(team.space), notesSpace, on);
      setSaid(
        on
          ? `${teamName(team)} may now read the public notes of this space.`
          : `${teamName(team)} no longer reads this space.`,
      );
    } catch (e) {
      setSaid(`Not changed: ${String(e)}`);
    }
  }

  // The public notes of the chosen space at notes v2, for the person: what
  // they may pin. Read again when they pick another space.
  useEffect(() => {
    if (!team || !notesSpace) {
      setPinnable(null);
      return;
    }
    let alive = true;
    setPinnable(null);
    setPinnableError(null);
    publicNotesIn(teamClient(team.space).withPeerSpace('notes', notesSpace))
      .rows()
      .then(
        (rows) => alive && setPinnable(rows),
        (e: unknown) => alive && setPinnableError(String(e)),
      );
    return () => {
      alive = false;
    };
  }, [team?.space, notesSpace]);

  async function pin(note: NoteRow) {
    if (!team || !notesSpace) return;
    setSaid(null);
    try {
      await pinNote(teamClient(team.space), {
        tenant: notesSpace,
        note: note.id as PinNoteParams['note'],
      }).commit();
      setSaid(`Pinned ${note.title} for ${teamName(team)}.`);
      setTick((n) => n + 1);
    } catch (e) {
      setSaid(`Not pinned: ${String(e)}`);
    }
  }

  // Signed in: every note this person may read in the chosen space of notes
  // v2. Read again when the person picks another space.
  useEffect(() => {
    if (!signedIn) {
      setMine(null);
      return;
    }
    let alive = true;
    setMine(null);
    setMineError(null);
    const client = new OrdoClient({ baseUrl: DOOR, space: SPACE, token }).withPeerSpace('notes', notesSpace);
    myNotes(client)
      .rows()
      .then(
        (rows) => alive && setMine(rows),
        (e: unknown) => alive && setMineError(String(e)),
      );
    return () => {
      alive = false;
    };
  }, [signedIn, notesSpace]);

  function pick(space: string | null) {
    keepSpace(space);
    setNotesSpace(space);
  }

  async function signIn() {
    setError(null);
    try {
      const begun = await call(endpoint, '/auth/begin', { method: CONNECTION, return_to: here() });
      const redirect = begun['redirect'];
      const binder = begun['binder'];
      if (typeof redirect !== 'string' || typeof binder !== 'string') throw new Error('The door gave no address to go to.');
      store(binder);
      store(notesSpace, SPACE_KEY);
      window.location.assign(redirect);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  }

  async function leave() {
    if (held) await signOut(endpoint, held.token).catch(() => undefined);
    setHeld(null);
  }

  return (
    <main>
      <header>
        <h1>Note viewer</h1>
        {checked &&
          (held ? (
            <button type="button" onClick={() => void leave()}>
              Sign out
            </button>
          ) : (
            <button type="button" onClick={() => void signIn()}>
              Sign in
            </button>
          ))}
      </header>
      {error && <p role="alert">{error}</p>}

      <section aria-labelledby="public-heading">
        <h2 id="public-heading">Public notes</h2>
        <p>Notes tagged “public” in notes v2. Anyone can read them here.</p>
        {openError ? (
          <p role="alert">{openError}</p>
        ) : (
          <Notes rows={open} label="Public notes" empty="No public notes yet." />
        )}
      </section>

      {held && (
        <section aria-labelledby="spaces-heading">
          <h2 id="spaces-heading">Your spaces in notes v2</h2>
          {spacesError ? (
            <p role="alert">{spacesError}</p>
          ) : spaces === null ? (
            <progress aria-label="Loading your spaces" />
          ) : (
            <Spaces rows={spaces} chosen={notesSpace} pick={pick} />
          )}
        </section>
      )}

      {held && (
        <section aria-labelledby="mine-heading">
          <h2 id="mine-heading">Your notes</h2>
          <p>
            Every note you can read in {notesSpace ? <>the space <code>{notesSpace}</code> of</> : 'the default space of'}{' '}
            notes v2: your own and the ones shared with you.
          </p>
          {team && notesSpace && (
            <div role="group" aria-labelledby="letin-heading">
              <h3 id="letin-heading">Pinning for {teamName(team)}</h3>
              <p>
                Let {teamName(team)} read the public notes of this space, with nobody signed in. Every member of the
                team then sees what is pinned. You must own this space and the team.
              </p>
              <button type="button" onClick={() => void letIn(true)}>
                Let {teamName(team)} in
              </button>{' '}
              <button type="button" onClick={() => void letIn(false)}>
                Turn it off
              </button>
            </div>
          )}
          <p role="status">{said}</p>
          {mineError ? (
            <p role="alert">{mineError}</p>
          ) : (
            <Notes rows={mine} label="Your notes" empty="You have no notes in notes v2 yet." />
          )}
        </section>
      )}

      {held && team && notesSpace && (
        <section aria-labelledby="pinnable-heading">
          <h2 id="pinnable-heading">Public notes to pin</h2>
          <p>The notes tagged “public” in this space. note_viewer reads only these with nobody signed in.</p>
          {pinnableError ? (
            <p role="alert">{pinnableError}</p>
          ) : (
            <Notes
              rows={pinnable}
              label="Public notes to pin"
              empty="This space has no public notes."
              action={(n) => (
                <button type="button" onClick={() => void pin(n)}>
                  Pin {n.title} for {teamName(team)}
                </button>
              )}
            />
          )}
        </section>
      )}

      {team && (
        <section aria-labelledby="pinned-heading">
          <h2 id="pinned-heading">Pinned notes</h2>
          <p>
            {teamName(team)}’s public notes from notes v2, read by note_viewer every 10 seconds. A space that has not
            let the team in, or turned it off, is not read.
          </p>
          {pinsError ? <p role="alert">{pinsError}</p> : <Pins rows={pins} />}
        </section>
      )}
    </main>
  );
}

/** A team's name, or its id when it has none. */
function teamName(t: ListedSpace): string {
  return t.name ?? t.space;
}

interface NoteRow {
  readonly id: string;
  readonly title: string;
  readonly body: string;
}

function Notes(props: {
  rows: readonly NoteRow[] | null;
  label: string;
  empty: string;
  action?: ((n: NoteRow) => ReactNode) | undefined;
}) {
  if (props.rows === null) return <progress aria-label={`Loading ${props.label.toLowerCase()}`} />;
  if (props.rows.length === 0) return <p>{props.empty}</p>;
  return (
    <ul aria-label={props.label}>
      {props.rows.map((n) => (
        <li key={n.id}>
          <h3>{n.title}</h3>
          {n.body && <p>{n.body}</p>}
          {props.action?.(n)}
        </li>
      ))}
    </ul>
  );
}

/** The team's pinned notes: the copy the routine wrote, and when it read it. */
function Pins(props: { rows: readonly PinnedRow[] | null }) {
  if (props.rows === null) return <progress aria-label="Loading pinned notes" />;
  if (props.rows.length === 0) return <p>Nothing is pinned yet.</p>;
  return (
    <ul aria-label="Pinned notes">
      {props.rows.map((p) => (
        <li key={p.id}>
          <h3>{p.title || 'Not read from notes v2 yet'}</h3>
          {p.body && <p>{p.body}</p>}
          <p>
            From <code>{p.tenant}</code>.{' '}
            {p.seen ? (
              <>
                Read at <time dateTime={p.seen}>{p.seen}</time>.
              </>
            ) : (
              'Not read yet.'
            )}
          </p>
        </li>
      ))}
    </ul>
  );
}

/**
 * The person's spaces in notes v2, one choice at a time. notes v2's own
 * space has no name; a guest seat has no role.
 */
function Spaces(props: {
  rows: readonly MySpacesRow[];
  chosen: string | null;
  pick: (space: string | null) => void;
}) {
  const own = props.rows.find((r) => !r.name);
  // The default is notes v2's own space; naming it is the same read.
  const current = props.chosen ?? own?.tenant ?? null;
  return (
    <fieldset>
      <legend>Read your notes in</legend>
      {props.rows.map((r) => (
        <label key={r.tenant}>
          <input
            type="radio"
            name="notes-space"
            value={r.tenant}
            checked={current === r.tenant}
            onChange={() => props.pick(r === own ? null : r.tenant)}
          />
          {r.name || 'notes v2’s own space'}
          {r.role ? ` (${r.role})` : ' (guest)'}
        </label>
      ))}
    </fieldset>
  );
}
