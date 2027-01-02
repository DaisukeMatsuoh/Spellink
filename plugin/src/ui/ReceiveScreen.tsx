import React, {useEffect, useRef, useState} from 'react';
import {trace} from '../trace';
import {Text, View} from 'react-native';
import {getAskState} from '../askController';
import {loadBridges} from '../bridgeConfig';
import {
  connectFirst,
  noBridgeMessage,
  type BridgeConnection,
} from '../bridgeClient';
import {t} from '../i18n';
import {MuseDelivery} from '../museDelivery';
import {MuseReadyAsker} from '../museReady';
import {acquireMuseGate, releaseMuseGate} from '../museGate';
import {parsePermittedNotes} from '../musePermission';
import {noteLabel} from '../noteList';
import type {Settings} from '../protocol';
import {closeView, ensurePermissions, noteContext} from '../sdk';
import {Button, styles} from './common';

/** How often the receive screen re-asks the bridge for a queued write
 * while it stays open, so a write queued after the screen opened is
 * still picked up without reopening it. */
const READY_POLL_MS = 10_000;

/**
 * The Muse receive screen: opened from the sidebar inside a note, it
 * connects to the bridge and takes any queued Muse writes for that
 * note, like checking a mailbox. Writes wait in the bridge queue until
 * this screen (or the settings) is opened; the plugin has no resident
 * connection, so nothing arrives while no plugin screen is open.
 */
export function ReceiveScreen() {
  const [status, setStatus] = useState(t('connecting'));
  const [note, setNote] = useState<string | null>(null);
  const [written, setWritten] = useState(0);
  const settingsRef = useRef<Settings | null>(null);
  const permittedRef = useRef<string[]>([]);

  useEffect(() => {
    let c: BridgeConnection | null = null;
    let delivery: MuseDelivery | null = null;
    let timer: ReturnType<typeof setInterval> | null = null;
    let inFlight = false;
    let openNote: string | null = null;
    let asker: MuseReadyAsker | null = null;
    const ready = () => {
      // Every permitted note, not only the open one: a write into a
      // closed note is attempted through the file API. One at a time,
      // synchronised by the bridge's answer (museReady.ts).
      if (c?.museSupported && !inFlight) {
        void asker?.askAll(permittedRef.current, () => !inFlight);
      }
    };
    if (!acquireMuseGate('receive')) {
      // The resident listener already owns delivery; this screen only
      // watches. Writes land without this screen doing anything.
      setStatus(t('museReceiveWaiting'));
      return;
    }
    (async () => {
      await ensurePermissions();
      try {
        c = await connectFirst((await loadBridges()).endpoints);
      } catch (e) {
        setStatus(noBridgeMessage(e));
        return;
      }
      settingsRef.current = c.settings;
      const seeded = parsePermittedNotes(c.musePermitted) ?? [];
      permittedRef.current = seeded;
      delivery = new MuseDelivery({
        send: m => {
          if (m.type === 'museWriteAck') {
            inFlight = false;
            if (m.ok) {
              setWritten(n => n + 1);
              setStatus(t('museReceiveWritten'));
            }
            // One delivery at a time: ask for the next queued write.
            ready();
          }
          c?.send(m);
        },
        settings: () =>
          settingsRef.current ?? {
            showProgress: false,
            lineTilt: true,
            thinkingAnimation: false,
            avoidOverwriting: false,
            busyNotice: true,
          },
        permittedNotes: () => permittedRef.current,
        askFinished: () => getAskState().finished,
      });
      asker = new MuseReadyAsker(m => c?.send(m));
      c.onMessage = m => {
        asker?.handle(m);
        if (m.type === 'museWrite') {
          inFlight = true;
          setStatus(t('museReceiveWriting'));
          delivery?.handleWrite(m);
        } else if (m.type === 'museWriteCancel') {
          delivery?.handleCancel(m.id);
        } else if (m.type === 'line') {
          delivery?.handleLine(m);
        } else if (m.type === 'done') {
          delivery?.handleDone(m);
        } else if (m.type === 'error') {
          inFlight = false;
          delivery?.handleError(m);
        }
      };
      c.onClose = reason => { trace('receive.closed', {d: reason}); delivery?.stop(); };
      if (!c.museSupported) {
        setStatus(t('musePermissionUnsupported'));
        return;
      }
      try {
        const ctx = await noteContext();
        openNote = ctx.filePath;
        setNote(ctx.filePath);
      } catch {
        setStatus(t('museReceiveNoNote'));
        return;
      }
      if (seeded.length === 0) {
        setStatus(t('museReceiveNotPermitted'));
        return;
      }
      setStatus(t('museReceiveWaiting'));
      ready();
      timer = setInterval(ready, READY_POLL_MS);
    })();
    return () => {
      if (timer) {
        clearInterval(timer);
      }
      delivery?.stop();
      c?.close();
      releaseMuseGate('receive');
    };
  }, []);

  return (
    <View style={styles.screen}>
      <View style={styles.titleRow}>
        <Text style={styles.title}>{t('museReceiveTitle')}</Text>
        <Button label={t('close')} onPress={() => void closeView()} />
      </View>
      {note ? <Text style={styles.text}>{noteLabel(note)}</Text> : null}
      <Text style={styles.text}>{status}</Text>
      {written > 0 ? (
        <Text style={styles.help}>{t('museReceiveCount', {n: written})}</Text>
      ) : null}
      <Text style={styles.help}>{t('museReceiveHelp')}</Text>
    </View>
  );
}
