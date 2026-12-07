/**
 * The space at another deployment a call's peer reads are made in
 * (`docs/plan-federation-grants.md` §4; owner, 2026-12-06).
 *
 * A deployment that reads another through a `peer` block reads it in that
 * deployment's default space, the setting `ORDO_PEER_<NAME>_SPACE`, unless
 * the call names another. The app names it per peer, beside its own space:
 * `client.withPeerSpace('notes', id)`. It rides as `X-Ordo-Peer-Space:
 * notes=<id>`.
 *
 * The other deployment decides whether the signed-in person may read that
 * space, as for a direct call. A call made with nobody signed in reaches
 * only the default, and naming another is refused. The person's spaces
 * there are listed by its `std.person.tenants`, read through the `peer`
 * block like any other op.
 */

/** The header the door reads. */
export const PEER_SPACE_HEADER = 'X-Ordo-Peer-Space';

/** The space named at each peer, by the `peer` block's name. */
export type PeerSpaces = Readonly<Record<string, string>>;

const PEER_NAME = /^[a-z][a-z0-9]*$/;
const SPACE_ID = /^[A-Za-z0-9_-]{1,128}$/;

/**
 * `spaces` with `peer` set to `space`, or dropped when `space` is `null`
 * (the default again). Throws `TypeError` for a peer name or a space id the
 * door would refuse, so the mistake is found before the wire.
 */
export function withPeerSpace(spaces: PeerSpaces, peer: string, space: string | null): PeerSpaces {
  if (!PEER_NAME.test(peer)) {
    throw new TypeError(
      `"${peer}" is not a peer name: a \`peer\` block's name is a lowercase letter, then lowercase letters and digits`,
    );
  }
  const next: Record<string, string> = { ...spaces };
  if (space === null) {
    delete next[peer];
    return next;
  }
  if (!SPACE_ID.test(space)) {
    throw new TypeError(`"${space}" is not a space id: letters, digits, "_" and "-", at most 128`);
  }
  next[peer] = space;
  return next;
}

/** The header's value, or `undefined` when no peer is named. */
export function peerSpaceHeader(spaces: PeerSpaces | undefined): string | undefined {
  const pairs = Object.entries(spaces ?? {})
    .sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0))
    .map(([peer, space]) => `${peer}=${space}`);
  return pairs.length === 0 ? undefined : pairs.join(',');
}
