/** Where a call's parameters go: the URL, or the body. */

import { describe, expect, it } from 'vitest';
import { sentParams } from '../src/core/json.js';

describe('sentParams', () => {
  it('sends a write in the body and a read in the query', () => {
    expect(sentParams('POST', { a: 1 }, '{"where":"x"}')).toEqual({
      query: '',
      body: '{"a":1,"$refine":{"where":"x"}}',
    });
    expect(sentParams('GET', { a: 1, b: null, c: [1] }, '{}')).toEqual({
      query: '?a=1&c=%5B1%5D&%24refine=%7B%7D',
    });
    expect(sentParams('GET', {})).toEqual({ query: '' });
  });

  it('sends a delete in the query, and in the body when it takes a list', () => {
    expect(sentParams('DELETE', { id: 'task_1', note: null })).toEqual({ query: '?id=task_1' });
    const gone = Array.from({ length: 100 }, (_, i) => ({ id: `task_${i}` }));
    const sent = sentParams('DELETE', { id: 'task_1', gone });
    expect(sent.query).toBe('');
    expect(JSON.parse(sent.body ?? '')).toEqual({ id: 'task_1', gone });
  });
});
