# Out-of-tree app manifest fragments

`app_manifest.rs` generates the app menu sources (`services/gam/src/apps.rs`,
`services/status/src/app_autogen.rs`, `apps/i18n.json`) from a JSON manifest.

Historically that manifest was a single file, `apps/manifest.json`, which meant
any app living outside this repository could not contribute a menu entry. Apps
built this way also had to have their `apps.rs` constants written by hand, and
broke whenever an image was built without them.

This module now merges additional *fragments* on top of the in-tree manifest.

## Where fragments are found

Applied in this order, later entries taking precedence:

1. `apps/<app>/manifest.json` — for each app **listed in the current build**.
   This lets an app repo carry its own menu metadata.
2. `apps/fragments/*.json` — a drop-in directory, applied in sorted filename
   order. Useful for distributing a curated app set, or for overriding an
   app's own fragment without forking it.

Both are optional. If neither exists, behaviour is identical to before.

## Fragment format

Identical to `apps/manifest.json`: an object keyed by app name.

```json
{
  "edlin": {
    "context_name": "edlin",
    "menu_name": {
      "appmenu.edlin": {
        "en": "Edlin editor",
        "en-tts": "Edlin editor",
        "fr": "Éditeur Edlin *EN*",
        "ja": "Edlin エディタ *EN*",
        "zh": "Edlin 编辑器 *EN*"
      }
    }
  }
}
```

- The key (`"edlin"`) must match the name used in the build's app list —
  normally the crate directory name, **not** necessarily the package name.
  (The mail app is the example to watch: directory `mail`, package `mailapp`.)
- `menu_name` must contain exactly one entry (asserted at generation time).
- All five locales are emitted into `apps/i18n.json`. Use the `*EN*` suffix
  convention for strings that are not yet translated.
- `"submenu": N` (optional) additionally emits `APP_MENU_<i>_<NAME>` constants
  for a multi-context app.

## Conflict handling

Re-declaring an existing app name with **different** content is a hard error:

```
Conflicting app manifest entry `hello`:
  defined in /path/to/apps/manifest.json
  redefined in /path/to/apps/fragments/hello.json
```

Identical duplicates are accepted silently, so an app can both live in-tree and
ship its own fragment. The failure mode this avoids is the nasty one: a
last-writer-wins merge silently producing a wrong menu label that is then very
hard to diagnose on device.

## Reproducibility

Fragments in `apps/fragments/` are sorted by filename, and app menus are emitted
in sorted key order (`BTreeMap`), so the generated sources are byte-identical
for the same set of inputs regardless of filesystem ordering.

## Testing

`cargo test -p xtask app_manifest` covers merging, precedence, conflict
detection, ordering, and an end-to-end check that a fragment's app reaches the
generated sources.

Note that `generate_app_menus` writes to fixed relative paths, so tests that
exercise it must change the process working directory and are serialized behind
a mutex. Prefer `load_merged_manifest_in` / `discover_fragments_in`, which take
an explicit root and need no `chdir`.
