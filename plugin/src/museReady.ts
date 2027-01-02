// Asking the bridge about queued Muse writes, one permitted note at a
// time, synchronised by the bridge's answer: a `museReady` is answered
// either by a `museWrite` (a delivery starts; stop asking) or by a
// `museReadyResult` (nothing queued for that note; ask about the next).
// Sending every note's `museReady` at once made the connection drop as
// soon as a `museWrite` arrived (device, 2027-01-01); waiting for each
// answer is the synchronisation, with no timer in the normal path. The
// timeout only covers an older bridge that never answers.
import type {BridgeMessage, ClientMessage} from './protocol';
import {trace} from './trace';

const ANSWER_TIMEOUT_MS = 5_000;

export class MuseReadyAsker {
  private waiting: ((started: boolean) => void) | null = null;
  private asking = false;

  constructor(private readonly send: (m: ClientMessage) => void) {}

  /** Feed every bridge message here; returns true when it was the
   * answer this asker was waiting for. */
  handle(m: BridgeMessage): boolean {
    if (!this.waiting) {
      return false;
    }
    if (m.type === 'museWrite') {
      this.settle(true);
      return true;
    }
    if (m.type === 'museReadyResult') {
      this.settle(false);
      return true;
    }
    return false;
  }

  private settle(started: boolean): void {
    const w = this.waiting;
    this.waiting = null;
    w?.(started);
  }

  /** Ask about each note in turn until a delivery starts. `stillWanted`
   * is checked before each note (the screen may have closed, or a
   * delivery may already be running on another path). */
  async askAll(
    notes: string[],
    stillWanted: () => boolean,
  ): Promise<void> {
    if (this.asking) {
      return;
    }
    this.asking = true;
    try {
      for (const note of notes) {
        if (!stillWanted()) {
          return;
        }
        const started = await new Promise<boolean>(resolve => {
          this.waiting = resolve;
          trace('museReady.ask', {d: note});
          this.send({type: 'museReady', note});
          setTimeout(() => {
            if (this.waiting === resolve) {
              trace('museReady.timeout', {d: note});
              this.settle(false);
            }
          }, ANSWER_TIMEOUT_MS);
        });
        if (started) {
          return;
        }
      }
    } finally {
      this.asking = false;
      this.waiting = null;
    }
  }
}
