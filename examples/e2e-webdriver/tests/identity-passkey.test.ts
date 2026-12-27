/**
 * The identity service's passkeys in a stock Firefox, its own WebAuthn code
 * answering through a WebDriver virtual authenticator.
 */
import assert from 'node:assert/strict';
import { after, before, test } from 'node:test';
import { Browser, invite, origin, sql, startStack } from '../harness.ts';

let stop: () => Promise<void>;
before(async () => {
  stop = await startStack();
});
after(async () => {
  await stop?.();
});

/** What the server holds for a passkey. */
function row(credentialId: string): { signCount: number; lastUsedAt: number; userHandle: string } {
  const [signCount, lastUsedAt, userHandle] = sql(
    `SELECT sign_count, last_used_at, user_handle FROM passkeys WHERE credential_id = '${credentialId}'`,
  ).split('|');
  assert.ok(userHandle, `the server holds no passkey ${credentialId}`);
  return { signCount: Number(signCount), lastUsedAt: Number(lastUsedAt), userHandle };
}
const liveSessions = () => Number(sql('SELECT count(*) FROM sessions WHERE ended_at IS NULL'));

async function withBrowser(body: (b: Browser) => Promise<void>): Promise<void> {
  const b = await Browser.open();
  try {
    console.log(await b.versions());
    await body(b);
  } finally {
    await b.quit();
  }
}

const USER_PRESENT = 0x01;
const USER_VERIFIED = 0x04;

test('a passkey Firefox makes is discoverable, signs in with no name typed, and counts each sign-in', () =>
  withBrowser(async (b) => {
    await b.join('Ada');
    const [made, ...others] = await b.credentials();
    assert.ok(made);
    assert.equal(others.length, 0);
    console.log('after join, authenticator:', { ...made, privateKey: '(omitted)' });
    assert.equal(made.isResidentCredential, true);
    assert.equal(made.rpId, 'localhost');
    const stored = row(made.credentialId);
    assert.equal(made.userHandle, stored.userHandle);
    assert.equal(stored.lastUsedAt, 0);

    const counts = [stored.signCount];
    for (const round of [1, 2, 3]) {
      await b.signOut();
      // No name field: the authenticator alone says who this is.
      await b.click('Sign in with a passkey');
      await b.signedInAs('Ada');
      const now = row(made.credentialId);
      const held = (await b.credentials())[0]!;
      console.log(`sign-in ${round}: authenticator signCount ${held.signCount}, server sign_count ${now.signCount}`);
      assert.ok(now.lastUsedAt > 0, 'the server marks the passkey used');
      assert.equal(held.signCount, round, 'the authenticator counts this sign-in');
      // Firefox 162's token signs the count it held before this sign-in, so
      // the first one sends 0, the same as an authenticator with no counter.
      // The server takes a 0 after a 0, and refuses any later repeat.
      assert.equal(now.signCount, round - 1, `the count Firefox sent; before: ${counts}`);
      counts.push(now.signCount);
    }

    const raw = await b.assertion('required');
    console.log('one assertion:', raw);
    assert.ok('flags' in raw, JSON.stringify(raw));
    assert.equal(raw.flags & (USER_PRESENT | USER_VERIFIED), USER_PRESENT | USER_VERIFIED);
    assert.equal(raw.userHandle, stored.userHandle);
    assert.equal(raw.signCount, counts.at(-1)! + 1);

    // What this Firefox offers the page: the server's options are read by its
    // own JSON readers; the two signals tell a provider about removed passkeys.
    console.log(
      'PublicKeyCredential statics:',
      await b.driver.executeScript(
        `return Object.fromEntries(['parseCreationOptionsFromJSON', 'parseRequestOptionsFromJSON',
           'signalUnknownCredential', 'signalAllAcceptedCredentials'].map((n) => [n, typeof PublicKeyCredential[n]]))`,
      ),
    );
  }));

test('a user who is not verified cannot sign in or join', () =>
  withBrowser(async (b) => {
    await b.join('Bea');
    const id = (await b.credentials())[0]!.credentialId;
    await b.signOut();
    const [before, sessions] = [row(id), liveSessions()];

    await b.driver.setUserVerified(false);
    const raw = await b.assertion('required');
    console.log('assertion, verification required, user not verified:', raw);
    assert.ok('error' in raw, 'Firefox refuses the ceremony itself');
    await b.click('Sign in with a passkey');
    console.log('sign-in page says:', await b.says('alert', /./));
    assert.equal(await b.driver.getCurrentUrl(), `${origin}/sign-in`);
    assert.equal(liveSessions(), sessions, 'no session was opened');
    assert.deepEqual(row(id), before);

    const lax = await b.assertion('discouraged');
    console.log('assertion, verification discouraged, user not verified:', lax);

    // Joining: no passkey is made, and nobody is added.
    const people = sql('SELECT count(*) FROM people');
    await b.driver.get(invite('Bo'));
    await b.driver.findElement({ id: 'display-name' }).sendKeys('Bo');
    await b.click('Create a passkey');
    console.log('join page says:', await b.says('alert', /./));
    assert.equal(sql('SELECT count(*) FROM people'), people, 'nobody joined');
    assert.equal((await b.credentials()).length, 1, 'no second passkey');
    await b.driver.get(`${origin}/sign-in`);

    // The same authenticator verifies again, and the passkey still works.
    await b.driver.setUserVerified(true);
    await b.click('Sign in with a passkey');
    await b.signedInAs('Bea');
  }));

test('a passkey removed from the account is refused, and one removed from the device is not offered', () =>
  withBrowser(async (b) => {
    await b.join('Cy');
    const first = (await b.credentials())[0]!;

    // The device that holds the passkey may not make a second one.
    await b.click('Add a passkey');
    await b.says('alert', /already holds a passkey for your account/);
    assert.equal((await b.credentials()).length, 1);

    // A second device: this one, emptied.
    await b.driver.removeAllCredentials();
    await b.click('Add a passkey');
    await b.says('status', /^Added a passkey\.$/);
    await b.passkeyRows(2);
    await b.click('Remove');
    await b.heading('Remove this passkey?');
    await b.driver.findElement({ css: '#confirm-remove button[value="remove"]' }).click();
    await b.says('status', /^Removed Passkey 1\.$/);
    await b.passkeyRows(1);
    assert.equal(sql(`SELECT count(*) FROM passkeys WHERE credential_id = '${first.credentialId}'`), '0');
    await b.signOut();
    const sessions = liveSessions();

    // The first device still holds the removed passkey.
    await b.driver.removeAllCredentials();
    await b.addCredential(first);
    assert.deepEqual((await b.credentials()).map((c) => c.credentialId), [first.credentialId]);
    await b.click('Sign in with a passkey');
    await b.says('alert', /not accepted/);
    assert.equal(liveSessions(), sessions, 'no session was opened');

    // A device with no passkey: Firefox refuses before the server is asked.
    await b.driver.removeAllCredentials();
    const raw = await b.assertion('required');
    console.log('assertion with no credential:', raw);
    assert.ok('error' in raw);
    await b.click('Sign in with a passkey');
    console.log('sign-in page says:', await b.says('alert', /./));
    assert.equal(await b.driver.getCurrentUrl(), `${origin}/sign-in`);
    assert.equal(liveSessions(), sessions, 'no session was opened');
  }));
