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

import { daily, domain, entity, every, f, fn, lit, op, secret, src, synth, t, when } from '../../src/index.js';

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

const suggestTitle = fn('suggestTitle', {
  in: 'notes',
  call: { text: t.text(20000), style: t.text().default(lit('short')) },
  code: 'fn/suggest-title.js',
  egress: ['api.anthropic.com', 'my-model.example.com', '*.example.org'],
  secrets: ['llmKey'],
  uses: ['oneNote', 'retitleNote'],
  limit: { wall: '30s', cpu: '1500ms', memory: '64 mb' },
  nopause: true,
});

const scan = fn('scan', {
  call: { file: t.blob(), pages: t.int().max(lit(50)) },
  code: 'fn/scan.mjs',
  egress: ['*'],
  secrets: ['anyKey', 'hookKey'],
  limit: { wall: '2m', cpu: '1h', memory: '512 kb' },
});

const ping = fn('ping', {
  call: {},
  code: 'fn/ping.js',
  limit: { memory: '1 gb' },
});

const nightlyDigest = fn('nightlyDigest', {
  in: 'notes',
  trigger: daily('07:00Z'),
  code: 'fn/digest.js',
  egress: ['api.anthropic.com'],
  secrets: ['llmKey'],
  uses: ['oneNote'],
});

const sweep = fn('sweep', {
  trigger: every('15m'),
  code: 'fn/sweep.js',
  limit: { wall: '5m' },
  nopause: true,
});

const onNote = fn('onNote', {
  in: 'notes',
  trigger: when('notes.notes.created'),
  code: 'fn/on-note.js',
  uses: ['retitleNote'],
});

const onNoteWide = fn('onNoteWide', {
  in: 'notes',
  trigger: when('notes.notes.written', { debounce: '90s', coalesce: true }),
  code: 'fn/on-note-wide.js',
  uses: ['retitleNote'],
  nopause: true,
  unguarded: true,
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
  nightlyDigest,
  sweep,
  onNote,
  onNoteWide,
);
