// GENERATED — do not edit; regenerate with `ordo gen ts`.
//
// One corpus program, rebuilt through the builder.
//
// Source of truth: the program's own parsed AST, translated by `ordo_gen::emit`
//
// This file is the GENERATED half of this package. The hand-written
// half is under `src/core/` and is versioned by hand; the boundary
// between them is documented in the package README. An edit here is
// lost the next time the generator runs.

import { backendFunction, domain, entity, f, lit, op, secret, src, synth, t } from '../../src/index.js';

const notes = entity('notes', {
  title: t.text(200),
  body: t.text(),
  summary: t.text(64).optional(),
});

const oneNote = op('oneNote', { id: t.id() }, (b, p) =>
  b
    .source(src('notes').args(f.id.eq(p.id)).pick('title', 'body')));

const retitleNote = op('retitleNote', { id: t.id(), title: t.text(200) }, (b, p) =>
  [
    b.set('notes', { id: p.id, title: p.title }),
  ]);

const suggestTitle = backendFunction('suggestTitle', {
  in: 'notes',
  call: { text: t.text(20000), style: t.text().default(lit('short')) },
  code: 'fn/suggest-title.js',
  egress: ['api.anthropic.com', 'my-model.example.com', '*.example.org'],
  secrets: ['llmKey'],
  uses: ['oneNote', 'retitleNote'],
  limit: { wall: '30s', cpu: '1500ms', memory: '64 mb' },
  nopause: true,
});

const scan = backendFunction('scan', {
  call: { file: t.blob(), pages: t.int().max(lit(50)) },
  code: 'fn/scan.mjs',
  egress: ['*'],
  secrets: ['anyKey', 'hookKey'],
  limit: { wall: '2m', cpu: '1h', memory: '512 kb' },
});

const ping = backendFunction('ping', {
  call: {},
  code: 'fn/ping.js',
  limit: { memory: '1 gb' },
});

export const ordo: string = synth(
  domain('notes'),
  notes,
  oneNote,
  retitleNote,
  secret('llmKey', ['api.anthropic.com', 'my-model.example.com', '*.example.org']),
  secret('anyKey', ['*']),
  secret('hookKey'),
  suggestTitle,
  scan,
  ping,
);
