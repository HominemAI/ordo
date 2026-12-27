// Temporary: what Firefox's own software passkey can do (removed before merge).
import { cpSync, existsSync, mkdtempSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { firefox } from 'playwright-core';

const server = createServer((q, r) => { r.writeHead(200, { 'content-type': 'text/html' }); r.end('<!doctype html><title>p</title>'); });
await new Promise((r) => server.listen(0, '127.0.0.1', r));
const url = `http://localhost:${server.address().port}/`;
const prefs = { 'security.webauth.webauthn_enable_softtoken': true, 'security.webauth.webauthn_enable_usbtoken': false };

function withAuthenticator() {
  const from = dirname(firefox.executablePath());
  const to = join(mkdtempSync(join(tmpdir(), 'ff-')), 'firefox');
  cpSync(from, to, { recursive: true, verbatimSymlinks: true });
  const gre = existsSync(join(to, '../Resources/defaults')) ? join(to, '../Resources') : to;
  writeFileSync(join(gre, 'defaults/pref/autoconfig.js'), [
    'pref("general.config.filename", "mozilla.cfg");',
    'pref("general.config.obscure_value", 0);',
    'pref("general.config.sandbox_enabled", false);',
    '',
  ].join('\n'));
  writeFileSync(join(gre, 'mozilla.cfg'), `// first line is skipped
Services.obs.addObserver(function add() {
  Services.obs.removeObserver(add, 'profile-after-change');
  try {
    Cc['@mozilla.org/webauthn/service;1'].getService(Ci.nsIWebAuthnService)
      .addVirtualAuthenticator('ctap2_1', 'internal', true, true, true, true);
    dump('passkey-authenticator: added\\n');
  } catch (e) {
    dump('passkey-authenticator: ' + e + '\\n');
  }
}, 'profile-after-change');
`);
  return join(to, 'firefox');
}

async function probe(label, executablePath) {
  console.log(`== ${label}`);
  const browser = await firefox.launch({ firefoxUserPrefs: prefs, executablePath, logger: { isEnabled: () => true, log: (_n, _s, m) => { if (/passkey-authenticator|mozilla\.cfg|autoconfig/i.test(String(m))) console.log(String(m)); } } });
  console.log('version', browser.version());
  const open = async () => {
    const page = await (await browser.newContext()).newPage();
    await page.goto(url);
    return page;
  };
  const ceremony = (page, args) => page.evaluate(async ({ kind, name, exclude }) => {
    const b = () => crypto.getRandomValues(new Uint8Array(32));
    const native = String(navigator.credentials[kind]).includes('[native code]');
    try {
      const uvpaa = await PublicKeyCredential.isUserVerifyingPlatformAuthenticatorAvailable();
      if (kind === 'create') {
        const c = await navigator.credentials.create({ publicKey: {
          rp: { id: 'localhost', name: 'x' }, user: { id: new TextEncoder().encode(name), name, displayName: name }, challenge: b(),
          pubKeyCredParams: [{ type: 'public-key', alg: -7 }], attestation: 'none', timeout: 8000,
          excludeCredentials: (exclude ?? []).map((id) => ({ type: 'public-key', id: Uint8Array.from(atob(id), (x) => x.charCodeAt(0)) })),
          authenticatorSelection: { residentKey: 'required', requireResidentKey: true, userVerification: 'required' } } });
        const flags = new Uint8Array(c.response.getAuthenticatorData())[32];
        return { native, uvpaa, ok: true, flags, transports: c.response.getTransports(), attachment: c.authenticatorAttachment,
          id: btoa(String.fromCharCode(...new Uint8Array(c.rawId))) };
      }
      const g = await navigator.credentials.get({ publicKey: { challenge: b(), rpId: 'localhost', userVerification: 'required', timeout: 8000 } });
      const d = new DataView(g.response.authenticatorData);
      return { native, uvpaa, ok: true, flags: d.getUint8(32), counter: d.getUint32(33), user: new TextDecoder().decode(g.response.userHandle) };
    } catch (e) { return { native, error: `${e.name}: ${e.message}` }; }
  }, args);
  const a = await open();
  const made = await ceremony(a, { kind: 'create', name: 'ann' });
  console.log('create', JSON.stringify(made));
  if (made.ok) {
    console.log('get', JSON.stringify(await ceremony(a, { kind: 'get' })));
    console.log('get again', JSON.stringify(await ceremony(a, { kind: 'get' })));
    console.log('create, excluded', JSON.stringify(await ceremony(a, { kind: 'create', name: 'ann', exclude: [made.id] })));
    const b = await open();
    console.log('other context, get', JSON.stringify(await ceremony(b, { kind: 'get' })));
    console.log('other context, create bo', JSON.stringify(await ceremony(b, { kind: 'create', name: 'bo' })));
    console.log('get with 2 passkeys', JSON.stringify(await ceremony(b, { kind: 'get' })));
  }
  await browser.close();
}

await probe('prefs only', undefined);
await probe('prefs and a virtual authenticator added by autoconfig', withAuthenticator());
server.close();
