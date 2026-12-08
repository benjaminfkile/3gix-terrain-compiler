# 3gix-terrain-compiler

A 3GIX compiler module that builds the matter of one frame from elevation data, plus the tool that cuts the elevation grid into source tiles. See the 3GIXHub architecture docs (`space-model.md`, `client-compute.md`, `matter-format.md`).

The module implements item 2 of the v2 milestone (`docs/universe/first-universe.md` in the hub repository): attached exclusively to the third planet's frame (frame 4 of the system module's registry; the layer config chooses the frame), it builds that frame's whole matter, solid rock up to the elevation surface on the WGS84 ellipsoid with the Preliminary Reference Earth Model's density below, and no water: the water compiler's sheet lies on it. The tiler implements the source data side of `client-compute.md` section 5: it cuts one pyramid of heights above the WGS84 ellipsoid from the Copernicus GLO-30 digital elevation model on land and the GEBCO global grid under the oceans, with the EGM2008 geoid added, the ground dug under lakes, rivers, and the sea, and the rock put under the ice, from the water compiler's tiles (and can still cut a GEBCO only pyramid).

Compilers are allowed to know what things are. This one knows it builds a planet's crust and interior; nothing it emits says so.

## Crates

| Crate | What it is |
|---|---|
| `crates/terrain-tiles` | The tile format, shared by the tiler and the module: grid geometry, tile bytes and ids, nearest sample and bicubic interpolation across tile edges. Builds for `wasm32-unknown-unknown`. |
| `crates/terrain-tiler` | The native CLI that cuts the source data into tiles and uploads them to a hub. It reads the water compiler's tiles through `water-tiles`. |
| `crates/terrain-module` | The module: library crate `terrain_module` (cdylib: the WebAssembly module; rlib: the CLI and the tests) and binary `terrain-module`. |
| `tools/tiles-wasm-check` | The determinism digest of `terrain-tiles` as a WebAssembly export, run under Node by `scripts/ci.sh`. |

`gx-core` and `gx-module-guest` come from GitHub, pinned by revision in the workspace `Cargo.toml`. The tiler (only the tiler; the module does not) uses `water-tiles` from `https://github.com/benjaminfkile/3gix-water-compiler`, pinned at revision `cd7734a2a0c607f63066c8b43bacc1f7463256cf` of its `grunt` branch (fine tiles of version 2, depth in steps of 0.1 m; the state map of version 2, with the coarse state; classes 5 and 6, land ice and floating ice). The zstd crates are locked exactly as the core library locks them, and `scripts/ci.sh` checks that.

## The module

One request in (`client-compute.md` section 4), one section out. The origin and the span are ignored.

- **`registry`**: the empty registry. The system module declares the frame; this module only fills it.
- **A cell of the frame**, depth 0 to 21, resolution 32 at every depth, in matter format 3. Each sample averages 4 x 4 x 4 stratified points, exactly as the system module samples its balls. A point is solid when its height above the ellipsoid is at or below the elevation surface there, vacuum above.
- **Occupancy** (`matter-format.md` section 3.3) is the share of the sample below the elevation surface: a linear ramp of the height of the sample's center below the bicubic elevation surface, twice as wide as the sample reaches along the vertical, clamped to 0 and 1. Interior samples have occupancy 1. Both samples next to the surface lie on the ramp, so occupancy is linear in the distance to the surface there and its 0.5 level, which is where the renderer draws the surface, lies on the elevation surface between sample centers: `tests/terrain.rs` checks that along vertical lines through cells at depths 10, 14, and 17 the 0.5 crossing lies within a tenth of a sample spacing of the bicubic elevation (the worst is under 1e-6 spacings, the rounding of the stored `f32`). Density is the occupancy times the mean density of rock at the sample's 64 points. Temperature and albedo are density-weighted means over the points counted as rock: in a sample with occupancy strictly between 0 and 1, the points inside the surface; in a sample with occupancy 1, all of them. Material: state solid, albedo 0.3 / 0.28 / 0.25 at or above the ellipsoid and 0.2 / 0.2 / 0.22 below it, roughness 0.9, attenuation 0 (opaque).
- **Geodesy** (`geodesy.rs`). Body z is the pole and body x points at the prime meridian, as the system module's registry orientation says. Latitude, longitude, and height come from Bowring's method with three iterations and a written-out inverse tangent (`gx_core::detmath` has none), from `+`, `-`, `*`, `/`, and `sqrt` only.
- **The surface** (`plan.rs`, `surface.rs`). Bicubic (Catmull-Rom) interpolation of one pyramid level, the coarsest whose equatorial spacing is no larger than the cell's sample spacing: level 10 for depths 0 to 5, then one level finer per depth, level 0 from depth 15. Where a fine tile does not exist (open ocean, see Tile format), the stencil reads the next coarser level that has one, down to level 4, which covers the globe. Below the data's spacing (about 29 m on land, about 463 m under the oceans) the surface is that smooth interpolation; nothing is invented. Elevations are heights above the WGS84 ellipsoid: the tiler adds the EGM2008 geoid height to GLO-30 and GEBCO when it cuts (see Cutting). The module reads tiles of version 1 (whole meters) and version 2 (half meters); the tiles of one pyramid are one version, and a stencil that meets two is an error.
- **The interior** (`interior.rs`). Density: the PREM piecewise polynomials (Dziewonski and Anderson 1981), evaluated at the point's ellipsoidal radius scaled to the model's 6371 km, with the model's ocean layer replaced by its upper crust. Temperature: 288 K at the surface, along a geotherm through 1600 K at 100 km, 1830 K at 410 km, 1960 K at 660 km, 2600 K at 2700 km, 4000 K at the core boundary (2891 km), and 6230 K at the inner core boundary, held below; the sources are in the module docs.
- **Sources.** `gx_sources` lists the tiles of the chosen level that the bicubic stencil can read anywhere in the cell's latitude and longitude range, the neighbors the interpolation needs included, and, where some of those do not exist, the existing tiles of each coarser level until the range is covered. Which fine tiles exist is the presence map `crates/terrain-module/data/glo30-presence.bin`, written by `terrain-tiler glo30-finish`; it must be the map of the manifest the layer uses, so a new cut is a new module version. A cell entirely more than 11 km below the ellipsoid lists none and is filled from the profile alone; a cell entirely more than 9 km above it lists none and is empty. A cell over a pole spans every longitude and lists every tile of its rows.
- **The frame record.** The module is module ABI v2 (`client-compute.md` sections 4.1 and 10). Its layer reads one input, the record of the frame it fills (`matter-format.md` section 11), and the module fills the frame that record names at the record's `root_extent`: it holds no frame id and no frame size of its own. Which frame is the layer config's choice (`attachment` and the frames slot name the same frame; `scripts/publish.sh` takes it as `GX_FRAME_ID`, default 4). `gx_inputs` returns an empty list. An empty record, or a number of records other than one, is a module failure with the reason. Keys of any other frame get empty sections and tiles.
- **Other keys.** Cells deeper than 21 and cells and surface tiles of every other frame are empty sections and empty tiles (the hub never directs them; an empty cell section of another frame carries the cube its key names at the record's `root_extent`, the only size the module knows). The registry key gets the empty registry and a frame key the empty record: the module declares no frame.
- **Mass.** With the fixture tiles, the matter at depth 3 adds up to 5.970e24 kg against the registry's 5.972e24 kg (0.04 percent low; the test requires 1 percent). The single depth 0 cell, 1.6e6 m per sample, gives 5.994e24 kg.

## Layer config

The matter depends on nothing but the key, the frame record, and the tiles, so the layer runs with `usesOrigin` false and its sections are shared by every space that runs the same module and manifest. It never changes, so `spanSeconds` is 0. It is attached to one frame alone and exclusively, so the system module's coarse ball is not directed there. Slot 0 of `inputs` is a frames slot with the system layer's record of the same frame (use the system layer's id for `"system"`). For the system module's frame 4:

```json
{
  "module": "<sha256 of target/module/terrain.wasm>",
  "sourceManifest": "<sha256 of out/manifest.bin>",
  "attachment": [4],
  "exclusive": true,
  "maxDepth": { "4": 21 },
  "spanSeconds": 0,
  "usesOrigin": false,
  "inputs": [{ "layer": "system", "frames": [4] }]
}
```

## Data source and license

The land elevation comes from the Copernicus DEM GLO-30 (30 m) with its water body mask, read from its public open data copy. Licence: the Copernicus DEM licence (its own text; use, change, and redistribution allowed, commercial too). Credit: "produced using Copernicus WorldDEM-30 (c) DLR e.V. 2010-2014 and (c) Airbus Defence and Space GmbH 2014-2018 provided under COPERNICUS by the European Union and ESA; all rights reserved", and "The organisations in charge of the Copernicus programme by law or by delegation do not incur any liability for any use of the Copernicus WorldDEM-30"; both pass on to whoever receives the tiles.

The geoid heights that put GLO-30 and GEBCO on the ellipsoid are the EGM2008 geoid (NGA), read from the water compiler's cut of it (coarse kind 1). Licence: no licence text on the page (archived copy read); a work of the United States government. Credit: Pavlis et al. 2012.

The mean sea surface that caps the sea floor is the DTU21 mean sea surface, read from the water compiler's cut of it (coarse kind 2). Licence: CC BY 4.0. Credit: Andersen 2022, doi 10.11583/DTU.19383221.v2.

Which samples are lakes, rivers, or sea, and the lakes' and rivers' surfaces, come from the water compiler's fine tiles, cut from the GLO-30 water body mask and elevation with the EGM2008 geoid added (credits above).

The seafloor (and land where GLO-30 has no tile) comes from the GEBCO global grid (General Bathymetric Chart of the Oceans), the 15 arcsecond grid in its NetCDF4 form, published by the GEBCO Compilation Group under the International Hydrographic Organization and the Intergovernmental Oceanographic Commission of UNESCO. The grid is in the public domain and may be used free of charge, including commercially, provided its source is acknowledged. Acknowledge it as "GEBCO Compilation Group (year) GEBCO year Grid", with the release year of the grid you cut, and keep that acknowledgement with anything built from the tiles. The grid is not for navigation. This repository holds no GLO-30 or GEBCO data: the tiles are cut on your machine and stored on your hub, and the committed fixture tiles are synthetic.

The interior density is the Preliminary Reference Earth Model: A. M. Dziewonski and D. L. Anderson (1981), Physics of the Earth and Planetary Interiors 25, 297 to 356.

## Tile format

The full definition is in the module docs of `terrain-tiles` (`grid` and `tile`). In short:

- **Grid.** Equirectangular in geodetic latitude and longitude, cell centered: data row `r` (first row northernmost) is centered on latitude `90 deg - (r + 1/2) s`, data column `c` on longitude `-180 deg + (c + 1/2) s`. The module's grid (`Grid::GLO30`) has `s = 0.9375 arcseconds` (691200 rows, 1382400 columns); the GEBCO grid (`Grid::GEBCO`) has `s = 15 arcseconds` (43200 rows, 86400 columns). No sample sits on a pole or on the antimeridian.
- **Levels.** Level 0 has the data's spacing; level `k` has `2^k` times it. GLO-30 tiles are 960 x 960 samples, so a level `k` tile spans `2^k / 4` degrees, and levels run to 10 (the first that covers the globe in at most 2 x 1 tiles); level 4 has GEBCO's spacing. GEBCO tiles are 240 x 240, levels 0 to 8. A tile's size follows from its byte length.
- **Fine levels.** Levels 0 to 3 of the GLO-30 pyramid hold a tile only where some sample of it is not ocean (land, lake, river, or ice) and the water compiler's state there is not coarse; level 4 and up cover the globe. Level 4 is the mean of level 3 where that tile exists, the rock or the sea floor from the water compiler's level 4 sample in a coarse place, and GEBCO plus the geoid, capped below the sea surface, sample for sample elsewhere (see Cutting). The presence map (`terrain_tiles::presence`, magic `3GTP`) is one bit per level 0 tile; a coarser fine tile exists when one of its children does.
- **Coarser levels.** Each sample is the mean of the 2 x 2 samples below it, in integer arithmetic, rounded half away from zero. Columns past 180 degrees wrap. Rows past the south pole repeat the last row that touches the globe.
- **Bytes.** One zstd frame (level 9) of: `"3GTE"`, version `u16` (1 or 2), level `u8`, reserved `u8` 0, row `u32`, col `u32`, then the tile's stored values (960 x 960 or 240 x 240), north row first, west column first. Everything little-endian. Version 2, which the GLO-30 cut writes: `u16` values in half meter steps, the height above the WGS84 ellipsoid being `value * 0.5 - 12000` meters (-12000 m to 20767.5 m). Version 1, which still decodes (and which the GEBCO only `cut` still writes, heights above mean sea level): `i16` whole meters. Readers work in the stored values (the mean of four is integer arithmetic on them) and give meters as `f64`.
- **Size.** Version 2 tiles are larger, the half meters being more entropy: the same synthetic band (32 level 0 tiles of `synth::elevation` plus a smooth 40 to 50 m geoid, cut in session on 2026-12-07) took 263629 bytes per tile in version 1 and 295806 in version 2 (12 percent more).
- **Id.** `(level << 48) | (row << 24) | col`.

Angles in the API are radians. `Grid::position`, `Grid::bicubic_tiles`, and `Grid::tiles_for_region` say where a point falls and which tiles it needs. `nearest` and `bicubic` (Catmull-Rom) read elevations from tiles the caller supplies. Only `+`, `-`, `*`, `/`, and `floor` are used, so native code and WebAssembly agree bit for bit. `scripts/ci.sh` proves it: it computes a digest over encoding, decoding, and interpolation of tiles of both versions natively and under Node and requires the two to match.

## Cutting

The module's pyramid:

```sh
cargo build --release -p terrain-tiler
sh scripts/glo30.sh WORK_DIR GEBCO_grid.nc WATER_DIR out [--keep-raw]
cp out/presence.bin crates/terrain-module/data/glo30-presence.bin
```

**Order of work.** The water compiler's tiler goes first, into `WATER_DIR`: its geoid (`water-tiler geoid`, coarse kind 1), its sea surface (`water-tiler sea-surface`, coarse kind 2), the land-water bands (`water-tiler land-water-band`, which writes the band's fine tiles and, last, `fine-bands/{band}.entries` with the state of each level 0 fine tile), and, for any band that has a coarse place (the inside of an ice sheet), its `land-water-finish`, which writes the level 4 fine tiles that are the only water values there. Then this band. So with ice the water directory must be finished, every water band cut and `land-water-finish` run, before the bands with coarse places are cut here (in practice: the whole water cut first, then `scripts/glo30.sh`); bands without coarse places may still be cut right after their water band. `glo30-band` refuses to run without `--water WATER_DIR`, refuses a band whose states are unknown (it reads them from `WATER_DIR/tiles/fine/state.3gwm` when the water directory is finished, else from the band's `fine-bands/{band}.entries`), and, before any work, refuses a band with a coarse place whose level 4 water tile is missing, with a message naming the tile and saying to run `land-water-finish` first. Both scripts keep raw tiles in `WORK_DIR/band-N`: run the water compiler's `scripts/land-water.sh` with `--keep-raw` through its finish, then this script on the same `WORK_DIR`, and only one download is needed; `--keep-raw` here leaves a band's raw tiles for the water tiler.

The script goes through 45 bands of 4 degrees of latitude, north first. For each it downloads that band's raw GLO-30 tiles (DEM and water body mask) into `WORK_DIR`, cuts them with `terrain-tiler glo30-band ... --water WATER_DIR`, and deletes them unless `--keep-raw` is given, so the raw set (about 1 TB) never sits on disk whole. The cutter holds one 4 degree block of raw tiles at a time. Then `terrain-tiler glo30-finish` builds levels 5 to 10, `presence.bin`, `manifest.bin`, and `summary.json`. Rerun the script to resume: done bands (`out/bands/{band}.entries`) are skipped, and a band in progress downloads only what is missing.

**Values** (heights above the WGS84 ellipsoid). With `N` the EGM2008 geoid height at the sample (coarse kind 1, bilinear) and `W` the water compiler's stored fine sample at the same level 0 row and column (the fine grid is this grid exactly; `water.rs` tests it), a level 0 sample is:

- dry land (`W` class 0, class 4, streams, which stay dry land for now, and class 5, land ice, whose thickness is 0, not known): the GLO-30 bilinear height plus `N`;
- lake or river (`W` class 2 or 3): `W`'s surface minus the depth, the stored depth when it is known and 3 m when it is 0 (unknown), so the bed and the water compiler's surface agree exactly;
- land ice of known thickness (`W` class 5, depth not 0; `W`'s surface is the top of the ice above the ellipsoid and its depth the thickness): the rock, `W.surface - depth`;
- floating ice (`W` class 6): the sea floor as under open ocean (GEBCO plus `N`, capped below the mean sea surface, as below), but never higher than 1 m below the underside of the ice, `W.surface - depth - 1 m`; a floating ice sample counts as not ocean, so its tile is kept;
- ocean (`W` class 1), and wherever GLO-30 has no height: the GEBCO bilinear height plus `N`, but never higher than 1 m below the DTU21 mean sea surface there (coarse kind 2, bilinear), so where GEBCO says land inside the ocean mask the bed is the sea surface minus 1 m;
- rounded to half meters, half away from zero; a height bounded by ice (the rock, and the floor where the underside caps it) is rounded down instead, in integer millimeters, to the half meter at or below it, so the rock is never above the top of the ice and the floor under floating ice is always at least 1 m below its underside.

A level 0 tile is kept when one of its samples is not ocean. Coarser levels are the mean of four as before; a level 4 sample with no fine tile under it is the GEBCO sample there plus `N`, capped 1 m below the mean sea surface in the same way.

**Coarse places.** A level 0 tile whose state in the water compiler's map is coarse (version 2 of the map: the inside of an ice sheet, where nothing is stored below level 4 and what is there is what level 4 says) is not cut at levels 0 to 3: it is not written, the entries and the manifest do not list it, and the presence map says no fine tile there, as for open ocean, so the module's stencil falls to a coarser level there, to level 4 at most. A level 4 sample in a coarse place is computed from the water compiler's level 4 sample `W4` there (`tiles/fine/4/{row}/{col}.3gwf` of the water directory), with the GEBCO sample, `N`, and the mean sea surface at the level 4 sample center, in place of the mean of level 3: under land ice of known thickness the rock `W4.surface - depth`; under floating ice the GEBCO sample plus `N`, capped 1 m below the mean sea surface and 1 m below the underside; under ocean the capped GEBCO sample; a lake or river bed as at level 0; anything else (land ice of unknown thickness, dry land) the GEBCO sample plus `N`, never above the top of any ice there. A level 1 to 3 tile whose children are all coarse is coarse and absent. A level 1 to 3 tile with some coarse children and some cut ones is cut: a cut child's quarter is the mean of four as usual, and a coarse child's quarter takes, for its sample `(r, c)` of level `k` (lattice row and column of that level), the level 4 value above at sample `(r >> (4 - k), c >> (4 - k))` of level 4, the rule the water compiler uses for its own tiles and its sampler; it is kept when a cut child is. A cut of a box skips coarse tiles and builds no level 1 to 4 tile, so it needs no level 4 water tile.

`tests/ice.rs` checks these rules on one whole band of the real grid over a synthetic water directory (one level 4 block with dry land, a lake, a glacier, a stream, an ice sheet edge of stored tiles next to coarse places, floating ice over a floor GEBCO puts above its underside, and open ocean; of its 256 level 0 tiles 15 are cut, 129 coarse, and 112 all ocean): every written sample of levels 0 to 4 against an independent computation, the coarse tiles absent from disk, the entries, and the presence map, the bounds under the ice, a cell compiled by the module across the border of a cut tile and a coarse place, the same bytes on 1 and 4 threads, and the error for a missing level 4 water tile.

**A box over an existing planet.** To look at a test area without cutting the planet again:

```sh
terrain-tiler glo30-band BAND RAW GEBCO out --water WATER_DIR --box LAT_MIN,LAT_MAX,LON_MIN,LON_MAX
terrain-tiler box-finish out --box LAT_MIN,LAT_MAX,LON_MIN,LON_MAX
terrain-tiler merge-manifest BASE_MANIFEST out NEW_MANIFEST
```

With `--box` the band cuts only the level 0 tiles touching the box, writes all of them (so their parents can be built), records them in `out/box-bands/{band}.entries`, and does not mark the band done. The water directory may then be a box cut too: where its band's states are not written, a fine tile on disk is stored and one that is not is uniform, dry where the nearest raw GLO-30 pixel is land and ocean elsewhere (the water tiler's own rule for a sample). `box-finish` builds levels 1 to 3 for the tiles touching the box whose four children were all cut, and writes `out/box.entries`: the ids and hashes of the kept level 0 tiles and those levels. `merge-manifest` writes the base manifest with those entries replaced or added and prints its hash. Upload the new tiles and use that manifest for the layer to see the area over the existing planet. Levels above 3 keep the base's values, so far views do not change; and the module reads a fine tile only where its compiled presence map says one exists, so a box adds detail only where the base planet already had land tiles.

A GEBCO only pyramid (`Grid::GEBCO`):

```sh
target/release/terrain-tiler cut GEBCO_grid.nc out
```

The file must be the NetCDF4 grid: one `elevation` variable of `i16`, 43200 x 86400, with `lat` and `lon` coordinate variables. The tiler checks the shape, the type, and the first and last coordinates before it cuts. Latitude may ascend (the dataset's file stores the south row first) or descend; tiles are always north first. HDF5 is built from source with zlib (`hdf5-metno` with `static` and `zlib`), so no system package is needed. Only a C compiler and CMake are required.

Output:

```
out/tiles/{level}/{row}/{col}.3gte   every tile of every level
out/manifest.bin                     the source manifest (client-compute.md 5.1)
out/summary.json                     counts and bytes per level, manifest hash, elevation range
```

The cut is deterministic: the same file always gives the same bytes, whatever the thread count. It is resumable: if you run it again, tiles already on disk with the right hash are not rewritten, and damaged or missing ones are. It streams: the grid is read one band of 240 rows at a time, and each level keeps at most two full-width rows of tiles in memory (about 250 MB at most for the full grid).

`--grid ROWSxCOLS` cuts a grid of another shape, and `terrain-tiler synth FILE ROWS` writes a synthetic grid in the same layout. The tests and the timing below use these.

## Uploading

```sh
GX_HUB_URL=... GX_API_KEY=... target/release/terrain-tiler upload out
```

For each tile in the manifest: read it, check it against the manifest, then `HEAD /source/{hash}` and `PUT /source/{hash}` unless the hub already has it. Tiles with identical bytes go up once. Then the manifest goes up with `PUT /source-manifest`, unless `HEAD /source-manifest/{hash}` says it is stored. The tool prints progress and the manifest hash. The key needs the admin capability. See `.env.example`.

## Publishing

Cut the grid and upload the tiles first (the two sections above); `upload` prints the manifest hash. Then

```sh
GX_HUB_URL=... GX_API_KEY=... GX_SPACE_ID=... sh scripts/publish.sh MANIFEST_SHA256
```

builds the module, uploads it (`PUT /module`, checking the returned hash), and puts layer `terrain` of the space (`PUT /space/{spaceId}/layer/terrain`) with the config above and the manifest hash from the argument. The key needs the admin capability. The variables come from the environment only; `.env.example` lists them.

## The module locally

```sh
sh scripts/build-module.sh                       # target/module/terrain.wasm, size and hash
cargo run --release -p terrain-module -- sources 4-16-40979-32775-32774
cargo run --release -p terrain-module -- describe 4-16-40979-32775-32774 --fixture
cargo run --release -p terrain-module -- describe KEY --tiles out/tiles
cargo run --release -p terrain-module -- compile KEY --tiles out/tiles --out cell.bin
cargo run --release -p terrain-module -- cell LAT_DEG LON_DEG HEIGHT_M DEPTH
cargo run --release -p terrain-module -- bench 21 KEY... --fixture
```

`--tiles` reads the tiles the tiler wrote; `--fixture` uses the synthetic fixture world. `cell` prints the key of the cell holding a place. `bench` makes or reads the tiles once, then times what `gx_compile` does (decode the tiles, compile, encode, validate) the given number of times per key and prints the median, minimum, and maximum.

## Conformance

`conformance/module/` holds twelve vectors (`NAME.request.bin`, `NAME.frames.bin`, `NAME.input-list.bin`, `NAME.tiles.bin`, `NAME.inputs.bin`, `NAME.sha256`; the frame bytes are the system module's record of frame 4, built from the values it declares, `fixture::record`) and `index.json` saying what each covers: the registry, cells at depths 0, 3, 6, 8, 9, 11, 12, 14, 16, and 21, an interior cell, a coastline cell, a cell against a tile edge, the fixture summit, the fixture trench floor, and an empty cell above the surface. The tiles are fixture tiles, version 2 (half meters): real ids of the dataset's pyramid filled from a synthetic world (`crates/terrain-module/src/fixture.rs`), mostly flat seafloor, so each vector's tiles take at most a few kilobytes. `tests/conformance.rs` regenerates them and requires every file to match; `scripts/ci.sh` runs them through the built module with the core determinism harness, through module ABI v2, natively and under Node. After an intended change:

```sh
cargo run --release -p terrain-module -- conformance conformance/module
```

and review the diff. A change of any hash is a new module hash, so the layer must be published again. On the build container (10 cores, aarch64) regenerating takes 0.3 s (`time cargo run --release -p terrain-module -- conformance conformance/module`) and `cargo test --release -p terrain-module --test conformance` 0.4 s; the vectors carry 14 fixture tiles in all.

## Timing

The GLO-30 pyramid, cut on an Apple M4 (10 cores, 16 GB) with the raw tiles downloaded at about 30 MB/s: 45 bands in about 8 hours, mostly download, then 73 s for `glo30-finish`. It wrote 511374 tiles, 182 GB in all, 374832 of them level 0 tiles with land; the manifest is 24.5 MB, and elevations run from -10931 m to 8735 m (GLO-30's Everest summit pixel is 8737.8 m). The cutter's memory stays near 1 GB: one 4 degree block of raw tiles, about 20 tiles of 43 MB.

The GEBCO only pyramid, measured on the build container (10 cores, aarch64) with a synthetic grid of 8640 x 17280 samples (149 million, 1/25 of the full grid) written by `terrain-tiler synth`: the cut took 2.3 s and wrote 3470 tiles, 201 MB in all, about 58 KB per tile. Scaled to the full grid's 3.73 billion samples and 86459 tiles, that is about 1 minute of cutting and about 5 GB of tiles. HDF5 decompression of the real file may add some time, because the file is larger per sample than the synthetic one. Real relief compresses differently from the synthetic relief, so the true size could be anywhere from about half of that estimate up to the uncompressed bound of 10 GB.

### The module

One surface section, native release build, on the build container (10 cores, aarch64), fixture tiles and the module's own presence map, measured with

```sh
cargo run --release -p terrain-module -- bench 21 KEY... --fixture
```

over five surface cells per depth: the island plateau (0.3, -0.3 degrees), the summit (0.0479, 0.0521), a flat cell with land tiles (45.5, 7.3), the ramp across longitude 0 (0.5, 0.01), and open ocean (-20, -140), each the cell holding the fixture surface there (`terrain-module cell LAT LON HEIGHT DEPTH`). Each key ran 21 times; the table gives the median over the five keys of each key's median.

| Depth | Before (format 2) | After (format 3) | Faster |
|---|---|---|---|
| 10 | 56.4 ms | 12.4 ms | 4.5 x |
| 14 | 191.8 ms | 17.3 ms | 11.1 x |
| 17 | 122.8 ms | 13.5 ms | 9.1 x |

Every key is at least 4.5 times faster (from 4.5 times for the ramp at depth 10 to 17.5 times for open ocean at depth 17); the slowest after is 26.0 ms (depth 14, open ocean, 8 tiles, 411.5 ms before), inside the rendering contract's 50 ms (`rendering.md` section 5.2). Where the time went before, and what changed:

- Every sample visited its 64 points with the geodetic conversion and a bicubic read each, though only the samples on the ramp (about one in ten) need them. Now each sample's occupancy comes first, from its center. Occupancy 0 is vacuum without visiting its points; occupancy 1 is all rock with no elevation read, and its points need their height (for the albedo) only where the sample may reach the ellipsoid.
- Within a sample, points move between a few neighboring bicubic stencils, and the surface kept only the last one, so it read 16 lattice samples again at every move. It now keeps every stencil it reads, so each is read once per cell.
- Each point's interior density was computed twice, and the layer search started at the center of the body; it is now computed once per point and searched from the top.
- Of what is left, decoding the tiles takes 0.3 to 3.4 ms, encoding the section 2 to 3.4 ms, and validating it 0.4 ms.

The section bytes are the same as a plain format 3 port of the old sampler (occupancy added, nothing else changed) for all 25 keys above and all 12 conformance vectors. They differ only in samples with occupancy 1 on slopes steep enough that some of their points lie above the bicubic surface while the center lies more than half the ramp below it, which happens on the fixture coast (at most 74 samples of a cell at depths 11 to 15). Those samples now count all their points as rock for temperature and albedo, as their occupancy and density already did; temperature moves by at most 0.26 K and albedo by at most 0.0004, and density and occupancy do not change.

## Checks

```sh
sh scripts/ci.sh
```

The script runs fmt, clippy with warnings as errors, the zstd pin check, the WebAssembly builds of the tile crate and the module, the tile determinism check under Node, the core module determinism harness over `conformance/module` (native host and Node), the tests, and a dash check. The harness comes from the core checkout cargo fetched for `gx-core`, or from `GX_CORE_DIR` when set. Node must be on the path. The tests write their own synthetic grid files in the dataset's HDF5 layout. They compare every tile with an independent in-memory pyramid, pin golden hashes, and cover resuming, both row orders, the file checks, and upload against a stand-in hub. The module's tests cover the summit (rock to the fixture elevation within one sample spacing, vacuum above), the 0.5 occupancy crossing on the bicubic elevation surface at depths 10, 14, and 17, the join of two cells across a tile edge, the mass at depth 3 against the registry mass, compiling twice, the registry, frame keys, and other frames, the frame record (a different `root_extent` moves the cell geometry, a record of another frame and an empty record fail), cells beyond the elevation shell, and that the listed tiles cover every read near the poles, the antimeridian, and tile corners.
