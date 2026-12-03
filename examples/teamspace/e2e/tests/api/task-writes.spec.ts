import { expect, test, type APIRequestContext, type APIResponse } from '@playwright/test';
import { founder, headers, project, read, rows, stack, unique, type Person } from '../support.js';

/** The project's one task, as `board` lists it. */
async function firstTask(request: APIRequestContext, who: Person, id: string) {
  const task = (await rows(await read(request, who, 'board', { project: id })))[0];
  expect(task.rev, JSON.stringify(task)).toEqual(expect.any(Number));
  return task;
}

const post = (request: APIRequestContext, who: Person, op: string, data: object) =>
  request.post(`${stack().door}/op/${op}`, { headers: { ...headers(who), 'Idempotency-Key': unique('write') }, data });

async function refusal(response: APIResponse, status: number, code: string) {
  expect(response.status(), await response.text()).toBe(status);
  expect((await response.json()).error.code).toBe(code);
}

test('two people edit one task: the second save is refused and the first text stays', async ({ request }) => {
  const fay = await founder(request, 'fay');
  const id = await project(request, fay);
  const task = await firstTask(request, fay, id);
  const first = unique('first');
  await rows(await post(request, fay, 'editTask', { id: task.id, rev: task.rev, title: first }));
  await refusal(await post(request, fay, 'editTask', { id: task.id, rev: task.rev, title: unique('second') }), 409, 'cas_miss');
  const now = await firstTask(request, fay, id);
  expect(now.title).toBe(first);
  expect(now.rev).toBe(task.rev + 1);
});

test('a move with no revision is refused and the task stays where it was', async ({ request }) => {
  const fay = await founder(request, 'fay');
  const id = await project(request, fay);
  const task = await firstTask(request, fay, id);
  await refusal(await post(request, fay, 'moveTask', { id: task.id, status: 'doing' }), 400, 'missing_param');
  expect((await firstTask(request, fay, id)).status).toBe('todo');
});

test('a task cannot take a status the board does not have', async ({ request }) => {
  const fay = await founder(request, 'fay');
  const id = await project(request, fay);
  const task = await firstTask(request, fay, id);
  const response = await post(request, fay, 'moveTask', { id: task.id, rev: task.rev, status: 'abandoned' });
  expect(response.status(), await response.text()).toBeGreaterThanOrEqual(400);
  expect((await response.json()).error.code).toBe('check_violation');
  expect((await firstTask(request, fay, id)).status).toBe('todo');
  expect(await rows(await post(request, fay, 'moveTask', { id: task.id, rev: task.rev, status: 'doing' }))).toHaveLength(1);
  expect((await firstTask(request, fay, id)).status).toBe('doing');
});
