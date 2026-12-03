import { expect, test } from '@playwright/test';
import { founder, identicalRefusal, project, read, rows, stack, stamp } from '../support.js';

test("a founder cannot read another team's board, team or report", async ({ request }) => {
  const fay = await founder(request, 'fay'), gus = await founder(request, 'gus');
  expect(fay.space).not.toBe(gus.space);
  const id = await project(request, fay);
  for (const op of ['board', 'projectTeam', 'reportByProject']) {
    const params: Record<string, string> = op === 'reportByProject'
      ? { today: stamp().slice(0, 10), $refine: JSON.stringify({ where: [{ field: 'id', op: 'eq', value: id }] }) }
      : { project: id };
    expect(await rows(await read(request, gus, op, params))).toEqual([]);
    await identicalRefusal(await read(request, { ...gus, space: fay.space }, op, params), await read(request, gus, 'noSuchOp'), [op, 'noSuchOp']);
  }
});

test('an undeclared op and a forbidden op look the same', async ({ request }) => {
  const fay = await founder(request, 'fay'), gus = await founder(request, 'gus');
  await project(request, fay);
  for (const token of ['', gus.token]) {
    const h = { Origin: stack().page, 'X-Ordo-Space': fay.space, ...(token ? { Authorization: `Bearer ${token}` } : {}) };
    const fetch = (op: string) => request.get(`${stack().door}/op/${op}`, { headers: h, params: { today: stamp().slice(0, 10) } });
    await identicalRefusal(await fetch('reportByProject'), await fetch('noSuchOp'), ['reportByProject', 'noSuchOp']);
  }
});
