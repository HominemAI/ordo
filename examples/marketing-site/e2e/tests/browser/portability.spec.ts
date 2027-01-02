import { readFileSync } from 'node:fs';
import { cp, mkdir, readFile, writeFile, rm } from 'node:fs/promises';
import { resolve } from 'node:path';
import { randomUUID } from 'node:crypto';
import { expect } from '@playwright/test';
import { test } from '../owner-session.js';
import { state, stack, rows, refused, sameRefusal, deleteTenant, deployment, served } from '../support.js';

test('a tenant exports real data and imports a staged bundle without duplicating it on retry', async ({ ownerPage, request }) => {
  const saved = await ownerPage.evaluate(() => JSON.parse(sessionStorage.getItem('lumen.studio')!));
  const headers = { Origin: stack().page, Authorization: `Bearer ${saved.token}`, 'X-Ordo-Space': 'system' };
  const admin = await deployment();
  const principal = readFileSync(`${state}/browser-owner-principal`, 'utf8').trim();
  const tenants: string[] = [];
  const scoped = (space: string) => ({ ...headers, 'X-Ordo-Space': space });
  try {
    for (const role of ['source', 'destination']) {
      const result = await rows(await request.post(`${stack().door}/op/std.space.create`, {
        headers: { ...admin, 'Idempotency-Key': randomUUID() }, data: { name: `Portability ${role} ${randomUUID()}`, owner: principal },
      }));
      expect(typeof result[0].space).toBe('string');
      tenants.push(result[0].space);
    }
    const [source, destination] = tenants;
    for (const tenant of tenants) await served(request, scoped(tenant));
    const title = `Portable ${randomUUID()}`;
    const created = await rows(await request.post(`${stack().door}/op/createCampaign`, {
      headers: scoped(source), data: { title, brief: 'Portable brief', tags: ['export'], budget: '42.75', due: '2027-02-03',
        created: new Date().toISOString().replace(/\.\d{3}Z$/, 'Z') },
    }));
    const id = created[0].created;
    const bytes = Buffer.from(`Portable attachment ${randomUUID()}`);
    const asset = (await rows(await request.post(`${stack().door}/op/addAsset`, { headers: scoped(source),
      data: { campaign: id, name: 'roundtrip.txt', kind: 'text/plain', size: bytes.length },
    })))[0].created;
    const uploaded = await request.put(`${stack().door}/blob/assets/file/${asset}`, {
      headers: { ...scoped(source), 'Content-Type': 'text/plain' }, data: bytes,
    });
    expect(uploaded.status()).toBe(204);
    await ownerPage.reload();
    await ownerPage.getByRole('combobox', { name: 'Workspace', exact: true }).selectOption(source);
    await ownerPage.getByRole('button', { name: 'Open workspace' }).click();
    await ownerPage.getByRole('button', { name: 'Data', exact: true }).click();
    const [exportResponse] = await Promise.all([
      ownerPage.waitForResponse(r => r.url().endsWith('/op/std.space.export') && r.status() === 200),
      ownerPage.getByRole('button', { name: 'Prepare workspace export' }).click(),
    ]);
    const exported = (await exportResponse.json()).rows[0];
    await expect(ownerPage.getByRole('status')).toContainText('Export prepared.');
    // The answer is the bundle's name, never the server's path. The stack
    // gave the directory, as a deployment owner does.
    expect(exported.bundle).toMatch(/^\d+$/);
    const path = resolve(state, 'exports', source, exported.bundle);
    const stage = resolve(state, 'imports', destination, 'roundtrip');
    await mkdir(resolve(stage, '..'), { recursive: true });
    // This is the documented operator staging boundary; export and import
    // themselves are real application calls, never internal executor calls.
    await cp(path, stage, { recursive: true, errorOnExist: true, force: false });
    const input = { bundle: 'roundtrip', name: `roundtrip-${randomUUID()}` };
    await ownerPage.getByRole('combobox', { name: 'Workspace', exact: true }).selectOption(destination);
    await ownerPage.getByRole('button', { name: 'Open workspace' }).click();
    await ownerPage.getByRole('button', { name: 'Data', exact: true }).click();
    await ownerPage.getByLabel('Staged bundle name (required)').fill(input.bundle);
    // With no people map staged, the first row naming a person is refused by
    // name: a bundle never makes its own members. Batches before it may have
    // landed, so the mapped run below resumes under the same import name.
    await ownerPage.getByLabel('Import name (required)').fill(input.name);
    await ownerPage.getByRole('button', { name: 'Import staged bundle' }).click();
    await expect(ownerPage.getByRole('alert')).toContainText('unresolved_ref');
    // The page builds the map: the exporting person is this owner here too.
    await ownerPage.getByLabel('Exported from workspace').selectOption(source);
    const mapped = ownerPage.getByLabel('People map to stage');
    await expect.poll(async () => Object.keys(JSON.parse(await mapped.inputValue() || '{}')).length).toBeGreaterThan(0);
    const people = JSON.parse(await mapped.inputValue()) as Record<string, string>;
    // The operator stages it beside the bundle, as the page asks.
    await writeFile(`${stage}.people`, JSON.stringify(people));
    await ownerPage.getByLabel('Import name (required)').fill(input.name);
    const [importResponse] = await Promise.all([
      ownerPage.waitForResponse(r => r.url().endsWith('/op/std.space.import') && r.status() === 200),
      ownerPage.getByRole('button', { name: 'Import staged bundle' }).click(),
    ]);
    await expect(ownerPage.getByRole('status')).toContainText('Import complete.');
    // Ordo took this bundle, so the import names the record of it.
    const cameFrom = (await importResponse.json()).rows[0].cameFrom;
    expect(exported.manifest_sha256).toMatch(/^[0-9a-f]{64}$/);
    expect(cameFrom.matched).toMatchObject({ digest: exported.manifest_sha256, kind: 'export', space: source });
    expect(cameFrom.note).toContain(source);
    const read = async (space: string) => rows(await request.get(`${stack().door}/op/campaignList`, { headers: scoped(space) }));
    // Import remaps row IDs. Verify values and remapped relationships rather
    // than assuming the destination reuses the source's primary keys.
    const imported = (await read(destination)).find(row => row.title === title)!;
    expect(imported).toMatchObject({ title, brief: 'Portable brief', budget: '42.75', due: '2027-02-03', tags: ['export'] });
    expect(imported.id).toEqual(expect.any(String));
    for (const door of [stack().door, stack().doorB]) {
      const files = await rows(await request.get(`${door}/op/campaignFiles`, {
        headers: scoped(destination), params: { campaign: imported.id },
      }));
      expect(files).toHaveLength(1);
      expect(files[0]).toMatchObject({ campaign: imported.id, name: 'roundtrip.txt', kind: 'text/plain', size: bytes.length });
      const downloaded = await request.get(`${door}/blob/${files[0].file}`, { headers: scoped(destination) });
      expect(downloaded.status()).toBe(200);
      expect(await downloaded.body()).toEqual(bytes);
      await refused(await request.get(`${door}/blob/${files[0].file}`, {
        headers: { 'X-Ordo-Space': destination },
      }), 403, 'access_denied');
    }
    const before = await read(destination);
    await rows(await request.post(`${stack().doorB}/op/std.space.import`, { headers: scoped(destination), data: input }));
    expect(await read(destination)).toEqual(before);
    // Model incomplete copying and an unsupported bundle format in the
    // operator staging area. Never mutate the live database or original export.
    for (const variant of ['incomplete', 'unknown-format']) {
      const broken = resolve(state, 'imports', destination, variant);
      await cp(path, broken, { recursive: true, errorOnExist: true, force: false });
      const manifestPath = resolve(broken, 'manifest.json');
      if (variant === 'incomplete') await rm(manifestPath);
      else {
        const manifest = JSON.parse(await readFile(manifestPath, 'utf8'));
        manifest.format = 'unsupported-release-journey-format';
        await writeFile(manifestPath, JSON.stringify(manifest));
      }
      await refused(await request.post(`${stack().doorB}/op/std.space.import`, {
        headers: scoped(destination), data: { bundle: variant, name: `refused-${randomUUID()}` },
      }), 409, 'import_refused');
      expect(await read(destination)).toEqual(before);
    }
    // The deployment owner lists the bundles Ordo took, this export among them.
    const listed = (await rows(await request.get(`${stack().door}/op/std.deployment.backups`, { headers: admin })))[0].backups;
    expect(listed.filter((b: { digest: string }) => b.digest === exported.manifest_sha256)).toEqual([
      expect.objectContaining({ kind: 'export', space: source, location: path }),
    ]);
    // Nobody else may: with no token it looks like an op that does not exist.
    const noOne = { Origin: stack().page, 'X-Ordo-Space': 'system' };
    await sameRefusal(
      await request.get(`${stack().door}/op/std.deployment.backups`, { headers: noOne }),
      await request.get(`${stack().door}/op/noSuchOp`, { headers: noOne }),
    );
    for (const bundle of ['../source', '/absolute', 'missing-bundle']) {
      await refused(await request.post(`${stack().door}/op/std.space.import`, {
        headers: scoped(destination), data: { bundle, name: `refusal-${randomUUID()}` },
      }), 409, 'import_refused');
      expect(await read(destination)).toEqual(before);
      expect((await read(source)).find(row => row.id === id)).toMatchObject({ title });
    }
    // A bundle edited after it was taken has another digest, and no record
    // answers for it. The import still runs, into an empty tenant, and says so.
    const made = await rows(await request.post(`${stack().door}/op/std.space.create`, {
      headers: { ...admin, 'Idempotency-Key': randomUUID() }, data: { name: `Portability edited ${randomUUID()}`, owner: principal },
    }));
    const third = made[0].space as string;
    tenants.push(third);
    const member = (await rows(await request.get(`${stack().door}/op/people`, { headers: scoped(third) })))[0].id;
    const edited = resolve(state, 'imports', third, 'edited');
    await mkdir(resolve(edited, '..'), { recursive: true });
    await cp(path, edited, { recursive: true, errorOnExist: true, force: false });
    const manifestPath = resolve(edited, 'manifest.json');
    await writeFile(manifestPath, JSON.stringify({ ...JSON.parse(await readFile(manifestPath, 'utf8')), note: 'edited by hand' }));
    await writeFile(`${edited}.people`, JSON.stringify(Object.fromEntries(Object.keys(people).map(k => [k, member]))));
    const twice = (await rows(await request.post(`${stack().door}/op/std.space.import`, {
      headers: scoped(third), data: { bundle: 'edited', name: `edited-${randomUUID()}` },
    })))[0].cameFrom;
    expect(twice.matched).toBeNull();
    expect(twice.digest).not.toBe(exported.manifest_sha256);
    expect(twice.note).toContain('no record of a bundle');
  } finally {
    for (const tenant of tenants.reverse()) {
      await deleteTenant(request, stack().door, scoped(tenant), tenant);
    }
  }
});
