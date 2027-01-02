import {olderSide, PLUGIN_VERSION} from '../version';
import React, {useCallback, useEffect, useRef, useState} from 'react';
import {ScrollView, Text, View} from 'react-native';
import {
  connectFirst,
  noBridgeMessage,
  type BridgeConnection,
} from '../bridgeClient';
import {getAskState} from '../askController';
import {loadBridges} from '../bridgeConfig';
import {t} from '../i18n';
import type {Settings} from '../protocol';
import {forgetThisNote} from '../forget';
import {MuseDelivery} from '../museDelivery';
import {acquireMuseGate, releaseMuseGate} from '../museGate';
import {
  grantNote,
  parsePermittedNotes,
  permittedNotesMessage,
  revokeNote,
} from '../musePermission';
import {listNotes, noteLabel} from '../noteList';
import {closeView, ensurePermissions, noteContext} from '../sdk';
import {show} from '../session';
import {Button, Section, styles, Switch} from './common';
import {Slider} from './Slider';

type Toggle =
  'lineTilt' | 'thinkingAnimation' | 'busyNotice' | 'avoidOverwriting';

function describeAngle(deg: number | undefined): string {
  if (!deg) {
    return t('level');
  }
  return t(deg > 0 ? 'risesRight' : 'fallsRight', {deg: Math.abs(deg)});
}

/** Opened from the plugin's config button. Settings live on the bridge. */
export function SettingsScreen() {
  const [status, setStatus] = useState(t('connecting'));
  const [settings, setSettings] = useState<Settings | null>(null);
  const [conn, setConn] = useState<BridgeConnection | null>(null);
  const [destination, setDestination] = useState('');
  const [bridgeVersion, setBridgeVersion] = useState('');
  /** The notes Muse may read and write in (ADR 0025): seeded from the
   * welcome, changed only by the toggle below, and sent to the bridge on
   * every change. The plugin cannot persist this on the device, so the
   * bridge is the list's home. */
  const [permitted, setPermitted] = useState<string[]>([]);
  /** Whether the connected bridge offers Muse-initiated writes at all,
   * as its welcome said. An older bridge does not say so, and would drop
   * the connection on the `musePermissions` frame the toggle sends, so
   * the toggle stays disabled (with a notice) until a bridge that
   * supports Muse writes is connected. */
  const [museSupported, setMuseSupported] = useState(false);
  /** The note that is open now (its file path is the note id the bridge
   * uses); null when the settings were opened from the plugin list. */
  const [currentNote, setCurrentNote] = useState<string | null>(null);
  /** Every note on the device, for the permission list below; null while
   * the list is still being read. Permission is picked from this list, so
   * the settings do not have to be opened from inside a note. */
  const [notes, setNotes] = useState<string[] | null>(null);
  useEffect(() => {
    let live = true;
    listNotes()
      .then(found => {
        if (live) {
          setNotes(found);
        }
      })
      .catch(() => {
        if (live) {
          setNotes([]);
        }
      });
    return () => {
      live = false;
    };
  }, []);
  /** What the delivery callbacks read: the state above, as it is now (the
   * connection's handlers are set once, when it is made). */
  const permittedRef = useRef<string[]>([]);
  const currentNoteRef = useRef<string | null>(null);
  const settingsRef = useRef<Settings | null>(null);
  useEffect(() => {
    permittedRef.current = permitted;
  }, [permitted]);
  useEffect(() => {
    currentNoteRef.current = currentNote;
  }, [currentNote]);
  useEffect(() => {
    settingsRef.current = settings;
  }, [settings]);

  useEffect(() => {
    let c: BridgeConnection | null = null;
    let delivery: MuseDelivery | null = null;
    // Delivery has one owner at a time (museGate.ts); when the resident
    // listener owns it, settings only change permissions.
    const ownsDelivery = acquireMuseGate('settings');
    (async () => {
      await ensurePermissions();
      try {
        c = await connectFirst((await loadBridges()).endpoints);
      } catch (e) {
        setStatus(noBridgeMessage(e));
        return;
      }
      // A Muse-initiated write is delivered on this connection
      // (muse-write.md W5): there is no resident connection in the plugin,
      // so a delivery only runs while the settings are open. The settings
      // frames above keep working as before.
      delivery = ownsDelivery ? new MuseDelivery({
        send: m => c?.send(m),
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
      }) : null;
      c.onMessage = m => {
        if (m.type === 'settings') {
          setSettings(m.settings);
          setStatus(t('saved'));
        } else if (m.type === 'historyCleared') {
          setStatus(t('forgotten', {n: m.notes}));
        } else if (m.type === 'museWrite') {
          delivery?.handleWrite(m);
        } else if (m.type === 'museWriteCancel') {
          delivery?.handleCancel(m.id);
        } else if (m.type === 'line') {
          delivery?.handleLine(m);
        } else if (m.type === 'done') {
          delivery?.handleDone(m);
        } else if (m.type === 'error') {
          delivery?.handleError(m);
        }
      };
      c.onClose = () => delivery?.stop();
      setConn(c);
      setMuseSupported(c.museSupported);
      setDestination(c.provider);
      setBridgeVersion(c.bridgeVersion);
      setSettings(c.settings);
      // Seeded here (not read back from the ref, which the effect below
      // updates only after a render): the note check below runs before that.
      const seeded = parsePermittedNotes(c.musePermitted) ?? [];
      setPermitted(seeded);
      setStatus(t('connectedTo', {name: c.name}));
      // The toggle below is for the note that is open now; like
      // `forgetThisNote`, there is no note when the settings were opened
      // from the plugin list rather than from inside a note.
      noteContext()
        .then(ctx => {
          setCurrentNote(ctx.filePath);
          // The note is open and permitted: tell the bridge this
          // connection can take a delivery for it (W5). Never to a
          // bridge without Muse support: it does not know the frame
          // and would close the connection.
          if (ownsDelivery && c?.museSupported && seeded.includes(ctx.filePath)) {
            c.send({type: 'museReady', note: ctx.filePath});
          }
        })
        .catch(() => setCurrentNote(null));
    })();
    return () => {
      delivery?.stop();
      c?.close();
      if (ownsDelivery) {
        releaseMuseGate('settings');
      }
    };
  }, []);

  const change = useCallback(
    (patch: Partial<Settings>) => {
      if (conn && settings) {
        conn.send({type: 'setSettings', settings: {...settings, ...patch}});
      }
    },
    [conn, settings],
  );
  const toggle = useCallback(
    (key: Toggle) => {
      if (settings) {
        change({[key]: !settings[key]});
      }
    },
    [change, settings],
  );

  /** A Muse permission toggle (ADR 0025, table 2, P1): grants or revokes
   * one note from the list below, and sends the whole permitted list to
   * the bridge, which saves it. MCP cannot change permission. */
  const toggleMusePermission = useCallback(
    (note: string, granted: boolean) => {
      if (!conn || !conn.museSupported) {
        return; // an older bridge would drop the connection on this frame
      }
      const next = granted
        ? grantNote(permitted, note)
        : revokeNote(permitted, note);
      const msg = permittedNotesMessage(next);
      if (!msg) {
        return; // the list is not one the bridge would accept: leave it alone
      }
      setPermitted(next);
      conn.send(msg);
      if (granted && note === currentNote) {
        // The open note just became permitted: tell the bridge this
        // connection can take a delivery for it (W5), so a queued write
        // need not wait for the next connection.
        conn.send({type: 'museReady', note});
      }
    },
    [conn, currentNote, permitted],
  );

  const older = olderSide(PLUGIN_VERSION, bridgeVersion);
  const versionNote = older
    ? t(older === 'plugin' ? 'versionPluginOlder' : 'versionBridgeOlder')
    : '';

  const on = (key: Toggle) => () => toggle(key);
  return (
    <View style={styles.screen}>
      <View style={styles.titleRow}>
        <Text style={styles.title}>{t('settingsTitle')}</Text>
        {/* Close stays at the top: the page is longer than the screen. */}
        <Button label={t('close')} onPress={() => void closeView()} />
      </View>
      <ScrollView style={styles.fill}>
        <Section title={t('sectionConnection')}>
          <Text style={styles.statusLine}>{status}</Text>
          {versionNote ? <Text style={styles.text}>{versionNote}</Text> : null}
          {destination ? (
            <Text style={styles.help}>
              {t('destination', {name: destination})}
            </Text>
          ) : null}
          {bridgeVersion ? (
            <Text style={styles.help}>
              {t('versionLine', {
                plugin: PLUGIN_VERSION,
                bridge: bridgeVersion,
              })}
            </Text>
          ) : null}
          <View style={styles.row}>
            <Button label={t('pairButton')} onPress={() => show('pair')} />
          </View>
        </Section>

        <Section title={t('sectionWriting')}>
          <Switch
            label={t('lineTilt')}
            help={t('lineTiltHelp', {
              angle: describeAngle(settings?.tiltDegrees),
            })}
            value={!!settings?.lineTilt}
            disabled={!settings}
            onChange={on('lineTilt')}
          />
          <Slider
            label={t('fullWidthSpacing')}
            value={settings?.fullWidthSpacing ?? 100}
            min={100}
            max={140}
            step={5}
            disabled={!settings}
            onCommit={v => change({fullWidthSpacing: v})}
          />
          <Slider
            label={t('halfWidthSpacing')}
            value={settings?.halfWidthSpacing ?? 110}
            min={100}
            max={160}
            step={5}
            disabled={!settings}
            onCommit={v => change({halfWidthSpacing: v})}
          />
          <Text style={styles.help}>{t('spacingHelp')}</Text>
        </Section>

        <Section title={t('sectionBehavior')}>
          <Switch
            label={t('thinkingAnimation')}
            help={t('thinkingAnimationHelp')}
            value={!!settings?.thinkingAnimation}
            disabled={!settings}
            onChange={on('thinkingAnimation')}
          />
          <Switch
            label={t('avoidOverwritingLabel')}
            help={t('avoidOverwritingHelp')}
            value={!!settings?.avoidOverwriting}
            disabled={!settings}
            onChange={on('avoidOverwriting')}
          />
          <Switch
            label={t('busyNoticeLabel')}
            help={t('busyNoticeHelp')}
            value={!!settings?.busyNotice}
            disabled={!settings}
            onChange={on('busyNotice')}
          />
        </Section>

        <Section title={t('sectionMuse')}>
          <Text style={styles.help}>{t('musePermissionHelp')}</Text>
          <View style={styles.row}>
            <Button
              label={t('museNoteListButton')}
              onPress={() => show('museNotes')}
            />
          </View>
        </Section>

        <Section title={t('sectionData')}>
          <View style={styles.row}>
            <Button
              disabled={!conn}
              label={t('forgetThisNote')}
              onPress={() => {
                if (conn) {
                  void forgetThisNote(conn).then(r => {
                    if (r === 'noNote') {
                      setStatus(t('noNoteOpen'));
                    }
                  });
                }
              }}
            />
          </View>
          <Text style={styles.help}>{t('forgetThisNoteHelp')}</Text>
          <View style={styles.row}>
            <Button
              disabled={!conn}
              label={t('forgetHistory')}
              onPress={() => conn?.send({type: 'clearHistory'})}
            />
          </View>
          <Text style={styles.help}>{t('forgetHistoryHelp')}</Text>
        </Section>

        <Section title={t('sectionSupport')}>
          <View style={styles.row}>
            <Button
              label={t('diagButton')}
              onPress={() => show('diagnostics')}
            />
          </View>
        </Section>
      </ScrollView>
    </View>
  );
}
