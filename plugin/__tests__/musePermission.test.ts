import {MAX_EXTRA_PAGES, parseFrame} from '../src/frames';
import {
  MAX_MUSE_TEXT_CHARS,
  grantNote,
  musePermissionToggleEnabled,
  museSupportedFromWelcome,
  museWriteAckMessage,
  parsePermittedNotes,
  permittedNotesMessage,
  revokeNote,
  validNoteId,
} from '../src/musePermission';

describe('a note id the bridge will accept', () => {
  it('accepts a path-like id, and refuses an empty, too-long, or spaced one', () => {
    expect(validNoteId('/notes/diary.note')).toBe(true);
    expect(validNoteId('diary')).toBe(true);
    expect(validNoteId('')).toBe(false);
    expect(validNoteId('bad id')).toBe(false);
    expect(validNoteId('bad\nid')).toBe(false);
    expect(validNoteId('x'.repeat(129))).toBe(false);
    expect(validNoteId('x'.repeat(128))).toBe(true);
    expect(validNoteId(7)).toBe(false);
    expect(validNoteId(null)).toBe(false);
  });
});

describe('the permitted-note list', () => {
  it('parses the welcome list, sorted with no duplicates', () => {
    expect(parsePermittedNotes(['b', 'a', 'b'])).toEqual(['a', 'b']);
    expect(parsePermittedNotes([])).toEqual([]);
    expect(parsePermittedNotes(undefined)).toBeNull();
    expect(parsePermittedNotes(['ok', 'bad id'])).toBeNull();
    expect(parsePermittedNotes('diary')).toBeNull();
    expect(parsePermittedNotes(Array(513).fill('n'))).toBeNull();
  });

  it('grants and revokes one note at a time', () => {
    expect(grantNote([], 'diary')).toEqual(['diary']);
    expect(grantNote(['other'], 'diary')).toEqual(['diary', 'other']);
    expect(grantNote(['diary'], 'diary')).toEqual(['diary']);
    expect(grantNote([], 'bad id')).toEqual([]);
    expect(revokeNote(['diary', 'other'], 'diary')).toEqual(['other']);
    expect(revokeNote(['other'], 'diary')).toEqual(['other']);
  });

  it('builds the sync message, or nothing when the list is not acceptable', () => {
    expect(permittedNotesMessage(['b', 'a'])).toEqual({
      type: 'musePermissions',
      notes: ['a', 'b'],
    });
    expect(permittedNotesMessage([])).toEqual({
      type: 'musePermissions',
      notes: [],
    });
    expect(permittedNotesMessage(['bad id'])).toBeNull();
  });
});

describe('whether the bridge offers Muse writes (backward compatibility)', () => {
  it('only an explicit true in the welcome counts', () => {
    expect(museSupportedFromWelcome(true)).toBe(true);
    // An older bridge sends no such field at all.
    expect(museSupportedFromWelcome(undefined)).toBe(false);
    expect(museSupportedFromWelcome(false)).toBe(false);
    // A damaged value must not enable the toggle either.
    expect(museSupportedFromWelcome('true')).toBe(false);
    expect(museSupportedFromWelcome(1)).toBe(false);
    expect(museSupportedFromWelcome(null)).toBe(false);
  });

  it('the toggle needs support, a connection, and an open note', () => {
    // A current bridge with nothing permitted yet: the permitted list is
    // empty, but the toggle must still work so the user can grant the
    // first note. The list itself is not part of this decision.
    expect(musePermissionToggleEnabled(true, true, 'diary')).toBe(true);
    // An older bridge: no toggle, so the plugin never sends it a
    // musePermissions or museReady frame it would close over.
    expect(musePermissionToggleEnabled(false, true, 'diary')).toBe(false);
    expect(musePermissionToggleEnabled(true, false, 'diary')).toBe(false);
    expect(musePermissionToggleEnabled(true, true, null)).toBe(false);
  });
});

describe('the ack for a museWrite delivery', () => {
  it('builds the ack, or nothing when the id or reason is not acceptable', () => {
    expect(museWriteAckMessage('w1', true)).toEqual({
      type: 'museWriteAck',
      id: 'w1',
      ok: true,
      reason: '',
    });
    expect(museWriteAckMessage('w1', false, 'not_implemented')).toEqual({
      type: 'museWriteAck',
      id: 'w1',
      ok: false,
      reason: 'not_implemented',
    });
    expect(museWriteAckMessage('bad id', true)).toBeNull();
    expect(museWriteAckMessage('w1', false, 'x'.repeat(257))).toBeNull();
  });
});

describe('a museWrite frame is checked before anything is written', () => {
  const write = (over: Record<string, unknown> = {}) => ({
    type: 'museWrite',
    id: 'w1',
    note: 'diary',
    text: 'hello',
    ...over,
  });
  const reason = (raw: unknown) => {
    const p = parseFrame(raw, MAX_EXTRA_PAGES);
    return p.kind === 'bad' ? p.reason : p.kind;
  };

  it('accepts a normal write, with or without a seq', () => {
    expect(parseFrame(write(), MAX_EXTRA_PAGES).kind).toBe('frame');
    expect(parseFrame(write({seq: 3}), MAX_EXTRA_PAGES).kind).toBe('frame');
  });

  it.each([
    ['a write without an id', write({id: ''}), /write id/],
    ['a write with a spaced id', write({id: 'bad id'}), /write id/],
    ['a write without a note', write({note: ''}), /note id/],
    ['a write with a spaced note', write({note: 'bad id'}), /note id/],
    ['a write without text', write({text: ''}), /text/],
    ['a write with text that is not a string', write({text: 7}), /text/],
    [
      'a write over 2000 characters',
      write({text: 'x'.repeat(MAX_MUSE_TEXT_CHARS + 1)}),
      /text/,
    ],
    ['a write with a negative seq', write({seq: -1}), /seq/],
  ])('rejects %s', (_name, frame, why) => {
    expect(reason(frame)).toMatch(why);
  });

  it('accepts a write of exactly 2000 characters', () => {
    expect(
      parseFrame(
        write({text: 'x'.repeat(MAX_MUSE_TEXT_CHARS)}),
        MAX_EXTRA_PAGES,
      ).kind,
    ).toBe('frame');
  });

  it('checks a museWriteCancel, and only its id', () => {
    expect(
      parseFrame({type: 'museWriteCancel', id: 'w1'}, MAX_EXTRA_PAGES).kind,
    ).toBe('frame');
    expect(reason({type: 'museWriteCancel', id: 'bad id'})).toMatch(/write id/);
    expect(reason({type: 'museWriteCancel'})).toMatch(/write id/);
  });
});
