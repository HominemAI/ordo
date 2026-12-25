// GENERATED — do not edit; regenerate with `ordo gen ts`.
//
// One typed function per op: params in, terminal-verb builder out.
//
// Source of truth: the deployment's `interface.json` (`ordo.interface/2`), itself a projection of `op_artifact`
//
// This file is the GENERATED half of this package. The hand-written
// half is under `src/core/` and is versioned by hand; the boundary
// between them is documented in the package README. An edit here is
// lost the next time the generator runs.

import type { OrdoClient } from '@hominemai/ordo-sdk/core/client.js';
import type { RefusalClass } from '@hominemai/ordo-sdk/core/refusal.js';
import {
  spec_myNotes,
  spec_mySpaces,
  spec_pinNote,
  spec_pinned,
  spec_publicNotes,
  spec_publicNotesIn,
  spec_std$entries$count,
  spec_std$entries$get,
  spec_std$entries$list,
  spec_std$notesSpaces$count,
  spec_std$notesSpaces$get,
  spec_std$notesSpaces$list,
  spec_std$pins$count,
  spec_std$pins$create,
  spec_std$pins$delete,
  spec_std$pins$get,
  spec_std$pins$list,
  spec_std$pins$update,
  spec_std$published$count,
  spec_std$published$get,
  spec_std$published$list,
} from './specs.js';
import { ReadCall, SingleReadCall, WriteCall } from '@hominemai/ordo-sdk/core/call.js';
import type { OpenField } from '@hominemai/ordo-sdk/core/refine.js';
import type { JsonValue } from '@hominemai/ordo-sdk/core/json.js';
import type * as Ids from './ids.js';

/**
 * One row of `myNotes`.
 *
 * Row identity: `entries`. `synthetic_rows` is false.
 */
export interface MyNotesRow {
  /** `id` */
  readonly id: Ids.EntriesId;
  /** `text` */
  readonly title: string;
  /** `text` */
  readonly body: string;
  /** `json` */
  readonly tags: JsonValue;
  /** `datetime` */
  readonly created: string;
}

/** `myNotes` takes no parameters. */
export type MyNotesParams = Record<never, never>;

/**
 * The fields a `.where` on `myNotes` may test.
 *
 * One per output in `refine.fields`, typed as the row types it. An open field takes all 8 operators; a sealed one takes `eq` and `in`, because a sealed condition rides the blind index. An output that is not here is not refinable, and naming it does not compile.
 */
export interface MyNotesFields {
  readonly id: OpenField<'id', Ids.EntriesId>;
  readonly title: OpenField<'title', string>;
  readonly body: OpenField<'body', string>;
  readonly created: OpenField<'created', string>;
}

/**
 * The refusals `myNotes` declares.
 *
 * The op's own set, not the whole table. The door has refusals that precede any op (`missing_space`, `caller_supplied`, `delegation_required`), so a caught refusal outside this union is not a bug — it is the door speaking before the op did, and `Refusal.declared` says which happened.
 */
export type MyNotesRefusal = Extract<RefusalClass, 'access_denied' | 'invalid_cursor' | 'invalid_refinement' | 'method_mismatch' | 'refinement_unbounded' | 'unknown_param' | 'version_skew'>;

/**
 * `myNotes` — read.
 * Cost class `sql`, rows: <= 100.
 * Terminates in `.fetch()` / `.live()` / `.pages()`.
 * `.live()` is **not generated**: the descriptor carries no log position on the read path, so a subscription cannot be ordered against its own first frame. See the package README.
 * Narrow it with `.where(v => …)` and `.pick(…)` before the verb.
 */
export function myNotes(client: OrdoClient): ReadCall<MyNotesRow, MyNotesRefusal, MyNotesFields> {
  return new ReadCall(client, spec_myNotes, {});
}

/**
 * One row of `mySpaces`.
 */
export interface MySpacesRow {
  /** `text` */
  readonly tenant: string;
  /** `text` */
  readonly name: string;
  /** `text` */
  readonly role: string;
  /** `text` */
  readonly status: string;
}

/** `mySpaces` takes no parameters. */
export type MySpacesParams = Record<never, never>;

/**
 * The fields a `.where` on `mySpaces` may test.
 *
 * One per output in `refine.fields`, typed as the row types it. An open field takes all 8 operators; a sealed one takes `eq` and `in`, because a sealed condition rides the blind index. An output that is not here is not refinable, and naming it does not compile.
 */
export interface MySpacesFields {
  readonly tenant: OpenField<'tenant', string>;
  readonly name: OpenField<'name', string>;
  readonly role: OpenField<'role', string>;
  readonly status: OpenField<'status', string>;
}

/**
 * The refusals `mySpaces` declares.
 *
 * The op's own set, not the whole table. The door has refusals that precede any op (`missing_space`, `caller_supplied`, `delegation_required`), so a caught refusal outside this union is not a bug — it is the door speaking before the op did, and `Refusal.declared` says which happened.
 */
export type MySpacesRefusal = Extract<RefusalClass, 'access_denied' | 'invalid_cursor' | 'invalid_refinement' | 'method_mismatch' | 'refinement_unbounded' | 'unknown_param' | 'version_skew'>;

/**
 * `mySpaces` — read.
 * Cost class `sql`, rows: <= 100.
 * Terminates in `.fetch()` / `.live()` / `.pages()`.
 * `.live()` is **not generated**: the descriptor carries no log position on the read path, so a subscription cannot be ordered against its own first frame. See the package README.
 * Narrow it with `.where(v => …)` and `.pick(…)` before the verb.
 */
export function mySpaces(client: OrdoClient): ReadCall<MySpacesRow, MySpacesRefusal, MySpacesFields> {
  return new ReadCall(client, spec_mySpaces, {});
}

/**
 * The row shape of `pinNote`.
 *
 * A write's rows are the summary `api-engine-design.md` §3 describes; the descriptor declares no output shape for it (`outputs: []`), so this is the honest type rather than an invented one.
 */
export type PinNoteRow = Readonly<Record<string, unknown>>;

/**
 * The parameters of `pinNote`.
 *
 * A type alias rather than an `interface`, deliberately: only an object type alias carries an implicit index signature, and the client's `request` takes the parameters as a record. An `interface` here would need a cast at every generated call site — a hole in exactly the code nobody reviews.
 */
export type PinNoteParams = {
  /** `text` · fills `pins.tenant` */
  readonly tenant: string;
  /** `id` · fills `pins.note` */
  readonly note: Ids.PublishedId;
};

/**
 * The refusals `pinNote` declares.
 *
 * The op's own set, not the whole table. The door has refusals that precede any op (`missing_space`, `caller_supplied`, `delegation_required`), so a caught refusal outside this union is not a bug — it is the door speaking before the op did, and `Refusal.declared` says which happened.
 */
export type PinNoteRefusal = Extract<RefusalClass, 'access_denied' | 'access_guard' | 'idempotency_in_flight' | 'idempotency_mismatch' | 'invalid_param' | 'log_append_failed' | 'method_mismatch' | 'missing_param' | 'not_found' | 'serialization_conflict' | 'unknown_param' | 'version_skew'>;

/**
 * `pinNote` — write.
 *
 * Mode: **creates**.
 * Terminates in `.commit()`.
 */
export function pinNote(client: OrdoClient, params: PinNoteParams): WriteCall<PinNoteRow, PinNoteRefusal> {
  return new WriteCall(client, spec_pinNote, params);
}

/**
 * One row of `pinned`.
 *
 * Row identity: `pins`. `synthetic_rows` is false.
 */
export interface PinnedRow {
  /** `id` */
  readonly id: Ids.PinsId;
  /** `text` */
  readonly tenant: string;
  /** `text` */
  readonly title: string;
  /** `text` */
  readonly body: string;
  /** `datetime` */
  readonly seen: string;
}

/** `pinned` takes no parameters. */
export type PinnedParams = Record<never, never>;

/**
 * The fields a `.where` on `pinned` may test.
 *
 * One per output in `refine.fields`, typed as the row types it. An open field takes all 8 operators; a sealed one takes `eq` and `in`, because a sealed condition rides the blind index. An output that is not here is not refinable, and naming it does not compile.
 */
export interface PinnedFields {
  readonly id: OpenField<'id', Ids.PinsId>;
  readonly tenant: OpenField<'tenant', string>;
  readonly title: OpenField<'title', string>;
  readonly body: OpenField<'body', string>;
  readonly seen: OpenField<'seen', string>;
}

/**
 * The refusals `pinned` declares.
 *
 * The op's own set, not the whole table. The door has refusals that precede any op (`missing_space`, `caller_supplied`, `delegation_required`), so a caught refusal outside this union is not a bug — it is the door speaking before the op did, and `Refusal.declared` says which happened.
 */
export type PinnedRefusal = Extract<RefusalClass, 'access_denied' | 'invalid_cursor' | 'invalid_refinement' | 'method_mismatch' | 'refinement_unbounded' | 'unknown_param' | 'version_skew'>;

/**
 * `pinned` — read.
 * Cost class `sql`, rows: <= 100.
 * Terminates in `.fetch()` / `.live()` / `.pages()`.
 * `.live()` is **not generated**: the descriptor carries no log position on the read path, so a subscription cannot be ordered against its own first frame. See the package README.
 * Narrow it with `.where(v => …)` and `.pick(…)` before the verb.
 */
export function pinned(client: OrdoClient): ReadCall<PinnedRow, PinnedRefusal, PinnedFields> {
  return new ReadCall(client, spec_pinned, {});
}

/**
 * One row of `publicNotes`.
 *
 * Row identity: `published`. `synthetic_rows` is false.
 */
export interface PublicNotesRow {
  /** `id` */
  readonly id: Ids.PublishedId;
  /** `text` */
  readonly title: string;
  /** `text` */
  readonly body: string;
  /** `datetime` */
  readonly created: string;
}

/** `publicNotes` takes no parameters. */
export type PublicNotesParams = Record<never, never>;

/**
 * The fields a `.where` on `publicNotes` may test.
 *
 * One per output in `refine.fields`, typed as the row types it. An open field takes all 8 operators; a sealed one takes `eq` and `in`, because a sealed condition rides the blind index. An output that is not here is not refinable, and naming it does not compile.
 */
export interface PublicNotesFields {
  readonly id: OpenField<'id', Ids.PublishedId>;
  readonly title: OpenField<'title', string>;
  readonly body: OpenField<'body', string>;
  readonly created: OpenField<'created', string>;
}

/**
 * The refusals `publicNotes` declares.
 *
 * The op's own set, not the whole table. The door has refusals that precede any op (`missing_space`, `caller_supplied`, `delegation_required`), so a caught refusal outside this union is not a bug — it is the door speaking before the op did, and `Refusal.declared` says which happened.
 */
export type PublicNotesRefusal = Extract<RefusalClass, 'access_denied' | 'invalid_cursor' | 'invalid_refinement' | 'method_mismatch' | 'refinement_unbounded' | 'unknown_param' | 'version_skew'>;

/**
 * `publicNotes` — read.
 * Cost class `sql`, rows: <= 100.
 * Terminates in `.fetch()` / `.live()` / `.pages()`.
 * `.live()` is **not generated**: the descriptor carries no log position on the read path, so a subscription cannot be ordered against its own first frame. See the package README.
 * Narrow it with `.where(v => …)` and `.pick(…)` before the verb.
 */
export function publicNotes(client: OrdoClient): ReadCall<PublicNotesRow, PublicNotesRefusal, PublicNotesFields> {
  return new ReadCall(client, spec_publicNotes, {});
}

/**
 * One row of `publicNotesIn`.
 *
 * Row identity: `published`. `synthetic_rows` is false.
 */
export interface PublicNotesInRow {
  /** `id` */
  readonly id: Ids.PublishedId;
  /** `text` */
  readonly title: string;
  /** `text` */
  readonly body: string;
  /** `datetime` */
  readonly created: string;
}

/** `publicNotesIn` takes no parameters. */
export type PublicNotesInParams = Record<never, never>;

/**
 * The fields a `.where` on `publicNotesIn` may test.
 *
 * One per output in `refine.fields`, typed as the row types it. An open field takes all 8 operators; a sealed one takes `eq` and `in`, because a sealed condition rides the blind index. An output that is not here is not refinable, and naming it does not compile.
 */
export interface PublicNotesInFields {
  readonly id: OpenField<'id', Ids.PublishedId>;
  readonly title: OpenField<'title', string>;
  readonly body: OpenField<'body', string>;
  readonly created: OpenField<'created', string>;
}

/**
 * The refusals `publicNotesIn` declares.
 *
 * The op's own set, not the whole table. The door has refusals that precede any op (`missing_space`, `caller_supplied`, `delegation_required`), so a caught refusal outside this union is not a bug — it is the door speaking before the op did, and `Refusal.declared` says which happened.
 */
export type PublicNotesInRefusal = Extract<RefusalClass, 'access_denied' | 'invalid_cursor' | 'invalid_refinement' | 'method_mismatch' | 'refinement_unbounded' | 'unknown_param' | 'version_skew'>;

/**
 * `publicNotesIn` — read.
 * Cost class `sql`, rows: <= 100.
 * Terminates in `.fetch()` / `.live()` / `.pages()`.
 * `.live()` is **not generated**: the descriptor carries no log position on the read path, so a subscription cannot be ordered against its own first frame. See the package README.
 * Narrow it with `.where(v => …)` and `.pick(…)` before the verb.
 */
export function publicNotesIn(client: OrdoClient): ReadCall<PublicNotesInRow, PublicNotesInRefusal, PublicNotesInFields> {
  return new ReadCall(client, spec_publicNotesIn, {});
}

/**
 * One row of `std.entries.count`.
 */
export interface StdEntriesCountRow {
  /** `int` */
  readonly n: number;
}

/** `std.entries.count` takes no parameters. */
export type StdEntriesCountParams = Record<never, never>;

/**
 * The fields a `.where` on `std.entries.count` may test.
 *
 * One per output in `refine.fields`, typed as the row types it. An open field takes all 8 operators; a sealed one takes `eq` and `in`, because a sealed condition rides the blind index. An output that is not here is not refinable, and naming it does not compile.
 */
export type StdEntriesCountFields = Record<never, never>;

/**
 * The refusals `std.entries.count` declares.
 *
 * The op's own set, not the whole table. The door has refusals that precede any op (`missing_space`, `caller_supplied`, `delegation_required`), so a caught refusal outside this union is not a bug — it is the door speaking before the op did, and `Refusal.declared` says which happened.
 */
export type StdEntriesCountRefusal = Extract<RefusalClass, 'access_denied' | 'invalid_cursor' | 'invalid_refinement' | 'method_mismatch' | 'refinement_unbounded' | 'unknown_param' | 'version_skew'>;

/**
 * `std.entries.count` — read.
 * Cost class `sql`, rows: <= 1.
 * Terminates in `.fetch()` / `.live()`.
 * `.live()` is **not generated**: the descriptor carries no log position on the read path, so a subscription cannot be ordered against its own first frame. See the package README.
 * Narrow it with `.where(v => …)` and `.pick(…)` before the verb.
 */
export function std$entries$count(client: OrdoClient): SingleReadCall<StdEntriesCountRow, StdEntriesCountRefusal, StdEntriesCountFields> {
  return new SingleReadCall(client, spec_std$entries$count, {});
}

/**
 * One row of `std.entries.get`.
 *
 * Row identity: `entries`. `synthetic_rows` is false.
 */
export interface StdEntriesGetRow {
  /** `id` */
  readonly id: Ids.EntriesId;
  /** `text` */
  readonly title: string;
  /** `text` */
  readonly body: string;
  /** `json` */
  readonly tags: JsonValue;
  /** `datetime` */
  readonly created: string;
}

/**
 * The parameters of `std.entries.get`.
 *
 * A type alias rather than an `interface`, deliberately: only an object type alias carries an implicit index signature, and the client's `request` takes the parameters as a record. An `interface` here would need a cast at every generated call site — a hole in exactly the code nobody reviews.
 */
export type StdEntriesGetParams = {
  /** `id` */
  readonly id: Ids.EntriesId;
};

/**
 * The fields a `.where` on `std.entries.get` may test.
 *
 * One per output in `refine.fields`, typed as the row types it. An open field takes all 8 operators; a sealed one takes `eq` and `in`, because a sealed condition rides the blind index. An output that is not here is not refinable, and naming it does not compile.
 */
export interface StdEntriesGetFields {
  readonly id: OpenField<'id', Ids.EntriesId>;
  readonly title: OpenField<'title', string>;
  readonly body: OpenField<'body', string>;
  readonly created: OpenField<'created', string>;
}

/**
 * The refusals `std.entries.get` declares.
 *
 * The op's own set, not the whole table. The door has refusals that precede any op (`missing_space`, `caller_supplied`, `delegation_required`), so a caught refusal outside this union is not a bug — it is the door speaking before the op did, and `Refusal.declared` says which happened.
 */
export type StdEntriesGetRefusal = Extract<RefusalClass, 'access_denied' | 'invalid_cursor' | 'invalid_param' | 'invalid_refinement' | 'method_mismatch' | 'missing_param' | 'refinement_unbounded' | 'unknown_param' | 'version_skew'>;

/**
 * `std.entries.get` — read.
 * Cost class `sql`, rows: <= 1.
 * Terminates in `.fetch()` / `.live()` / `.pages()`.
 * `.live()` is **not generated**: the descriptor carries no log position on the read path, so a subscription cannot be ordered against its own first frame. See the package README.
 * Narrow it with `.where(v => …)` and `.pick(…)` before the verb.
 */
export function std$entries$get(client: OrdoClient, params: StdEntriesGetParams): ReadCall<StdEntriesGetRow, StdEntriesGetRefusal, StdEntriesGetFields> {
  return new ReadCall(client, spec_std$entries$get, params);
}

/**
 * One row of `std.entries.list`.
 *
 * Row identity: `entries`. `synthetic_rows` is false.
 */
export interface StdEntriesListRow {
  /** `id` */
  readonly id: Ids.EntriesId;
  /** `text` */
  readonly title: string;
  /** `text` */
  readonly body: string;
  /** `json` */
  readonly tags: JsonValue;
  /** `datetime` */
  readonly created: string;
}

/** `std.entries.list` takes no parameters. */
export type StdEntriesListParams = Record<never, never>;

/**
 * The fields a `.where` on `std.entries.list` may test.
 *
 * One per output in `refine.fields`, typed as the row types it. An open field takes all 8 operators; a sealed one takes `eq` and `in`, because a sealed condition rides the blind index. An output that is not here is not refinable, and naming it does not compile.
 */
export interface StdEntriesListFields {
  readonly id: OpenField<'id', Ids.EntriesId>;
  readonly title: OpenField<'title', string>;
  readonly body: OpenField<'body', string>;
  readonly created: OpenField<'created', string>;
}

/**
 * The refusals `std.entries.list` declares.
 *
 * The op's own set, not the whole table. The door has refusals that precede any op (`missing_space`, `caller_supplied`, `delegation_required`), so a caught refusal outside this union is not a bug — it is the door speaking before the op did, and `Refusal.declared` says which happened.
 */
export type StdEntriesListRefusal = Extract<RefusalClass, 'access_denied' | 'invalid_cursor' | 'invalid_refinement' | 'method_mismatch' | 'refinement_unbounded' | 'unknown_param' | 'version_skew'>;

/**
 * `std.entries.list` — read.
 * Cost class `sql`, rows: unbounded (pageable).
 * Terminates in `.fetch()` / `.live()` / `.pages()`.
 * `.live()` is **not generated**: the descriptor carries no log position on the read path, so a subscription cannot be ordered against its own first frame. See the package README.
 * Narrow it with `.where(v => …)` and `.pick(…)` before the verb.
 */
export function std$entries$list(client: OrdoClient): ReadCall<StdEntriesListRow, StdEntriesListRefusal, StdEntriesListFields> {
  return new ReadCall(client, spec_std$entries$list, {});
}

/**
 * One row of `std.notesSpaces.count`.
 */
export interface StdNotesSpacesCountRow {
  /** `int` */
  readonly n: number;
}

/** `std.notesSpaces.count` takes no parameters. */
export type StdNotesSpacesCountParams = Record<never, never>;

/**
 * The fields a `.where` on `std.notesSpaces.count` may test.
 *
 * One per output in `refine.fields`, typed as the row types it. An open field takes all 8 operators; a sealed one takes `eq` and `in`, because a sealed condition rides the blind index. An output that is not here is not refinable, and naming it does not compile.
 */
export type StdNotesSpacesCountFields = Record<never, never>;

/**
 * The refusals `std.notesSpaces.count` declares.
 *
 * The op's own set, not the whole table. The door has refusals that precede any op (`missing_space`, `caller_supplied`, `delegation_required`), so a caught refusal outside this union is not a bug — it is the door speaking before the op did, and `Refusal.declared` says which happened.
 */
export type StdNotesSpacesCountRefusal = Extract<RefusalClass, 'access_denied' | 'invalid_cursor' | 'invalid_refinement' | 'method_mismatch' | 'refinement_unbounded' | 'unknown_param' | 'version_skew'>;

/**
 * `std.notesSpaces.count` — read.
 * Cost class `sql`, rows: <= 1.
 * Terminates in `.fetch()` / `.live()`.
 * `.live()` is **not generated**: the descriptor carries no log position on the read path, so a subscription cannot be ordered against its own first frame. See the package README.
 * Narrow it with `.where(v => …)` and `.pick(…)` before the verb.
 */
export function std$notesSpaces$count(client: OrdoClient): SingleReadCall<StdNotesSpacesCountRow, StdNotesSpacesCountRefusal, StdNotesSpacesCountFields> {
  return new SingleReadCall(client, spec_std$notesSpaces$count, {});
}

/**
 * One row of `std.notesSpaces.get`.
 *
 * Row identity: `notesSpaces`. `synthetic_rows` is false.
 */
export interface StdNotesSpacesGetRow {
  /** `id` */
  readonly id: Ids.NotesSpacesId;
  /** `text` */
  readonly tenant: string;
  /** `text` */
  readonly name: string;
  /** `text` */
  readonly role: string;
  /** `text` */
  readonly status: string;
}

/**
 * The parameters of `std.notesSpaces.get`.
 *
 * A type alias rather than an `interface`, deliberately: only an object type alias carries an implicit index signature, and the client's `request` takes the parameters as a record. An `interface` here would need a cast at every generated call site — a hole in exactly the code nobody reviews.
 */
export type StdNotesSpacesGetParams = {
  /** `id` */
  readonly id: Ids.NotesSpacesId;
};

/**
 * The fields a `.where` on `std.notesSpaces.get` may test.
 *
 * One per output in `refine.fields`, typed as the row types it. An open field takes all 8 operators; a sealed one takes `eq` and `in`, because a sealed condition rides the blind index. An output that is not here is not refinable, and naming it does not compile.
 */
export interface StdNotesSpacesGetFields {
  readonly id: OpenField<'id', Ids.NotesSpacesId>;
  readonly tenant: OpenField<'tenant', string>;
  readonly name: OpenField<'name', string>;
  readonly role: OpenField<'role', string>;
  readonly status: OpenField<'status', string>;
}

/**
 * The refusals `std.notesSpaces.get` declares.
 *
 * The op's own set, not the whole table. The door has refusals that precede any op (`missing_space`, `caller_supplied`, `delegation_required`), so a caught refusal outside this union is not a bug — it is the door speaking before the op did, and `Refusal.declared` says which happened.
 */
export type StdNotesSpacesGetRefusal = Extract<RefusalClass, 'access_denied' | 'invalid_cursor' | 'invalid_param' | 'invalid_refinement' | 'method_mismatch' | 'missing_param' | 'refinement_unbounded' | 'unknown_param' | 'version_skew'>;

/**
 * `std.notesSpaces.get` — read.
 * Cost class `sql`, rows: <= 1.
 * Terminates in `.fetch()` / `.live()` / `.pages()`.
 * `.live()` is **not generated**: the descriptor carries no log position on the read path, so a subscription cannot be ordered against its own first frame. See the package README.
 * Narrow it with `.where(v => …)` and `.pick(…)` before the verb.
 */
export function std$notesSpaces$get(client: OrdoClient, params: StdNotesSpacesGetParams): ReadCall<StdNotesSpacesGetRow, StdNotesSpacesGetRefusal, StdNotesSpacesGetFields> {
  return new ReadCall(client, spec_std$notesSpaces$get, params);
}

/**
 * One row of `std.notesSpaces.list`.
 *
 * Row identity: `notesSpaces`. `synthetic_rows` is false.
 */
export interface StdNotesSpacesListRow {
  /** `id` */
  readonly id: Ids.NotesSpacesId;
  /** `text` */
  readonly tenant: string;
  /** `text` */
  readonly name: string;
  /** `text` */
  readonly role: string;
  /** `text` */
  readonly status: string;
}

/** `std.notesSpaces.list` takes no parameters. */
export type StdNotesSpacesListParams = Record<never, never>;

/**
 * The fields a `.where` on `std.notesSpaces.list` may test.
 *
 * One per output in `refine.fields`, typed as the row types it. An open field takes all 8 operators; a sealed one takes `eq` and `in`, because a sealed condition rides the blind index. An output that is not here is not refinable, and naming it does not compile.
 */
export interface StdNotesSpacesListFields {
  readonly id: OpenField<'id', Ids.NotesSpacesId>;
  readonly tenant: OpenField<'tenant', string>;
  readonly name: OpenField<'name', string>;
  readonly role: OpenField<'role', string>;
  readonly status: OpenField<'status', string>;
}

/**
 * The refusals `std.notesSpaces.list` declares.
 *
 * The op's own set, not the whole table. The door has refusals that precede any op (`missing_space`, `caller_supplied`, `delegation_required`), so a caught refusal outside this union is not a bug — it is the door speaking before the op did, and `Refusal.declared` says which happened.
 */
export type StdNotesSpacesListRefusal = Extract<RefusalClass, 'access_denied' | 'invalid_cursor' | 'invalid_refinement' | 'method_mismatch' | 'refinement_unbounded' | 'unknown_param' | 'version_skew'>;

/**
 * `std.notesSpaces.list` — read.
 * Cost class `sql`, rows: unbounded (pageable).
 * Terminates in `.fetch()` / `.live()` / `.pages()`.
 * `.live()` is **not generated**: the descriptor carries no log position on the read path, so a subscription cannot be ordered against its own first frame. See the package README.
 * Narrow it with `.where(v => …)` and `.pick(…)` before the verb.
 */
export function std$notesSpaces$list(client: OrdoClient): ReadCall<StdNotesSpacesListRow, StdNotesSpacesListRefusal, StdNotesSpacesListFields> {
  return new ReadCall(client, spec_std$notesSpaces$list, {});
}

/**
 * One row of `std.pins.count`.
 */
export interface StdPinsCountRow {
  /** `int` */
  readonly n: number;
}

/** `std.pins.count` takes no parameters. */
export type StdPinsCountParams = Record<never, never>;

/**
 * The fields a `.where` on `std.pins.count` may test.
 *
 * One per output in `refine.fields`, typed as the row types it. An open field takes all 8 operators; a sealed one takes `eq` and `in`, because a sealed condition rides the blind index. An output that is not here is not refinable, and naming it does not compile.
 */
export type StdPinsCountFields = Record<never, never>;

/**
 * The refusals `std.pins.count` declares.
 *
 * The op's own set, not the whole table. The door has refusals that precede any op (`missing_space`, `caller_supplied`, `delegation_required`), so a caught refusal outside this union is not a bug — it is the door speaking before the op did, and `Refusal.declared` says which happened.
 */
export type StdPinsCountRefusal = Extract<RefusalClass, 'access_denied' | 'invalid_cursor' | 'invalid_refinement' | 'method_mismatch' | 'refinement_unbounded' | 'unknown_param' | 'version_skew'>;

/**
 * `std.pins.count` — read.
 * Cost class `sql`, rows: <= 1.
 * Terminates in `.fetch()` / `.live()`.
 * `.live()` is **not generated**: the descriptor carries no log position on the read path, so a subscription cannot be ordered against its own first frame. See the package README.
 * Narrow it with `.where(v => …)` and `.pick(…)` before the verb.
 */
export function std$pins$count(client: OrdoClient): SingleReadCall<StdPinsCountRow, StdPinsCountRefusal, StdPinsCountFields> {
  return new SingleReadCall(client, spec_std$pins$count, {});
}

/**
 * The row shape of `std.pins.create`.
 *
 * A write's rows are the summary `api-engine-design.md` §3 describes; the descriptor declares no output shape for it (`outputs: []`), so this is the honest type rather than an invented one.
 */
export type StdPinsCreateRow = Readonly<Record<string, unknown>>;

/**
 * The parameters of `std.pins.create`.
 *
 * A type alias rather than an `interface`, deliberately: only an object type alias carries an implicit index signature, and the client's `request` takes the parameters as a record. An `interface` here would need a cast at every generated call site — a hole in exactly the code nobody reviews.
 */
export type StdPinsCreateParams = {
  /** `text` · fills `pins.tenant` */
  readonly tenant: string;
  /** `id` · fills `pins.note` */
  readonly note: Ids.PublishedId;
  /** `text` · fills `pins.title` · has a default; omit to take it */
  readonly title?: string;
  /** `text` · fills `pins.body` · has a default; omit to take it */
  readonly body?: string;
  /** `datetime` · fills `pins.seen` · has a default; omit it or pass null to take it */
  readonly seen?: string | null;
};

/**
 * The refusals `std.pins.create` declares.
 *
 * The op's own set, not the whole table. The door has refusals that precede any op (`missing_space`, `caller_supplied`, `delegation_required`), so a caught refusal outside this union is not a bug — it is the door speaking before the op did, and `Refusal.declared` says which happened.
 */
export type StdPinsCreateRefusal = Extract<RefusalClass, 'access_denied' | 'access_guard' | 'idempotency_in_flight' | 'idempotency_mismatch' | 'invalid_param' | 'log_append_failed' | 'method_mismatch' | 'missing_param' | 'not_found' | 'serialization_conflict' | 'unknown_param' | 'version_skew'>;

/**
 * `std.pins.create` — write.
 *
 * Mode: **creates**.
 * Terminates in `.commit()`.
 */
export function std$pins$create(client: OrdoClient, params: StdPinsCreateParams): WriteCall<StdPinsCreateRow, StdPinsCreateRefusal> {
  return new WriteCall(client, spec_std$pins$create, params);
}

/**
 * The row shape of `std.pins.delete`.
 *
 * A write's rows are the summary `api-engine-design.md` §3 describes; the descriptor declares no output shape for it (`outputs: []`), so this is the honest type rather than an invented one.
 */
export type StdPinsDeleteRow = Readonly<Record<string, unknown>>;

/**
 * The parameters of `std.pins.delete`.
 *
 * A type alias rather than an `interface`, deliberately: only an object type alias carries an implicit index signature, and the client's `request` takes the parameters as a record. An `interface` here would need a cast at every generated call site — a hole in exactly the code nobody reviews.
 */
export type StdPinsDeleteParams = {
  /** `id` */
  readonly id: Ids.PinsId;
};

/**
 * The refusals `std.pins.delete` declares.
 *
 * The op's own set, not the whole table. The door has refusals that precede any op (`missing_space`, `caller_supplied`, `delegation_required`), so a caught refusal outside this union is not a bug — it is the door speaking before the op did, and `Refusal.declared` says which happened.
 */
export type StdPinsDeleteRefusal = Extract<RefusalClass, 'access_denied' | 'access_guard' | 'idempotency_in_flight' | 'idempotency_mismatch' | 'invalid_param' | 'log_append_failed' | 'method_mismatch' | 'missing_param' | 'not_found' | 'serialization_conflict' | 'unknown_param' | 'version_skew'>;

/**
 * `std.pins.delete` — delete.
 *
 * Mode: **deletes**.
 * Terminates in `.commit()`.
 */
export function std$pins$delete(client: OrdoClient, params: StdPinsDeleteParams): WriteCall<StdPinsDeleteRow, StdPinsDeleteRefusal> {
  return new WriteCall(client, spec_std$pins$delete, params);
}

/**
 * One row of `std.pins.get`.
 *
 * Row identity: `pins`. `synthetic_rows` is false.
 */
export interface StdPinsGetRow {
  /** `id` */
  readonly id: Ids.PinsId;
  /** `int` */
  readonly rev: number;
  /** `text` */
  readonly tenant: string;
  /** `id` */
  readonly note: Ids.PublishedId;
  /** `text` */
  readonly title: string;
  /** `text` */
  readonly body: string;
  /** `datetime` */
  readonly seen: string;
}

/**
 * The parameters of `std.pins.get`.
 *
 * A type alias rather than an `interface`, deliberately: only an object type alias carries an implicit index signature, and the client's `request` takes the parameters as a record. An `interface` here would need a cast at every generated call site — a hole in exactly the code nobody reviews.
 */
export type StdPinsGetParams = {
  /** `id` */
  readonly id: Ids.PinsId;
};

/**
 * The fields a `.where` on `std.pins.get` may test.
 *
 * One per output in `refine.fields`, typed as the row types it. An open field takes all 8 operators; a sealed one takes `eq` and `in`, because a sealed condition rides the blind index. An output that is not here is not refinable, and naming it does not compile.
 */
export interface StdPinsGetFields {
  readonly id: OpenField<'id', Ids.PinsId>;
  readonly rev: OpenField<'rev', number>;
  readonly tenant: OpenField<'tenant', string>;
  readonly note: OpenField<'note', Ids.PublishedId>;
  readonly title: OpenField<'title', string>;
  readonly body: OpenField<'body', string>;
  readonly seen: OpenField<'seen', string>;
}

/**
 * The refusals `std.pins.get` declares.
 *
 * The op's own set, not the whole table. The door has refusals that precede any op (`missing_space`, `caller_supplied`, `delegation_required`), so a caught refusal outside this union is not a bug — it is the door speaking before the op did, and `Refusal.declared` says which happened.
 */
export type StdPinsGetRefusal = Extract<RefusalClass, 'access_denied' | 'invalid_cursor' | 'invalid_param' | 'invalid_refinement' | 'method_mismatch' | 'missing_param' | 'refinement_unbounded' | 'unknown_param' | 'version_skew'>;

/**
 * `std.pins.get` — read.
 * Cost class `sql`, rows: <= 1.
 * Terminates in `.fetch()` / `.live()` / `.pages()`.
 * `.live()` is **not generated**: the descriptor carries no log position on the read path, so a subscription cannot be ordered against its own first frame. See the package README.
 * Narrow it with `.where(v => …)` and `.pick(…)` before the verb.
 */
export function std$pins$get(client: OrdoClient, params: StdPinsGetParams): ReadCall<StdPinsGetRow, StdPinsGetRefusal, StdPinsGetFields> {
  return new ReadCall(client, spec_std$pins$get, params);
}

/**
 * One row of `std.pins.list`.
 *
 * Row identity: `pins`. `synthetic_rows` is false.
 */
export interface StdPinsListRow {
  /** `id` */
  readonly id: Ids.PinsId;
  /** `int` */
  readonly rev: number;
  /** `text` */
  readonly tenant: string;
  /** `id` */
  readonly note: Ids.PublishedId;
  /** `text` */
  readonly title: string;
  /** `text` */
  readonly body: string;
  /** `datetime` */
  readonly seen: string;
}

/** `std.pins.list` takes no parameters. */
export type StdPinsListParams = Record<never, never>;

/**
 * The fields a `.where` on `std.pins.list` may test.
 *
 * One per output in `refine.fields`, typed as the row types it. An open field takes all 8 operators; a sealed one takes `eq` and `in`, because a sealed condition rides the blind index. An output that is not here is not refinable, and naming it does not compile.
 */
export interface StdPinsListFields {
  readonly id: OpenField<'id', Ids.PinsId>;
  readonly rev: OpenField<'rev', number>;
  readonly tenant: OpenField<'tenant', string>;
  readonly note: OpenField<'note', Ids.PublishedId>;
  readonly title: OpenField<'title', string>;
  readonly body: OpenField<'body', string>;
  readonly seen: OpenField<'seen', string>;
}

/**
 * The refusals `std.pins.list` declares.
 *
 * The op's own set, not the whole table. The door has refusals that precede any op (`missing_space`, `caller_supplied`, `delegation_required`), so a caught refusal outside this union is not a bug — it is the door speaking before the op did, and `Refusal.declared` says which happened.
 */
export type StdPinsListRefusal = Extract<RefusalClass, 'access_denied' | 'invalid_cursor' | 'invalid_refinement' | 'method_mismatch' | 'refinement_unbounded' | 'unknown_param' | 'version_skew'>;

/**
 * `std.pins.list` — read.
 * Cost class `sql`, rows: unbounded (pageable).
 * Terminates in `.fetch()` / `.live()` / `.pages()`.
 * `.live()` is **not generated**: the descriptor carries no log position on the read path, so a subscription cannot be ordered against its own first frame. See the package README.
 * Narrow it with `.where(v => …)` and `.pick(…)` before the verb.
 */
export function std$pins$list(client: OrdoClient): ReadCall<StdPinsListRow, StdPinsListRefusal, StdPinsListFields> {
  return new ReadCall(client, spec_std$pins$list, {});
}

/**
 * The row shape of `std.pins.update`.
 *
 * A write's rows are the summary `api-engine-design.md` §3 describes; the descriptor declares no output shape for it (`outputs: []`), so this is the honest type rather than an invented one.
 */
export type StdPinsUpdateRow = Readonly<Record<string, unknown>>;

/**
 * The parameters of `std.pins.update`.
 *
 * A type alias rather than an `interface`, deliberately: only an object type alias carries an implicit index signature, and the client's `request` takes the parameters as a record. An `interface` here would need a cast at every generated call site — a hole in exactly the code nobody reviews.
 */
export type StdPinsUpdateParams = {
  /** `id` */
  readonly id: Ids.PinsId;
  /** `int` */
  readonly rev: number;
  /** `text` · fills `pins.tenant` */
  readonly tenant: string;
  /** `id` · fills `pins.note` */
  readonly note: Ids.PublishedId;
  /** `text` · fills `pins.title` */
  readonly title: string;
  /** `text` · fills `pins.body` */
  readonly body: string;
  /** `datetime` · fills `pins.seen` */
  readonly seen: string;
};

/**
 * The refusals `std.pins.update` declares.
 *
 * The op's own set, not the whole table. The door has refusals that precede any op (`missing_space`, `caller_supplied`, `delegation_required`), so a caught refusal outside this union is not a bug — it is the door speaking before the op did, and `Refusal.declared` says which happened.
 */
export type StdPinsUpdateRefusal = Extract<RefusalClass, 'access_denied' | 'access_guard' | 'cas_miss' | 'idempotency_in_flight' | 'idempotency_mismatch' | 'invalid_param' | 'log_append_failed' | 'method_mismatch' | 'missing_param' | 'not_found' | 'serialization_conflict' | 'unknown_param' | 'version_skew'>;

/**
 * `std.pins.update` — write.
 *
 * Mode: **converges**.
 * Terminates in `.commit()`.
 */
export function std$pins$update(client: OrdoClient, params: StdPinsUpdateParams): WriteCall<StdPinsUpdateRow, StdPinsUpdateRefusal> {
  return new WriteCall(client, spec_std$pins$update, params);
}

/**
 * One row of `std.published.count`.
 */
export interface StdPublishedCountRow {
  /** `int` */
  readonly n: number;
}

/** `std.published.count` takes no parameters. */
export type StdPublishedCountParams = Record<never, never>;

/**
 * The fields a `.where` on `std.published.count` may test.
 *
 * One per output in `refine.fields`, typed as the row types it. An open field takes all 8 operators; a sealed one takes `eq` and `in`, because a sealed condition rides the blind index. An output that is not here is not refinable, and naming it does not compile.
 */
export type StdPublishedCountFields = Record<never, never>;

/**
 * The refusals `std.published.count` declares.
 *
 * The op's own set, not the whole table. The door has refusals that precede any op (`missing_space`, `caller_supplied`, `delegation_required`), so a caught refusal outside this union is not a bug — it is the door speaking before the op did, and `Refusal.declared` says which happened.
 */
export type StdPublishedCountRefusal = Extract<RefusalClass, 'access_denied' | 'invalid_cursor' | 'invalid_refinement' | 'method_mismatch' | 'refinement_unbounded' | 'unknown_param' | 'version_skew'>;

/**
 * `std.published.count` — read.
 * Cost class `sql`, rows: <= 1.
 * Terminates in `.fetch()` / `.live()`.
 * `.live()` is **not generated**: the descriptor carries no log position on the read path, so a subscription cannot be ordered against its own first frame. See the package README.
 * Narrow it with `.where(v => …)` and `.pick(…)` before the verb.
 */
export function std$published$count(client: OrdoClient): SingleReadCall<StdPublishedCountRow, StdPublishedCountRefusal, StdPublishedCountFields> {
  return new SingleReadCall(client, spec_std$published$count, {});
}

/**
 * One row of `std.published.get`.
 *
 * Row identity: `published`. `synthetic_rows` is false.
 */
export interface StdPublishedGetRow {
  /** `id` */
  readonly id: Ids.PublishedId;
  /** `text` */
  readonly title: string;
  /** `text` */
  readonly body: string;
  /** `datetime` */
  readonly created: string;
}

/**
 * The parameters of `std.published.get`.
 *
 * A type alias rather than an `interface`, deliberately: only an object type alias carries an implicit index signature, and the client's `request` takes the parameters as a record. An `interface` here would need a cast at every generated call site — a hole in exactly the code nobody reviews.
 */
export type StdPublishedGetParams = {
  /** `id` */
  readonly id: Ids.PublishedId;
};

/**
 * The fields a `.where` on `std.published.get` may test.
 *
 * One per output in `refine.fields`, typed as the row types it. An open field takes all 8 operators; a sealed one takes `eq` and `in`, because a sealed condition rides the blind index. An output that is not here is not refinable, and naming it does not compile.
 */
export interface StdPublishedGetFields {
  readonly id: OpenField<'id', Ids.PublishedId>;
  readonly title: OpenField<'title', string>;
  readonly body: OpenField<'body', string>;
  readonly created: OpenField<'created', string>;
}

/**
 * The refusals `std.published.get` declares.
 *
 * The op's own set, not the whole table. The door has refusals that precede any op (`missing_space`, `caller_supplied`, `delegation_required`), so a caught refusal outside this union is not a bug — it is the door speaking before the op did, and `Refusal.declared` says which happened.
 */
export type StdPublishedGetRefusal = Extract<RefusalClass, 'access_denied' | 'invalid_cursor' | 'invalid_param' | 'invalid_refinement' | 'method_mismatch' | 'missing_param' | 'refinement_unbounded' | 'unknown_param' | 'version_skew'>;

/**
 * `std.published.get` — read.
 * Cost class `sql`, rows: <= 1.
 * Terminates in `.fetch()` / `.live()` / `.pages()`.
 * `.live()` is **not generated**: the descriptor carries no log position on the read path, so a subscription cannot be ordered against its own first frame. See the package README.
 * Narrow it with `.where(v => …)` and `.pick(…)` before the verb.
 */
export function std$published$get(client: OrdoClient, params: StdPublishedGetParams): ReadCall<StdPublishedGetRow, StdPublishedGetRefusal, StdPublishedGetFields> {
  return new ReadCall(client, spec_std$published$get, params);
}

/**
 * One row of `std.published.list`.
 *
 * Row identity: `published`. `synthetic_rows` is false.
 */
export interface StdPublishedListRow {
  /** `id` */
  readonly id: Ids.PublishedId;
  /** `text` */
  readonly title: string;
  /** `text` */
  readonly body: string;
  /** `datetime` */
  readonly created: string;
}

/** `std.published.list` takes no parameters. */
export type StdPublishedListParams = Record<never, never>;

/**
 * The fields a `.where` on `std.published.list` may test.
 *
 * One per output in `refine.fields`, typed as the row types it. An open field takes all 8 operators; a sealed one takes `eq` and `in`, because a sealed condition rides the blind index. An output that is not here is not refinable, and naming it does not compile.
 */
export interface StdPublishedListFields {
  readonly id: OpenField<'id', Ids.PublishedId>;
  readonly title: OpenField<'title', string>;
  readonly body: OpenField<'body', string>;
  readonly created: OpenField<'created', string>;
}

/**
 * The refusals `std.published.list` declares.
 *
 * The op's own set, not the whole table. The door has refusals that precede any op (`missing_space`, `caller_supplied`, `delegation_required`), so a caught refusal outside this union is not a bug — it is the door speaking before the op did, and `Refusal.declared` says which happened.
 */
export type StdPublishedListRefusal = Extract<RefusalClass, 'access_denied' | 'invalid_cursor' | 'invalid_refinement' | 'method_mismatch' | 'refinement_unbounded' | 'unknown_param' | 'version_skew'>;

/**
 * `std.published.list` — read.
 * Cost class `sql`, rows: unbounded (pageable).
 * Terminates in `.fetch()` / `.live()` / `.pages()`.
 * `.live()` is **not generated**: the descriptor carries no log position on the read path, so a subscription cannot be ordered against its own first frame. See the package README.
 * Narrow it with `.where(v => …)` and `.pick(…)` before the verb.
 */
export function std$published$list(client: OrdoClient): ReadCall<StdPublishedListRow, StdPublishedListRefusal, StdPublishedListFields> {
  return new ReadCall(client, spec_std$published$list, {});
}

/**
 * Every op, keyed by its real (possibly dotted) name.
 *
 * For dispatch that is dynamic on the caller's side. Prefer the named exports where the op is known at author time — they tree-shake and this object does not.
 */
export const ops = {
  myNotes: myNotes,
  mySpaces: mySpaces,
  pinNote: pinNote,
  pinned: pinned,
  publicNotes: publicNotes,
  publicNotesIn: publicNotesIn,
  'std.entries.count': std$entries$count,
  'std.entries.get': std$entries$get,
  'std.entries.list': std$entries$list,
  'std.notesSpaces.count': std$notesSpaces$count,
  'std.notesSpaces.get': std$notesSpaces$get,
  'std.notesSpaces.list': std$notesSpaces$list,
  'std.pins.count': std$pins$count,
  'std.pins.create': std$pins$create,
  'std.pins.delete': std$pins$delete,
  'std.pins.get': std$pins$get,
  'std.pins.list': std$pins$list,
  'std.pins.update': std$pins$update,
  'std.published.count': std$published$count,
  'std.published.get': std$published$get,
  'std.published.list': std$published$list,
} as const;
