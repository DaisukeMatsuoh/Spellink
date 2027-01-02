import React, {useCallback, useRef, useState} from 'react';
import {ScrollView, Text, View} from 'react-native';
import * as diag from '../diagnostics';
import {t} from '../i18n';
import {closeView} from '../sdk';
import * as probe from '../pairingProbe';
import * as net from '../netProbe';
import * as input from '../inputProbe';
import * as speed from '../speedProbe';
import {QrView} from './QrView';
import {Button, styles} from './common';

/**
 * Developer tools for verifying device behaviour (experiments about the SDK and the device). Not for
 * users: it is reached from the diagnostics screen by tapping its title five times. Results can be
 * sent to the bridge's log.
 */
/** The log outlives the screen: closing the plugin view to write on the note must not lose it. */
const history: {lines: string[]} = {lines: []};

export function DeveloperScreen({onBack}: {onBack: () => void}) {
  const [lines, setLines] = useState<string[]>(history.lines);
  const [busy, setBusy] = useState(false);
  const [qr, setQr] = useState<{text: string; size: number} | null>(null);
  const all = useRef<string[]>(history.lines);
  const log = useCallback((line: string) => {
    history.lines = [...history.lines, line];
    all.current = history.lines;
    setLines(history.lines);
  }, []);
  /**
   * Runs one experiment. `hint` says what to do; `send` sends the whole log to the bridge when it
   * ends (the screen may have been closed meanwhile, so the log is also kept for the next time).
   */
  const run =
    (
      label: string,
      f: (log: diag.Log) => Promise<void>,
      hint?: string,
      send = false,
    ) =>
    async () => {
      setBusy(true);
      log(`--- ${label}`);
      if (hint) {
        log(`やること: ${hint}`);
      }
      try {
        await f(log);
      } catch (e) {
        log(`ERROR ${(e as Error).message}`);
      }
      if (send) {
        await diag.sendReport(history.lines, log);
      }
      setBusy(false);
    };

  return (
    <View style={styles.screen}>
      <Text style={styles.title}>Spellink developer tools</Text>
      <View style={styles.row}>
        <Button
          disabled={busy}
          label="1. Environment"
          onPress={run('environment', diag.environment)}
        />
        <Button
          disabled={busy}
          label="2. Permissions"
          onPress={run('permissions', diag.requestPermissions)}
        />
        <Button
          disabled={busy}
          label="3. Network"
          onPress={run('network', diag.network)}
        />
        <Button
          disabled={busy}
          label="4. Strokes ×10"
          onPress={run('strokes 10', l => diag.strokeBenchmark(10, l))}
        />
        <Button
          disabled={busy}
          label="5. Strokes ×200"
          onPress={run('strokes 200', l => diag.strokeBenchmark(200, l))}
        />
        <Button
          disabled={busy}
          label="6. Text box"
          onPress={run('textbox', diag.textBoxTest)}
        />
        <Button
          disabled={busy}
          label="7. Ask (no lasso)"
          onPress={run('ask', diag.askWithoutLasso)}
        />
        <Button
          disabled={busy}
          label="8. New page"
          onPress={run('new page', diag.newPageTest)}
        />
        <Button
          disabled={busy}
          label="9. Marker (userData)"
          onPress={run('marker', diag.markerTest)}
        />
        <Button
          disabled={busy}
          label="10. Cache number"
          onPress={run('cache number', diag.cacheNumberTest)}
        />
        <Button
          disabled={busy}
          label="11. Seed in package"
          onPress={run('seed', probe.probeSeed)}
        />
        <Button
          disabled={busy}
          label="12. SDK names"
          onPress={run('sdk names', probe.probeApis)}
        />
        <Button
          disabled={busy}
          label="12b. Network channels"
          onPress={run('channels', net.probeChannels)}
        />
        <Button
          disabled={busy}
          label="13. Files (file://)"
          onPress={run('files', probe.probeFiles)}
        />
        <Button
          disabled={busy}
          label="15. Name store"
          onPress={run('name store', probe.probeNameStore)}
        />
        <Button
          disabled={busy}
          label="16. Read existing"
          onPress={run('read existing', probe.probeReadExisting)}
        />
        <Button
          disabled={busy}
          label="17. Pen-up events (30 s)"
          onPress={run(
            'pen-up',
            input.penUpProbe,
            '押したあと「閉じる」でノートに戻り、30 秒のあいだにペンで数本書く。そのあと開発者画面を開き直すと、結果が出ている（ブリッジにも送られる）',
            true,
          )}
        />
        <Button
          disabled={busy}
          label="20. Template and layers"
          onPress={run(
            'template',
            input.templateProbe,
            'ノートを開いたまま押すだけ（読み取りのみ）',
            true,
          )}
        />
        <Button
          disabled={busy}
          label="22a. Eraser × layers: place"
          onPress={run(
            'eraser place',
            input.eraserPlace,
            'ノートを開いて押す。「閉じる」で戻ると、横線が 2 本ある。消しゴムで両方消し、もう一度開発者画面を開いて 22b を押す',
            true,
          )}
        />
        <Button
          disabled={busy}
          label="22b. Eraser × layers: check"
          onPress={run(
            'eraser check',
            input.eraserCheck,
            '消しゴムで消したあとに押す。残った線と、レイヤーの状態を出し、試験用の線とレイヤーを片づける',
            true,
          )}
        />
        <Button
          disabled={busy}
          label="23. Note capabilities"
          onPress={run(
            'note capabilities',
            input.noteCapabilityProbe,
            '字が書いてあるページで、押すだけ（読み取りのみ。何も書かない）。標準のノートと、文字認識ノートの両方で押して、結果を比べる',
            true,
          )}
        />
        <Button
          disabled={busy}
          label="24. Layer API"
          onPress={run(
            'layer api',
            input.layerApiProbe,
            '標準のノートで、押すだけ（数秒かかる）。試験用のレイヤー（SpellinkL…）を最大 12 枚まで作り、名前・表示・現在のレイヤー・順序を変えて、最後に全部消して元に戻す。終わるまで画面を触らない',
            true,
          )}
        />
        <Button
          disabled={busy}
          label="25. Speed: read / send / recognise"
          onPress={run(
            'lasso speed',
            speed.lassoSpeedProbe,
            '先にラッソで、質問を囲んでおく（囲んでいなければ、いまのページの線で測る）。押すだけ（数秒）。ストロークの読み取り・ブリッジへの送信・端末の文字認識の時間を、1 回ずつ出す。ノートは変えない',
            true,
          )}
        />
        <Button
          disabled={busy}
          label="26. Speed: write batches"
          onPress={run(
            'write speed',
            speed.writeSpeedProbe,
            '標準のノートで、押すだけ（30 秒ほど）。試験用の線を 120 本ずつ、15・30・60・120 本ごとにまとめて書き、時間を比べて、最後に全部消す。終わるまで画面を触らない',
            true,
          )}
        />
        <Button
          disabled={busy}
          label={qr ? '14. QR: hide' : '14. QR: show'}
          onPress={() => {
            if (qr) {
              return setQr(null);
            }
            const t0 = Date.now();
            setQr({
              text: 'spellink://pair?v=1&n=0123456789abcdef&h=192.168.2.180:8766',
              size: 640,
            });
            requestAnimationFrame(() =>
              log(`qr: first frame after ${Date.now() - t0}ms`),
            );
          }}
        />
        <Button
          disabled={busy}
          label="Reload file"
          onPress={run('reload', diag.reloadFile)}
        />
        <Button
          disabled={busy}
          label="Send log to bridge"
          onPress={run('report', l => diag.sendReport(all.current, l))}
        />
        <Button label={t('back')} onPress={onBack} />
        <Button label={t('close')} onPress={() => void closeView()} />
      </View>
      {qr ? <QrView text={qr.text} size={qr.size} /> : null}
      <ScrollView style={styles.fill}>
        {lines.map((l, i) => (
          <Text key={i} style={styles.small}>
            {l}
          </Text>
        ))}
      </ScrollView>
    </View>
  );
}
