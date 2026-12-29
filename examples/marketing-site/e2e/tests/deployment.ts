import { spawn } from 'node:child_process';
import { openSync, closeSync } from 'node:fs';
import { appendFile, mkdir, readFile } from 'node:fs/promises';
import { createServer } from 'node:net';
import { fileURLToPath } from 'node:url';
import { expect, type APIRequestContext, type TestInfo } from '@playwright/test';
import { stack, state } from './support.js';

async function freePort(): Promise<string> {
  const server = createServer();
  await new Promise<void>((resolve, reject) => { server.once('error', reject); server.listen(0, '127.0.0.1', resolve); });
  const address = server.address();
  if (!address || typeof address === 'string') throw new Error('No test port allocated');
  await new Promise<void>((resolve, reject) => server.close(error => error ? reject(error) : resolve()));
  return String(address.port);
}

/** A failed deployment must not take down the other tests' live fixture. */
export async function withDeployment(request: APIRequestContext, info: TestInfo, use: (s: ReturnType<typeof stack>) => Promise<void>, env: Record<string, string> = {}) {
  const here = fileURLToPath(new URL('..', import.meta.url));
  const isolated = `${state}-deploy`;
  await mkdir(isolated, { recursive: true });
  const ports = new Set<string>();
  while (ports.size < 4) ports.add(await freePort());
  const [door, doorB, page, identity] = [...ports];
  const fd = openSync(`${isolated}/stack.log`, 'w');
  const child = spawn('bash', ['stack.sh'], { cwd: here, detached: true, stdio: ['ignore', fd, fd], env: {
    ...process.env, E2E_STATE: isolated, E2E_DOOR_PORT: door, E2E_DOOR_B_PORT: doorB, E2E_PAGE_PORT: page, E2E_IDENTITY_PORT: identity, ...env,
  } });
  closeSync(fd);
  const done = new Promise<void>((resolve, reject) => { child.once('exit', () => resolve()); child.once('error', reject); });
  try {
    // Ready is what this stack says of itself, in its own new log: the line it
    // prints last, after `stack.json` is written and the page is up. A 200 from
    // the page port is not enough. It has come early, and `stack.json` then
    // still held the previous deployment of this directory, which is stopped.
    await expect.poll(async () => {
      if (child.exitCode !== null) throw new Error(`Isolated stack exited ${child.exitCode}`);
      return readFile(`${isolated}/stack.log`, 'utf8');
    }, { timeout: 120_000, intervals: [200], message: 'Isolated deployment becomes ready' }).toContain(`stack: marketing site at http://localhost:${page};`);
    await use(JSON.parse(await readFile(`${isolated}/stack.json`, 'utf8')));
  } finally {
    if (child.pid && child.exitCode === null) process.kill(-child.pid, 'SIGTERM');
    let timer: ReturnType<typeof setTimeout> | undefined;
    try {
      await Promise.race([done, new Promise<never>((_, reject) => { timer = setTimeout(() => reject(new Error('Isolated stack did not stop cleanly')), 60_000); })]);
    } finally {
      clearTimeout(timer);
      // The normal report checks every started host, including these replicas.
      const pids = await readFile(`${isolated}/host-pids`, 'utf8').catch(() => '');
      await mkdir(state, { recursive: true });
      await appendFile(`${state}/host-pids`, pids);
      for (const log of ['stack', 'apply', 'identity', 'door', 'door-b']) {
        const body = await readFile(`${isolated}/${log}.log`).catch(() => undefined);
        if (body) await info.attach(`isolated-${log}`, { body, contentType: 'text/plain' });
      }
    }
  }
}
