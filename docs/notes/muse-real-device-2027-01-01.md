# Muse-initiated writing: first real-device day (2027-01-01)

Record of what was built, verified on the real device, and left open.
Base: `feat/muse-backward-compat` (a020314a). All changes below are
local only, not pushed, no PR. The Mac bridge and the Japan relay run
this code; the plugin package was delivered in chat per build.

## Verified on the real device

- MCP token issued in the Bridge App, registered as a Muse custom
  connector; `list_permitted_notes`, `append_note`, `get_write_status`
  work end to end through the Japan relay to the Mac bridge.
- First Muse-initiated handwritten write landed in a permitted note.
- Note-list permission toggles in settings work, including a
  Japanese-named note. Notes with spaces in the path are excluded by
  the note-id rule and silently do not appear.
- Writing into a closed note works through the file API
  (`PluginFileAPI.insertElements`) while another note is open.
- A resident listener started at plugin load connects with no screen
  open and, after the bridge fix below, delivers while idle.
- Pen-up (`event_pen_up`) debounced by 2 s also triggers collection.
  Decision: keep periodic polling plus pen-up; pen-up alone would
  require writing something to receive, and must not interrupt
  writing in progress.

## Findings and fixes made the same day

- The settings screen had no entry from inside a note, so the per-note
  permission toggle was unreachable. A settings button was added to
  the diagnostics screen. The user finds the settings screen deep.
- Sending `museReady` for two or more notes at once dropped the
  connection as soon as a `museWrite` arrived. Readiness is now
  synchronised one note at a time: the bridge answers `museReady`
  with `museWrite` or the new `museReadyResult` frame, and the plugin
  waits for that answer before asking about the next note. No timer
  in the normal path (5 s timeout only for an older bridge).
- Delivery has one owner at a time (`museGate`): resident listener,
  receive screen, and settings each used to hold a connection and ask
  independently, interleaving frames and dropping connections
  mid-delivery. First to acquire owns delivery; others only watch.
- A write whose reported progress already covers the whole text now
  counts as written even if the ack never arrives. Before this, one
  ack-lost write blocked its note's whole queue behind it.
- Relay answers the MCP initialization notification with 204 instead
  of 202; the connector helper accepts both. Relay fix still to do.
- Replacing the Mac bridge binary needs `codesign --force --sign -`
  or macOS kills it (SIGKILL), and the launchd service must actually
  restart; `service uninstall`/`install` alone left the old process
  running once.

## Changes in this work copy

Plugin: diagnostics settings button; note-list permission section;
sidebar receive screen (now NO_UI, pokes the listener); closed-note
delivery via file API; resident listener with polling and pen-up
debounce; synchronised readiness (`museReady.ts`); single-owner gate
(`museGate.ts`); trace lines for listener/gate/ready.
Bridge: `museReadyResult` frame and answer; session-fail logging;
progress-complete counts as written (on session end and at queue
head). Spec/docs not yet updated for any of this.

## Open items

1. Settings UI: the note list must move to its own pane/screen with a
   way back. Inline, the main settings screen grows by one row per
   note. (User, 2027-01-01.)
2. Tests and review of everything above, including new bridge frames
   and the gate/asker; fuller plugin and bridge suites. To be done
   with another AI in Zed as well.
3. Spec updates: `docs/spec/muse-write.md`, interfaces ledger, ADR
   0025 notes for note list, receive screen, closed-note delivery,
   resident listener, pen-up, `museReadyResult`, ack-lost rule.
4. Push this work on a `feat/` branch as bot-shiroan, only on the
   user's go-ahead naming the branch. No PR unless asked.
5. Relay: answer MCP initialization notification with 202; redeploy
   Japan relay; US relay and names service still on old image.
   Invalidate the Kagoya-issued private key supplied 2026-12-26.
6. Full-text `read_note`: still bridge history only
   (`full_text_available: false`). Probe whole-page recognition
   first, then bridge-to-plugin read round trip.
7. Space-named notes excluded by the note-id rule: relax the rule or
   surface excluded notes in the UI instead of hiding them.
8. Delivery while the user is writing in the target note, busy
   behaviour, placement near the topic: impressions still to collect.
9. Cancel-operation wiring and plugin note-deletion notification:
   still unwired.
10. Claude Code login on the Mac for lasso answers; new bridge + old
    plugin combination still unconfirmed.
11. Proposal values still enforced without final decision (text cap,
    attempts, queue retention, rate limit, bounds marked ❓).
12. ADR 0024/0025 remain Proposed.
