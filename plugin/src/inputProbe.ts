// Device experiments on what the note app delivers and allows: pen-up events, templates, layers,
// the eraser, note capabilities. Each listens for a fixed window or runs once. They only read, or
// write test strokes that they remove again.
import {
  EventType,
  PluginCommAPI,
  PluginFileAPI,
  PluginManager,
} from 'sn-plugin-lib';
import type {Log} from './diagnostics';
import {
  call,
  callChecked,
  currentPen,
  deleteElementsAt,
  noteContext,
  readPage,
  releaseElements,
  writeStrokes,
} from './sdk';

export const LISTEN_MS = 30000;

const sleep = (ms: number) => new Promise<void>(r => setTimeout(r, ms));
const clip = (s: string, n = 300) => (s.length > n ? `${s.slice(0, n)}…` : s);
const show = (v: unknown): string => {
  try {
    return clip(JSON.stringify(v) ?? String(v));
  } catch {
    return `(${typeof v}, not printable)`;
  }
};
/** Runs a host callback so that nothing it does can throw back into the note app. */
const guarded =
  (log: Log, f: (msg: unknown) => void) =>
  (msg: unknown): void => {
    try {
      f(msg);
    } catch (e) {
      try {
        log(`listener: ERROR ${(e as Error).message}`);
      } catch {
        // the log itself is broken: nothing left to do
      }
    }
  };
const median = (xs: number[]) =>
  xs.length ? [...xs].sort((a, b) => a - b)[Math.floor(xs.length / 2)] : 0;

/**
 * 1. What does `event_pen_up` carry, and how often does it come? Write a few strokes during the
 * window. Prints the shape of each message.
 */
export async function penUpProbe(
  log: Log,
  windowMs = LISTEN_MS,
): Promise<void> {
  let n = 0;
  let last = 0;
  const gaps: number[] = [];
  let slowest = 0;
  const sub = PluginManager.registerEventListener(EventType.PEN_UP, 1, {
    onMsg: guarded(log, (msg: unknown) => {
      const t0 = Date.now();
      n++;
      if (last) {
        gaps.push(t0 - last);
      }
      last = t0;
      const list = Array.isArray(msg) ? msg : null;
      const first = (list?.[0] ?? msg) as Record<string, unknown> | null;
      const keys =
        first && typeof first === 'object'
          ? Object.keys(first).slice(0, 14)
          : [];
      log(
        `pen-up #${n}: ${
          list ? `array of ${list.length}` : typeof msg
        } keys=${show(keys)} type=${show(first?.type)} numInPage=${show(
          first?.numInPage,
        )}${gaps.length ? ` gap=${gaps[gaps.length - 1]}ms` : ''}`,
      );
      slowest = Math.max(slowest, Date.now() - t0);
    }),
  });
  log(`pen-up: write now (${windowMs / 1000} s)…`);
  try {
    await sleep(windowMs);
  } finally {
    sub.remove();
  }
  log(
    `pen-up: ${n} event(s); gap min/median/max = ${
      gaps.length ? Math.min(...gaps) : 0
    }/${median(gaps)}/${gaps.length ? Math.max(...gaps) : 0} ms; handler max ${slowest} ms`,
  );
  if (n === 0) {
    log(
      '→ no pen-up event arrived (is the plugin view in the way, or not delivered?)',
    );
  }
}

/**
 * 4. Read-only look at the page's background template, its layers and the built-in templates,
 * for a planner whose lines cannot be erased.
 */
export async function templateProbe(log: Log): Promise<void> {
  const ctx = await noteContext().catch(() => null);
  if (!ctx) {
    return log('template: no note open');
  }
  const standard = await standardNote(ctx.filePath, log).catch(e => {
    log(`note type: ERROR ${(e as Error).message}`);
    return false;
  });
  try {
    const t = await call<{name?: unknown; md5?: unknown}>(
      'getNotePageTemplate',
      () => PluginFileAPI.getNotePageTemplate(ctx.filePath, ctx.page),
    );
    log(`template: this page uses ${show(t)} (md5 0 = a built-in style)`);
  } catch (e) {
    log(`template: ERROR ${(e as Error).message}`);
  }
  try {
    if (!standard) {
      throw new Error('skipped: not a standard note');
    }
    const layers = await call<unknown[]>('getLayers', () =>
      PluginFileAPI.getLayers(ctx.filePath, ctx.page),
    );
    log(
      `layers: ${Array.isArray(layers) ? layers.length : 'not a list'} → ${show(
        layers,
      )}`,
    );
  } catch (e) {
    log(`layers: ERROR ${(e as Error).message}`);
  }
  try {
    // Not wrapped in {success, result}: the SDK returns the list itself.
    const list = await PluginCommAPI.getNoteSystemTemplates();
    log(
      Array.isArray(list)
        ? `built-in templates: ${list.length} → ${show(list.slice(0, 5))}`
        : `built-in templates: not a list (${show(list)})`,
    );
  } catch (e) {
    log(`built-in templates: ERROR ${(e as Error).message}`);
  }
}

const ERASER_MARK = 'spellink-eraser-test:';
const TEST_LAYER = 'SpellinkTest';
/**
 * Layers and templates need a standard note: a "recognition" note (real-time recognition) refuses
 * them with error 804. Returns false, after saying so, when the note is not a standard one.
 */
async function standardNote(filePath: string, log: Log): Promise<boolean> {
  const kind = await call<number>('getNoteType', () =>
    PluginFileAPI.getNoteType(filePath),
  );
  if (kind === 0) {
    return true;
  }
  log(
    `note type ${show(kind)}: ${
      kind === 1
        ? 'この「文字認識ノート」はレイヤーを扱えない（804）。新しい「標準」のノートで試す'
        : '想定外の種類。標準のノートで試す'
    }`,
  );
  return false;
}

type LayerInfo = {layerId: number; name: string; isCurrentLayer: boolean};
const layersOf = async (
  filePath: string,
  page: number,
): Promise<LayerInfo[]> => {
  const list = await call<unknown>('getLayers', () =>
    PluginFileAPI.getLayers(filePath, page),
  );
  if (
    !Array.isArray(list) ||
    !list.every(l => Number.isInteger((l as LayerInfo)?.layerId))
  ) {
    throw new Error(`getLayers returned something else: ${show(list)}`);
  }
  return list as LayerInfo[];
};

/**
 * 22a. Does the eraser work layer by layer? Writes a short test stroke into each of two layers
 * (making a second layer if the page has one), and says where each one landed. Then erase both
 * with the eraser, and press 22b.
 */
export async function eraserPlace(log: Log): Promise<void> {
  const ctx = await noteContext();
  if (!(await standardNote(ctx.filePath, log))) {
    return;
  }
  // A standard page already has a "Background Layer" (id -1, the template's). Elements cannot
  // be written into it (the layer number must be 0 or more), so only layers 0 and up count.
  const writable = (all: LayerInfo[]) => all.filter(l => l.layerId >= 0);
  let layers = await layersOf(ctx.filePath, ctx.page);
  log(`eraser: layers now ${show(layers)}`);
  if (writable(layers).length < 2) {
    const id = Math.max(0, ...writable(layers).map(l => l.layerId)) + 1;
    await callChecked('insertLayer', () =>
      PluginFileAPI.insertLayer(ctx.filePath, ctx.page, {
        layerId: id,
        name: TEST_LAYER,
        isCurrentLayer: false,
        isVisible: true,
      }),
    );
    layers = await layersOf(ctx.filePath, ctx.page);
    if (writable(layers).length < 2) {
      return log(
        `eraser: could not make a second layer (insertLayer said yes, but the list did not grow): ${show(
          layers,
        )}`,
      );
    }
    log(`eraser: made layer ${id}; layers now ${show(layers)}`);
  }
  const targets = writable(layers).slice(0, 2);
  const pen = await currentPen();
  const w = ctx.size.width;
  for (let i = 0; i < targets.length; i++) {
    const y = Math.round(ctx.size.height * (0.4 + 0.1 * i));
    const xs = [0.3, 0.4, 0.5, 0.6, 0.7].map(r => Math.round(w * r));
    await writeStrokes(
      [{p: xs.flatMap(x => [x, y]), w: xs.map(() => 2500)}],
      ctx.page,
      pen,
      undefined,
      `${ERASER_MARK}${i}`,
      false,
      targets[i].layerId,
    );
  }
  const els = (await readPage(ctx.filePath, ctx.page)).filter(e =>
    e.userData?.startsWith(ERASER_MARK),
  );
  log(
    `eraser: wrote 2 lines into layers ${show(
      targets.map(l => l.layerId),
    )}; found ${els.length}: ${show(
      els.map(e => ({mark: e.userData, layerNum: e.layerNum})),
    )}`,
  );
  releaseElements(els);
  log(
    'eraser: 閉じて、消しゴムで両方の線を消す（まず「現在のレイヤー」を Main Layer にして）。そのあと 22b。次に、もう一度 22a を押し、現在のレイヤーを SpellinkTest に切り替えて消し、22b',
  );
}

/** 22b. Which test lines are left? Reports, then removes what is left and the layer it made. */
export async function eraserCheck(log: Log): Promise<void> {
  const ctx = await noteContext();
  if (!(await standardNote(ctx.filePath, log))) {
    return;
  }
  const els = (await readPage(ctx.filePath, ctx.page)).filter(e =>
    e.userData?.startsWith(ERASER_MARK),
  );
  const left = els.map(e => ({mark: e.userData, layerNum: e.layerNum}));
  log(`eraser: ${els.length} of 2 test line(s) left: ${show(left)}`);
  const layers = await layersOf(ctx.filePath, ctx.page).catch(e => {
    log(`eraser: layers: ERROR ${(e as Error).message}`);
    return [] as LayerInfo[];
  });
  log(`eraser: layers ${show(layers)}`);
  // The test layer is found by its name, so a plugin restart in between does not lose it.
  const test = layers.find(l => l.name === TEST_LAYER);
  // A line in a layer that is not the current one cannot be deleted by element number (the note
  // app refuses), so the test layer is emptied and removed as a whole; the rest is deleted.
  const others = els.filter(e => e.layerNum !== test?.layerId);
  const nums = others.map(e => e.numInPage);
  releaseElements(els);
  try {
    await deleteElementsAt(ctx.filePath, ctx.page, nums);
    log(`eraser: removed ${nums.length} line(s) outside the test layer`);
  } catch (e) {
    log(
      `eraser: could not remove lines outside the test layer: ${(e as Error).message}`,
    );
  }
  if (test) {
    try {
      await callChecked('clearLayerElements', () =>
        PluginFileAPI.clearLayerElements(ctx.filePath, ctx.page, test.layerId),
      );
      await callChecked('deleteLayers', () =>
        PluginFileAPI.deleteLayers(ctx.filePath, ctx.page, [test.layerId]),
      );
      const after = await layersOf(ctx.filePath, ctx.page);
      log(
        after.some(l => l.layerId === test.layerId)
          ? 'eraser: the test layer is still there (delete it by hand in the layer menu)'
          : 'eraser: removed the test layer',
      );
    } catch (e) {
      log(`eraser: could not remove the test layer: ${(e as Error).message}`);
    }
  }
}

/**
 * 7. What does this note allow? Runs the read-only note APIs and the text recogniser on the open
 * note and prints each outcome, so a standard note and a recognition note can be compared. Writes
 * nothing.
 */
export async function noteCapabilityProbe(log: Log): Promise<void> {
  const ctx = await noteContext();
  const {filePath: fp, page} = ctx;
  const readers: [string, () => Promise<unknown>][] = [
    ['getNoteType', () => PluginFileAPI.getNoteType(fp)],
    ['getFileMachineType', () => PluginFileAPI.getFileMachineType(fp)],
    ['getNoteTotalPageNum', () => PluginFileAPI.getNoteTotalPageNum(fp)],
    ['getElementCounts', () => PluginFileAPI.getElementCounts(fp, page)],
    ['getLayers', () => PluginFileAPI.getLayers(fp, page)],
    ['getNotePageTemplate', () => PluginFileAPI.getNotePageTemplate(fp, page)],
    ['getTitles', () => PluginFileAPI.getTitles(fp, [page])],
    ['getKeyWords', () => PluginFileAPI.getKeyWords(fp, [page])],
    ['getMarkPages', () => PluginFileAPI.getMarkPages(fp)],
  ];
  for (const [api, start] of readers) {
    const t0 = Date.now();
    try {
      const v = await call<unknown>(api, start);
      log(`${api}: OK ${show(v)} (${Date.now() - t0}ms)`);
    } catch (e) {
      log(`${api}: ERROR ${(e as Error).message}`);
    }
  }
  // The recogniser takes the elements themselves, so no lasso is needed: try the first strokes.
  let els: Awaited<ReturnType<typeof readPage>> = [];
  try {
    els = await readPage(fp, page);
    const strokes = els.filter(e => e.type === 0).slice(0, 8);
    if (strokes.length === 0) {
      return log('recognizeElements: no strokes on this page to try');
    }
    const t0 = Date.now();
    const text = await call<string | null>('recognizeElements', () =>
      PluginCommAPI.recognizeElements(strokes, ctx.size),
    );
    log(
      `recognizeElements (${strokes.length} of ${els.length} strokes): ${show(
        text,
      )} (${Date.now() - t0}ms)`,
    );
  } catch (e) {
    log(`recognizeElements: ERROR ${(e as Error).message}`);
  } finally {
    releaseElements(els);
  }
}

const LAYER_PREFIX = 'SpellinkL';
const LAYER_MARK = 'spellink-layer-test';
/** How many test layers to try to make at most (the app's own limit, if any, ends it sooner). */
const MAX_TEST_LAYERS = 12;

/**
 * 8. The layer API: how many layers can be made, and whether a layer can be renamed, hidden,
 * made the current one and re-ordered, and what a write into a hidden layer or into the
 * template layer does. Makes test layers named "SpellinkL…" and removes them (and puts the
 * current layer back) at the end, even after a failure. A leftover from an earlier run is removed
 * first.
 */
export async function layerApiProbe(log: Log): Promise<void> {
  const ctx = await noteContext();
  if (!(await standardNote(ctx.filePath, log))) {
    return;
  }
  const {filePath: fp, page} = ctx;
  const read = () => layersOf(fp, page);
  const isTest = (l: LayerInfo) => l.name.startsWith(LAYER_PREFIX);
  const note = async <T>(label: string, f: () => Promise<T>) => {
    try {
      const v = await f();
      log(`layers: ${label}: OK`);
      return {ok: true as const, v};
    } catch (e) {
      log(`layers: ${label}: ERROR ${(e as Error).message}`);
      return {ok: false as const, v: undefined};
    }
  };
  const remove = async (ids: number[], why: string) => {
    if (ids.length === 0) {
      return;
    }
    for (const id of ids) {
      await note(`empty layer ${id}`, () =>
        callChecked('clearLayerElements', () =>
          PluginFileAPI.clearLayerElements(fp, page, id),
        ),
      );
    }
    await note(`delete ${why} ${show(ids)}`, () =>
      callChecked('deleteLayers', () =>
        PluginFileAPI.deleteLayers(fp, page, ids),
      ),
    );
  };

  let before = await read();
  log(`layers: at the start ${show(before)}`);
  await remove(
    before.filter(isTest).map(l => l.layerId),
    'leftover layers',
  );
  before = await read();
  const current = before.find(l => l.isCurrentLayer)?.layerId;
  let made: number[] = [];
  try {
    // a. How many layers can be made?
    for (let i = 1; i <= MAX_TEST_LAYERS; i++) {
      const now = await read();
      const id = Math.max(0, ...now.map(l => l.layerId)) + 1;
      try {
        await callChecked('insertLayer', () =>
          PluginFileAPI.insertLayer(fp, page, {
            layerId: id,
            name: `${LAYER_PREFIX}${i}`,
            isCurrentLayer: false,
            isVisible: true,
          }),
        );
      } catch (e) {
        log(`layers: layer ${i} was refused: ${(e as Error).message}`);
        break;
      }
      const after = await read();
      if (after.length !== now.length + 1) {
        log(
          `layers: layer ${i}: insertLayer said yes but the list went from ${now.length} to ${after.length}`,
        );
        break;
      }
      made.push(id);
    }
    const all = await read();
    log(
      `layers: made ${made.length} test layer(s); ${all.length} layers on the page in all`,
    );
    if (made.length === 0) {
      return;
    }
    const target = made[0];
    const get = async () => (await read()).find(l => l.layerId === target);

    // b. Rename and hide, read back.
    await note('rename and hide', () =>
      callChecked('modifyLayers', () =>
        PluginFileAPI.modifyLayers(fp, page, [
          {
            layerId: target,
            name: `${LAYER_PREFIX}Renamed`,
            isCurrentLayer: false,
            isVisible: false,
          },
        ]),
      ),
    );
    log(`layers: read back ${show(await get())}`);

    // c. A write into the hidden layer.
    const pen = await currentPen();
    const y = Math.round(ctx.size.height * 0.45);
    const xs = [0.3, 0.4, 0.5, 0.6, 0.7].map(r =>
      Math.round(ctx.size.width * r),
    );
    await note('write into the hidden layer', () =>
      writeStrokes(
        [{p: xs.flatMap(x => [x, y]), w: xs.map(() => 2500)}],
        page,
        pen,
        undefined,
        LAYER_MARK,
        false,
        target,
      ),
    );
    const els = (await readPage(fp, page)).filter(
      e => e.userData === LAYER_MARK,
    );
    log(
      `layers: the line is on layer ${show(els.map(e => e.layerNum))} (asked for ${target})`,
    );
    releaseElements(els);

    // d. Show it again, make it the current layer, read back.
    await note('show and make current', () =>
      callChecked('modifyLayers', () =>
        PluginFileAPI.modifyLayers(fp, page, [
          {
            layerId: target,
            name: `${LAYER_PREFIX}Renamed`,
            isCurrentLayer: true,
            isVisible: true,
          },
        ]),
      ),
    );
    const cur = await read();
    log(
      `layers: current layer is now ${show(cur.filter(l => l.isCurrentLayer).map(l => l.layerId))} (asked for ${target})`,
    );

    // e. Re-order: the test layer to the bottom (the last one listed), then to the top.
    const ids = (await read()).map(l => l.layerId);
    const bottom = [...ids.filter(i => i !== target), target];
    await note('sort to the bottom', () =>
      callChecked('sortLayers', () =>
        PluginFileAPI.sortLayers(fp, page, bottom),
      ),
    );
    log(
      `layers: order now ${show((await read()).map(l => l.layerId))} (asked for ${show(bottom)})`,
    );

    // f. A write into the template layer.
    await note('write into the template layer (-1)', () =>
      writeStrokes(
        [{p: xs.flatMap(x => [x, y + 80]), w: xs.map(() => 2500)}],
        page,
        pen,
        undefined,
        LAYER_MARK,
        false,
        -1,
      ),
    );
  } finally {
    // Put things back: the original current layer, then remove every test layer and its lines.
    if (current !== undefined) {
      const orig = (await read().catch(() => [])).find(
        l => l.layerId === current,
      );
      if (orig) {
        await note('restore the current layer', () =>
          callChecked('modifyLayers', () =>
            PluginFileAPI.modifyLayers(fp, page, [
              {
                layerId: orig.layerId,
                name: orig.name,
                isCurrentLayer: true,
                isVisible: true,
              },
            ]),
          ),
        );
      }
    }
    const left = (await read().catch(() => [] as LayerInfo[])).filter(isTest);
    await remove(
      left.map(l => l.layerId),
      'test layers',
    );
    const end = await read().catch(() => [] as LayerInfo[]);
    log(`layers: at the end ${show(end)}`);
    made = [];
  }
}
