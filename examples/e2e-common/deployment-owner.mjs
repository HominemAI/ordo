// The deployment owner of a throwaway stack: a machine key at its identity
// service, so a script signs in with no browser. The service makes the key
// `provisioner` of the public half at its first start
// (ORDO_IDENTITY_PROVISIONER_KEY). The file holds the private half, and is
// written for its owner alone. For stacks on this machine only.
//
//   node deployment-owner.mjs key <file> <identity url>   make the key; prints the public half
//   node deployment-owner.mjs id <file>                   keep the key's id, read from stdin
//   node deployment-owner.mjs admit <file> <door> <space> <principal>
//                                    make a person who signed up an owner of the space
//   node deployment-owner.mjs machine-key <file>          the value of ORDO_MACHINE_KEY
import { createPrivateKey, generateKeyPairSync, sign } from 'node:crypto';
import { existsSync, readFileSync, realpathSync, writeFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';

const load = file => JSON.parse(readFileSync(file, 'utf8'));
const save = (file, held) => writeFileSync(file, JSON.stringify(held), { mode: 0o600 });

/** The key in `file`, made on the first call. Answers its public half. */
function makeKey(file, identity) {
  if (!existsSync(file)) save(file, { jwk: generateKeyPairSync('ed25519').privateKey.export({ format: 'jwk' }) });
  const held = { ...load(file), identity };
  save(file, held);
  return held.jwk.x;
}

async function post(url, body, headers = {}) {
  const response = await fetch(url, {
    method: 'POST', headers: { 'Content-Type': 'application/json', ...headers }, body: JSON.stringify(body),
  });
  const text = await response.text();
  let json;
  try { json = JSON.parse(text); } catch { json = {}; }
  return { status: response.status, json, text };
}

/** Sign in with the key in `file`: the deployment owner's token. */
export async function deploymentToken(file) {
  const { id, identity, jwk } = load(file);
  const asked = async (path, body) => {
    const answer = await post(`${identity}${path}`, body);
    if (answer.status !== 200) throw new Error(`${path} refused (${answer.status}): ${answer.text}`);
    return answer.json;
  };
  const { challenge } = await asked('/machine/begin', { key: id });
  const signature = sign(null, Buffer.from(challenge, 'base64url'), createPrivateKey({ key: jwk, format: 'jwk' }));
  return (await asked('/machine/complete', { key: id, challenge, signature: signature.toString('base64url') })).token;
}

/** Make `principal` an owner of `space`. One who is a member already stays as they are. */
async function admit(file, door, space, principal) {
  const answer = await post(`${door}/op/std.space.admit`, { principal, role: 'owner' }, {
    Authorization: `Bearer ${await deploymentToken(file)}`, 'X-Ordo-Space': space,
  });
  if (answer.json.error?.code === 'duplicate') console.error(`${principal} is already a member of ${space}; their role is unchanged`);
  else if (answer.status !== 200) throw new Error(`std.space.admit refused (${answer.status}): ${answer.text}`);
}

if (process.argv[1] && realpathSync(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const [command, file, ...rest] = process.argv.slice(2);
  if (command === 'key') console.log(makeKey(file, rest[0]));
  else if (command === 'id') {
    const id = readFileSync(0, 'utf8').trim();
    if (!id) throw new Error('the identity service has no machine key `provisioner`');
    save(file, { ...load(file), id });
  } else if (command === 'admit') await admit(file, ...rest);
  else if (command === 'machine-key') {
    const { id, jwk } = load(file);
    console.log(`ordo-mk-v1:${id}:${jwk.d}`);
  } else throw new Error(`unknown command ${command}`);
}
