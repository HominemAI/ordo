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
 * passkey copied to another context counts from 0 again, which the server
 * refuses once it has seen that passkey sign.
 *
 * Like developer.ts, this file imports nothing from `@playwright/test`.
 */

/** One passkey as the browser's device holds it. Only `id` is common. */
export interface Passkey {
  /** The credential id, base64 in Chromium and base64url in Firefox. */
  id: string;
  [field: string]: unknown;
}

/** The part of Playwright's `Page` the device uses. */
export interface PageLike {
  context(): any;
}

/** What differs between the two browsers. */
interface Device {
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
  return {
    list: async () => {
      const { credentials } = await cdp.send('WebAuthn.getCredentials', { authenticatorId });
      return credentials.map((c: { credentialId: string }) => ({ ...c, id: c.credentialId }));
    },
    add: async ({ id: _, ...credential }) => {
      await cdp.send('WebAuthn.addCredential', { authenticatorId, credential });
    },
    remove: async (id) => {
      await cdp.send('WebAuthn.removeCredential', { authenticatorId, credentialId: id });
    },
  };
}

async function standIn(page: PageLike): Promise<Device> {
  const credentials = page.context().credentials;
  await credentials.install();
  return {
    list: () => credentials.get(),
    add: async ({ rpId, ...passkey }) => {
      await credentials.create(rpId, passkey);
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
    clear: async () => remove(await list()),
    count: async () => (await list()).length,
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
