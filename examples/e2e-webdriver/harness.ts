/**
 * The identity service's throwaway stack (its own e2e's stack.sh, on ports
 * of its own) and a stock Firefox driven through geckodriver, with a
 * WebDriver virtual authenticator. Firefox's own passkey code runs.
 */
import { execFileSync, spawn } from 'node:child_process';
import { existsSync, readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { Builder, By, until, type WebDriver, type WebElement } from 'selenium-webdriver';
import firefox from 'selenium-webdriver/firefox.js';
import { Command, Name } from 'selenium-webdriver/lib/command.js';
import virtual from 'selenium-webdriver/lib/virtual_authenticator.js';

const here = (path: string) => fileURLToPath(new URL(path, import.meta.url));
const repo = here('../../');
const state = here('./.stack');
export const origin = 'http://localhost:4692';
const WAIT = 15_000;

interface Stack {
  data: string;
  bin: string;
  env: Record<string, string>;
}
const stack = (): Stack => JSON.parse(readFileSync(`${state}/stack.json`, 'utf8')) as Stack;

export async function startStack(): Promise<() => Promise<void>> {
  const child = spawn('bash', [`${repo}crates/ordo-identity-service/e2e/stack.sh`], {
    env: { E2E_PG_PORT: '55494', ...process.env, E2E_STATE: state, E2E_IDENTITY_PORT: '4692', E2E_CONSOLE_PORT: '4693' },
    stdio: 'inherit',
  });
  const exited = new Promise<void>((done) => child.once('exit', () => done()));
  const stop = async () => {
    child.kill('SIGTERM');
    await exited;
  };
  const deadline = Date.now() + 120_000;
  while (Date.now() < deadline && child.exitCode === null) {
    const ready = await fetch(`${origin}/health/ready`).then((r) => r.ok, () => false);
    if (ready && existsSync(`${state}/stack.json`)) return stop;
    await new Promise((r) => setTimeout(r, 200));
  }
  await stop();
  throw new Error('the identity service did not become ready');
}

/** A fresh invite link, as the host command makes one. */
export function invite(label: string): string {
  const s = stack();
  const out = execFileSync(s.bin, ['invite', '--label', label], { env: { ...process.env, ...s.env }, encoding: 'utf8' });
  const m = /https?:\/\/\S+\/join#\S+/.exec(out);
  if (!m) throw new Error(`no link in: ${out}`);
  return m[0];
}

/** Run SQL on the stack's database with psql (ORDO_PSQL names the binary). */
export function sql(statement: string): string {
  const brew = '/opt/homebrew/opt/postgresql@17/bin/psql';
  const psql = process.env['ORDO_PSQL'] ?? (existsSync(brew) ? brew : 'psql');
  const url = stack().env['ORDO_IDENTITY_DATABASE_URL']!;
  const password = /password=(\S+)/.exec(url)?.[1];
  return execFileSync(psql, [url, '-t', '-A', '-c', statement], {
    env: { ...process.env, ...(password ? { PGPASSWORD: password } : {}) },
    encoding: 'utf8',
  }).trim();
}

/** The pinned stock Firefox that fetch.sh downloaded; FIREFOX_BIN names another. */
function firefoxBinary(): string {
  const found = [process.env['FIREFOX_BIN'], here('./.bin/firefox/firefox'), here('./.bin/Firefox.app/Contents/MacOS/firefox')]
    .find((p) => p && existsSync(p));
  if (!found) throw new Error('no Firefox: run `npm run fetch` or set FIREFOX_BIN');
  return found;
}

/**
 * The authenticator commands of selenium-webdriver 4.55.0 that its types
 * (4.35.7, the newest) leave out.
 */
export type Driver = WebDriver & {
  addVirtualAuthenticator(options: unknown): Promise<unknown>;
  virtualAuthenticatorId(): string | null;
  removeAllCredentials(): Promise<void>;
  setUserVerified(verified: boolean): Promise<void>;
};
const names = Name as unknown as Record<'GET_CREDENTIALS' | 'ADD_CREDENTIAL', string>;

/** A passkey as the WebDriver `Get Credentials` command answers it. */
export interface HeldCredential {
  credentialId: string;
  isResidentCredential: boolean;
  rpId: string;
  privateKey: string;
  userHandle: string | null;
  signCount: number | null;
}

export class Browser {
  readonly driver: Driver;
  private constructor(driver: Driver) {
    this.driver = driver;
  }

  /** A new Firefox with a new profile and an internal, resident-key authenticator. */
  static async open(): Promise<Browser> {
    const options = new firefox.Options()
      .setBinary(firefoxBinary())
      .addArguments('-headless')
      // The software token is the one WebDriver adds authenticators to.
      .setPreference('security.webauth.webauthn_enable_softtoken', true)
      .setPreference('security.webauth.webauthn_enable_usbtoken', false);
    const driver = await new Builder()
      .forBrowser('firefox')
      .setFirefoxOptions(options)
      .setFirefoxService(new firefox.ServiceBuilder(here('./.bin/geckodriver')))
      .build() as Driver;
    const authenticator = new virtual.VirtualAuthenticatorOptions();
    authenticator.setProtocol(virtual.Protocol.CTAP2);
    authenticator.setTransport(virtual.Transport.INTERNAL);
    authenticator.setHasResidentKey(true);
    authenticator.setHasUserVerification(true);
    authenticator.setIsUserVerified(true);
    authenticator.setIsUserConsenting(true);
    await driver.addVirtualAuthenticator(authenticator);
    return new Browser(driver);
  }

  async versions(): Promise<string> {
    const c = await this.driver.getCapabilities();
    return `Firefox ${c.get('browserVersion')}, geckodriver ${c.get('moz:geckodriverVersion')}, headless ${c.get('moz:headless')}`;
  }

  quit(): Promise<void> {
    return this.driver.quit();
  }

  /** A command of this authenticator, its answer as it came on the wire. */
  private command(name: string, parameters: object = {}): Promise<unknown> {
    const authenticatorId = this.driver.virtualAuthenticatorId();
    return this.driver.execute(new Command(name).setParameters({ ...parameters, authenticatorId })) as Promise<unknown>;
  }

  /** The authenticator's passkeys; selenium's own reader is not used. */
  async credentials(): Promise<HeldCredential[]> {
    return (await this.command(names.GET_CREDENTIALS)) as HeldCredential[];
  }

  /** Put back a passkey `credentials` answered. */
  async addCredential(c: HeldCredential): Promise<void> {
    await this.command(names.ADD_CREDENTIAL, c);
  }

  private async visible(by: By): Promise<WebElement> {
    return this.driver.wait(
      async () => {
        for (const e of await this.driver.findElements(by)) {
          if (await e.isDisplayed().catch(() => false)) return e;
        }
        return null;
      },
      WAIT,
      `nothing visible for ${by}`,
    ) as Promise<WebElement>;
  }

  async click(text: string): Promise<void> {
    const e = await this.visible(By.xpath(`//*[self::button or self::summary or self::label][normalize-space()="${text}"]`));
    await this.driver.wait(until.elementIsEnabled(e), WAIT);
    await e.click();
  }

  heading(text: string): Promise<WebElement> {
    return this.visible(By.xpath(`//*[self::h1 or self::h2][normalize-space()="${text}"]`));
  }

  /** Wait for the alert or status line to say `text`. */
  async says(role: 'alert' | 'status', text: RegExp): Promise<string> {
    let last = '';
    await this.driver.wait(
      async () => {
        last = await this.driver.findElement(By.css(`[role="${role}"]`)).getText().catch(() => '');
        return text.test(last);
      },
      WAIT,
    ).catch(() => {
      throw new Error(`the ${role} line says "${last}", not ${text}`);
    });
    return last;
  }

  async signedInAs(name: string): Promise<void> {
    await this.driver.wait(until.urlIs(`${origin}/account`), WAIT);
    await this.visible(By.xpath(`//*[@id="signed-in"]//strong[normalize-space()="${name}"]`));
  }

  async passkeyRows(count: number): Promise<void> {
    await this.driver.wait(async () => (await this.driver.findElements(By.css('#passkeys li'))).length === count, WAIT);
  }

  /** Join by invite: a name, a passkey made by Firefox, the recovery codes. */
  async join(name: string, link = invite(name)): Promise<void> {
    await this.driver.get(link);
    await (await this.visible(By.id('display-name'))).sendKeys(name);
    await this.click('Create a passkey');
    await this.heading('Save your recovery codes');
    await this.click('I saved these codes somewhere safe');
    await this.click('Continue');
    await this.signedInAs(name);
  }

  async signOut(): Promise<void> {
    await this.click('Sign out');
    await this.heading('Sign in');
  }

  /**
   * One `navigator.credentials.get` of the page, whose answer goes to the
   * test and to no server: what Firefox puts in an assertion.
   */
  async assertion(userVerification: 'required' | 'discouraged'): Promise<{ flags: number; signCount: number; userHandle: string | null } | { error: string }> {
    return this.driver.executeAsyncScript(
      `const [userVerification, done] = arguments;
       navigator.credentials
         .get({ publicKey: { challenge: new Uint8Array(32), rpId: location.hostname, userVerification } })
         .then((c) => {
           const data = c.response.authenticatorData;
           const handle = c.response.userHandle;
           done({
             flags: new Uint8Array(data)[32],
             signCount: new DataView(data).getUint32(33),
             userHandle: handle && btoa(String.fromCharCode(...new Uint8Array(handle))).replaceAll('+', '-').replaceAll('/', '_').replace(/=+$/, ''),
           });
         })
         .catch((e) => done({ error: e.name + ': ' + e.message }));`,
      userVerification,
    );
  }
}
