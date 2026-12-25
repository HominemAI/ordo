/**
 * The team side of the page: pinned notes.
 *
 * A tenant of note_viewer is a team. A team keeps a copy of public notes
 * from notes v2 (`pins`), which its routine `readPins` reads from notes v2
 * with nobody signed in. notes v2 answers only for a tenant whose owner let
 * the team in, with `std.peer.setGrantee`.
 */

import { WriteCall } from '@hominemai/ordo-sdk/core/call.js';
import type { OpSpec } from '@hominemai/ordo-sdk/core/spec.js';
import type { OrdoClient } from '@hominemai/ordo-sdk/core/client.js';

/**
 * `std.peer.setGrantee($peer, $space, $on)`: the platform's op, so the
 * program's generated client does not carry it. The same shape as its row
 * in ordo-react's platform table (`clients/ordo-react/src/platform.ts`).
 * Called in the team's space here by an owner of the team, it lets the team
 * in at the tenant `$space` of notes v2, for that person, or turns it off.
 */
const spec_setGrantee = {
  op: 'std.peer.setGrantee',
  version: 'platform',
  method: 'POST',
  kind: 'write',
  terminal: ['commit'],
  paged: false,
  singleRow: false,
  sync: null,
  order: null,
  refine: { tier: 'none', fields: [], decimals: [], types: {}, sealed: [], limits: null },
  casParam: null,
  params: [
    { name: 'peer', type: 'text', required: true, idEntity: null, enumValues: null, min: null, max: null, places: null },
    { name: 'space', type: 'text', required: true, idEntity: null, enumValues: null, min: null, max: null, places: null },
    { name: 'on', type: 'bool', required: true, idEntity: null, enumValues: null, min: null, max: null, places: null },
  ],
  refusals: ['access_denied', 'idempotency_in_flight', 'idempotency_mismatch', 'invalid_param', 'method_mismatch', 'missing_param', 'unknown_param'],
  standingError: null,
} as const satisfies OpSpec;

/** Let the team the client works in read `space` at notes v2, or stop it. */
export async function setGrantee(team: OrdoClient, space: string, on: boolean): Promise<void> {
  await new WriteCall(team, spec_setGrantee, { peer: 'notes', space, on }).commit();
}
