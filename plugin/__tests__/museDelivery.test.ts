import {fakeNote} from '../__mocks__/sn-plugin-lib';
import {answerLayout} from '../src/askFlow';
import {MAX_EXTRA_PAGES} from '../src/frames';
import {
  appendLayout,
  findNearbyGap,
  MuseDelivery,
  museWriteLayoutMessage,
  type MuseDeliveryDeps,
} from '../src/museDelivery';
import type {
  BridgeMessage,
  ClientMessage,
  LayoutParams,
  Settings,
} from '../src/protocol';

const NOTE = '/note.note';
const SIZE = {width: 1404, height: 1872};

const settings = (patch: Partial<Settings> = {}): Settings => ({
  showProgress: false,
  lineTilt: true,
  thinkingAnimation: false,
  avoidOverwriting: false,
  busyNotice: true,
  ...patch,
});

const stroke = () => ({
  p: [100, 100, 110, 110, 120, 120],
  w: [2000, 2000, 2000],
});

const line = (
  id: string,
  seq: number,
  page = 0,
): Extract<BridgeMessage, {type: 'line'}> => ({
  type: 'line',
  id,
  index: 0,
  seq,
  page,
  text: 'あ',
  strokes: [stroke()],
});

const done = (
  id: string,
  seq: number,
): Extract<BridgeMessage, {type: 'done'}> => ({
  type: 'done',
  id,
  seq,
  text: 'あ',
  missing: [],
  truncated: false,
  pages: 1,
  elapsedMs: 1,
});

const sleep = (ms: number) =>
  new Promise<void>(resolve => setTimeout(resolve, ms));

describe('appendLayout', () => {
  it('uses the same numbers as answerLayout (margin, charSize, maxPages, continueTop)', () => {
    const a = answerLayout(SIZE, {left: 200, bottom: 400});
    const l = appendLayout(
      {filePath: NOTE, page: 0, size: SIZE},
      400,
      settings(),
    );
    expect(l.charSize).toBe(a.charSize);
    expect(l.charSize).toBe(47); // 1404 / 30 = 46.8, clamped to 24–96
    expect(l.x).toBe(84); // margin = 6% of 1404
    expect(l.maxPages).toBe(1 + MAX_EXTRA_PAGES);
    expect(l.maxPages).toBe(a.maxPages);
    expect(l.continueTop).toBe(84);
    expect(l.continueTop).toBe(a.continueTop);
    expect(l.width).toBe(SIZE.width - 2 * 84);
    expect(l.bottomMargin).toBe(84);
    expect(l.pageHeight).toBe(SIZE.height);
  });

  it('starts just below the lowest writing', () => {
    const l = appendLayout(
      {filePath: NOTE, page: 0, size: SIZE},
      400,
      settings(),
    );
    expect(l.y).toBe(400 + Math.round(47 * 0.6));
  });

  it('starts at the top margin on an empty or fresh page', () => {
    const l = appendLayout(
      {filePath: NOTE, page: 0, size: SIZE},
      null,
      settings(),
    );
    expect(l.y).toBe(84);
  });

  it('never starts below the page', () => {
    const l = appendLayout(
      {filePath: NOTE, page: 0, size: SIZE},
      SIZE.height - 1,
      settings(),
    );
    expect(l.y).toBeLessThanOrEqual(SIZE.height);
  });
});

describe('museWriteLayoutMessage', () => {
  const layout: LayoutParams = {
    x: 84,
    y: 84,
    width: 1236,
    pageHeight: 1872,
    bottomMargin: 84,
    charSize: 47,
    maxPages: 3,
    continueTop: 84,
  };

  it('builds the message', () => {
    expect(museWriteLayoutMessage('w1', layout)).toEqual({
      type: 'museWriteLayout',
      id: 'w1',
      layout,
    });
  });

  it('refuses a bad id or a layout that is not sane numbers', () => {
    expect(museWriteLayoutMessage('bad id', layout)).toBeNull();
    expect(museWriteLayoutMessage('w1', {...layout, y: NaN})).toBeNull();
    expect(museWriteLayoutMessage('w1', {...layout, maxPages: 0})).toBeNull();
  });
});

describe('findNearbyGap', () => {
  const ctx = {filePath: NOTE, page: 0, size: SIZE};
  const box = (top: number, bottom: number) => ({
    left: 100,
    top,
    right: 600,
    bottom,
  });

  it('finds a gap between writings, nearest the bottom first', () => {
    // Writing at 200-300 and 900-1000: the gap between them (300-900)
    // and the space below (1000-1788) both fit one character; the
    // lower one, nearer the most recent writing, wins.
    const gap = findNearbyGap([box(200, 300), box(900, 1000)], ctx, 1);
    expect(gap).not.toBeNull();
    expect(gap!.y).toBe(1000 + Math.round(47 * 0.6));
  });

  it('uses a middle gap when the space below the last writing is too small', () => {
    const gap = findNearbyGap([box(200, 300), box(1700, 1760)], ctx, 1);
    expect(gap).not.toBeNull();
    expect(gap!.y).toBe(300 + Math.round(47 * 0.6));
    expect(gap!.startLimit).toBeLessThan(1700);
  });

  it('never uses the space above the first writing', () => {
    // Only writing is at the very bottom: no usable gap.
    expect(findNearbyGap([box(1700, 1760)], ctx, 1)).toBeNull();
  });
});

describe('MuseDelivery', () => {
  let sent: ClientMessage[];
  let permitted: string[];
  let askFinished: boolean;
  let deps: MuseDeliveryDeps;
  let delivery: MuseDelivery;

  beforeEach(() => {
    fakeNote.reset();
    sent = [];
    permitted = [NOTE];
    askFinished = true;
    deps = {
      send: m => {
        sent.push(m);
      },
      settings: () => settings({avoidOverwriting: false}),
      permittedNotes: () => permitted,
      askFinished: () => askFinished,
    };
    delivery = new MuseDelivery(deps);
  });

  const waitFor = async (
    pred: (m: ClientMessage) => boolean,
    label: string,
  ): Promise<ClientMessage> => {
    const deadline = Date.now() + 5000;
    for (;;) {
      const found = sent.find(pred);
      if (found) {
        return found;
      }
      if (Date.now() > deadline) {
        throw new Error(
          `timed out waiting for ${label}; sent: ${JSON.stringify(sent)}`,
        );
      }
      await sleep(5);
    }
  };
  const waitForLayout = (id: string) =>
    waitFor(
      m => m.type === 'museWriteLayout' && m.id === id,
      `layout ${id}`,
    ) as Promise<Extract<ClientMessage, {type: 'museWriteLayout'}>>;
  const waitForAck = (id: string) =>
    waitFor(
      m => m.type === 'museWriteAck' && m.id === id,
      `ack ${id}`,
    ) as Promise<Extract<ClientMessage, {type: 'museWriteAck'}>>;

  const write = (
    id: string,
    note = NOTE,
  ): Extract<BridgeMessage, {type: 'museWrite'}> => ({
    type: 'museWrite',
    id,
    note,
    text: 'あ',
  });

  /** Drives one delivery to its ack: layout, one line, done. */
  const driveToAck = async (id: string) => {
    await waitForLayout(id);
    delivery.handleLine(line(id, 0));
    delivery.handleDone(done(id, 1));
    return waitForAck(id);
  };

  it('writes on the open page when it is empty, reports progress, and acks ok', async () => {
    delivery.handleWrite(write('w1'));
    const layout = await waitForLayout('w1');
    expect(fakeNote.inserted).toEqual([]); // the open page itself
    expect(layout.layout.y).toBe(84); // the top margin
    delivery.handleLine(line('w1', 0));
    delivery.handleDone(done('w1', 1));
    const ack = await waitForAck('w1');
    expect(ack).toEqual({
      type: 'museWriteAck',
      id: 'w1',
      ok: true,
      reason: '',
      writtenChars: 1,
    });
    expect(
      sent.some(
        m =>
          m.type === 'museWriteProgress' &&
          m.id === 'w1' &&
          m.writtenChars === 1,
      ),
    ).toBe(true);
    expect(fakeNote.strokes(0).length).toBe(1);
    // After the ack it pulls the next write for the note.
    await waitFor(
      m => m.type === 'museReady' && m.note === NOTE,
      'museReady after the ack',
    );
  });

  it('inserts a continuation page for a line on the next page', async () => {
    delivery.handleWrite(write('w1'));
    await waitForLayout('w1');
    delivery.handleLine(line('w1', 0, 1));
    delivery.handleDone(done('w1', 1));
    await waitForAck('w1');
    expect(fakeNote.inserted).toEqual([1]);
    expect(fakeNote.strokes(1).length).toBe(1);
  });

  it('writes lines in 15-stroke steps', async () => {
    delivery.handleWrite(write('w1'));
    await waitForLayout('w1');
    const many = Array.from({length: 40}, () => stroke());
    delivery.handleLine({
      type: 'line',
      id: 'w1',
      index: 0,
      seq: 0,
      page: 0,
      text: 'あ',
      strokes: many,
    });
    delivery.handleDone(done('w1', 1));
    await waitForAck('w1');
    expect(fakeNote.strokes(0).length).toBe(40);
  });

  it('stays on the page when avoidOverwriting is on and there is room, with the freeLimit as startLimit', async () => {
    deps.settings = () => settings({avoidOverwriting: true});
    fakeNote.addUserStroke(0, [
      {x: 100, y: 500},
      {x: 200, y: 520},
    ]);
    delivery.handleWrite(write('w1'));
    const layout = await waitForLayout('w1');
    expect(fakeNote.inserted).toEqual([]); // no fresh page
    expect(layout.layout.y).toBe(520 + Math.round(47 * 0.6));
    // Nothing below the start in the band, so the limit is the page bottom.
    expect(layout.layout.startLimit).toBe(1872 - 84);
    delivery.handleLine(line('w1', 0));
    delivery.handleDone(done('w1', 1));
    await waitForAck('w1');
    expect(fakeNote.strokes(0).length).toBe(2); // the user's stroke, then ours
  });

  it('inserts a fresh page when the lowest writing leaves less than one character below the start', async () => {
    deps.settings = () => settings({avoidOverwriting: true});
    // Page bottom is 1872 - 84 = 1788; the writing ends at 1741, so the
    // start (1741 + 28 = 1769) leaves 19 < 47 below it.
    fakeNote.addUserStroke(0, [
      {x: 100, y: 1700},
      {x: 200, y: 1741},
    ]);
    delivery.handleWrite(write('w1'));
    const layout = await waitForLayout('w1');
    expect(fakeNote.inserted).toEqual([1]);
    expect(layout.layout.y).toBe(84);
    expect(layout.layout.startLimit).toBeUndefined();
  });

  it('inserts a fresh page when the lowest writing plus one character passes the page bottom', async () => {
    deps.settings = () => settings({avoidOverwriting: true});
    fakeNote.addUserStroke(0, [
      {x: 100, y: 1700},
      {x: 200, y: 1750},
    ]);
    delivery.handleWrite(write('w1'));
    await waitForLayout('w1');
    expect(fakeNote.inserted).toEqual([1]);
  });

  it('delivers writes one at a time, in order', async () => {
    delivery.handleWrite(write('w1'));
    delivery.handleWrite(write('w2'));
    const ack1 = await driveToAck('w1');
    expect(ack1.ok).toBe(true);
    const ack2 = await driveToAck('w2');
    expect(ack2.ok).toBe(true);
    // The chain is strictly serial: w2's layout only follows w1's ack
    // (and the museReady pull after it), never the other way round.
    const order = sent
      .filter(m => m.type === 'museWriteLayout' || m.type === 'museWriteAck')
      .map(m => `${m.type}:${(m as {id: string}).id}`);
    expect(order).toEqual([
      'museWriteLayout:w1',
      'museWriteAck:w1',
      'museWriteLayout:w2',
      'museWriteAck:w2',
    ]);
  });

  it('refuses a note that is not permitted', async () => {
    permitted = [];
    delivery.handleWrite(write('w1'));
    const ack = await waitForAck('w1');
    expect(ack).toEqual({
      type: 'museWriteAck',
      id: 'w1',
      ok: false,
      reason: 'not_permitted',
    });
    expect(sent.some(m => m.type === 'museWriteLayout')).toBe(false);
  });

  it('writes into a note that is not the open one, through the file API', async () => {
    fakeNote.currentFile = '/other.note';
    delivery.handleWrite(write('w1'));
    await waitForLayout('w1');
    delivery.handleLine(line('w1', 1));
    delivery.handleDone(done('w1', 2));
    const ack = await waitForAck('w1');
    expect(ack.ok).toBe(true);
    expect(fakeNote.fileWrites).toEqual([{path: NOTE, page: 0, count: 1}]);
    expect(fakeNote.strayWrites).toBe(0);
  });

  it('acks busy when a lasso answer is still running after the wait', async () => {
    askFinished = false;
    deps.busyWaitMs = 50;
    deps.busyPollMs = 5;
    delivery.handleWrite(write('w1'));
    const ack = await waitForAck('w1');
    expect(ack).toEqual({
      type: 'museWriteAck',
      id: 'w1',
      ok: false,
      reason: 'busy',
      writtenChars: 0,
    });
    expect(sent.some(m => m.type === 'museWriteLayout')).toBe(false);
  });

  it('acks write_failed when a line cannot be written, and still ends the delivery', async () => {
    fakeNote.refuse.add('insertPageElements');
    delivery.handleWrite(write('w1'));
    await waitForLayout('w1');
    delivery.handleLine(line('w1', 0));
    delivery.handleDone(done('w1', 1));
    const ack = await waitForAck('w1');
    expect(ack.ok).toBe(false);
    expect(ack.reason).toBe('write_failed');
  });

  it('ignores a replayed line frame', async () => {
    delivery.handleWrite(write('w1'));
    await waitForLayout('w1');
    delivery.handleLine(line('w1', 0));
    delivery.handleLine(line('w1', 0)); // same seq: a replay
    delivery.handleDone(done('w1', 1));
    await waitForAck('w1');
    expect(fakeNote.strokes(0).length).toBe(1);
  });

  it('ignores line frames for another write', async () => {
    delivery.handleWrite(write('w1'));
    await waitForLayout('w1');
    delivery.handleLine(line('wX', 0));
    delivery.handleDone(done('w1', 1));
    await waitForAck('w1');
    expect(fakeNote.strokes(1).length).toBe(0);
  });

  it('stops on museWriteCancel, keeps what was written, and sends no ack', async () => {
    delivery.handleWrite(write('w1'));
    await waitForLayout('w1');
    delivery.handleLine(line('w1', 0));
    await sleep(50); // let the line be written
    delivery.handleCancel('w1');
    delivery.handleDone(done('w1', 1)); // arrives too late: ignored
    await sleep(50);
    expect(fakeNote.strokes(0).length).toBe(1); // the written line stays
    expect(sent.some(m => m.type === 'museWriteAck')).toBe(false);
  });

  it('a cancel before the write starts sends no layout and no ack', async () => {
    delivery.handleWrite(write('w1'));
    delivery.handleCancel('w1');
    await sleep(100);
    expect(sent).toEqual([]);
  });

  it('a queued write cancelled while another runs is skipped, and the chain stays alive', async () => {
    delivery.handleWrite(write('w1'));
    delivery.handleWrite(write('w2'));
    delivery.handleCancel('w2');
    await driveToAck('w1');
    await sleep(100);
    expect(
      sent.filter(m => m.type === 'museWriteLayout').map(m => (m as {id: string}).id),
    ).toEqual(['w1']);
    expect(
      sent.some(
        m => m.type === 'museWriteAck' && (m as {id: string}).id === 'w2',
      ),
    ).toBe(false);
    // A later write still delivers.
    delivery.handleWrite(write('w3'));
    const ack3 = await driveToAck('w3');
    expect(ack3.ok).toBe(true);
  });

  it('ends without an ack when the bridge ends the attempt with an error frame', async () => {
    delivery.handleWrite(write('w1'));
    await waitForLayout('w1');
    delivery.handleError({
      type: 'error',
      id: 'w1',
      seq: 0,
      code: 'no_handwriting_data',
      message: 'no handwriting data',
    });
    await sleep(100);
    expect(sent.some(m => m.type === 'museWriteAck')).toBe(false);
  });

  it('stops on connection close, keeps what was written, and sends no ack', async () => {
    delivery.handleWrite(write('w1'));
    await waitForLayout('w1');
    delivery.handleLine(line('w1', 0));
    await sleep(50);
    delivery.stop();
    await sleep(50);
    expect(fakeNote.strokes(0).length).toBe(1);
    expect(sent.some(m => m.type === 'museWriteAck')).toBe(false);
  });
});
