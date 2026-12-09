# Film rolls

A film roll is a synced document of the library, like trips: a roll loaded in a film camera, the frames logged while
shooting it, how it was developed, and the scans that came back. A frontend draws it from the `roll.*` commands; nothing
here is image math.

## What a roll holds

`rolls.json` beside `trips.json` (one item per roll, merged item by item by the sync server and stored one record per
roll in the cloud folder, as trips are): `id` (`r` and 16 hex digits), `name`, `stock` (free text, such as the film's
name; written to scans as their film stock, never used to name a look), `iso` (box speed), `shotAt` (the speed it was exposed
at: pushed or pulled when it differs), `format` (`35mm`, `half`, `120`, `sheet` or free text), `camera`, `lenses`,
`frames` (1 to 250), `status` (`loaded`, `finished`, `developing`, `developed`, `scanned`; a status a build doesn't know
reads as loaded), `<status>Ms` stamps, `dev` (free texts and numbers: `developer`, `dilution`, `minutes`, `tempC`,
`lab`, `notes`, `recipe`), `note`, `albums` (one album reference, `a:<id>` or `u:<uid>`, like a trip's) and `framesLog`.

A frame: `n` (1 up), `tMs`, `tz` (minutes east of UTC), and what was noted: `aperture`, `shutter` (seconds), `iso`, `ev`,
`lens`, `focal`, `note`, `lat`/`lon` (together). Frames live inside their roll: two devices logging the same roll at the
same moment is rare, and the newer list wins.

Every number is checked when rolls come from elsewhere (sync, a cloud record), item by item: a roll with a bad field is
left out (and logged), never half read; one saved by a newer format is kept as it is and listed as `unreadable`.

## Commands

| Command | Does |
|---|---|
| `roll.create {stock?, iso?, shotAt?, format?, camera?, lenses?, frames?, name?, note?}` | loads a new roll (status `loaded`, `loadedMs` now); its name defaults to the stock |
| `roll.update {roll, ...}` | changes fields; `status` stamps `<status>Ms` (a step it skips takes the same moment) and clears later stamps; `dev: null` clears |
| `roll.delete {roll}` | removes the roll (its album and scans stay) |
| `roll.list {}` | every roll, latest loaded first, without frames |
| `roll.get {roll}` | a roll with `framesLog` and `photos` (its album's, in order) |
| `roll.frame.add {roll, carry?, time?, tz?, ...}` | logs the next frame now; `carry` copies aperture, shutter, iso, lens and focal from the last frame where not given |
| `roll.frame.update {roll, frame, ...}` / `roll.frame.delete {roll, frame}` | corrects or removes a frame (numbers are kept) |
| `roll.addPhotos {roll, ids}` | scans join the roll's album (made the first time in a top-level folder "Film rolls"); the roll moves to `scanned` (an undo step) |
| `roll.match {roll, offset?}` | which scan takes which frame: the *i*-th scan (album order) takes the *(i + offset)*-th frame logged; answers `{offset, rows: [{photo, frame (its number, or null)}], unmatchedFrames: [frame numbers no scan takes]}` |
| `roll.apply {roll, offset?}` | writes the frames into the scans' metadata in one undo step: capture time (in the frame's zone), camera, lens, focal length, aperture, shutter, ISO (the frame's, else the speed shot at), place, the stock as the film stock (`photo.setMeta`'s `filmStock`), the note as the caption when it has none |

`photo.setMeta` takes `camera`, `lens`, `focal`, `aperture`, `shutter` (seconds) and `iso` too (null clears): a new
camera replaces the file's camera details. Exports write them as Exif, and a scan's XMP sidecar carries them when it
has a film stock (a digital photo's camera is its file's own and stays out of its sidecar); import reads them back.

Tests: `crates/engine/src/tests_rolls.rs` and the checks in `crates/engine/src/rolls.rs`.
