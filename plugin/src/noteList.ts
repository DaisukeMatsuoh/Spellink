// Listing the notes on the device, for the Muse permission section of the
// settings screen: the user picks which notes Muse may read and write in
// from a list, instead of opening each note first. The SDK's file module
// lists one directory at a time, so this walks the note folder a few
// levels deep. What comes back is checked, not trusted: only `.note`
// paths the bridge would accept as a note id are kept.
import {TurboModuleRegistry} from 'react-native';
import {validNoteId} from './musePermission';

export const NOTE_DIR = '/storage/emulated/0/Note';

const TIMEOUT_MS = 5000;
const MAX_DEPTH = 4;
const MAX_DIRS = 200;
const MAX_NOTES = 512;

interface FileUtils {
  exists(path: string): Promise<boolean>;
  listFiles(
    dir: string,
  ): Promise<Array<{type?: unknown; path?: unknown}> | null | undefined>;
}

const limited = <T>(p: Promise<T>, what: string): Promise<T> =>
  new Promise<T>((resolve, reject) => {
    const timer = setTimeout(
      () => reject(new Error(`${what}: no answer in ${TIMEOUT_MS}ms`)),
      TIMEOUT_MS,
    );
    p.then(
      v => {
        clearTimeout(timer);
        resolve(v);
      },
      e => {
        clearTimeout(timer);
        reject(e);
      },
    );
  });

/** The full path of one listed entry: the module may answer with full
 * paths or with bare names, so a name without a slash is joined to the
 * directory that was listed. */
function entryPath(dir: string, raw: unknown): string | null {
  if (typeof raw !== 'string' || raw === '') {
    return null;
  }
  return raw.includes('/') ? raw : `${dir}/${raw}`;
}

/**
 * Every `.note` file under `root`, sorted, as full paths (the note ids
 * the bridge uses). A directory that cannot be listed is skipped, not
 * fatal: a partial list is still useful, and an empty list tells the
 * settings screen to say so. `module` is the native file module; a test
 * passes its own.
 */
export async function listNotes(
  root: string = NOTE_DIR,
  module: unknown = TurboModuleRegistry.get('RTNFileUtils'),
): Promise<string[]> {
  const fu = module as FileUtils | null;
  if (!fu) {
    return [];
  }
  const notes: string[] = [];
  const queue: Array<{dir: string; depth: number}> = [{dir: root, depth: 0}];
  let dirs = 0;
  while (queue.length > 0 && dirs < MAX_DIRS && notes.length < MAX_NOTES) {
    const {dir, depth} = queue.shift()!;
    dirs += 1;
    let entries: Array<{type?: unknown; path?: unknown}> | null | undefined;
    try {
      if ((await limited(fu.exists(dir), 'exists')) !== true) {
        continue;
      }
      entries = await limited(fu.listFiles(dir), 'listFiles');
    } catch {
      continue;
    }
    if (!Array.isArray(entries)) {
      continue;
    }
    for (const e of entries) {
      const path = entryPath(dir, e?.path);
      if (!path) {
        continue;
      }
      if (path.toLowerCase().endsWith('.note')) {
        if (validNoteId(path)) {
          notes.push(path);
        }
      } else if (depth < MAX_DEPTH) {
        // Not a note: it may be a folder. Listing a plain file answers
        // with nothing useful, which the loop above skips.
        queue.push({dir: path, depth: depth + 1});
      }
    }
  }
  return [...new Set(notes)].sort();
}

/** How a note is shown in the list: its name without the folder or the
 * `.note` ending, with the folder kept when it is not the note folder
 * itself, so same-named notes in different folders stay apart. */
export function noteLabel(path: string, root: string = NOTE_DIR): string {
  const rel = path.startsWith(`${root}/`) ? path.slice(root.length + 1) : path;
  return rel.replace(/\.note$/i, '');
}
