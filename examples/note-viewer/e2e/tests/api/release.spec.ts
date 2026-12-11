/**
 * The release check's peers and consumers, through the door
 * (plan-evolution-federation.md §5, step F6; owner ruling 2026-11-23, Q16;
 * plan-federation-grants.md §6, step G8).
 *
 * The viewer keeps the version and release notes v2 answered, at its
 * apply and through its live read of notes v2's grant (step G10).
 * `ordo release-check --direct` run as note_viewer names its peer `notes`
 * and that release. notes v2 keeps nothing about its consumers (owner,
 * 2026-11-30, ask 29), so its check names none. Neither fails the check,
 * and neither app reads the other's database for it.
 *
 * A regression looks like a viewer's check that leaves out the peer or
 * names no release for it, or a granter that keeps a consumer's release.
 */

import { expect, test } from '@playwright/test';
import { ordoAs, sqlAs } from '../support.js';

interface Neighbour {
  kind: string;
  name: string;
  at: string;
  release: string | null;
  otherRelease: boolean;
}

function neighbours(app: 'notes' | 'viewer'): { release: string; neighbours: Neighbour[] } {
  const r = ordoAs(app, ['release-check', '--direct', '--json']);
  expect([0, 1], `${r.out}\n${r.err}`).toContain(r.code);
  return JSON.parse(r.out) as { release: string; neighbours: Neighbour[] };
}

test('the viewer’s release check names its peer notes and the release it answered', () => {
  const report = neighbours('viewer');
  const peer = report.neighbours.find((n) => n.kind === 'peer' && n.name === 'notes');
  expect(peer, JSON.stringify(report.neighbours)).toBeDefined();
  expect(peer?.at).toBe('notes');
  // One build runs both, so the peer is on this release.
  expect(peer?.release).toBe(report.release);
  expect(peer?.otherRelease).toBe(false);
});

test('notes v2’s release check names no consumer: the granter keeps nothing about one', () => {
  const report = neighbours('notes');
  const consumers = report.neighbours.filter((n) => n.kind === 'consumer');
  expect(consumers, JSON.stringify(report.neighbours)).toEqual([]);
});

test('neither role is granted the other’s release table', () => {
  expect(() => sqlAs('viewer_app', 'SELECT release FROM notes."$ordorelease"')).toThrow(/permission denied|does not exist/);
  expect(() => sqlAs('notes_app', 'SELECT release FROM viewer."$ordorelease"')).toThrow(/permission denied|does not exist/);
});
