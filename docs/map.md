# Map and places

LightCraft reads the GPS position of your photos, shows them on a **Map**, and understands **place names** in
the search field: type `madrid` and you get the photos taken in Madrid. Everything about *where* a photo is
runs on your computer; only the map's background pictures come from the internet, and that can be switched off.

The Map view's pins and geotagging, the location filter, saved locations, the track logs drawn on the map and the tile
sources are upstream LightCraft's, merged on 2026-12-22. The place search in the search field, the built-in world map,
estimated routes, recorded tracks, trips and `map.path` are this fork's. A *track log* is a GPX file shown for the
session; a *recorded track* is kept in the library and synced.

## Where positions come from

GPS is read at import, from the file (Exif GPS in JPEG, PNG, WebP, TIFF, DNG and raw files, Canon CR3, HEIC and
AVIF) and from XMP sidecars; stored in the catalog like any other metadata. Photos without GPS get one from a GPX
track log (Photo ▸ Auto-Tag from Tracklog…), from the recorded tracks the library keeps (`photo.autoTagTracks`,
[below](#auto-tag-from-the-recorded-tracks)), by dropping them on the map ([Geotagging](#geotagging)) or by typing a
position in the Info panel. `photo.setMeta gps` and `photo.setGps` write it.
An existing library needs no re-import: photos that had a position already have it.

## The Map view

Window ▸ Map ▸ Map View (⌘⌥3 / Ctrl+Alt+3), the pin button in the bottom bar, or a click on the Info panel's map. On
a phone: "…" ▸ Map.

The map shows the photos of the current list (the same source, filter and sort as the grid) that have a
valid GPS position as pins. A position that is out of range or not a number counts as no position.

- **Pins and clusters.** Pins closer than about 60 points merge into a cluster with their count. The
  groups are cells anchored to the world, not the screen, and each zoom's cells nest in the one above, so
  panning never regroups the pins and zooming in only splits clusters. Positions are projected once per
  change of the photo list; clustering then costs one hash lookup per photo in view (see Performance).
- **Pictures and the grid.** A marker pictures what it holds: up to four of its photos, the best-rated first, spread
  through the group, with a count. Its photos can be shown in the grid, and only those; the "Only N photos" chip above
  the grid takes that off.
- **Follows the search.** Type `photos in portugal` in the search field, then open the Map. The search chip says how the
  text was understood: `Search: “photos in madrid in june” → Madrid, Spain · June`.
- **Selection.** Selected photos' pins are yellow. A cluster holding selected photos is yellow and carries a
  small blue bubble with how many of its photos are selected. A click on a pin selects its photo; a click on
  a cluster selects all its photos, the first one active. The filmstrip shows them selected and scrolls to
  the active one. ⌘-click (Ctrl-click) adds them to the selection instead. Hovering a photo in the filmstrip makes its pin (or the
  cluster holding it) pulse.
- **Opening.** A double-click on a pin opens its photo in Detail; on a cluster it zooms in two levels.
  Hovering a pin shows its photo's thumbnail. A cluster's card says which of its photos it shows ("2 of 7") and
  has previous / next buttons: the card stays open while the pointer moves onto it, and takes the pointer (a click
  or the wheel on it isn't the map's, and a pin under it isn't hovered). It opens below its pin when there is no
  room above it, clear of the filter bar. By keyboard, a focused pin shows its card and Shift+← / Shift+→ step it
  (see the keys below; the card's buttons are for the pointer and are not Tab stops); `map.hoverCard` does the
  same without a pointer. A screen reader hears the card's photo count when it opens and when it steps.
- **Moving around.** Drag the map to pan, scroll to zoom around the pointer, double-click the empty map to
  zoom in. Alt-drag (Option-drag) draws a box: let go, and the map zooms to show it. The bottom toolbar has the Map Style list, Tracklog, Fit to Photos, − / the zoom slider / +, Hide Pins
  and Lock Markers. The chevron next to its first button (which folds the navigator panel) lists them with check boxes: untick one to hide it (saved in `ui.json`;
  `map.toolbar {item, on?}`); its command and keys still work. The first time the map is shown in a session it fits the photos with a position; after that it
  stays where you left it.
- **Photos without a position.** "N photos without GPS" at the bottom left counts the photos of the list
  that have none. Drag them onto the map from the filmstrip (below), type a position in the Info panel, or use
  Photo ▸ Auto-Tag from Tracklog….

The filmstrip runs under the map, as in Detail: View ▸ Filmstrip, `/` (F6), or the Filmstrip button at the
right of the bottom bar, which in the Map view takes the place of the grid's thumbnail size.

**Performance.** Clustering 50,000 photos in view (spread over Europe, zoom 5, 240 clusters) took 1.7 ms in a
release build on the machine this was measured on (the `many_photos_cluster_quickly` test prints it).

## Finding a place on the map

The field at the map's top right (under the location filter bar) finds a place and centres the map on it:

- **Coordinates** go there as typed, in any form the Info panel's GPS field takes (`48.8584, 2.2945`,
  `48°51'30"N 2°17'40"E`, `40.7484 N 73.9857 W`).
- **Place names** are looked up in the offline GeoNames list that Fill Location from GPS uses (towns of 15 000
  people or more): places whose name starts with what you type come first, then those with a later word that does
  (`par` finds Paris, then Cormeilles-en-Parisis), the most populous first. The accent-free spelling also matches
  (`montreal` finds Montréal). Without the list, the field offers Download Place Names.
- Return goes to the first place listed, a click to another; the map shows it with a **search pin** in the theme's
  accent colour until Esc in the field or the next search. Nothing you type leaves the machine.

`map.search {query, limit?}` (engine) lists what a query finds; `map.find {query}` (app) goes to the first.
`map.place {query}` answers from this fork's built-in gazetteer instead, which needs no download and knows cities,
regions and countries by their names in several languages ([Searching by place](#searching-by-place)).

## Geotagging

As in Lightroom Classic's Map module:

- **Drop photos on the map.** Drag photos from the filmstrip onto the map and let go where they were taken.
  The drag carries the selection, or only the photo dragged when it isn't selected. While they are over the
  map a pin with their count follows the pointer; the drop gives every one of them that point's position,
  overwriting a position they had. That is one undo step, "Set GPS Coordinates" (`photo.setGps`). A release
  over the map's toolbar or location filter bar, or outside the map, changes nothing.
- **Move a pin.** Drag a single photo's pin to its new place: one undo step. A cluster isn't moved:
  dragging it pans the map, as a drag on the empty map does, so zoom in until the photo has its own pin. A
  pin let go outside the map (over the filmstrip, say) stays where it was.
- **The map's right-click menu.** On the empty map: **Add GPS Coordinates to Selected Photos** gives the selected
  photos the point clicked, and **Paste Coordinates to Selected Photos** the position Copy Coordinates took (one undo
  step each, "Set GPS Coordinates"). On a pin: **Copy Coordinates** (a single photo's pin) keeps its position for
  Paste Coordinates and copies it as text (`48.858400, 2.294500`), **Create Album…** opens Create Album with the pin's
  photos (the selection stays as it was), and Remove GPS Coordinates. Photo ▸ Metadata ▸ Copy Coordinates / Paste Coordinates do the
  same for the active photo and the selection (`map.copyCoordinates {id?}`, `map.pasteCoordinates {ids?}`).
- **Lock Markers** (the bottom toolbar, ⌘K / Ctrl+K in the Map view, `map.lockMarkers {on?}`) stops pins
  from being moved; dragging one then pans the map. Add GPS Coordinates to Selected Photos and Paste Coordinates
  (the map's menu, Photo ▸ Metadata ▸ Paste Coordinates and `map.pasteCoordinates` without `ids`) then place only the
  selected photos (the active one when none is selected) that have no position yet. It is saved with the window state (`ui.json`).
- **Remove GPS Coordinates.** Photo ▸ Metadata ▸ Remove GPS Coordinates clears the position of the selected photos; a
  right-click on a pin offers the same for that pin's photos. One undo step, "Remove GPS Coordinates"
  (`photo.removeGps`; `photo.clearGps` is its older name).
- **The poles.** The map can't show them (Web Mercator stops at ±85.05° latitude), so a drop or a pin move
  reaches 85.05° north or south at most. The longitude of a drop on the world's repeat at low zoom is
  wrapped into −180…180. Type a position closer to a pole in the Info panel's GPS field.
- **Sidecars.** Positions are written to XMP sidecars as EXIF GPS (`exif:GPSLatitude`, `exif:GPSLongitude`)
  when sidecars are written (Photo ▸ Save Metadata to File, or at once with automatic XMP writing on). For a
  photo whose position you set or cleared in LightCraft (a drop, a pin move, Remove GPS Coordinates, the Info
  panel's GPS field), the sidecar takes LightCraft's position as it is: clearing it, or undoing a geotag,
  removes the GPS from the sidecar. The library remembers these photos (`prefs.json` `gpsOwned`), so a
  position cleared before you close it still leaves the sidecar when it is written later. A photo whose position you never touched here keeps
  whatever GPS another app put in its sidecar (which import and Read Metadata from File take as the photo's position).

`map.state` reports the view (`lat`, `lon`, `zoom`, `maxZoom`, `source`, `offline`, `attribution`), the map
canvas, whether the filmstrip is drawn, every pin or cluster drawn in the last frame (`pins`: `ids`, `count`,
`selected`, screen `x` / `y`, `lat` / `lon`; at most 500 listed, `clusterCount` counts them all),
`clusterMs`, `withGps` / `withoutGps`, `lockMarkers`, `movingPin` (`{id, x, y}` while a pin is dragged),
`hovered` (the hovered pin's photos), `hoverCard` (`{ids, index}`: the card shown) and `hoverPhoto` (the photo on it), `stripHover` (`{id, x, y}`: the photo hovered in the filmstrip and its pin) and `drop` (`{count, x, y, lat, lon}` while photos are carried over the
map). Widgets: `map:canvas`, `map:pin:<first photo id>`, `map:fit`, `map:lockMarkers`, `map:withoutGps`,
`map:hoverThumb`, `icon:map:hoverThumb:<prev|next>`, `map:pinMenu:<addGps|pasteCoordinates|copyCoordinates|createAlbum|removeGps>`, `map:attribution`.

## Info panel map

Under the location fields, the Info panel shows a small map of the active photo's place (with several photos
selected, the active one's): the fields' width, 160 points tall, zoom 14 (or the tile source's deepest zoom),
the photo's pin and the tile credit. Near a pole, where the map stops at ±85.05°, the pin stays on the map's edge.
A photo without a valid position has no map. The map doesn't pan; a click opens the Map view centred there at
zoom 14. **Open in Browser** (formerly Show on Map) still opens the place on openstreetmap.org.

It draws from the same tile service and texture cache as the Map view, so tiles it loaded are not fetched again
when you open the Map view. It asks only for the tiles it shows (no ring around them), and only while it is on
screen: with the Info panel closed or the map scrolled out of view, nothing is fetched for it. Offline it stays
grey with the pin and "Map tiles are off".

`map.state` reports it as `miniMap`: `{photo, lat, lon, zoom, rect, pin, tiles: {drawn, fromParent, missing,
offline}}` (null when it wasn't drawn in the last frame). Widgets: `info:miniMap`, `info:miniMapAttribution`.

## Location filter

The bar over the map (show or hide it with `\` in the Map view, or Window ▸ Map ▸ Location Filter Bar) narrows
the photos in view, as Lightroom Classic's Location Filter does. Each choice shows its count:

- **Visible on Map**: the photos whose position is inside the part of the world the map shows. The count
  follows the view at once; the filmstrip follows once the view has rested for a quarter of a second, so
  panning doesn't refilter it every frame. A view set by a command (`map.setView`, `map.fit`, zoom) applies at
  once. When the map is wider than the world, every longitude counts; a view across ±180° wraps.
- **Tagged**: the photos with a valid position. **Untagged**: those without; the map then shows no pins and
  says the photos can be dragged onto it from the filmstrip.
- **None**: no narrowing.

It sits on top of the library's own filter (source, Filter Bar, search), which it never changes: the
filmstrip, the selection and the keys follow it while the Map view is shown, and leaving the Map view brings
back exactly the grid's list. The choice is kept for the session. Pins always come from the photos before the
location filter, so a pin's photos are the ones it would narrow to.

It is made of two smart-rule fields that `library.filter`, smart albums and the rule editor also take
(Location group):

- **Has GPS** (`hasGps`, yes / no) counts only a valid position: finite, latitude −90…90, longitude
  −180…180.
- **GPS Area** (`gpsArea`, is inside / is outside) takes `{south, west, north, east}` in degrees. East < west
  means the box crosses the antimeridian and wraps. Edges count as inside, and a photo without a position is
  neither inside nor outside. Missing edges, text, out-of-range values or south north of north are refused by
  `library.filter`, `album.createSmart` and `album.setRules`; the rule editor shows four numbers.
  `album.ruleFields` reports its kind as `area`.

`map.locationFilter {mode?: visible | tagged | untagged | none}` sets it (without `mode`, reports) and returns
`{mode, visible, tagged, untagged, all, area, countMs, shown}` (`area`: the box Visible on Map narrows to;
`shown`: the photos in the filmstrip now). `map.state` reports the same as `locationFilter`. Widgets:
`map:filterBar`, `map:filter:<mode>`, `map:untaggedNote`.

**Performance.** Narrowing 50,000 photos to an area took 9 ms, and counting 20,000 positions in one 0.1 ms, in a
release build (`narrowing_and_counting_many_photos`).

In the search field and `library.filter` `text`, `bbox:`, `near:` and `gps:no` do the same by hand
([Searching by place](#searching-by-place)).

## Saved locations

Saved locations are named circles on the map: a centre and a radius (1 m to 1000 km), measured along the
Earth's surface, so a circle across ±180° or around a pole holds what it should.

- **The list** is in the navigator panel at the left of the map (Window ▸ Map ▸ Map Navigator), above its **Albums**
  section: open it (its header) to pick another album without leaving the map, and the pins follow. Each location
  shows how many photos in view are inside it. A click goes to it (the map centres and zooms to show it) and
  makes it the active one. Its checkbox selects its photos in view, or takes them out of the selection. Its
  right-click menu has Go To, Select Photos, Rename…, Edit Radius…, Private, Move To, and Delete…, which asks first.
- **Edit Radius…** opens a field under the row: type the radius in metres, kilometres, feet or miles (the unit
  is remembered in `ui.json`) and press Return or Apply. It is kept in metres (`map.location.update {radius}`);
  past 1 m–1000 km it is refused and the field stays open, and so is a number such as "1,500" that could be a
  decimal comma or a thousands separator. Apply with nothing typed keeps the radius as it is.
- **Drop photos on a location.** Photos dragged from the filmstrip and let go on a location's row get its centre,
  overwriting a position they had: one undo step, "Set GPS Coordinates" (`photo.setGps` with the location's
  `lat` and `lon`). A folder's row takes nothing. Place names aren't filled in; Fill Location from GPS does that.
- **`+`** makes a new location around the selected photos that have a position (a radius that holds them, 10 % to
  spare, at least 100 m), or at the map's centre with a 1 km radius when none has. Its name is offered for
  editing at once.
- **Folders.** Locations can be kept in folders, and folders in folders (up to 16 levels). The folder button next
  to `+` makes one (in the folder picked, or at the top level); `+` also makes its location in the folder picked.
  A click on a folder's name picks it; a click on the picked folder again, or on a location at the top level,
  unpicks it, back to the top level.
  A folder's disclosure button opens and closes it (remembered with the library); its count and checkbox cover
  every location inside it, at any depth, each photo once. Its right-click menu has New Folder Inside, Rename…,
  Move To, and Delete…, which asks first: what the folder holds moves up to its parent, nothing else is
  deleted. To move a location or a folder, drag it onto a folder (onto the list's header for the top level), or
  use Move To in its right-click menu. A folder never goes inside itself or a folder it holds.
- **By keys.** With a row's name focused (Tab), Up and Down move to the row above and below, Right opens a
  closed folder (an open one: to its first row), Left closes an open folder (else to the folder holding the
  row), Return goes to a location or picks a folder, F2 renames the row, and the Menu key or Shift+F10 opens
  the row's menu (the arrows or Tab move through its items, Return runs one; Esc closes it and the row has the
  keys again). Return or Esc in a rename or Edit Radius… field also gives the row its keys back.
- **On the map** every location in view is drawn as a circle with its name; private ones are red. The active
  one has a centre handle and a radius handle: drag them to move it or change its size (saved when let go over
  the map). Lock Markers keeps them in place; a drag then pans the map.
- **Private locations.** A photo inside one is exported without its location, as if "Remove location info" were
  on for it: no GPS and no place fields (sublocation, city, state, country) in rendered exports. An Original or
  DNG export of such a photo is refused when the file itself carries GPS or place names, as with Remove location
  info. The photo keeps its position in the library. The Info panel shows no map for it (so no tiles of the
  place are fetched) until you click Show Map. The Map view asks the same: while its centre is inside a private
  location (after Show in Map, Fit to Photos, or panning there) it draws no tiles and fetches none, in the
  navigator's overview map either, and says "In private location" with Show Map; panning the centre out of the
  location, or Show Map, ends that (asked once per location until another library is opened). Pins and
  circles are your own data and are still drawn. A wide view whose centre is outside the location can still
  include it; use the offline map style (Settings › Map) to keep the Map view off the network.
  While the saved locations are incomplete (see below: entries were left out, or `locations.json` couldn't be
  read), a location left out may have been private, so neither map fetches tiles anywhere until you click Show
  Map: the Map view and the Info panel say why in place of the map (Keep This List, or reopening the library once
  the file is readable, ends that). One Show Map covers both maps until another library is opened.
- **Where they are kept.** In `locations.json` in the library folder, written atomically on every change, outside
  the catalog's journal: they are not undo steps. The file is hostile input: one that doesn't parse is kept aside
  as `locations.json.corrupt-<time>` with a warning and the library opens without locations; entries that aren't
  valid (NaN, out of range, an empty name, a duplicate id, past 10,000 locations or 1,000 folders) are left out one by
  one after the file is kept aside, and a location or folder whose folder is missing (or folders nested in a loop, or past 16 levels)
  goes back to the top level the same way. A file that can't be read is never overwritten in that session: the
  list then says to make it readable and reopen the library. Keep This List is offered after location entries were
  left out and after a damaged file was set aside (the file stays writable then), not when the file couldn't be read.
  Until the list is kept, each open also says so in a warning (not when the file couldn't be read: its read error
  says what happened).
- **Older libraries.** Builds of this branch before kept saved locations in `prefs.json` (`savedLocations`). On
  first open they are written to `locations.json`, read back to confirm, and only then left out of `prefs.json`
  (from its next save). Until confirmed, and when `locations.json` is damaged, `prefs.json` keeps them. Their ids
  become numbers.

The rule editor and smart albums also have **GPS Radius** (`gpsRadius`, Location group): is inside / is outside
`{lat, lon, radius}` (degrees, metres).

| Command | Params | Result |
|---|---|---|
| `map.locations` | — | `{locations: [{id, name, lat, lon, radius, private, folder, photos, inView}], count, folders: [{id, name, parent, open, photos, inView}], incomplete, countMs}` (`folder` / `parent`: the folder id, null at the top level; `photos`: library photos inside; `inView`: of the photos in view; a folder's counts cover every location inside it, at any depth, each photo once; `incomplete`: see `map.locations.confirm`) |
| `map.location.add` | `{name, lat, lon, radius?, private?, folder?}` or `{name, fromSelection: true, ids?, radius?, private?, folder?}` | The new location with its counts (`folder`: a folder id; none: the top level) |
| `map.location.update` | `{id, name?, lat?, lon?, radius?, private?, folder?}` | Checked as a whole: nothing changes when any part is refused (`folder`: a folder id, or null for the top level) |
| `map.location.remove` | `{id}` | `{removed, name, deleted}`; the photos keep their positions |
| `map.location.photos` | `{id, inView?}` | `{id, ids, count}` |
| `map.locations.confirm` | — | `{incomplete: false, notSaved?}`: after location entries of `locations.json` were left out or the file was damaged (`map.locations` → `incomplete`), exports remove the location of every photo that has one; this keeps the list as it is so they go by its private locations again (the list's Keep This List button). Refused when `locations.json` couldn't be read or kept safe at open: make it readable and reopen the library |
| `map.folder.add` | `{name, parent?}` | The new folder (open) with its counts; `parent`: a folder id (none: the top level). Refused past 16 levels or 1,000 folders |
| `map.folder.update` | `{id, name?, parent?, open?}` | Checked as a whole; `parent` null moves it to the top level. A folder never goes inside itself or a folder it holds, nor past 16 levels |
| `map.folder.remove` | `{id}` | `{removed, name, movedTo}`; what it held (locations and folders) moves up to its parent, nothing else is deleted |
| `map.folder.photos` | `{id, inView?}` | `{id, ids, count}`: the photos inside every location in the folder, at any depth, each once |
| `map.location.show` / `map.location.select` / `map.location.new` | `{id}` / `{id}` / `{name?}` | Go to a location / select its photos in view / a new one at the map's centre or around the selection, in the folder picked in the list (app only) |

`map.savedLocations.list`, `.create` and `.delete` are the older names of `map.locations`, `map.location.add` and
`map.location.remove` (ids are numbers now). `map.state` reports `locations` (each drawn: `{id, x, y, radiusPx,
active}`), `activeLocation` and `locationDrag`. Widgets: `map:location:new`, `map:location:<id>`,
`map:location:check:<id>`, `map:location:menu:<goto|select|rename|private|delete>`, `map:location:confirmDelete`,
`map:locations:header` (drop a row on it for the top level), `map:locations:confirm` (Keep This List), folders: `map:folder:<id>`,
`map:folder:check:<id>`, `icon:map:folder:toggle:<id>`, `icon:map:folder:new`, `map:folder:menu:<newFolder|rename|delete>`,
`map:folder:confirmDelete`, `field:folderName` and `field:locationName` (the rename fields), and in Move To
`map:menu:moveTo`, `map:move:top` and `map:move:<folder id>`; `button:showPrivateMap`, and the Map view's `map:privateNote` and `button:showPrivateMapView`.

The list stays in the navigator panel of this branch's Map view rather than over the map's top-left corner.

## Track logs

A GPS track log (GPX) can be shown on the map and used to place the selected photos by their capture time, as
Lightroom Classic's Map ▸ Tracklog does.

- **Load.** The Tracklog button in the map's bottom toolbar ▸ Load Tracklog… picks a `.gpx` file. It is read on a
  worker thread, with a "Loading tracklog <file>" row on the activity stack, so a large file never freezes the
  window; the map fits the log when it lands. A file that isn't GPX, has no tracks or no timed points, is larger
  than 50 MB or has more than 2 million timed points (or 10,000 tracks) is refused with a message, and the log
  loaded before stays. The log is for the session only: it isn't saved with the library.
- **Recent Tracklogs.** The Tracklog menu lists the last 5 logs that loaded, newest first (kept with the window
  state in `ui.json`, not with a library; a refused file isn't listed). Picking one loads it again; a file that is
  gone is greyed. Clear Recent Tracklogs empties the list.
- **Drawing.** Each track's segments are projected once when it loads. Every point gets a Douglas–Peucker rank, so
  the line for a zoom keeps the points above that zoom's tolerance (about 0.6 points of error; the ends are always
  kept), built once per zoom in chunks that are clipped to the view. Lines are cut where they cross ±180° and
  never drawn across a gap between segments. Measured on a synthetic 2-million-point track in a release build:
  370 ms to build, 1–29 ms per zoom level, under 1 ms per frame of clipped lines.
- **The menu** lists the tracks (up to 40; `map.trackLog {active}` picks any), each with its point count: picking
  one makes it the active one (drawn on top, the others dimmed) and the one Auto-Tag uses; All Tracks uses every
  one. It shows the active track's start, end and duration on the camera's clock, Set Time Zone Offset… (the
  camera's offset from UTC, as `+02:00`; asked for when Auto-Tag runs without one), Auto-Tag N Selected Photos
  (hovering it says how many fall within the track's time), Fit Map to Tracklog, Load Another Tracklog… and Clear
  Tracklog.
- **Before tagging**, the selected photos (up to 5,000) are marked as white dots where their capture times fall on
  the track, so a wrong offset shows before anything is written.
- **Auto-Tag** sets the selected photos' positions from the active track by capture time (interpolated between
  points of a segment, else the nearest point within 10 minutes; never across a segment break), in one undo step,
  leaving photos that already have a position alone. It is `photo.autoTagTracklog {loaded: true}`.

| Command | Params | Result |
|---|---|---|
| `map.trackLog` | `{path?, gpx?, active?: index or "all", offset?: "+02:00" or hours or null, clear?: true (alone)}`; `{}` reports | Load (synchronously), pick the track, set the offset or clear → `{loaded, path, name, points, untimed, tracks: [{index, name, points, segments, start, end, duration}], active, activePoints, start, end, duration, offset, startLocal, endLocal, loadMs, generation}` |
| `photo.autoTagTracklog` | `{loaded: true, ids?, offset?, maxGap?, replace?, dryRun?}` (or `{path}` / `{gpx}` as before) | Tag from the Map view's log |
| `map.loadTrackLog` | `{path?}` (without it, a file dialog) | Read a log on a worker thread (app only) → `{loading: path}` |
| `map.trackLog.autoTag` / `.setOffset` / `.fit` | `{offset?}` / `{offset?}` / — | The menu's Auto-Tag, Set Time Zone Offset… and Fit Map to Tracklog (app only) |

`map.state` → `trackLog` adds `loading` (the file being read), `drawn` (lines, points handed to the painter, the
level's points, zoom, `levelMs`, `clipMs`), `ticks` (the marks on screen) and `onTrack`. Widgets: `map:tracklog`,
`map:tracklog:<load|info|offset|autoTag|fit|clear|name>`, `map:tracklog:track:<index|all>`, `map:tracklog:recent`,
`map:tracklog:recent:<index>`, `map:tracklog:recentClear`.

The track maths, the loader and the menu are ported from PR #916 (Jason Baldwin); the GPX parser's track indexes,
names and caps are in the shared craft-metadata library this repository already uses.

## Estimated routes

`map.route` works out a smooth path through the photos that have a GPS position *and* a capture time, even when
they were tagged by hand or by a camera and no track log exists. It is an estimate, not a recording, and its answer
says so (`estimated: true`): a screen should show it as one (dashed, say, and labelled).

- **Which photos.** The visible ones (the current view and filter, as `map.points` does), or the `ids` given.
- **Routes.** Photos are put in time order. A pause of more than `gapHours` (36) between two photos ends a route
  and starts the next, so a trip and the one after it are never joined by a line across the weeks between them.
- **Stops.** Photos taken one after another within `stopRadius` (150 m) of each other are one stop, with their ids.
- **Legs.** Consecutive stops are joined by a leg: its distance, the time between the last photo of one stop and the
  first of the next, the speed that implies and a guessed `mode`: `walk` (under 6 km/h), `bike` (under 20), `road`, or
  `flight` (at least 200 km at 150 km/h or more). The speed is a lower bound, since the person may have stopped on the way.
- **Lines.** A leg is a great-circle arc (a flight, a leg of `arcKm` (300) or more, or a stop beyond 80° of latitude)
  or a smooth curve through the stops (a centripetal Catmull-Rom spline in Web Mercator: between only two stops it
  is straight, and a longer trail bends smoothly through them). A line that crosses the antimeridian comes in two
  pieces, so a map never draws it across the whole world. The lines of one answer hold about 60 000 points at most;
  with more legs than that they get coarser. `detail` caps the intervals of one leg.
- **Time zones.** A capture time is the camera's clock. With a recorded offset (Exif `OffsetTimeOriginal`) it is
  exact; without one, the zone of the photo's longitude, to the hour, stands in. That orders and paces photos across
  zones (how long a flight took) well enough for an estimate; `zoneEstimated` counts the photos it was used for.
- **Left out,** and counted in `skipped`: photos without a position, photos without a capture time (a date alone is
  too coarse to put a photo between two others) and ids that aren't photos of the library.

The estimate never changes a photo, and is not a track log: `photo.autoTagTracklog` takes positions from a real
track, and the two shouldn't be mixed up (an estimated route fed back as a track would only repeat the photos).
The code is `crates/geo/src/route.rs` (the maths, on plain positions and times) and `crates/engine/src/map.rs`
(photos in, JSON out).

## Recorded tracks

Where someone actually went: recorded by a phone (a native (non-Rust) frontend records the positions while a
tracking session runs and hands them over when it ends, `track.create`) or imported from a GPX file
(`track.import`). Unlike an estimated route, a track is a recording, and it is stored in the library and synced to the
person's other devices ([sync.md](sync.md#recorded-tracks)).

- **Points.** A point is a moment (milliseconds since 1970, UTC), a position, and optionally an elevation and the
  accuracy of the fix. A point can begin a new stretch of recording (reception was lost, or the recording paused):
  nothing is drawn or counted across that break. A GPX file's segments and tracks each begin a stretch.
- **Sessions and chunks.** A recording is a *session*, stored in *chunks* of at most 20 000 points and 24 hours, one
  item each of the shared document `tracks` (`tracks.json` in the library). The points are packed (columnar
  differences, deflated, base64): some 6 to 10 bytes a point, so a day of walking at a point every 5 seconds takes
  about 100 to 170 KB. A session's distance, climb and descent are the sums of its chunks' (the one step between two
  chunks counts in neither); climbs under 3 m are GPS wobble and don't count.
- **The same recording is the same session.** A session's id (`s` and 16 hex digits) is worked out from its points
  (their count, and the first and last moment and position), so importing a file again, or a phone handing the same
  recording over twice, adds nothing (`existing: true`).
- **Left out, and counted in `dropped`:** points whose time or position isn't real, that go back in time, or that
  repeat a moment. An elevation or accuracy that isn't real leaves only itself out. A point left out that began a
  stretch passes that on to the next one kept.
- **Only the name changes** once a track is stored. Renaming and deleting are not undo steps (a screen asks before a
  delete), and no `track.*` call goes into the command journal: a track says where someone was.
- **Limits.** A new track is refused with an error that starts `limit:` when the document would pass 16 MiB or 1500
  items, the chunks and the settings item (a sync server keeps 24 MiB and 2000 items a document; the margin is for
  what two devices add while apart). `docBytes` and `docItems` in the answers say where it stands.
  A track holds at most 2 000 000 points, and a GPX file read from a path is at most 256 MiB.
- **Privacy trim** (`tracking.settings`, off until turned on): what is exported can leave out the start and the end of
  a track that lie within a radius (300 m by default, 50 to 5000) of where it began and ended, often a home. It is
  applied to what is exported and to the path `map.path` draws ([below](#privacy-trim)) only, never to what is stored,
  and the setting syncs (the item `settings` of the `tracks` document).
- **Export.** `track.export` writes one or several sessions as GPX 1.1, as text or to a file (replaced whole, never
  half written), with the privacy trim when asked or set. `write_gpx(name, points)` in `lightcraft_meta` writes
  time-ordered track points as GPX 1.1 (one `<trkseg>` per run of equal `segment`, positions to 6 decimals, elevation
  to 1 decimal, UTC times with milliseconds only when present, points with an invalid position or a time outside
  years 1 to 9999 skipped), and `parse_gpx` reads the result back: an exported track imports as the same points.
- **Damaged files.** A `tracks.json` that can't be read whole is kept as `tracks.json.corrupt-<time>`, the library
  opens with the tracks that could be read and says so, and a new track is saved beside them.

The code is `crates/geo/src/track.rs` (packing, figures, chunks, simplifying for a map, the privacy trim),
`crates/engine/src/tracks.rs` (the document and its checks) and `crates/engine/src/cmd/track.rs` (the commands).

## Trips

A trip is a saved, named grouping of photos and paths with notes, linked to albums both ways: a native (non-Rust)
frontend shows trips, the core keeps and syncs them ([sync.md](sync.md#trips), where the documents and the album
references are described).

- **Its photos** (`trip.photos`) are the members of the albums it links (manual albums only), the photos added to it one
  by one (`photos`, kept by content hash so they mean the same on every device; at most 5000, more go in an album) and, when `photosInRange`
  is on, the photos with a position captured inside its range (both ends included), each once, by capture time
  (photos without one last). Photos in Recently Deleted or hidden are left out, and so are Local records and virtual
  copies from the range. A capture time is read as `map.route` reads it: exact with its recorded zone, else in the zone
  of the photo's longitude; a photo without a position or a zone is read as UTC (for a trip's span), and one without a
  time (or with a date alone) is never inside a range, though an album still brings it.
- **Its tracks** are the recorded sessions it lists, or with `tracks: "range"` every stored session that overlaps its
  range (or, without one, the span of its photos). Its path is `map.path {trip}`.
- **From an album** (`trip.fromAlbum`): a trip that links the album, its range the span of the album's photos.
  **To an album** (`trip.toAlbum`): a new album with the trip's photos, one undo step; the trip doesn't link it.
- **Notes** (`trip.note.*`) have a moment, an optional place and an optional photo, and are listed by time. Deleting a
  trip deletes its notes. None of `trip.*` but `trip.toAlbum` is an undo step, and none goes into the command journal.
- For the native frontend's map, the core offers `Session::trip_photos`, `trip_tracks`, `trip_range` and
  `trip_overrides` (the modes given to estimated legs).

The code is `crates/engine/src/trips.rs` (the documents, their checks, the album references and a trip's photos)
and `crates/engine/src/cmd/trip.rs` (the commands).

## Recorded and estimated paths

`map.path` gives one path for a selection (the visible photos, `ids`, an `album`, or a `trip`;
`fromMs`/`toMs` narrow it to a time): **recorded** where a stored track covers the time, **estimated** (the legs of
[`map.route`](#estimated-routes)) everywhere else. A screen draws the two differently (solid and dashed); the answer
says which each piece is (`source`).

- **A trip** (`trip`) brings its photos (`trip.photos`), its range as the window, the sessions it lists (or, with
  `tracks: "range"`, those that overlap its span; a listed session this device doesn't have is skipped) and its
  `overrides`: the estimated leg that leaves within a minute of an override's `atMs` takes its mode (a mode this
  version doesn't know is ignored). What the call gives (`tracks`, `fromMs`, `toMs`) wins over the trip.
- **Which tracks.** `tracks: "auto"` (the default) takes the recorded sessions that overlap the window, or, where it
  is open, the time of the photos; a list of sessions takes those whole. Each is read once, one at a time.
- **Recorded pieces.** A track is cut into pieces wherever it pauses longer than `gapHours`, so no line crosses the
  days between. A break in the recording (lost reception, a pause, a chunk of the track that is missing or from a
  newer version) is a new line inside its piece: nothing is drawn across it, and its time counts as neither moving
  nor stopped. When two tracks cover the same time (a phone and a watch), the one that began first keeps it and the
  other keeps only what comes after, so nothing is drawn twice. A piece has its distance, duration, climb and
  descent from every point, its `lines` with a parallel list of `times`, and is simplified by shape to `maxPoints`
  (4000; a long stay gives up its points before a bend does, both ends and both sides of every break are kept);
  all the recorded lines of one answer hold 60 000 points at most.
- **Estimated legs fill the rest.** A recording replaces the estimate over its time: a photo taken while a track was
  recording sits on the track, and the legs run only through the photos taken between recordings (or before the
  first, after the last), from where one recording ends to where the next begins. An estimated leg's `from`/`to` name
  its stops, or are `null` where the leg meets a recording.
- **Stops.** For estimated parts, the stops of the estimate that hold photos. On a recording, a place where the track
  stays within `stopRadius` (150 m) of where the stay began for `stopMinutes` (10) or more: a red light or a photo is
  not a stop, lunch is. Photos taken during a recorded stop are listed with it.
- **Photos on the path.** Each photo with a position and a time is listed with its time and place (`t`, `lat`, `lon`)
  and the piece it is on (`piece`, and `at`: how far through that piece's time, 0 to 1). A photo taken while a track
  was recording is on that recording; a photo at an estimated stop is at the end of the leg that arrives there or the
  start of the one that leaves (or at the end of the recording the stop joins), whichever is nearer in time. A photo
  whose stop is on no piece (a route of a single stop) has `piece: null`.
- **Stats** are the sums of the pieces: distance (recorded and estimated), the time on the path, the moving time
  (the time not in a stop nor in a break of a recording), climb and descent (recorded only), photos and stops.
- **Bounded:** at most 5000 recorded pieces and 4 000 000 recorded points read per answer (more is refused with
  `limit: …`, naming fewer tracks or a shorter time); points and photos that aren't real are left out and counted.

Pieces come in time order and never overlap; lines cross the antimeridian as two, as `map.route`'s do; every time is
seconds since 1970 (UTC). The maths is `crates/geo/src/path.rs` (positions and times in, pieces out); the command is
`crates/engine/src/cmd/path.rs`.

### Privacy trim

A track often begins and ends at home. With the trim on (`tracking.settings` `trim` and `trimRadiusM`, shared by a
person's devices, or `privacyTrim: true | metres` in the call; 0 or `false` is off), `map.path` leaves out what lies
within the radius (on the globe) of where each **track** began and ended (everything before its first point farther
than that from the start, and likewise from the end), and the same for each **estimated route** at its ends that
are photos (an end that meets a recording is not a home). The photos taken in what was cut go too, and the stops,
pieces and stats follow. A track or route that never leaves the radius vanishes. `trim` in the answer says what was
removed: `{applied, radiusM, removed: {start, end (photos), routes (gone whole), points (positions cut)}}`. Only the
answer changes: what is stored, and what syncs, keeps every point.

### Auto-tag from the recorded tracks

`photo.autoTagTracks` gives photos without a position the place a stored track says they were taken at, as
`photo.autoTagTracklog` does from a GPX file and with the same parameters (`ids`, `offset`, `maxGap` 600 s,
`replace`, `dryRun`) and answers, plus the `track` (session) each place came from and `tracks`/`points`/`start`/`end`
for what was searched. Between two points of one stretch at most `maxGap` apart the place is interpolated; else the
nearest point within `maxGap` counts; never across a break, a missing chunk or from one session to the next. Where two
tracks cover a photo, an interpolated place beats a nearest one and a nearer point a farther one. One undo step. With
no stored track the answer is `no such track: none stored`.

- **A camera that writes no time zone.** Its capture times are read at `offset`, else as UTC, or with `offset: "track"` in
  the zone each track was recorded in: the camera was most likely set to it, wherever the photos are tagged later. Such a
  photo is then matched with no track that doesn't say its zone (a GPX file), as a guess could put it hours along it.
- **Near a track, not on it: only the place's names.** With `near` (seconds), a photo `maxGap` finds no position for, taken
  at most that long before or after a recorded point, gets the names of the town, region and country at the nearest one
  (in time) as its City, State and Country, and no position: no pin on the map claims where it was taken. The names are
  those the library shows for a photo with a position there ([Searching by place](#searching-by-place)), so a search for
  the town finds it; the gazetteer has places of 15 000 people and more, so a village is named by the nearest larger town
  (within 50 km, else region and country alone). A photo that has a position or any place field is left as it is
  (`skipped.hasPlace`), and so is one whose point lies in a private saved location (`skipped.private`): the names would
  tell an export where that is. `named` counts them and `places` lists them (`{id, city, state, country, track, apart}`,
  `apart` in seconds).
- **On import.** `library.import {tracks: {offset?, maxGap?, near?}}` (`import.start` too) does this for the photos the
  import adds, in the import's undo step, and answers `tracks: {tagged, named}` (`import.start`: `tagged` and `named`). Without
  a stored track nothing happens, and what goes wrong is said (`error`) without stopping the import. A photo with a
  position of its own keeps it.

## Searching by place

The search field (and `library.filter` `text`, smart albums, the CLI and MCP) understands:

| You type | It finds |
|---|---|
| `madrid`, `photos in Madrid`, `fotos en madrid` | photos taken in Madrid and its metropolitan area (by GPS), and photos whose city / state / country fields say so |
| `españa`, `spain`, `usa`, `reino unido` | a country, by its names in several languages: every photo whose nearest city is in it |
| `new york`, `alcalá de henares`, `rio de janeiro`, `東京`, `Москва` | multi-word names; accents and case don't matter; 34 000 cities with their alternate names |
| `madrid 2024`, `june`, `june 2024`, `paris or rome` | combine with a year, a month, "or"; filler words (`photos`, `taken`, `in`, `at`, `from`, `near`, `the`, `fotos`, `de`, `en`…) are ignored when other words are present |
| `place:madrid`, `city:`, `region:`, `country:` | the same, written as a field (`place:new_york`) |
| `near:40.4,-3.7,5` | within 5 km of a position (default 1 km) |
| `bbox:south,west,north,east` | inside a box (what the map shows) |
| `gps:no` | photos without a position |

A word that is also a place ("nice", "reading") still matches text, so natural language only ever adds results.
Smart albums have a rule **Place (from GPS)**: `place contains madrid`.

How it works: `crates/geo` embeds a gazetteer built from [GeoNames](https://www.geonames.org/) (cities with 15 000
inhabitants or more, with regions, countries and alternate names; CC BY 4.0, see `NOTICE`). A photo's place is its
nearest city within 150 km; a city covers its metropolitan area (9–40 km by population). Photos in the open sea
or polar regions have no place. It's an approximation: a photo near a border can fall in the neighbouring
country, and a town under 15 000 inhabitants is "near" a bigger one. The derived place is shown in the Info panel
but never written to your files; the IPTC fields stay yours.

`cargo xtask geodata <dir>` rebuilds the two embedded files (`crates/geo/data/places.bin`, `land.bin`) from the
GeoNames dumps (`cities15000.txt`, `countryInfo.txt`, `admin1CodesASCII.txt`) and Natural Earth's
`ne_110m_land.shp` found in `<dir>`.

## Keys and menus

In the Map view (and only there; elsewhere the keys keep their meaning, see `docs/library-shortcuts.md`):

| Key | Action |
|---|---|
| ⌘K / Ctrl+K | Lock Markers on / off |
| `\` | Location filter bar shown / hidden |
| `H` | Photo pins hidden / shown (Hide Pins) |
| `O` | Saved locations list (the navigator panel) shown / hidden |
| `=` / `-`, ⌘= / ⌘- | Zoom the map in / out |
| ⌘0 | Fit to Photos |
| ⌘1 … ⌘6 | The Map Style list's styles, in its order (`map.style1` … `map.style6`) |
| ⌘⇧K / Ctrl+Shift+K | Map legend shown / hidden |

**By keyboard.** Tab reaches the pins; with a pin (or group) focused, the arrow keys move to the nearest pin in
that direction, Return or Space selects its photos (⌘/Ctrl+Return adds them to the selection) and its preview
shows, as on hover; Shift+← / Shift+→ step a group's card through its photos. The other Map keys keep working.
Screen readers hear each pin as a button ("Photo pin" or "Group of 3 photos, 1 selected", with "2 of 7" for the
photo a group's card shows) that their Click action selects.

**Hide Pins** (`H`, the bottom toolbar, `map.showPins {on?}`) hides the photo pins: hidden, they can't be clicked,
hovered or dragged. Saved locations and the track log stay. The choice is saved with the window state (`ui.json`).

**Window ▸ Map** gathers the map's commands, greyed outside the Map view: Fit to Photos, Zoom In / Out on Map, Map
Pins, Lock Markers, Location Filter Bar, Location Filter ▸ (Visible On Map, Tagged, Untagged, None), Saved
Locations ▸ (New Location…, Saved Locations List), Tracklog ▸ (Load Tracklog…, Auto-Tag Photos from Map Tracklog,
Set Time Zone Offset…, Fit Map to Tracklog, Clear Tracklog) and Map Tiles…. Window ▸ Map keeps the panel toggles
(Map View, Map Navigator, Location Filter Bar, Map Legend, Lock Map Markers).

**Settings ▸ Map** (Map Tiles…, `map.settings`) starts with *Load map tiles from the internet* (off: the built-in world
map and the tiles saved earlier, no request) and a tile server address (empty: the source chosen below). Then the tile source (each built-in one usable now, the Esri styles only
with a key; Offline), or a custom tile server (URL template, attribution, max zoom) applied with Apply or Return,
never while typing. A server that is refused (not `https://`, a missing placeholder, no credit, a bad max zoom) shows
why, and nothing changes. Then the tile cache's size with Delete Cached Tiles, what a tile server sees, a link to this page,
and the ArcGIS API key. The map's offline note ("Map tiles are off (Settings › Map)") points there.

| Command | Params | Result |
|---|---|---|
| `map.showPins` | `{on?}` | Hide Pins off / on (toggles without `on`) → `{on}` (app only) |
| `map.showLocations` | `{on?}` | The saved locations list (navigator panel; the toolbar's first button folds it) → `{on}` (app only) |
| `map.navigatorWidth` | `{width}` | The navigator panel's width (dragging its edge, or Left / Right with the edge focused), kept within 180–420 points and saved in `ui.json`; the map keeps at least 240 → `{width}` (app only) |
| `map.toolbar` | `{item, on?}`: `style`, `tracklog`, `fit`, `zoom`, `pins` or `lock` | Shows or hides that toolbar item (toggles without `on`) → `{item, on, hidden}` (app only) |
| `map.hoverCard` | `{photo?, step?, close?}`: opens the hover card on the pin holding `photo` (it stays open without the pointer until closed or another pin is hovered), steps through the open card's photos (`step` wraps), or closes it → the map state (`hoverCard`, `hoverPhoto`) (app only) |
| `map.showAlbums` | `{on?}` | The navigator panel's Albums section, under the saved locations (toggles without `on`; saved in `ui.json`) → `{on}` (app only) |
| `map.settings` | — | Opens Settings ▸ Map (app only) |

`map.state` also reports `showPins`, `showLocations` and `navigatorWidth`. Long location and folder names are cut short with … in the panel and shown in full on hover. Widgets: `map:hidePins`, `map:navigator:toggle`, `map:navigator:resize`, `settings:mapSource:<id>`,
`settings:mapSource:custom`, `field:mapTemplate`, `field:mapAttribution`, `field:mapMaxZoom`, `button:mapCustomApply`,
`settings:mapError`, `settings:mapCacheSize`, `button:mapClearCache`, `link:mapDocs`.

## Tile sources and cache

Under the tiles lie the ocean and coastlines built into the app (Natural Earth, public domain), so the map isn't blank
and works offline at world and country scale.

The tiles are raster images in the Web Mercator projection (256 px, zoom 0–19). Where they come from is a
library preference (`prefs.json` → `mapSource`), set with the Map Style list at the bottom of the map or
the `map.tileSource` command:

| Source | Id | Tiles | Max zoom | Credit shown on the map |
|--------|----|-------|----------|-------------------------|
| OpenStreetMap (default) | `osm` | `https://tile.openstreetmap.org/{z}/{x}/{y}.png` | 19 | © OpenStreetMap contributors |
| OpenTopoMap | `opentopomap` | `https://tile.opentopomap.org/{z}/{x}/{y}.png` | 17 | Map data: © OpenStreetMap contributors, SRTM \| Map style: © OpenTopoMap (CC-BY-SA) |
| Offline | `offline` | none: a grey map, nothing is fetched and no tile service runs | 19 | — |
| Custom | your id | an `https://…/{z}/{x}/{y}…` template you give, with its credit | 0–24 | the credit you give (required) |

The credit of the source in use is always painted at the bottom right of the map, never behind a toggle.
A stored source is checked again when the library opens: one that is damaged or not `https://` falls back
to OpenStreetMap and the rest of `prefs.json` is kept. A custom source that points at OpenStreetMap's own
tile servers (`tile.openstreetmap.org`, whatever its id) is the OpenStreetMap source, with its credit and
zoom 19: another credit, or a higher zoom, is refused.

**Cache.** Tiles are cached on disk in the per-user cache folder: `~/Library/Caches/LightCraft/maptiles` on
macOS, `%LOCALAPPDATA%\LightCraft\Cache\maptiles` on Windows, `$XDG_CACHE_HOME/lightcraft/maptiles` (else
`~/.cache/lightcraft/maptiles`) elsewhere, `<exe dir>/LightCraftData/Cache/maptiles` in portable mode, or
`$LIGHTCRAFT_MAP_CACHE` when set. Each source has its own subfolder. Clearing and trimming the cache only
delete files named as LightCraft names its tiles (`<source>/<z>/<x>/<y>.tile`, with numeric `z`, `x` and
`y`, and their temporary files); point `$LIGHTCRAFT_MAP_CACHE` at a folder of its own. The cache follows the server's
`Cache-Control` / `Expires` headers (7 days when there are none), refreshes an expired tile with a
conditional request (`If-None-Match` / `If-Modified-Since`; a `304` only renews it) while still showing it,
writes atomically (a temporary file renamed into place), deletes and fetches again an entry that is
damaged, and stays under 500 MB by deleting the least recently used tiles. `map.cacheInfo` reports its size;
`map.clearCache` empties it.

On screen, up to 256 tile textures are kept (least recently used dropped first); a tile that is not
loaded yet is drawn from a loaded tile up to four zoom levels above it, else the map's grey shows.

## OpenStreetMap tile usage policy

LightCraft uses OpenStreetMap's tile server under its tile usage policy
(<https://operations.osmfoundation.org/policies/tiles/>, read 2026-11-14):

- **Only what is in view.** The tiles requested are those drawn plus at most one ring around them, at the
  zoom drawn. There is no prefetching, no "download area" and no offline download. When the view moves,
  queued requests that left it are dropped before they start, and the newest view's tiles nearest the
  centre go first. When no map is on screen for two frames, the queue is emptied.
- **Gently.** At most two requests at a time. After an error, a `429` or a `5xx` the host is left alone with
  exponential backoff (1 s doubling up to 5 min, at least its `Retry-After`), then asked one request at a
  time until it answers. A tile the server refuses (404, not an image) is not asked for again for 10 min.
- **Identified.** Every request carries `User-Agent: LightCraft/<version> (+https://github.com/storytold/lightcraft)`,
  and nothing about you. Requests never send `Cache-Control: no-cache` or `Pragma`.
- **Cached** as described above, honouring the server's headers.
- **Checked.** A response over 2 MiB, one that is not a PNG, JPEG or WebP image of at most 1024 px a side,
  or one that does not decode is an error for that tile, never a crash, and is not cached.
- **Visible.** While tiles are queued or loading, one "Loading map tiles" row is on the activity stack.

Sessions that a host has not put online (tests) never fetch tiles. OpenStreetMap's servers are for light use: if you
deploy LightCraft for many people (the web build on a shared server), point the tile server setting at your own or a
commercial one.

## Esri layers (your own ArcGIS key)

Two Esri map styles are offered once you give LightCraft your own ArcGIS Location Platform API key:
**Esri Streets** (`esri-streets`, Esri's `arcgis/streets` style) and **Esri Outdoor (topographic)**
(`esri-topo`, the `arcgis/outdoor` style). This is the "bring your own key" pattern of QGIS, darktable and
digiKam: LightCraft has no Esri account of its own, and your tile use counts against your key.

**Setting it up.** Create a free ArcGIS Location Platform account at <https://location.arcgis.com>, create an
API key with the static basemap tiles privilege (`premium:user:staticbasemaptiles`) and nothing else, and paste
it in Settings ▸ Map ▸ ArcGIS API key, then press Return or Apply (`map.setEsriKey {key}`; `""` removes it).
The key is checked for its shape only; nothing is sent until a map shows an Esri style. The Esri styles then
appear in the Map Style list at the bottom of the map.

**Without a key** the Esri styles are not in the Map Style list, `map.tileSource` refuses them with a message
saying a key is needed and where to get one, and nothing is fetched from Esri. A library saved with an Esri
style opens on OpenStreetMap with a one-line notice; `prefs.json` keeps the Esri choice, which comes back once
a key is set.

**The key is a secret.** It is kept in LightCraft's settings folder in `map-keys.json` (readable only by you
on macOS and Linux), never in the library, `prefs.json` or `ui.json`. It is not journaled, never logged, never
shown again after you apply it (Settings shows only whether one is set), and `map.tileSource`,
`map.providers` and `map.setEsriKey` report only `esriKeySet: true | false`. It is sent only to Esri's tile
server, as the `token` query parameter of tile and metadata requests. The tile cache is keyed by style and
tile (`maptiles/esri-streets/<z>/<x>/<y>.tile`), never by URL, so the key is in no file name or cache entry;
an error message that would quote a request URL has the key replaced by `[key]`.

**The service.** Tiles come from Esri's static basemap tiles service,
`https://static-map-tiles-api.arcgis.com/arcgis/rest/services/static-basemap-tiles-service/v1/arcgis/<style>/static/tile/{z}/{y}/{x}?token=<key>`
(read 2026-11-15: <https://developers.arcgis.com/rest/static-basemap-tiles/>,
<https://developers.arcgis.com/rest/static-basemap-tiles/arcgis-streets-tile-get/>). Its tiles are 512 px PNGs on
the same grid as a 256 px pyramid one level down ("zoom levels are 1 less"), so LightCraft fetches the 512 px
tile once and cuts the four 256 px tiles it holds out of it; at zoom 0 it scales the world tile down. The same
fetch queue as for OpenStreetMap applies (two requests at a time, backoff, cache with the server's
`Cache-Control`). The keyless `services.arcgisonline.com` / `server.arcgisonline.com` endpoints are not used:
Esri's terms summary (<https://www.esri.com/content/dam/arcgisonline/docs/tou_summary.pdf>, April 21, 2025)
allows them only with Esri software or an ArcGIS subscription.

**No imagery.** The static tiles service has no satellite imagery style (only `arcgis/imagery/labels`, a
labels overlay), and Esri's `arcgis/topographic` and `arcgis/imagery` styles exist only as vector styles, which
this renderer can't draw. Earlier builds of this branch offered World Imagery and World Topographic Map from the
keyless endpoints; a library saved with World Imagery opens on OpenStreetMap (its saved value can't be read
any more). Outdoor is Esri's raster topographic style.

**Credit.** While an Esri style is shown the map's credit is "Powered by Esri" followed by the style's data
credits, taken from the style's metadata (`…/arcgis/<style>/static?f=json`, its `copyrightText`), fetched once
per style with the key. The answer is checked: at most 64 KiB, JSON, one line of plain text of at most 400
characters, no markup. Until it arrives, or when it fails, the credit is the providers the service's
documentation lists: "Powered by Esri | Esri, TomTom, Garmin, FAO, NOAA, USGS, © OpenStreetMap contributors,
and the GIS User Community". The service's page says: "Applications that use this service must display both
basemap and data attribution."

**Terms: what was checked and what wasn't.** Read on 2026-11-15: the static tiles pages above (tile URL, 512
px PNG, zoom 0–22, `token` parameter, the privilege, "2 million free then $0.15 per 1,000 tiles", metadata
calls free) and <https://developers.arcgis.com/documentation/security-and-authentication/api-key-authentication/>
(API keys "are typically embedded directly into client applications", usage "is billed to the ArcGIS
subscription … associated with the developer's account who created the key"). Not verified, because the pages
were not readable: Esri's attribution guide (<https://developers.arcgis.com/documentation/esri-and-data-attribution/>
returned an empty page) and the ArcGIS Location Platform Agreement
(<https://www.esri.com/content/dam/esrisites/en-us/media/legal/platform/platform-legal.pdf>), so whether its
terms limit keeping tiles in a local cache is not confirmed. Your key, your account: read those terms before
use.

**Custom templates.** A custom tile source (`map.tileSource {urlTemplate, attribution}`) may carry your own
key in its URL, for any provider, on your own responsibility. It is stored as you typed it in `prefs.json`
(it is the source's URL), and it stays checked: `https://` only, `{z}`, `{x}` and `{y}` each once, at most
512 characters.

**Other keyless providers (checked, none added).** CARTO's free basemaps are for non-commercial use only;
OpenFreeMap serves vector tiles only, which this renderer can't draw. OpenStreetMap stays the default and
OpenTopoMap the other keyless choice.

## Privacy

The tile server sees which tiles you look at (so roughly which places), your IP address and the
User-Agent above. Nothing else leaves the machine: no photo, place name or coordinate is sent except as the
tile `z/x/y` in the URL. Reverse geocoding (place names from GPS) is offline (`metadata.reverseGeocode`,
GeoNames). Choose Offline, or untick *Load map tiles from the internet*, to fetch nothing. Recorded tracks
and trips stay in the library and go only to the sync you set up ([sync.md](sync.md#recorded-tracks)).

## Commands

| Command | |
|---|---|
| `view.map {lat?, lon?, zoom?, place?, fit?}` | show the Map; look at a position, a place by name, or fit the photos |
| `map.points {zoom?, cell?, bbox?, ids?}` | the visible located photos grouped as markers (what the map draws), for agents and scripts |
| `map.bounds` | the box around the visible located photos |
| `map.route {ids?, stopRadius?, gapHours?, arcKm?, detail?}` | an [estimated route](#estimated-routes) through the located photos by capture time: routes, stops, legs (distance, speed, mode) and their lines |
| `map.path {ids? \| album? \| trip?, fromMs?, toMs?, tracks?, privacyTrim?, stopRadius?, gapHours?, arcKm?, detail?, stopMinutes?, maxPoints?}` | [one path](#recorded-and-estimated-paths): recorded where a stored track covers the time, estimated elsewhere, with stops, the photos placed on it, stats and the privacy trim |
| `photo.autoTagTracks {ids?, tracks?, offset?, maxGap?, near?, replace?, dryRun?}` | positions (with `near`, also place names) for photos from the [stored tracks](#auto-tag-from-the-recorded-tracks) by capture time; one undo step. `library.import`'s `tracks` does it for the photos it adds |
| `map.place {query}` | what a place name means (city, region, country) with the box that shows it |
| `photo.place {id?}` | a photo's GPS position and the place it is in, in words |
| `map.tileSource` | `{}` reports the source; `{id: "osm" \| "opentopomap" \| "esri-streets" \| "esri-topo" \| "offline"}`, `{offline: true \| false}`, or `{urlTemplate, attribution, maxZoom?, id?}` sets it (saved in `prefs.json`); the Esri styles need a key → `{…, esriKeySet}` |
| `map.setEsriKey` | `{key}`: sets your ArcGIS API key (`""` or null removes it); shape-checked only, never journaled or reported → `{esriKeySet, notice}` |
| `map.providers` | The sources offered now, with credit and max zoom |
| `map.cacheInfo` | `{bytes, tiles, capBytes, dir}` of the tile cache |
| `map.clearCache` | Deletes every cached tile |
| `map.state` | The view, the pins drawn (with how many of their photos are selected), counts, a pin move or a drop in progress (app only; see Map view) |
| `map.fit` | Fit the view to the photos with a position (app only) |
| `map.setView` | `{lat?, lon?, zoom?}`: centre and zoom; lat −90…90 (shown within ±85.05°), lon wrapped, zoom 0…24 shown within the source's own range (`zoom: 22` on OpenStreetMap shows 19); anything else is refused (app only) |
| `map.zoomIn` / `map.zoomOut` | One zoom level in / out (app only) |
| `map.search` | `{query, limit?}`: typed coordinates → `{coordinates: {lat, lon}}`; else the places whose name starts with the query (then those with a later word that does), most populous first, from the offline place names → `{places: [{name, state, country, iso, lat, lon, population}]}`; at most 200 characters, no control characters |
| `map.find` | `{query}`: centres the map on the first place `map.search` finds and shows the search pin; `""` removes the pin (app only) |
| `map.lockMarkers` | `{on?}`: Lock Markers on / off, toggles without `on` (app only) |
| `map.locationFilter` | `{mode?}`: the location filter (visible, tagged, untagged, none) and its counts (app only) |
| `photo.setGps` | `{ids?, lat, lon}`: sets the position of the photos (default: the selection), one undo step; lat −90…90, lon wrapped into −180…180; unknown ids are refused |
| `photo.removeGps` | `{ids?}`: removes the position of the photos (default: the selection), one undo step; unknown ids are refused; `photo.clearGps` is its older name |
| `map.copyCoordinates` | `{id?}`: keeps the photo's position (default: the active photo) for Paste Coordinates and copies it as text; refused for a photo without one (app only) |
| `map.pasteCoordinates` | `{ids?}`: gives the photos (default: the selection; with Lock Markers on, its photos without a position) the copied position, one undo step (app only) |
| `track.create {points? \| data?, name?, source?, device?, tz?}` | store a [recording](#recorded-tracks) (`[[tMs, lat, lon, ele?, acc?, seg?]]`, or a packed track) as a session: its chunks, what was left out, the document's size |
| `track.import {gpx? \| path?, name?, tz?}` | a GPX file as one session (every track and segment of it), as `track.create` plus the file's track and untimed point counts |
| `track.list {fromMs?, toMs?, chunks?}` | the stored sessions (start, end, points, distance, climb, box, chunks, `unreadable`), the document's size and limits |
| `track.get {session \| id, points?, maxPoints?, fromMs?, toMs?}` | one session (or one chunk), with its points on request: at most `maxPoints` (4000), both ends and both sides of every break kept |
| `track.lines {maxPoints?, bbox?, sessions?}` | every session's line at once, simplified by shape (200 points each by default), only those whose box meets `bbox` when given: a map of all the tracks asks for the world coarsely, then for what is on screen in more detail |
| `track.rename {session, name}`, `track.delete {session}` | rename (empty clears) or delete a session, on every device through the sync |
| `track.export {session \| sessions, privacyTrim?, name?, path?}` | sessions as GPX 1.1 text, or written to `path`; `privacyTrim` (`true`, `false` or metres) defaults to the setting |
| `tracking.settings {trim?, trimRadiusM?}` | the privacy trim for exports, read (no params) or set; shared by the person's devices |
| `trip.create {name, albums?, photos?, people?, range?, photosInRange?, tracks?, cover?}`, `trip.fromAlbum {album, name?}` | a new [trip](#trips) (`limit:` past 500); answers as `trip.get` |
| `trip.update {id, …}`, `trip.link`, `trip.unlink {id, album \| ref}`, `trip.delete {id}` | change a trip (`null` clears a field), link or unlink an album, delete it with its notes |
| `trip.addPhotos {id, photos}`, `trip.removePhotos {id, photos}` | photos added to a trip one by one, or taken out (by photo id; kept by content hash) |
| `trip.list {peek?}`, `trip.get {id}`, `trip.photos {id}` | the trips (photos, albums and notes counted, the span; with `peek`, what a list shows of each: a few photos, the note it opens with, its points, where it begins and whether it has a map, so one command draws every row), one trip with its linked albums resolved, its tracks, people and cameras, a trip's photos |
| `trip.toAlbum {id, name?}` | a new album with the trip's photos (one undo step) |
| `trip.note.add {trip, text, tMs?, lat?, lon?, photo?}`, `trip.note.update`, `trip.note.delete`, `trip.notes {trip}` | a trip's notes (`limit:` past 1500), by time |
| `album.ref {id}`, `album.resolve {ref}`, `album.trips {id}` | an album's sync-stable reference, the album a reference names here (or `{id: null}`), the trips that link an album |

`ui.inspect` → `map` reports the camera and what the map drew; `map.state` and its widgets are
listed with each part of the view above.

The tile core (Web Mercator maths, source checks, cache, fetch queue) and the pin clustering are ported
from PR #797, and the pin moves, Lock Markers, Remove GPS Coordinates and the sidecar GPS rule from PR #810,
both by Jason Baldwin.

## Platforms

One implementation (`crates/ui-egui/src/panels/map.rs` and `panels/map/`) serves all of them; only fetching tiles
differs: desktop and iOS use the engine's tile service with the disk cache (`crates/engine/src/map/service.rs`); the
web build uses the browser's `fetch` and its cache (`apps/lightcraft-web/src/tiles.rs`). The gazetteer adds about 1.5 MB to the app
(the web bundle too).

## Not yet

A recorded track or an estimated route drawn
on this app's Map (`track.get`, `map.route` and `map.path` give the data, `map.path` made for a native (non-Rust)
frontend's map; the desktop and web Map don't draw them yet), recording a track in the egui apps, showing trips in the egui apps, satellite layers, and checking the Map in a browser and on an iPhone (it is tested headlessly on the desktop UI and
type-checked for wasm and iOS).
