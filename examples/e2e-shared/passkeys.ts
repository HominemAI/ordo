/**
 * The virtual passkey device of the e2e suites. It answers each ceremony at
 * once, verifies the user, and keeps discoverable passkeys.
 *
 * Chromium uses its own WebAuthn with the test authenticator of Chrome
 * DevTools (the CDP `WebAuthn` domain), so a test there covers the
 * browser's passkey code too.
 *
 * Firefox has no such device for Playwright, and its software token signs
 * only for authenticators that WebDriver adds. There the device is
 * Playwright's `browserContext.credentials`, a stand-in: `install()`
 * replaces `navigator.credentials.create` and `get` in every page of the
 * context with functions that sign in the test runner. It covers the page's
 * ceremony code and the server's checks. It takes no signature counter: a
 * passkey copied to another context would count from 0 again, which the
 * server refuses once it has seen that passkey sign. So the helper carries
 * the counter itself: `list` reads it by signing a challenge nobody sees,
 * and `add` signs that many times before the passkey is used.
 *
 * Like developer.ts, this file imports nothing from `@playwright/test`.
 */

/** One passkey as the browser's device holds it. Only `id` is common. */
export interface Passkey {
  /** The credential id, base64 in Chromium and base64url in Firefox. */
  id: string;
  /** How often it has signed, which the server expects to keep rising. */
  signCount?: number;
  [field: string]: unknown;
}

/** The part of Playwright's `Page` the device uses. */
export interface PageLike {
  context(): any;
}

/**
 * Sign `times` with one passkey of the stand-in and answer its counter. It
 * runs in a blank page of its own, so no page under test can navigate away
 * from under it.
 */
async function sign(context: any, id: string, rpId: string, times: number): Promise<number> {
  const page = await context.newPage();
  try {
    return await page.evaluate(
      async ({ id, rpId, times }: { id: string; rpId: string; times: number }) => {
        const bytes = Uint8Array.from(atob(id.replaceAll('-', '+').replaceAll('_', '/')), (c) => c.charCodeAt(0));
        let count = 0;
        for (let i = 0; i < times; i++) {
          const used = (await (globalThis as any).navigator.credentials.get({
            publicKey: { challenge: new Uint8Array(32), rpId, allowCredentials: [{ type: 'public-key', id: bytes }] },
          })) as any;
          // The counter follows the 32 byte rp id hash and the flags byte.
          count = new DataView(used.response.authenticatorData).getUint32(33);
        }
        return count;
      },
      { id, rpId, times },
    );
  } finally {
    await page.close();
  }
}

/** What differs between the two browsers. */
interface Device {
  ids(): Promise<string[]>;
  list(): Promise<Passkey[]>;
  add(passkey: Passkey): Promise<void>;
  remove(id: string): Promise<void>;
}

async function chromium(page: PageLike): Promise<Device> {
  const cdp = await page.context().newCDPSession(page);
  await cdp.send('WebAuthn.enable');
  const { authenticatorId } = await cdp.send('WebAuthn.addVirtualAuthenticator', {
    options: {
      protocol: 'ctap2',
      transport: 'internal',
      hasResidentKey: true,
      hasUserVerification: true,
      isUserVerified: true,
      automaticPresenceSimulation: true,
    },
  });
  const list = async (): Promise<Passkey[]> => {
    const { credentials } = await cdp.send('WebAuthn.getCredentials', { authenticatorId });
    return credentials.map((c: { credentialId: string }) => ({ ...c, id: c.credentialId }));
  };
  return {
    ids: async () => (await list()).map((c) => c.id),
    list,
    add: async ({ id: _, ...credential }) => {
      await cdp.send('WebAuthn.addCredential', { authenticatorId, credential });
    },
    remove: async (id) => {
      await cdp.send('WebAuthn.removeCredential', { authenticatorId, credentialId: id });
    },
  };
}

async function standIn(page: PageLike): Promise<Device> {
  const context = page.context();
  const credentials = context.credentials;
  await credentials.install();
  return {
    ids: async () => (await credentials.get()).map((c: Passkey) => c.id),
    list: async () => {
      const held: Passkey[] = [];
      // One at a time: each reads its counter in a page of its own.
      for (const c of await credentials.get()) {
        held.push({ ...c, signCount: await sign(context, c.id, c.rpId, 1) });
      }
      return held;
    },
    add: async ({ rpId, signCount = 0, ...passkey }) => {
      // Without the public key, the stand-in makes a new key pair and drops
      // the private key given here.
      if (!passkey.privateKey || !passkey.publicKey) {
        throw new Error(`Passkey ${passkey.id} was not made by the Firefox stand-in`);
      }
      await credentials.create(rpId, passkey);
      if (signCount) await sign(context, passkey.id, rpId as string, signCount);
    },
    remove: (id) => credentials.delete(id),
  };
}

/**
 * The passkey device of a page. Call before the page first touches
 * `navigator.credentials`.
 */
export async function passkeyDevice(page: PageLike) {
  const name: string = page.context().browser().browserType().name();
  const device = await (name === 'chromium' ? chromium(page) : standIn(page));
  const list = () => device.list();
  const add = async (passkeys: Passkey[]) => {
    for (const passkey of passkeys) await device.add(passkey);
  };
  const remove = async (passkeys: Passkey[]) => {
    for (const { id } of passkeys) await device.remove(id);
  };
  return {
    list,
    add,
    remove,
    clear: async () => {
      for (const id of await device.ids()) await device.remove(id);
    },
    count: async () => (await device.ids()).length,
    /** Take the passkeys off the device, as if it were a new one; `back` puts them back. */
    setAside: async () => {
      const held = await list();
      await remove(held);
      return {
        /** Restore what was set aside, and answer what the device held meanwhile. */
        back: async () => {
          const meanwhile = await list();
          await remove(meanwhile);
          await add(held);
          return meanwhile;
        },
      };
    },
  };
}
