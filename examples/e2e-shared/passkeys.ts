/**
 * A virtual passkey device for the e2e suites, on Playwright's
 * `browserContext.credentials`, the same in Chromium and Firefox.
 *
 * It is a stand-in, and not the browser's own WebAuthn: `install()` replaces
 * `navigator.credentials.create` and `get` in every page of the context with
 * functions that sign in the test runner. What a test drives with it is the
 * page's ceremony code and the server's checks.
 *
 * The device answers each ceremony at once, verifies the user, and keeps
 * discoverable passkeys. It takes no signature counter: a passkey put back
 * or copied to another context counts from 0 again, which the server
 * refuses once it has seen that passkey sign.
 *
 * Like developer.ts, this file imports nothing from `@playwright/test`.
 */

export interface Passkey {
  id: string;
  rpId: string;
  userHandle: string;
  privateKey: string;
  publicKey: string;
}

/** The part of Playwright's `Credentials` the device uses. */
export interface CredentialsLike {
  install(): Promise<void>;
  get(): Promise<Passkey[]>;
  create(rpId: string, options: Omit<Passkey, 'rpId'>): Promise<Passkey>;
  delete(id: string): Promise<void>;
}

/**
 * The passkey device of a context. Call before a page of the context first
 * touches `navigator.credentials`.
 */
export async function passkeyDevice(context: { credentials: CredentialsLike }) {
  const device = context.credentials;
  await device.install();
  const list = () => device.get();
  const add = async (passkeys: Passkey[]) => {
    for (const { rpId, ...rest } of passkeys) await device.create(rpId, rest);
  };
  const remove = async (passkeys: Passkey[]) => {
    for (const { id } of passkeys) await device.delete(id);
  };
  const clear = async () => remove(await list());
  return {
    list,
    add,
    remove,
    clear,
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
