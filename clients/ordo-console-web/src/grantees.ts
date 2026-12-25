/**
 * The Grantees screen's calls (docs/plan-federation-service-spaces.md I8):
 * a tenant's list of the calling spaces of other deployments it let in,
 * and turning a row on or off. The console server reaches the deployment
 * through its one client to the door.
 */

import { get, post } from './api';

/** One row of `std.space.grantees`. */
export interface GranteeRow {
  /** The grantee deployment's handle at the identity service. */
  grantee: string;
  /** The calling space in the grantee deployment. */
  from: string;
  on: boolean;
  /** Who last set the row: a member of the tenant. */
  by: string;
  /** When, in seconds. */
  at: number;
}

export interface TenantGrantees {
  tenant: string;
  grantees: GranteeRow[];
}

export const listGrantees = (tenant: string) =>
  get<TenantGrantees>(`grantees?tenant=${encodeURIComponent(tenant)}`);

export const setGrantee = (tenant: string, row: { grantee: string; from: string; on: boolean }) =>
  post<{ row: GranteeRow & { outcome: string } }>('grantees/set', { tenant, ...row });

/** Only an owner of a tenant turns a row on or off (`setGrantee` is owner-only). */
export const mayChange = (yourRole: string | null) => yourRole === 'owner';
