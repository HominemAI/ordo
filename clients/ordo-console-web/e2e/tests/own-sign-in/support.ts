/**
 * What only the console's own sign-in needs: the setup code, `ordo console
 * recover`, the codes screen, and the link of the console's key to the
 * deployment. The stack is stack.sh with E2E_SIGN_IN=own.
 *
 * This folder goes with the console key: removing the key and the console's
 * own sign-in deletes `tests/own-sign-in`, its projects and its web server
 * in playwright.config.ts, and the `own` branch of stack.sh.
 */

import { execFileSync } from 'node:child_process';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { expect, type Page } from '@playwright/test';
import { readStack, signedIn, type PasskeyDevice, type Stack } from '../support';

/** The running stack with the console's own sign-in. */
export function stack(): Stack {
  return readStack(process.env['E2E_OWN_STATE'] ?? fileURLToPath(new URL('../../.stack-own', import.meta.url)));
}

/** The first-run setup code the console wrote to its data folder. */
export function setupCode(): string {
  return readFileSync(`${stack().data}/setup-code`, 'utf8').trim();
}

const CODE = /[0-9A-Z]{4}(?:-[0-9A-Z]{4}){5}/;

/** `ordo console recover`, as a deployment owner runs it inside the image. */
export function recoverCode(): string {
  const s = stack();
  const out = execFileSync(s.ordo, ['console', 'recover'], {
    env: { ...process.env, ORDO_CONSOLE_DATABASE_URL: s.databaseUrl, ORDO_CONSOLE_DEPLOYMENT: 'main' },
    encoding: 'utf8',
  });
  const m = CODE.exec(out);
  if (!m) throw new Error(`no code in the output of ordo console recover: ${out}`);
  return m[0];
}

/** Come in as the console owner with a code from `ordo console recover` and a new passkey. */
export async function recovered(page: Page): Promise<void> {
  await page.goto('/');
  await page.getByRole('button', { name: 'Have an invite code?' }).click();
  await page.getByLabel('Code').fill(recoverCode());
  await page.getByRole('button', { name: 'Continue with a passkey' }).click();
  await expect(page.getByRole('heading', { name: 'Your new passkey is ready' })).toBeVisible();
}

/** Say the codes are saved and go on to the console. */
export async function savedAndContinue(page: Page): Promise<void> {
  const go = page.getByRole('button', { name: 'Continue' });
  await expect(go).toBeDisabled();
  await page.getByLabel('I saved these codes').check();
  await go.click();
  await signedIn(page);
}

export async function signOut(page: Page): Promise<void> {
  await page.getByRole('button', { name: 'Sign out' }).click();
  await expect(page.getByRole('heading', { name: 'Sign in' })).toBeVisible();
}

/**
 * Register a new passkey at the deployment and have it named the owner,
 * as `ORDO_DEPLOYMENT_OWNERS` does at a real deployment, then link the
 * console by sign-in with it from the Connection page: the claim step
 * was removed with the claim code (2026-10-30). The ceremony runs in
 * `page`, whose origin the door lists; the two calls go to the door
 * directly. The console's own passkey shares the relying party, so the
 * link runs with only the deployment's passkey on the device.
 */
export async function linkAsNamedOwner(page: Page, device: PasskeyDevice): Promise<void> {
  const door = stack().door;
  const begun = await page.request.post(`${door}/auth/register`, {
    data: { method: 'passkey', display: 'Deployment owner' },
  });
  expect(begun.ok()).toBeTruthy();
  const options = (await begun.json()) as Record<string, unknown>;
  const credential = await page.evaluate(async (o) => {
    const from = (s: string): ArrayBuffer => {
      const b64 = s.replace(/-/g, '+').replace(/_/g, '/') + '==='.slice((s.length + 3) % 4);
      const bin = atob(b64);
      const out = new Uint8Array(bin.length);
      for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
      return out.buffer;
    };
    const to = (b: ArrayBuffer): string =>
      btoa(String.fromCharCode(...new Uint8Array(b)))
        .replace(/\+/g, '-')
        .replace(/\//g, '_')
        .replace(/=+$/, '');
    const user = o['user'] as { id: string; name: string; display_name: string };
    const cred = (await navigator.credentials.create({
      publicKey: {
        challenge: from(o['challenge'] as string),
        rp: { id: o['rp_id'] as string, name: o['rp_name'] as string },
        user: { id: from(user.id), name: user.name, displayName: user.display_name },
        pubKeyCredParams: (o['algorithms'] as number[]).map((alg) => ({ type: 'public-key' as const, alg })),
        authenticatorSelection: { residentKey: 'required', userVerification: 'preferred' },
        attestation: 'none',
      },
    })) as PublicKeyCredential;
    const r = cred.response as AuthenticatorAttestationResponse;
    return {
      id: to(cred.rawId),
      kind: 'passkey_registration',
      challenge: o['challenge'] as string,
      client_data_json: to(r.clientDataJSON),
      attestation_object: to(r.attestationObject),
    };
  }, options);
  const { id, ...body } = credential;
  const done = await page.request.post(`${door}/auth/complete`, {
    data: { method: 'passkey', ...body },
  });
  expect(done.ok()).toBeTruthy();
  await device.only(id, async () => {
    await page.getByRole('button', { name: 'Link with your passkey' }).click();
    await expect(page.getByRole('status')).toContainText('Linked.');
  });
}
