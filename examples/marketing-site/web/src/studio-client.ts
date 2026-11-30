import { DescriptorClient, parseInterface, withPlatformOps, OrdoRefusal } from '@hominemai/ordo-react';
import { doorRequest, readBody, refusalOf } from '@hominemai/ordo-sdk/core/door.js';
import type { Params, Row } from '@hominemai/ordo-sdk/core/client.js';
import { DOOR } from './config.js';
import type { Session } from './session.js';

export async function studioClient(session: Session): Promise<DescriptorClient> {
  const response = await doorRequest({ baseUrl: DOOR, timeoutOption: 'callTimeoutMs' }, `${DOOR}/interface`, {
    headers: { Authorization: `Bearer ${await session.token()}`, 'X-Ordo-Space': session.space },
  });
  if (!response.ok) throw await refusalOf(response, 'interface');
  const body = await readBody(response);
  return new DescriptorClient({
    baseUrl: DOOR,
    space: session.space,
    token: () => session.token(),
    iface: withPlatformOps(
      parseInterface(body),
      'std.space.invite',
      'std.space.invitations',
      'std.space.revokeInvitation',
      'std.space.setRole',
      'std.space.suspend',
      'std.space.reinstate',
      'std.space.leave',
    ),
  });
}

export async function commit(client: DescriptorClient, session: Session, name: string, params: Params) {
  try {
    return await client.commit(name, { params });
  } catch (error) {
    if (!(error instanceof OrdoRefusal) || error.refusal.code !== 'presence_required') throw error;
    await session.stepUp();
    return client.commit(name, { params });
  }
}

export function message(error: unknown): string {
  if (error instanceof OrdoRefusal) {
    if (error.refusal.code === 'cas_miss')
      return 'Someone changed this record. Close the editor, refresh, and review the latest version before saving again.';
    if (error.refusal.code === 'access_denied' || error.refusal.code === 'access_guard')
      return 'Your account does not have access to this action. Ask a studio owner for access.';
  }
  return error instanceof Error ? error.message : 'The action could not be completed. Please try again.';
}

export interface WorkspaceChoice { space: string; name: string | null; role: string | null; status: string }
export async function workspaces(session: Session): Promise<WorkspaceChoice[]> {
  const response = await doorRequest({ baseUrl: DOOR, timeoutOption: 'callTimeoutMs' }, `${DOOR}/op/std.person.tenants`, {
    headers: { Authorization: `Bearer ${await session.token()}`, 'X-Ordo-Space': session.space },
  });
  if (!response.ok) throw await refusalOf(response, 'std.person.tenants');
  const body = await readBody(response) as { rows: WorkspaceChoice[] };
  return body.rows;
}

/** Only the explicit tenant operations used by the data panel. */
export async function workspaceData(session: Session, action: 'export' | 'import' | 'attach' | 'detach', params: Params) {
  const name = { export: 'std.space.export', import: 'std.space.import', attach: 'std.space.attachBucket', detach: 'std.space.detachBucket' }[action];
  return tenantCall(session, name, params);
}

export interface MemberChoice { member: string; principal: string; name: string | null }
/** Every member of `space`, following each keyset page of `std.space.members`. */
export async function membersOf(session: Session, space: string): Promise<MemberChoice[]> {
  const all: MemberChoice[] = [];
  let after = '';
  for (;;) {
    const url = `${DOOR}/op/std.space.members${after ? `?after=${encodeURIComponent(after)}` : ''}`;
    const response = await doorRequest({ baseUrl: DOOR, timeoutOption: 'callTimeoutMs' }, url, {
      headers: { Authorization: `Bearer ${await session.token()}`, 'X-Ordo-Space': space },
    });
    if (!response.ok) throw await refusalOf(response, 'std.space.members');
    const rows = (await readBody(response) as { rows: MemberChoice[] }).rows;
    const fresh = rows.filter(r => !all.some(a => a.member === r.member));
    if (fresh.length === 0) return all;
    all.push(...fresh);
    after = fresh[fresh.length - 1]!.member;
  }
}

export async function tenantConnections(session: Session, action: 'list' | 'add' | 'update' | 'retire', params: Params = {}) {
  const name = { list: 'std.space.connections', add: 'std.space.addConnection', update: 'std.space.updateConnection', retire: 'std.space.retireConnection' }[action];
  return tenantCall(session, name, params, action === 'list');
}

async function tenantCall(session: Session, name: string, params: Params, read = false): Promise<Row[]> {
  const idempotency = crypto.randomUUID();
  async function send(): Promise<Row[]> {
    const response = await doorRequest({ baseUrl: DOOR, timeoutOption: 'callTimeoutMs' }, `${DOOR}/op/${name}`, {
      method: read ? 'GET' : 'POST',
      headers: { Authorization: `Bearer ${await session.token()}`, 'X-Ordo-Space': session.space,
        'Content-Type': 'application/json', 'Idempotency-Key': idempotency },
      ...(read ? {} : { body: JSON.stringify(params) }),
    });
    if (!response.ok) throw await refusalOf(response, name);
    return (await readBody(response) as { rows: Row[] }).rows;
  }
  try { return await send(); }
  catch (error) {
    if (!(error instanceof OrdoRefusal) || error.refusal.code !== 'presence_required') throw error;
    await session.stepUp();
    return send();
  }
}
