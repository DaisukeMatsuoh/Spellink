import {fakeEvents, fakeNote} from '../__mocks__/sn-plugin-lib';
import {PluginCommAPI} from 'sn-plugin-lib';
import {
  eraserCheck,
  eraserPlace,
  layerApiProbe,
  noteCapabilityProbe,
  penUpProbe,
  templateProbe,
} from '../src/inputProbe';

const lines: string[] = [];
const log = (l: string) => lines.push(l);
const WINDOW = 30;

beforeEach(() => {
  lines.length = 0;
  fakeEvents.listeners.clear();
  fakeEvents.removed.length = 0;
  fakeEvents.lassoRects.length = 0;
});

describe('penUpProbe', () => {
  it('prints each message and removes the listener at the end', async () => {
    const p = penUpProbe(log, WINDOW);
    fakeEvents.listeners.get('event_pen_up')!.onMsg([{type: 0, numInPage: 4}]);
    fakeEvents.listeners.get('event_pen_up')!.onMsg({weird: true});
    await p;
    expect(lines.join('\n')).toMatch(/pen-up #1: array of 1/);
    expect(lines.join('\n')).toMatch(/pen-up #2: object/);
    expect(lines.join('\n')).toMatch(/2 event\(s\)/);
    expect(fakeEvents.removed).toEqual(['event_pen_up']);
  });
  it('says so when nothing arrives', async () => {
    await penUpProbe(log, WINDOW);
    expect(lines.join('\n')).toMatch(/no pen-up event arrived/);
    expect(fakeEvents.removed).toEqual(['event_pen_up']);
  });
  it('never throws into the host, and still removes the listener', async () => {
    let calls = 0;
    const p = penUpProbe(() => {
      if (++calls > 1) {
        throw new Error('log failed');
      }
    }, WINDOW);
    expect(() =>
      fakeEvents.listeners.get('event_pen_up')!.onMsg([]),
    ).not.toThrow();
    await p.catch(() => undefined);
    expect(fakeEvents.removed).toEqual(['event_pen_up']);
  });
});

describe('templateProbe', () => {
  it('prints the template, layers and built-in templates', async () => {
    fakeNote.currentFile = '/note.note';
    await templateProbe(log);
    const out = lines.join('\n');
    expect(out).toMatch(/template: this page uses .*style_blank/);
    expect(out).toMatch(/layers: [12]/);
    expect(out).toMatch(/built-in templates: 1/);
  });
});

describe('eraser and layers', () => {
  beforeEach(() => fakeNote.reset());
  it('stops with a clear message in a recognition note, writing nothing', async () => {
    fakeNote.noteType = 1;
    await eraserPlace(log);
    await eraserCheck(log);
    expect(lines.join('\n')).toMatch(/文字認識ノート.*804/);
    expect(fakeNote.layers).toHaveLength(2);
    expect(fakeNote.saves).toBeLessThanOrEqual(0);
    expect(fakeNote.deleted).toHaveLength(0);
  });
  it('writes one test line per layer (making a second layer), then reports and cleans up', async () => {
    await eraserPlace(log);
    const out = lines.join('\n');
    expect(out).toMatch(/made layer 1/);
    expect(out).toMatch(/found 2: /);
    expect(out).toContain('"layerNum":0');
    expect(out).toContain('"layerNum":1');
    expect(fakeNote.layers).toHaveLength(3); // main, background, and the test layer
    // the user erased the line in the main layer only
    const page = (await PluginCommAPI.getCurrentPageNum()) as unknown as {
      result: number;
    };
    const list = fakeNote.pages.get(page.result) ?? [];
    fakeNote.pages.set(
      page.result,
      list.filter(e => e.layerNum !== 0),
    );
    lines.length = 0;
    await eraserCheck(log);
    const after = lines.join('\n');
    expect(after).toMatch(/1 of 2 test line\(s\) left: .*"layerNum":1/);
    expect(after).toMatch(/removed the test layer/);
    expect(fakeNote.layers).toHaveLength(2); // the test layer is gone
    expect(fakeNote.deleted).toHaveLength(0); // by layer, not by element number
    expect(fakeNote.pages.get(page.result) ?? []).toHaveLength(0);
  });
  it('says so when no second layer can be made', async () => {
    const real = PluginCommAPI as unknown as Record<string, unknown>;
    expect(real).toBeDefined();
    const {PluginFileAPI} = require('sn-plugin-lib');
    const orig = PluginFileAPI.insertLayer;
    PluginFileAPI.insertLayer = async () => ({success: true, result: true}); // says yes, does nothing
    try {
      await eraserPlace(log);
    } finally {
      PluginFileAPI.insertLayer = orig;
    }
    expect(lines.join('\n')).toMatch(/could not make a second layer/);
  });
});

describe('noteCapabilityProbe', () => {
  beforeEach(() => fakeNote.reset());
  it('prints one line per API (an API the host lacks is an ERROR line, not a crash) and the recogniser', async () => {
    const page = (await PluginCommAPI.getCurrentPageNum()) as unknown as {
      result: number;
    };
    fakeNote.addUserStroke(page.result, [
      {x: 1, y: 1},
      {x: 5, y: 5},
    ]);
    fakeNote.ocrResult = 'こんにちは';
    await noteCapabilityProbe(log);
    const out = lines.join('\n');
    for (const api of [
      'getNoteType',
      'getLayers',
      'getNotePageTemplate',
      'getTitles',
      'getMarkPages',
    ]) {
      expect(out).toContain(`${api}:`);
    }
    expect(out).toMatch(/getNoteType: OK 0/);
    expect(out).toMatch(/recognizeElements \(1 of 1 strokes\): "こんにちは"/);
  });
  it('says so when the page has no strokes', async () => {
    await noteCapabilityProbe(log);
    expect(lines.join('\n')).toMatch(/no strokes on this page to try/);
  });
});

describe('layerApiProbe', () => {
  beforeEach(() => fakeNote.reset());
  it('finds the limit, reads back each change, and leaves the page as it was', async () => {
    const before = JSON.stringify(fakeNote.layers);
    fakeNote.maxLayers = 5; // main, template and 3 test layers
    await layerApiProbe(log);
    const out = lines.join('\n');
    expect(out).toMatch(/made 3 test layer\(s\); 5 layers on the page in all/);
    expect(out).toMatch(/layer 4 was refused: .*Too many layers/);
    expect(out).toMatch(/read back .*SpellinkLRenamed.*"isVisible":false/);
    expect(out).toMatch(/the line is on layer \[1\] \(asked for 1\)/);
    expect(out).toMatch(/current layer is now \[1\] \(asked for 1\)/);
    expect(out).toMatch(/order now .* \(asked for /);
    expect(out).toMatch(
      /write into the template layer \(-1\): ERROR .*Layer does not exist/,
    );
    expect(out).toMatch(/restore the current layer: OK/);
    // everything it made is gone, and the original current layer is back
    expect(
      fakeNote.layers.filter(l => l.name.startsWith('SpellinkL')),
    ).toHaveLength(0);
    expect(fakeNote.layers.find(l => l.isCurrentLayer)?.layerId).toBe(0);
    expect(fakeNote.layers.map(l => l.layerId).sort()).toEqual(
      (JSON.parse(before) as {layerId: number}[]).map(l => l.layerId).sort(),
    );
    const page = (await PluginCommAPI.getCurrentPageNum()) as unknown as {
      result: number;
    };
    expect(fakeNote.pages.get(page.result) ?? []).toHaveLength(0);
  });
  it('removes a leftover from an earlier run first', async () => {
    fakeNote.layers.unshift({
      layerId: 7,
      name: 'SpellinkL9',
      isCurrentLayer: false,
      isVisible: true,
    });
    await layerApiProbe(log);
    expect(lines.join('\n')).toMatch(/delete leftover layers \[7\]: OK/);
    expect(fakeNote.layers.some(l => l.layerId === 7)).toBe(false);
  });
  it('does nothing in a recognition note', async () => {
    fakeNote.noteType = 1;
    await layerApiProbe(log);
    expect(lines.join('\n')).toMatch(/文字認識ノート/);
    expect(fakeNote.layers).toHaveLength(2);
  });
  it('still cleans up when a step throws', async () => {
    const {PluginFileAPI} = require('sn-plugin-lib');
    const orig = PluginFileAPI.sortLayers;
    PluginFileAPI.sortLayers = async () => {
      throw new Error('boom');
    };
    try {
      await layerApiProbe(log);
    } finally {
      PluginFileAPI.sortLayers = orig;
    }
    expect(lines.join('\n')).toMatch(/sort to the bottom: ERROR .*boom/);
    expect(
      fakeNote.layers.filter(l => l.name.startsWith('SpellinkL')),
    ).toHaveLength(0);
  });
});
