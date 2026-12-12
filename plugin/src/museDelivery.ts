// The plugin side of the real delivery of a Muse-initiated write (ADR 0025,
// muse-write.md W5/W9/W10/W11): a `museWrite` frame arrives on the settings
// screen's connection, this module appends the text as handwriting, and
// answers `museWriteAck`.
//
// How the text becomes handwriting is borrowed, not built here: the bridge
// composes the text into strokes (`bridge/src/layout.rs` Composer, with the
// owner's slope and spacing from `composed_layout`), and this module only
// places it and writes the `line` frames — with the same numbers as a lasso
// answer (`answerLayout`, `freeLimit`, `STROKES_PER_STEP`, `MAX_EXTRA_PAGES`).
// The plugin has no font and cannot turn text into strokes itself.
//
// Delivery rides the settings screen's connection (`SettingsScreen.tsx`):
// there is no resident connection in the plugin (the entry point only
// starts an ask on a button press), so a delivery only runs while the
// settings are open. A resident/background listener is out of scope for
// this slice (see docs/notes/muse-plugin-delivery-2026-12-12.md).
//
// Full-note reading is NOT in this slice: `read_note` still returns bridge
// history only. Whether the plugin SDK can read a note's full text is still
// unverified on a real device (ADR 0025).

import {getAskState} from './askController';
import {MAX_EXTRA_PAGES} from './frames';
import {freeLimit, type Box} from './freeSpace';
import {museWriteAckMessage, validNoteId} from './musePermission';
import type {
  BridgeMessage,
  ClientMessage,
  LayoutParams,
  Settings,
} from './protocol';
import {
  boxesOf,
  CallTimeoutError,
  currentPen,
  insertPageAfter,
  NoteMovedError,
  noteContext,
  readPage,
  writeStrokesAt,
  type NoteContext,
  type PenStyle,
} from './sdk';

type MuseWriteFrame = Extract<BridgeMessage, {type: 'museWrite'}>;
type LineFrame = Extract<BridgeMessage, {type: 'line'}>;
type DoneFrame = Extract<BridgeMessage, {type: 'done'}>;
type ErrorFrame = Extract<BridgeMessage, {type: 'error'}>;

/** One delivery's end, as the plugin reports it (or does not). */
type DeliveryOutcome = 'done' | 'failed' | 'cancelled' | 'error';

/**
 * Why a delivery failed: a short code, never note text (the bridge stores
 * it as the write's `WriteFailed` reason). `note_closed` is the one W6
 * needs: the bridge treats it as a failed attempt (W10/W11), so the write
 * is retried, not lost, while the strokes already written stay.
 */
export type MuseFailureReason =
  | 'note_closed'
  | 'note_mismatch'
  | 'not_permitted'
  | 'busy'
  | 'timeout'
  | 'write_failed';

function reasonOf(e: unknown): MuseFailureReason {
  if (e instanceof NoteMovedError) {
    return 'note_closed';
  }
  if (e instanceof CallTimeoutError) {
    return 'timeout';
  }
  return 'write_failed';
}

/** Answers are written this many strokes at a time (askFlow's value). */
const STROKES_PER_STEP = 15;
/** Working out where existing content is stops after this long (askFlow's value). */
const SCAN_BUDGET_MS = 2500;
/** How long a delivery waits for a lasso answer to finish before giving up. */
const BUSY_WAIT_MS = 30_000;
const BUSY_POLL_MS = 250;

const sleep = (ms: number) =>
  new Promise<void>(resolve => setTimeout(resolve, ms));

/**
 * Where an append starts, from the page's lowest existing writing — the
 * same numbers as `answerLayout`: a 6% margin, `charSize` clamped from
 * `width / 30` to 24–96, at most `1 + MAX_EXTRA_PAGES` pages, continuation
 * pages from the top margin. `x` is the margin (an append has no lasso to
 * sit under); `y` is just below the lowest writing, or the top margin when
 * the page is empty (`lastBottom` null) or the text starts on a fresh page.
 * `settings` is carried to keep the specified shape (`ctx, lastBottom,
 * settings`); the geometry itself does not depend on any setting — the
 * `avoidOverwriting` branch that decides whether the page is read at all
 * lives in the placement step — so it is marked unused.
 */
export function appendLayout(
  ctx: NoteContext,
  lastBottom: number | null,
  _settings: Settings,
): LayoutParams {
  const margin = Math.round(ctx.size.width * 0.06);
  const charSize = Math.max(24, Math.min(96, Math.round(ctx.size.width / 30)));
  const y =
    lastBottom === null
      ? margin
      : Math.min(
          ctx.size.height,
          Math.round(lastBottom + charSize * 0.6),
        );
  return {
    x: margin,
    y,
    width: ctx.size.width - margin * 2,
    pageHeight: ctx.size.height,
    bottomMargin: margin,
    charSize,
    maxPages: 1 + MAX_EXTRA_PAGES,
    continueTop: margin,
  };
}

/** The `museWriteLayout` message for a delivery, or null when the id is not
 * one the bridge would accept or the layout is not sane numbers (the bridge
 * re-checks it with `valid_layout` anyway). */
export function museWriteLayoutMessage(
  id: string,
  layout: LayoutParams,
): Extract<ClientMessage, {type: 'museWriteLayout'}> | null {
  if (!validNoteId(id)) {
    return null;
  }
  const nums = [
    layout.x,
    layout.y,
    layout.width,
    layout.pageHeight,
    layout.bottomMargin,
    layout.charSize,
  ];
  if (!nums.every(n => typeof n === 'number' && Number.isFinite(n))) {
    return null;
  }
  if (
    layout.maxPages !== undefined &&
    (!Number.isInteger(layout.maxPages) || layout.maxPages < 1)
  ) {
    return null;
  }
  return {type: 'museWriteLayout', id, layout};
}

interface ActiveDelivery {
  id: string;
  /** The note id is the open note's file path. */
  note: string;
  /** Page the delivery starts on (after a fresh page was inserted, if any). */
  page: number;
  pen: PenStyle;
  /** Line writes, in order (each line waits for the one before). */
  writes: Promise<void>;
  /** The first line-write failure, if any: `done` then acks with it. */
  failedReason: MuseFailureReason | null;
  /** Cancelled, or the connection closed: stop between stroke chunks. */
  stopped: boolean;
  finished: boolean;
  nextSeq: number;
  /** Pages inserted for line frames so far (1 = the starting page). */
  pagesReady: number;
  finish: (outcome: DeliveryOutcome) => void;
}

export interface MuseDeliveryDeps {
  send: (m: ClientMessage) => void;
  /** Read when a delivery starts, so a setting changed while the settings
   * screen is open is honoured. */
  settings: () => Settings;
  /** The notes Muse may write in now (the settings screen's list). */
  permittedNotes: () => string[];
  /** Whether a lasso answer is finished (default: the ask controller's
   * state). Injected so tests can pretend an answer is running. */
  askFinished?: () => boolean;
  /** How long to wait for a lasso answer (default 30 s), and how often to
   * look (tests shorten both). */
  busyWaitMs?: number;
  busyPollMs?: number;
}

/**
 * One connection's deliveries, one at a time (I3, per-note first-come
 * first-served; the bridge also queues per note). A `museWrite` is queued
 * on a promise chain; `line` / `done` / `error` / `museWriteCancel` frames
 * are routed to the delivery that is running. AskFlow's write queue is
 * private to an AskFlow instance, so it cannot be shared directly: the
 * best this slice does is wait for a running answer (up to 30 s) before
 * starting, and ack `busy` when it still has not finished. A true shared
 * queue (one chain for AskFlow and MuseDelivery) is still open (see the
 * delivery note).
 */
export class MuseDelivery {
  private queue: Promise<void> = Promise.resolve();
  private active: ActiveDelivery | null = null;
  private cancelled = new Set<string>();
  private stopped = false;

  constructor(private readonly deps: MuseDeliveryDeps) {}

  /** A `museWrite` frame arrived: queue it behind the deliveries before it. */
  handleWrite(m: MuseWriteFrame): void {
    this.queue = this.queue.then(() => this.deliver(m)).catch(() => {
      // `deliver` acks every failure itself; this only keeps the chain
      // alive if something unexpected threw (the bridge then holds the
      // write as Delivering until the session ends, W6, and retries it).
    });
  }

  /** A `museWriteCancel` frame arrived: stop the delivery, keep what was
   * written, and send no ack (the bridge has already cancelled it). */
  handleCancel(id: string): void {
    const a = this.active;
    if (a && a.id === id && !a.finished) {
      a.stopped = true;
      void a.writes.then(() => a.finish('cancelled'));
      return;
    }
    this.cancelled.add(id);
  }

  /** A `line` frame for the running delivery: write its strokes, in order. */
  handleLine(m: LineFrame): void {
    const a = this.active;
    if (!a || a.id !== m.id || a.finished) {
      return; // not ours (a late frame for a finished write)
    }
    if (typeof m.seq === 'number') {
      if (m.seq < a.nextSeq) {
        return; // a replayed frame: never handle one twice
      }
      a.nextSeq = m.seq + 1;
    }
    const strokes = m.strokes ?? []; // a line may have no glyphs at all
    a.writes = a.writes
      .then(async () => {
        if (a.stopped || a.finished) {
          return;
        }
        while (a.pagesReady <= m.page) {
          await insertPageAfter(a.note, a.page + a.pagesReady, a.page);
          a.pagesReady++;
        }
        // A few strokes at a time, so the append is seen being written,
        // not appearing whole (askFlow's step).
        for (let i = 0; i < strokes.length; i += STROKES_PER_STEP) {
          if (a.stopped || a.finished) {
            return;
          }
          await writeStrokesAt(
            a.note,
            a.page + m.page,
            strokes.slice(i, i + STROKES_PER_STEP),
            a.pen,
          );
        }
      })
      .catch(e => {
        // The first failure decides the ack; later lines are still
        // attempted, so `done` can ack with the reason.
        a.failedReason ??= reasonOf(e);
      });
  }

  /** A `done` frame for the running delivery: ack once the lines are written. */
  handleDone(m: DoneFrame): void {
    const a = this.active;
    if (!a || a.id !== m.id || a.finished) {
      return;
    }
    if (typeof m.seq === 'number') {
      if (m.seq < a.nextSeq) {
        return;
      }
      a.nextSeq = m.seq + 1;
    }
    void a.writes.then(() =>
      a.finish(a.failedReason ? 'failed' : 'done'),
    );
  }

  /** An `error` frame for the running delivery: the bridge ended this
   * attempt itself (e.g. it has no handwriting data) and already moved
   * the write (W10/W11), so wait for the strokes in flight, then end
   * without an ack. */
  handleError(m: ErrorFrame): void {
    const a = this.active;
    if (!a || a.id !== m.id || a.finished) {
      return;
    }
    void a.writes.then(() => a.finish('error'));
  }

  /** The connection closed: stop the running delivery, keep what was
   * written, and send no ack (the bridge applies W6 on session end). */
  stop(): void {
    this.stopped = true;
    const a = this.active;
    if (a && !a.finished) {
      a.stopped = true;
      void a.writes.then(() => a.finish('cancelled'));
    }
  }

  private ack(id: string, ok: boolean, reason: MuseFailureReason | '' = ''): void {
    const msg = museWriteAckMessage(id, ok, reason);
    if (msg) {
      this.deps.send(msg);
    }
  }

  private async deliver(m: MuseWriteFrame): Promise<void> {
    if (this.stopped || this.cancelled.has(m.id)) {
      this.cancelled.delete(m.id);
      return; // cancelled before it started: no ack (the bridge knows)
    }
    if (!this.deps.permittedNotes().includes(m.note)) {
      this.ack(m.id, false, 'not_permitted');
      return;
    }
    // A lasso answer and an append must not write at once (their queues
    // are separate): wait for the answer, then give up with `busy`.
    const askFinished =
      this.deps.askFinished ?? (() => getAskState().finished);
    const busyWaitMs = this.deps.busyWaitMs ?? BUSY_WAIT_MS;
    const busyPollMs = this.deps.busyPollMs ?? BUSY_POLL_MS;
    const busySince = Date.now();
    while (!askFinished() && Date.now() - busySince < busyWaitMs) {
      if (this.stopped || this.cancelled.has(m.id)) {
        this.cancelled.delete(m.id);
        return;
      }
      await sleep(busyPollMs);
    }
    if (!askFinished()) {
      this.ack(m.id, false, 'busy');
      return;
    }
    if (this.stopped || this.cancelled.has(m.id)) {
      this.cancelled.delete(m.id);
      return;
    }
    let ctx: NoteContext;
    try {
      ctx = await noteContext();
    } catch (e) {
      this.ack(m.id, false, reasonOf(e));
      return;
    }
    if (ctx.filePath !== m.note) {
      // The note the bridge means is not the one open now (it was
      // closed, or another note was opened): W6's `note_closed`.
      this.ack(m.id, false, 'note_mismatch');
      return;
    }
    let pen: PenStyle;
    try {
      pen = await currentPen();
    } catch (e) {
      this.ack(m.id, false, reasonOf(e));
      return;
    }
    let placed: {page: number; layout: LayoutParams};
    try {
      placed = await this.place(ctx);
    } catch (e) {
      this.ack(m.id, false, reasonOf(e));
      return;
    }
    if (this.stopped || this.cancelled.has(m.id)) {
      this.cancelled.delete(m.id);
      return;
    }
    let resolveWait!: (outcome: DeliveryOutcome) => void;
    const wait = new Promise<DeliveryOutcome>(resolve => {
      resolveWait = resolve;
    });
    const active: ActiveDelivery = {
      id: m.id,
      note: m.note,
      page: placed.page,
      pen,
      writes: Promise.resolve(),
      failedReason: null,
      stopped: false,
      finished: false,
      nextSeq: 0,
      pagesReady: 1,
      finish: outcome => {
        if (active.finished) {
          return;
        }
        active.finished = true;
        resolveWait(outcome);
      },
    };
    this.active = active;
    const layoutMsg = museWriteLayoutMessage(m.id, placed.layout);
    if (!layoutMsg) {
      this.active = null;
      this.ack(m.id, false, 'write_failed');
      return;
    }
    this.deps.send(layoutMsg);
    const outcome = await wait;
    this.active = null;
    if (outcome === 'done') {
      this.ack(m.id, true);
    } else if (outcome === 'failed') {
      this.ack(m.id, false, active.failedReason ?? 'write_failed');
    }
    // `cancelled` and `error` send no ack: the bridge already moved the
    // write. After an ack, pull the next write for this note, if the note
    // is still the open, permitted one.
    if (outcome === 'done' || outcome === 'failed') {
      await this.pullNext(m.note);
    }
  }

  /**
   * Where the append goes. With `avoidOverwriting` on, the current page is
   * read (saved first, so the user's latest writing is in it) and the
   * lowest writing in the append's band decides the start: below it, unless
   * there is no room (`freeLimit` leaves less than one character), in which
   * case a fresh page is inserted. With it off, the page is not read at
   * all: a fresh page is inserted, so the append cannot land on existing
   * writing — the safe side, since an append has no lasso to sit under.
   * A page that cannot be read is treated as full (a fresh page), except a
   * timeout or a closed note, which fail the delivery instead.
   */
  private async place(
    ctx: NoteContext,
  ): Promise<{page: number; layout: LayoutParams}> {
    const settings = this.deps.settings();
    if (!settings.avoidOverwriting) {
      return this.freshPage(ctx);
    }
    const margin = Math.round(ctx.size.width * 0.06);
    const charSize = Math.max(
      24,
      Math.min(96, Math.round(ctx.size.width / 30)),
    );
    const pageBottom = ctx.size.height - margin;
    let boxes: Box[] = [];
    try {
      const elements = await readPage(ctx.filePath, ctx.page);
      boxes = await boxesOf(elements, SCAN_BUDGET_MS);
    } catch (e) {
      if (e instanceof NoteMovedError || e instanceof CallTimeoutError) {
        throw e;
      }
      // A page that cannot be read is treated as full (a fresh page),
      // rather than writing over unknown content.
      return this.freshPage(ctx);
    }
    const band = {left: margin, right: ctx.size.width - margin};
    let lastBottom: number | null = null;
    for (const b of boxes) {
      if (b.right > band.left && b.left < band.right) {
        lastBottom = lastBottom === null ? b.bottom : Math.max(lastBottom, b.bottom);
      }
    }
    if (lastBottom !== null && lastBottom + charSize > pageBottom) {
      return this.freshPage(ctx);
    }
    if (lastBottom === null) {
      return {page: ctx.page, layout: appendLayout(ctx, null, settings)};
    }
    const y = Math.round(lastBottom + charSize * 0.6);
    // The selection passed to `freeLimit` is the region above the start:
    // a box fully inside it already has `bottom <= startY`, so the
    // selection ignores nothing `freeLimit` would not ignore anyway —
    // there is no lasso selection to ignore here.
    const startLimit = freeLimit(
      boxes,
      {left: 0, top: 0, right: ctx.size.width, bottom: y},
      band,
      y,
      pageBottom,
      charSize * 0.4,
    );
    if (startLimit - y < charSize) {
      return this.freshPage(ctx);
    }
    return {
      page: ctx.page,
      layout: {...appendLayout(ctx, lastBottom, settings), startLimit: Math.round(startLimit)},
    };
  }

  private async freshPage(
    ctx: NoteContext,
  ): Promise<{page: number; layout: LayoutParams}> {
    await insertPageAfter(ctx.filePath, ctx.page + 1, ctx.page);
    const page = ctx.page + 1;
    return {page, layout: appendLayout({...ctx, page}, null, this.deps.settings())};
  }

  /** After an ack, ask the bridge for the next write for this note, if the
   * note is still the open, permitted one. */
  private async pullNext(note: string): Promise<void> {
    if (this.stopped) {
      return;
    }
    let ctx: NoteContext;
    try {
      ctx = await noteContext();
    } catch {
      return; // the note closed: nothing more to pull on this connection
    }
    if (ctx.filePath !== note) {
      return;
    }
    if (!this.deps.permittedNotes().includes(note)) {
      return;
    }
    this.deps.send({type: 'museReady', note});
  }
}
