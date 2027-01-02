// The Muse note-permission list, one level below the main settings:
// the list grows with the number of notes, so it gets its own pane
// instead of lengthening the settings screen.
import React, {useCallback, useEffect, useRef, useState} from 'react';
import {ScrollView, Text, View} from 'react-native';
import {loadBridges} from '../bridgeConfig';
import {
  connectFirst,
  noBridgeMessage,
  type BridgeConnection,
} from '../bridgeClient';
import {t} from '../i18n';
import {parsePermittedNotes} from '../musePermission';
import {listNotes, noteLabel} from '../noteList';
import {ensurePermissions} from '../sdk';
import {show} from '../session';
import {Button, Section, Switch, styles} from './common';

export function MuseNotesScreen() {
  const [status, setStatus] = useState(t('connecting'));
  const [notes, setNotes] = useState<string[] | null>(null);
  const [permitted, setPermitted] = useState<string[]>([]);
  const [supported, setSupported] = useState(false);
  const connRef = useRef<BridgeConnection | null>(null);
  const permittedRef = useRef<string[]>([]);
  permittedRef.current = permitted;

  useEffect(() => {
    let c: BridgeConnection | null = null;
    listNotes()
      .then(setNotes)
      .catch(() => setNotes([]));
    (async () => {
      await ensurePermissions();
      try {
        c = await connectFirst((await loadBridges()).endpoints);
      } catch (e) {
        setStatus(noBridgeMessage(e));
        return;
      }
      connRef.current = c;
      setSupported(c.museSupported);
      setPermitted(parsePermittedNotes(c.musePermitted) ?? []);
      setStatus(t('connectedTo', {name: c.name}));
    })();
    return () => c?.close();
  }, []);

  const toggle = useCallback((note: string, granted: boolean) => {
    const c = connRef.current;
    if (!c || !c.museSupported) {
      return;
    }
    const next = granted
      ? [...new Set([...permittedRef.current, note])]
      : permittedRef.current.filter(n => n !== note);
    setPermitted(next);
    c.send({type: 'musePermissions', notes: next});
  }, []);

  return (
    <View style={styles.screen}>
      <ScrollView>
        <Section title={t('sectionMuse')}>
          <Text style={styles.help}>{t('musePermissionHelp')}</Text>
          <Text style={styles.help}>{status}</Text>
          {connRef.current && !supported ? (
            <Text style={styles.help}>{t('musePermissionUnsupported')}</Text>
          ) : notes === null ? (
            <Text style={styles.help}>{t('museNoteListLoading')}</Text>
          ) : notes.length === 0 ? (
            <Text style={styles.help}>{t('museNoteListEmpty')}</Text>
          ) : (
            notes.map(note => (
              <Switch
                key={note}
                label={noteLabel(note)}
                value={permitted.includes(note)}
                disabled={!supported}
                onChange={() => toggle(note, !permitted.includes(note))}
              />
            ))
          )}
          <View style={styles.row}>
            <Button label={t('back')} onPress={() => show('settings')} />
          </View>
        </Section>
      </ScrollView>
    </View>
  );
}
