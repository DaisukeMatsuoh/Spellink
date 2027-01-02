import {listNotes, noteLabel, NOTE_DIR} from '../src/noteList';

function fakeModule(tree: Record<string, string[]>) {
  return {
    exists: async (p: string) => p in tree,
    listFiles: async (p: string) =>
      (tree[p] ?? []).map(path => ({type: 0, path})),
  };
}

describe('listNotes', () => {
  it('lists .note files under the note folder, sorted', async () => {
    const mod = fakeModule({
      [NOTE_DIR]: [
        `${NOTE_DIR}/20270101.note`,
        `${NOTE_DIR}/diary.note`,
        `${NOTE_DIR}/photo.png`,
      ],
    });
    await expect(listNotes(NOTE_DIR, mod)).resolves.toEqual([
      `${NOTE_DIR}/20270101.note`,
      `${NOTE_DIR}/diary.note`,
    ]);
  });

  it('walks subfolders and joins bare names to their folder', async () => {
    const mod = fakeModule({
      [NOTE_DIR]: ['work', 'top.note'],
      [`${NOTE_DIR}/work`]: ['plan.note'],
    });
    await expect(listNotes(NOTE_DIR, mod)).resolves.toEqual([
      `${NOTE_DIR}/top.note`,
      `${NOTE_DIR}/work/plan.note`,
    ]);
  });

  it('skips ids the bridge would not accept, such as names with spaces', async () => {
    const mod = fakeModule({
      [NOTE_DIR]: [`${NOTE_DIR}/my diary.note`, `${NOTE_DIR}/ok.note`],
    });
    await expect(listNotes(NOTE_DIR, mod)).resolves.toEqual([
      `${NOTE_DIR}/ok.note`,
    ]);
  });

  it('answers empty when the folder or module is missing', async () => {
    await expect(listNotes(NOTE_DIR, fakeModule({}))).resolves.toEqual([]);
    await expect(listNotes(NOTE_DIR, null)).resolves.toEqual([]);
  });
});

describe('noteLabel', () => {
  it('shows the name, keeping a subfolder', () => {
    expect(noteLabel(`${NOTE_DIR}/diary.note`)).toBe('diary');
    expect(noteLabel(`${NOTE_DIR}/work/plan.note`)).toBe('work/plan');
  });
});
