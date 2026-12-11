import {olderSide, PLUGIN_VERSION} from '../version';
import React, {useCallback, useEffect, useState} from 'react';
import {ScrollView, Text, View} from 'react-native';
import {
  connectFirst,
  noBridgeMessage,
  type BridgeConnection,
} from '../bridgeClient';
import {loadBridges} from '../bridgeConfig';
import {t} from '../i18n';
import type {Settings} from '../protocol';
import {forgetThisNote} from '../forget';
import {
  grantNote,
  parsePermittedNotes,
  permittedNotesMessage,
  revokeNote,
} from '../musePermission';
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
  /** The note that is open now (its file path is the note id the bridge
   * uses); null when the settings were opened from the plugin list. */
  const [currentNote, setCurrentNote] = useState<string | null>(null);

  useEffect(() => {
    let c: BridgeConnection | null = null;
    (async () => {
      await ensurePermissions();
      try {
        c = await connectFirst((await loadBridges()).endpoints);
      } catch (e) {
        setStatus(noBridgeMessage(e));
        return;
      }
      c.onMessage = m => {
        if (m.type === 'settings') {
          setSettings(m.settings);
          setStatus(t('saved'));
        } else if (m.type === 'historyCleared') {
          setStatus(t('forgotten', {n: m.notes}));
        }
      };
      setConn(c);
      setDestination(c.provider);
      setBridgeVersion(c.bridgeVersion);
      setSettings(c.settings);
      setPermitted(parsePermittedNotes(c.musePermitted) ?? []);
      setStatus(t('connectedTo', {name: c.name}));
      // The toggle below is for the note that is open now; like
      // `forgetThisNote`, there is no note when the settings were opened
      // from the plugin list rather than from inside a note.
      noteContext()
        .then(ctx => setCurrentNote(ctx.filePath))
        .catch(() => setCurrentNote(null));
    })();
    return () => c?.close();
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

  /** The Muse permission toggle (ADR 0025, table 2, P1): grants or revokes
   * the note that is open now, and sends the whole permitted list to the
   * bridge, which saves it. MCP cannot change permission. */
  const toggleMusePermission = useCallback(
    (granted: boolean) => {
      if (!conn || !currentNote) {
        return;
      }
      const next = granted
        ? grantNote(permitted, currentNote)
        : revokeNote(permitted, currentNote);
      const msg = permittedNotesMessage(next);
      if (!msg) {
        return; // the list is not one the bridge would accept: leave it alone
      }
      setPermitted(next);
      conn.send(msg);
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
          <Switch
            label={t('musePermissionLabel')}
            help={t('musePermissionHelp')}
            value={!!currentNote && permitted.includes(currentNote)}
            disabled={!conn || !currentNote}
            onChange={() =>
              toggleMusePermission(
                !(!!currentNote && permitted.includes(currentNote)),
              )
            }
          />
          {!currentNote ? (
            <Text style={styles.help}>{t('musePermissionNoNote')}</Text>
          ) : null}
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
