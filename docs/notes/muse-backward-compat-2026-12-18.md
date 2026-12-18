# Muse backward compatibility (2026-12-18)

## Problem

The plugin did not check whether the bridge offers Muse-initiated
writes. Against an older bridge, the settings screen's permission
toggle looked usable; turning it on sent a `musePermissions` frame the
older bridge does not know, so the older bridge answered
`bad_request` and closed the connection, while the screen could still
show the toggle as on. The permission was never saved.

`musePermitted` alone cannot distinguish the two cases: a current
bridge omits it when nothing is permitted yet, exactly like an older
bridge that never sends it.

## Fix

- The bridge always sends `museSupported` in the welcome: `true` when
  the Muse write service is wired up (the shipped bridge always wires
  it), `false` when it is not. `musePermitted` keeps its
  omit-when-empty rule.
- The plugin treats only an explicit `true` as support. Without it,
  the settings screen disables the permission toggle, shows a notice
  (en/ja/es/fr), and sends neither `musePermissions` nor `museReady`.
- With a current bridge, the toggle works even when the permitted
  list is empty.
- An older plugin reads only the welcome fields it knows, so the extra
  fields are ignored there; it has no toggle, so Muse writes stay
  queued and lasso questions keep working.

Spec: `docs/spec/muse-write.md` (backward-compatibility section),
ledger I42 in `docs/spec/interfaces.md`.

## Tests

- Bridge: `protocol` welcome shape (signal always present, list
  omitted when empty), `muse_plugin_sync` welcome cases (supported
  with a permitted note, supported with nothing permitted, no service
  signals false), contract golden updated for the new welcome shape.
- Plugin: `musePermission` capability parsing and toggle-enable
  matrix, `contract` golden welcome carries the boolean signal.

## Real-device checks

1. Older bridge + new plugin: lasso question still answers; settings
   open connected with the toggle disabled and the notice shown;
   nothing disconnects.
2. New bridge + older plugin: lasso question still answers; Muse
   writes stay queued (no toggle on the older plugin).
3. New bridge + new plugin: with nothing permitted yet, the toggle
   works; granting, delivery, and revoking work as before.
