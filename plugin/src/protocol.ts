// Plugin-side copy of bridge/internal/protocol (Go). Change both together.

export const PROTOCOL_VERSION = 1;

export type Lang = 'ja' | 'en';

export interface LayoutParams {
  x: number;
  y: number;
  width: number;
  pageHeight: number;
  bottomMargin: number;
  charSize: number;
  /** Pages the answer may use: 1 = only below the selection; more = continue on inserted pages. */
  maxPages?: number;
  /** Top of the first line on continuation pages. */
  continueTop?: number;
  /** Lowest y the answer may reach on the starting page (existing content below). */
  startLimit?: number;
}

/** One pen stroke in page pixels: `p` = [x0,y0,x1,y1,…], `w` = pressure per point (0..4096). */
export interface InkStroke {
  p: number[];
  w: number[];
}

/** User preferences, stored on the bridge (the plugin cannot persist data on the device). */
export interface Settings {
  /** Open the progress panel while answering; off = just write onto the page. */
  showProgress: boolean;
  /** Apply the agent's writing slope to answers. */
  lineTilt: boolean;
  /** The agent's own habit (positive rises to the right); chosen by the bridge, read-only. */
  tiltDegrees?: number;
  /** Draw a wave on the page while the AI thinks. */
  thinkingAnimation: boolean;
  /** Letter spacing in percent of the glyph's own advance (100 = tightest). */
  fullWidthSpacing?: number;
  halfWidthSpacing?: number;
  /**
   * Read the page before answering so the answer keeps clear of existing writing. Costs a save
   * and a read of the whole page for every question: off unless turned on.
   */
  avoidOverwriting: boolean;
  /** Tell the user, with a short notice, when they ask again while an answer is being written. */
  busyNotice: boolean;
}

export type ClientMessage =
  | {type: 'hello'; token: string; client: string}
  | {
      type: 'ask';
      id: string;
      question: string;
      /** Key of the open note: the bridge hands earlier questions of the same note to the AI. */
      note: string;
      lang: Lang;
      layout: LayoutParams;
    }
  /**
   * A question is about to come (the handwriting is still being read): the bridge may start the AI
   * now. Not answered. `lang` is a guess, the language of the last question; the real one is in
   * the `ask` (docs/spec/ai-warm.md).
   */
  | {type: 'prepare'; lang: Lang; layout: LayoutParams}
  | {type: 'cancel'; id: string}
  /** After a dropped connection: send the answer's frames from number `next` on. */
  | {type: 'resume'; id: string; next: number}
  | {type: 'report'; data: unknown}
  /** A speed measurement (diagnostics): the bridge answers `probeAck` and stores nothing. */
  | {type: 'probe'; id: string; data: unknown}
  | {type: 'setSettings'; settings: Settings}
  | {type: 'clearHistory'}
  /** Forget the conversation of the note with this key only. */
  | {type: 'forgetNote'; note: string}
  /**
   * The permitted-note list for this session (ADR 0025, table 2): the notes
   * Muse may read and write in. The bridge grants the notes newly in the
   * list and revokes the ones this session granted before but no longer
   * lists. Permission is granted only here, in the plugin, never by MCP.
   */
  | {type: 'musePermissions'; notes: string[]}
  /**
   * The answer to a `museWrite` delivery: whether the write finished, and
   * why not when it did not (`reason` is a short error string, never note
   * text). Sent by `museDelivery.ts` once a delivery ends.
   */
  | {
      type: 'museWriteAck';
      id: string;
      ok: boolean;
      reason: string;
      /** Characters of this attempt's text already written (W6). */
      writtenChars?: number;
    }
  /**
   * Progress of a `museWrite` delivery (W6): characters of this attempt's
   * text already written, reported as lines finish, so a disconnect
   * mid-delivery re-sends only the remainder.
   */
  | {type: 'museWriteProgress'; id: string; writtenChars: number}
  /**
   * The settings screen's connection is ready to receive a delivery for
   * the note that is open now (W5): the bridge answers with a `museWrite`
   * frame for the head of that note's queue, or with nothing when nothing
   * is queued or the note is not permitted any more. Sent again after a
   * delivery is acked, to pull the next write for the note.
   */
  | {type: 'museReady'; note: string}
  | {type: 'museNoteText'; note: string; text: string}
  /**
   * The placement for a `museWrite` delivery (W5): where the appended text
   * goes, worked out by `museDelivery.ts` from the open note. The bridge
   * checks the layout, composes the text with it, and streams `line` /
   * `done` frames back, as for a lasso answer.
   */
  | {type: 'museWriteLayout'; id: string; layout: LayoutParams};

export type BridgeMessage =
  | {
      type: 'welcome';
      bridge: string;
      version: string;
      protocol: number;
      settings?: Settings;
      /** The notes the bridge already permits Muse to write in (ADR 0025):
       * the plugin seeds its permission toggle from this on connect.
       * Omitted when nothing is permitted yet. */
      musePermitted?: string[];
      /** Whether the bridge offers Muse-initiated writes at all. Always
       * sent by a bridge that knows Muse writes, even when nothing is
       * permitted yet; absent from an older bridge, which would drop the
       * connection on a `musePermissions` frame it does not know. The
       * settings screen disables its permission toggle unless this is
       * true. */
      museSupported?: boolean;
    }
  | {type: 'settings'; settings: Settings}
  | {type: 'historyCleared'; notes: number}
  | {type: 'probeAck'; id: string; bytes: number}
  | {type: 'status'; id: string; stage: 'thinking' | 'writing' | 'alive'}
  | {
      type: 'line';
      id: string;
      index: number;
      /** Number of this frame within the answer (line, done and error frames count together). */
      seq?: number;
      /** Page relative to the page the question was asked on (0, 1, …). */
      page: number;
      text: string;
      strokes: InkStroke[];
    }
  | {
      type: 'done';
      id: string;
      seq?: number;
      text: string;
      missing: string[];
      truncated: boolean;
      /** Pages the answer used, counting the starting page. */
      pages: number;
      elapsedMs: number;
    }
  | {
      type: 'error';
      id?: string;
      seq?: number;
      code: string;
      message: string;
    }
  /**
   * A Muse-initiated write into a permitted note (ADR 0025, muse-write.md):
   * `id` is the write id, `note` the note id, `text` the text to append
   * (at most 2000 characters). `museDelivery.ts` writes it as handwriting,
   * in the same way a lasso answer is written, and answers `museWriteAck`.
   */
  | {
      type: 'museWrite';
      id: string;
      seq?: number;
      note: string;
      text: string;
    }
  /** Cancels a `museWrite` delivery in flight; written strokes are kept. */
  | {type: 'museWriteCancel'; id: string; seq?: number}
  /** A `museReady` that started no delivery: ask about the next note. */
  | {type: 'museReadyResult'; note: string};
