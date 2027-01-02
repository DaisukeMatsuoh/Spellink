// A resident Muse-write listener, started when the plugin loads
// (index.js), so a queued write can land without any plugin screen
// being opened. The PluginHost is resident on the device; whether this
// JS context and its connection survive with no screen open, across
// note switches and sleep, is what this is finding out on the device.
//
// The listener holds one bridge connection, tells the bridge it can
// take deliveries for every permitted note, and re-asks on a poll so a
// write queued later is picked up. The bridge hands a queued write to
// one session only (its state leaves Queued), so the receive and
// settings screens holding their own connections cannot double-deliver.
import {getAskState} from './askController';
import {loadBridges} from './bridgeConfig';
import {connectFirst, type BridgeConnection} from './bridgeClient';
import {MuseDelivery} from './museDelivery';
import {MuseReadyAsker} from './museReady';
import {acquireMuseGate, releaseMuseGate} from './museGate';
import {parsePermittedNotes} from './musePermission';
import type {Settings} from './protocol';
import {trace} from './trace';
import {recognizeNoteText} from './sdk';

const READY_POLL_MS = 15_000;
const RECONNECT_MS = 30_000;
/** A session is recycled this often so a permission changed in the
 * settings screen (another connection) is picked up from the next
 * welcome, instead of this session holding a stale list forever. */
const SESSION_MS = 5 * 60_000;

let started = false;
let poke: (() => void) | null = null;

/** Wake the listener now (the sidebar button, NO_UI): ask the bridge
 * for queued writes immediately instead of waiting for the poll. */
export function pokeMuseListener(): void {
  trace('museListener.poke', {});
  startMuseListener();
  poke?.();
}

export function startMuseListener(): void {
  if (started) {
    return;
  }
  started = true;
  void run();
}

async function run(): Promise<void> {
  for (;;) {
    try {
      await session();
    } catch (e) {
      trace('museListener.error', {err: (e as Error).message});
    }
    await sleep(RECONNECT_MS);
  }
}

const sleep = (ms: number) =>
  new Promise<void>(resolve => setTimeout(resolve, ms));

async function session(): Promise<void> {
  if (!acquireMuseGate('listener')) {
    await sleep(RECONNECT_MS);
    return;
  }
  try {
    await sessionOwned();
  } finally {
    releaseMuseGate('listener');
  }
}

async function sessionOwned(): Promise<void> {
  const conn: BridgeConnection = await connectFirst(
    (await loadBridges()).endpoints,
  );
  trace('museListener.connected', {d: conn.name});
  if (!conn.museSupported) {
    conn.close();
    return;
  }
  let permitted = parsePermittedNotes(conn.musePermitted) ?? [];
  let settings: Settings | null = conn.settings;
  let inFlight = false;
  const asker = new MuseReadyAsker(m => conn.send(m));
  poke = () => ready();
  let lastPush = 0;
  const pushTexts = async () => {
    // Recognising takes a moment; at most once per 10 seconds, and
    // never while a delivery is running.
    if (inFlight || Date.now() - lastPush < 10_000) {
      return;
    }
    lastPush = Date.now();
    for (const note of permitted) {
      try {
        const text = await recognizeNoteText(note);
        // No dedupe: a send into a dead connection would otherwise
        // mark the text sent and it would never go again.
        trace('museListener.noteText', {d: `${note} ${text.length}`});
        conn.send({type: 'museNoteText', note, text});
      } catch (e) {
        trace('museListener.noteTextFailed', {err: (e as Error).message});
      }
    }
  };
  const ready = () => {
    void asker.askAll(permitted, () => !inFlight).then(pushTexts);
  };
  const delivery = new MuseDelivery({
    send: m => {
      if (m.type === 'museWriteAck') {
        inFlight = false;
        ready();
      }
      trace('museListener.send', {d: m.type}); conn.send(m);
    },
    settings: () =>
      settings ?? {
        showProgress: false,
        lineTilt: true,
        thinkingAnimation: false,
        avoidOverwriting: false,
        busyNotice: true,
      },
    permittedNotes: () => permitted,
    askFinished: () => getAskState().finished,
  });
  conn.onMessage = m => {
    trace('museListener.msg', {d: m.type});
    asker.handle(m);
    if (m.type === 'settings') {
      settings = m.settings;
    } else if (m.type === 'museWrite') {
      inFlight = true;
      trace('museListener.write', {d: m.note});
      delivery.handleWrite(m);
    } else if (m.type === 'museWriteCancel') {
      delivery.handleCancel(m.id);
    } else if (m.type === 'line') {
      delivery.handleLine(m);
    } else if (m.type === 'done') {
      delivery.handleDone(m);
    } else if (m.type === 'error') {
      inFlight = false;
      delivery.handleError(m);
    }
  };
  const closed = new Promise<void>(resolve => {
    conn.onClose = reason => {
      delivery.stop();
      trace('museListener.closed', {d: reason});
      resolve();
    };
  });
  // The permitted list can change in the settings screen on another
  // connection; this session's welcome seeded it once. Reconnecting on
  // the poll would churn, so a changed list is picked up at the next
  // reconnect. Permission itself is re-checked by the bridge on every
  // delivery, so a stale list here cannot write into a revoked note:
  // the bridge refuses, and this delivery acks not_permitted.
  ready();
  const timer = setInterval(ready, READY_POLL_MS);
  const tick = setInterval(() => trace('museListener.tick', {}), 5_000);
  try {
    await Promise.race([closed, sleep(SESSION_MS)]);
  } finally {
    clearInterval(timer);
    clearInterval(tick);
    delivery.stop();
    conn.close();
  }
}
