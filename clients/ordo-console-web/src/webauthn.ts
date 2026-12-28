/**
 * The reauth's passkey ceremony, with the browser's own WebAuthn API.
 *
 * The identity service sends options as WebAuthn JSON (base64url fields).
 * The browser's `parseRequestOptionsFromJSON` reads them where it exists; a
 * few lines below do the same for older browsers, in place of a polyfill
 * package. The answer goes back as base64url fields, with the challenge the
 * service handed out, which is how it finds the ceremony again.
 */

type Json = Record<string, unknown>;

function fromB64url(s: string): ArrayBuffer {
  const b64 = s.replace(/-/g, '+').replace(/_/g, '/') + '==='.slice((s.length + 3) % 4);
  const bin = atob(b64);
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
  return out.buffer;
}

function toB64url(buf: ArrayBuffer): string {
  const bytes = new Uint8Array(buf);
  let bin = '';
  for (const b of bytes) bin += String.fromCharCode(b);
  return btoa(bin).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');
}

interface Descriptor {
  type: 'public-key';
  id: string;
}

function descriptors(list: unknown): PublicKeyCredentialDescriptor[] {
  return ((list as Descriptor[] | undefined) ?? []).map((d) => ({ type: 'public-key', id: fromB64url(d.id) }));
}

interface ParseJson {
  parseRequestOptionsFromJSON?: (o: Json) => PublicKeyCredentialRequestOptions;
}

function requestOptions(o: Json): PublicKeyCredentialRequestOptions {
  const native = (PublicKeyCredential as unknown as ParseJson).parseRequestOptionsFromJSON;
  if (native) return native(o);
  return {
    ...(o as unknown as PublicKeyCredentialRequestOptions),
    challenge: fromB64url(o['challenge'] as string),
    allowCredentials: descriptors(o['allowCredentials']),
  };
}

/** Run an assertion through `send`, the identity service's touch routes (`identity.ts`). */
export async function assertWith<T>(
  send: <R>(path: string, body?: unknown) => Promise<R>,
  beginPath: string,
  finishPath: string,
): Promise<T> {
  const begun = await send<{ publicKey: Json }>(beginPath);
  const publicKey = requestOptions(begun.publicKey);
  const cred = (await navigator.credentials.get({ publicKey })) as PublicKeyCredential | null;
  if (!cred) throw new DOMException('No passkey was used.', 'NotAllowedError');
  const r = cred.response as AuthenticatorAssertionResponse;
  return send<T>(finishPath, {
    challenge: begun.publicKey['challenge'],
    credentialId: toB64url(cred.rawId),
    clientDataJSON: toB64url(r.clientDataJSON),
    authenticatorData: toB64url(r.authenticatorData),
    signature: toB64url(r.signature),
  });
}
