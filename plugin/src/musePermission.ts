// The plugin side of ADR 0025 permission sync (muse-write.md, table 2):
// the user grants Muse permission for the note that is open now, and the
// plugin sends the permitted-note list to the bridge, which saves it
// (muse-writes.json, 0600). Permission is granted only here, in the plugin,
// never by MCP (ADR 0022 T3).
//
// The plugin cannot persist data on the device, so the list lives only in
// this session: the bridge names the notes it already permits in the
// welcome (`musePermitted`), and the settings screen seeds its list from
// that on connect. A grant made in an earlier session is therefore not lost
// when the plugin restarts.
//
// Full-note reading is NOT in this slice: `read_note` still returns bridge
// history only. Whether the plugin SDK can read a note's full text is still
// unverified on a real device (ADR 0025), so nothing here claims it can.

import type {ClientMessage} from './protocol';

/** A note id the bridge will accept: 1–128 characters, no control
 * characters, no whitespace (the bridge's `musewrite::valid_id`,
 * muse-write.md note-id row). The note id is the open note's file path;
 * whether that id is stable across a rename is still unverified on a real
 * device (ADR 0025). */
export function validNoteId(id: unknown): id is string {
  if (typeof id !== 'string') {
    return false;
  }
  const chars = [...id];
  if (chars.length < 1 || chars.length > NOTE_ID_MAX_CHARS) {
    return false;
  }
  return chars.every(c => {
    const cp = c.codePointAt(0) ?? 0;
    return cp > 0x20 && cp !== 0x7f && !/\s/.test(c);
  });
}

export const NOTE_ID_MAX_CHARS = 128;

/** A `museWrite` text is at most 2000 characters (muse-write.md ❓2, the
 * bridge's `MAX_TEXT_CHARS`). */
export const MAX_MUSE_TEXT_CHARS = 2000;

/** The most notes one sync may carry (the bridge's `MAX_PERSISTED_NOTES`). */
export const MAX_PERMITTED_NOTES = 512;

/** Whether the bridge offers Muse-initiated writes, from its welcome.
 * Only an explicit `true` counts: an older bridge sends no such field
 * (and drops the connection on a `musePermissions` frame it does not
 * know), and a damaged value must not enable the toggle either. This is
 * separate from the permitted list, which a current bridge omits when
 * nothing is permitted yet — the toggle must still work then. */
export function museSupportedFromWelcome(raw: unknown): boolean {
  return raw === true;
}

/** Whether the settings screen's permission toggle may be used: the
 * bridge must offer Muse writes, a connection must be up, and a note
 * must be open. When this is false the plugin sends no `musePermissions`
 * and no `museReady` — an older bridge would close the connection. */
export function musePermissionToggleEnabled(
  museSupported: boolean,
  hasConnection: boolean,
  currentNote: string | null,
): boolean {
  return museSupported && hasConnection && currentNote !== null;
}

/** The permitted notes, sorted, with no duplicates. */
export function normalizeNotes(notes: readonly string[]): string[] {
  return [...new Set(notes)].sort();
}

/** The list the bridge sent in the welcome, or null when it is not a list
 * of valid note ids (a damaged welcome must not seed a permission). */
export function parsePermittedNotes(raw: unknown): string[] | null {
  if (!Array.isArray(raw) || raw.length > MAX_PERMITTED_NOTES) {
    return null;
  }
  if (!raw.every(validNoteId)) {
    return null;
  }
  return normalizeNotes(raw as string[]);
}

/** Grants one note: the list with it added, sorted, or the list unchanged
 * when the id is not one the bridge would accept. */
export function grantNote(notes: readonly string[], note: string): string[] {
  if (!validNoteId(note)) {
    return [...notes];
  }
  return normalizeNotes([...notes, note]);
}

/** Revokes one note: the list without it. */
export function revokeNote(notes: readonly string[], note: string): string[] {
  return notes.filter(n => n !== note);
}

/** The sync message for a list, or null when the list is not one the bridge
 * would accept (an invalid id, or too many notes). */
export function permittedNotesMessage(
  notes: readonly string[],
): Extract<ClientMessage, {type: 'musePermissions'}> | null {
  const list = parsePermittedNotes([...notes]);
  if (list === null) {
    return null;
  }
  return {type: 'musePermissions', notes: list};
}

/** The ack for a `museWrite` delivery, or null when the id is not one the
 * bridge would accept or the reason is too long (the bridge's
 * `WriteFailure` cap is 256 characters). Sent by `museDelivery.ts` once a
 * delivery ends: `ok` when the text is written, `ok: false` with a short
 * reason code otherwise. No ack is sent for a delivery the bridge
 * cancelled (`museWriteCancel`) or ended with an `error` frame — the
 * bridge has already moved the write then. */
export function museWriteAckMessage(
  id: string,
  ok: boolean,
  reason = '',
  writtenChars?: number,
): Extract<ClientMessage, {type: 'museWriteAck'}> | null {
  if (!validNoteId(id) || [...reason].length > 256) {
    return null;
  }
  const msg: Extract<ClientMessage, {type: 'museWriteAck'}> = {
    type: 'museWriteAck',
    id,
    ok,
    reason,
  };
  if (
    writtenChars !== undefined &&
    Number.isInteger(writtenChars) &&
    writtenChars >= 0
  ) {
    msg.writtenChars = writtenChars;
  }
  return msg;
}

/** A progress report for a delivery in flight (W6), or null when the id
 * or count is not one the bridge would accept. */
export function museWriteProgressMessage(
  id: string,
  writtenChars: number,
): Extract<ClientMessage, {type: 'museWriteProgress'}> | null {
  if (!validNoteId(id) || !Number.isInteger(writtenChars) || writtenChars < 0) {
    return null;
  }
  return {type: 'museWriteProgress', id, writtenChars};
}
