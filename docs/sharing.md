# Sharing edits and presets

A photo's edits, or presets, leave the device as a small piece of JSON (the **share payload**) and come back on another
one, through a link (`https://lightbites.app/s/<token>`, the server side is `apps/lightbites-web/docs/sharing.md`) or a
QR card that holds the same link. This page is the core's part: the payload and what it may hold. The engine never
sends or fetches anything; a frontend does that, so nothing leaves the device until a person taps Create link.

## The payload (`crate::share`)

A `.lcpreset` file (`lightcraft.preset`, version 1) with one extra top-level object, so an app that knows nothing of
sharing still imports it as a preset:

```json
{"format": "lightcraft.preset", "version": 1,
 "share": {"kind": "edit", "author": "Mia"},
 "presets": [{"id": "shared.warm-dusk.1", "name": "Warm dusk", "group": "Shared", "settings": {"light": {"exposure": 0.8}}}]}
```

- `kind` is `edit` (one photo's develop settings, exactly one preset) or `preset` (one to 20 presets or looks).
- At most **64 KB**; names 80 characters, `author` 60 (optional: the app leaves it out unless the person turns it on).
- `settings` is a *partial* develop object, as a preset's is: only the leaves it names are applied.
- **Never in it:** the crop and orientation, local masks, Remove spots, red eye, the depth map, Lens Blur, Geometry
  (Upright guides and the solved transform), an Instant frame's caption and sketch, a file name, a place, a photo or
  any metadata. The white balance can be ticked but is not by default (it is of one shot). Both ends drop those keys:
  `encode_*` before the text is made, `decode` again when one arrives, and the server refuses a payload that names them.

## Hostile input

`share::decode` is the one door in. It bounds the size, the preset count, every text and the nesting; refuses a
document that is not a share, or is of a newer version, with a sentence a person can read; keeps only the shareable
groups (`dropped` lists the keys it left out); and brings every number into its control's range by merging the settings
over the defaults (`DevelopSettings::merged`) and reading back only the leaves the share named. The sender's preset ids
are never kept. Tests: `cargo test -p lightcraft-engine --lib share::`.

## Commands

| id | |
|---|---|
| `share.groups` | the groups an edit can share: `[{id, label, defaultOn, inUse}]` (`inUse`: the open photo has edited it) |
| `share.encode` | `{kind: "edit", name, groups?, author?}` or `{kind: "preset", presetIds, author?}` → `{payload, bytes, kind, name, groups}` |
| `share.review` | `{payload}` → what it would bring, cleaned: `{kind, author, bytes, groups, dropped, presets: [{id, name, group, settings}]}`; changes nothing |
| `share.save` | `{payload, only?, group?}` → `{ids, skipped}`: adds the share's presets to the user's presets (they sync like any) |

To **apply** a share to the open photo a frontend calls `develop.merge {settings: <a reviewed preset's settings>,
label}`: one undo step, the same path a preset's values take.

Not done: a share that names a LightBites + look the receiver lacks applies without that look (the profile id is kept; the
review shows it); no preview picture is made here.
