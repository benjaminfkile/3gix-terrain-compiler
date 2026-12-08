//! Cutting the GLO-30 pyramid ([`Grid::GLO30`]): Copernicus GLO-30 on land,
//! GEBCO under the oceans.
//!
//! The raw GLO-30 set is about 26,450 one degree tiles of `f32` heights
//! (GeoTIFF, pixel is point, the north row at the tile's north edge, 3600
//! rows and a width that shrinks toward the poles), each with a water body
//! mask (`_WBM`, 0 land, 1 ocean, 2 lake, 3 river). Tiles exist only where
//! there is land. It is far too large to hold, so it is cut band by band:
//! [`cut_band`] cuts one band of four degrees of latitude (one row of
//! level 4 tiles) from the raw tiles of that band on local disk, and
//! [`finish`] builds the coarse levels, the presence map, the manifest, and
//! the summary once every band is done. A driver downloads a band, cuts it,
//! and deletes it before the next (`scripts/glo30.sh`).
//!
//! # Values
//!
//! Heights above the WGS84 ellipsoid, in version 2 tiles (half meters,
//! [`terrain_tiles::tile`]). With `N` the geoid height at the sample (the
//! water compiler's coarse kind 1, bilinear) and `W` the water compiler's
//! stored fine sample at the same level 0 row and column ([`crate::water`];
//! the fine grid is this grid), a level 0 sample (15/16 arcsecond, cell
//! centered as in [`terrain_tiles::grid`]) is
//!
//! - dry land (`W` class 0, class 4, streams, and class 5, land ice, of
//!   thickness 0, not known): the bilinear interpolation of the four
//!   GLO-30 pixels around it (across tile edges where the neighbor tile is
//!   in the band; clamped to the tile's edge pixels otherwise) plus `N`;
//! - lake or river (`W` class 2 or 3): `W`'s surface minus the depth, the
//!   stored depth or [`UNKNOWN_DEPTH`] where it is 0 (unknown);
//! - land ice of known thickness (`W` class 5, depth not 0): the rock,
//!   `W`'s surface (the top of the ice) minus the thickness;
//! - floating ice (`W` class 6): the sea floor as under open ocean (below),
//!   but never higher than [`SEA_FLOOR_MARGIN`] below the underside of the
//!   ice, `W`'s surface minus the thickness;
//! - ocean (`W` class 1), and where GLO-30 gives no height: the bilinear
//!   interpolation of the four GEBCO samples around it plus `N`, never
//!   higher than [`SEA_FLOOR_MARGIN`] below the mean sea surface (coarse
//!   kind 2, bilinear);
//!
//! rounded to half meters, half away from zero, except that a height
//! bounded by ice (the rock, the cap under floating ice) is rounded down,
//! in integer millimeters, to the half meter at or below it, so the rock
//! is never above the top of the ice and the floor never less than 1 m
//! below the underside.
//!
//! A level 0 tile exists when one of its samples is not ocean (floating ice
//! counts as not ocean: its floor comes from the ice)
//! ([`terrain_tiles::presence`]). Levels 1 to 3 are built from the one
//! below by the mean of four of the stored values, over every sample
//! (computed whether its tile is kept or not), and a tile is kept when one
//! of its children is. A level 4 sample is the mean of its four level 3
//! samples when their level 3 tile exists, and otherwise the GEBCO sample
//! at the same place (level 4 has GEBCO's spacing exactly) plus `N`, capped
//! as at sea. Levels 5 and up are built from level 4 by the mean of four
//! ([`terrain_tiles::grid`]).
//!
//! # Coarse places
//!
//! A level 0 tile whose state in the water compiler's map is coarse (the
//! inside of an ice sheet, where the water compiler stores nothing below
//! level 4) is not cut: it is not written, not in the entries, and not in
//! the presence map, as open ocean, so the module's stencil falls to a
//! coarser level there. A level 4 sample in a coarse place is computed
//! from the water compiler's level 4 sample `W4` there (the GEBCO sample
//! and `N` and the sea surface at the level 4 sample center) in place of
//! the mean of level 3: the rock `W4.surface - depth` under land ice of
//! known thickness; under floating ice the GEBCO sample plus `N`, capped
//! 1 m below the mean sea surface and 1 m below the underside; under ocean
//! the capped GEBCO sample; a lake or river bed as at level 0; anything
//! else (land ice of unknown thickness, dry land) the GEBCO sample plus
//! `N`, never above the top of any ice. A level 1 to 3 tile whose children
//! are all coarse is coarse and absent. One with some coarse children and
//! some cut ones is built: a cut child's quarter is the mean of four as
//! usual, a coarse child's quarter takes sample `(r, c)` of level `k` from
//! the level 4 value above at `(r >> (4 - k), c >> (4 - k))` (the rule the
//! water compiler's sampler and tiles use). It is kept when a cut child is
//! kept.
//!
//! The level 4 water tiles exist only once the water directory is finished
//! (the water tiler's `land-water-finish`), so a band with coarse places
//! needs that; [`cut_band`] checks every level 4 water tile its coarse
//! places need before any work and fails with a message that says so. A
//! cut of a box (`--box`) skips coarse tiles and does not build levels 1
//! to 4, so it needs no level 4 water tile.
//!
//! # Resuming and determinism
//!
//! Every tile is a pure function of the raw data and the water tiles. A
//! band writes its tiles,
//! then `bands/{band}.entries` (its manifest entries, the level 0 tiles
//! it kept, and its elevation range), and that file marks it done. Running
//! a done band again rewrites nothing.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io::BufReader;
use std::path::{Path, PathBuf};

use gx_core::manifest::{self, Entry, Manifest};
use gx_core::sha256::{sha256, to_hex, DIGEST_LEN};
use terrain_tiles::grid::{mean4_v2, FINE_LEVELS};
use terrain_tiles::tile::{meters, v2_value, VERSION};
use terrain_tiles::{Grid, Presence, Tile, TileKey};
use tiff::decoder::{Decoder, DecodingResult};
use tiff::tags::Tag;
use water_tiles::fine::{class, Stored, DEPTH_STEP, SURFACE_STEP};

use crate::cut::{tile_path, write_atomic, MANIFEST_FILE, SUMMARY_FILE};
use crate::source::RowSource;
use crate::water::{Level0, Water};
use water_tiles::state::TileState;

/// The grid this module cuts.
pub const GRID: Grid = Grid::GLO30;

/// Bands: rows of level 4 tiles, four degrees each, from the north.
pub const BANDS: u32 = 45;

/// The presence map file in the output directory.
pub const PRESENCE_FILE: &str = "presence.bin";

/// Level 0 samples per degree.
const PER_DEGREE: f64 = 3840.0;

/// GEBCO samples per degree.
const GEBCO_PER_DEGREE: f64 = 240.0;

/// A GLO-30 height at or below this is no data.
const NO_DATA_BELOW: f32 = -10000.0;

/// Why a band or the finish failed.
#[derive(Debug)]
pub struct Glo30Error(pub String);

impl fmt::Display for Glo30Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Glo30Error {}

fn err(e: impl fmt::Display) -> Glo30Error {
    Glo30Error(e.to_string())
}

/// The base name of the GLO-30 tile whose south edge is latitude `lat` and
/// west edge longitude `lon` (degrees), for example
/// `Copernicus_DSM_COG_10_N46_00_E007_00`.
pub fn tile_name(lat: i32, lon: i32) -> String {
    format!(
        "Copernicus_DSM_COG_10_{}{:02}_00_{}{:03}_00",
        if lat < 0 { 'S' } else { 'N' },
        lat.unsigned_abs(),
        if lon < 0 { 'W' } else { 'E' },
        lon.unsigned_abs()
    )
}

/// The south edges (degrees) of the GLO-30 tile rows of band `band`, north
/// first.
pub fn band_latitudes(band: u32) -> [i32; 4] {
    let north = 90 - 4 * band as i32;
    [north - 1, north - 2, north - 3, north - 4]
}

/// One GLO-30 tile with its water body mask.
struct SourceTile {
    north: f64,
    west: f64,
    width: usize,
    height: usize,
    dem: Vec<f32>,
    wbm: Vec<u8>,
}

fn read_tiff(path: &Path) -> Result<(usize, usize, [f64; 2], DecodingResult), Glo30Error> {
    let f = fs::File::open(path).map_err(|e| err(format!("{}: {e}", path.display())))?;
    let mut d =
        Decoder::new(BufReader::new(f)).map_err(|e| err(format!("{}: {e}", path.display())))?;
    let (w, h) = d.dimensions().map_err(err)?;
    let tie = d
        .get_tag_f64_vec(Tag::ModelTiepointTag)
        .map_err(|e| err(format!("{}: tiepoint: {e}", path.display())))?;
    if tie.len() < 6 || tie[0] != 0.0 || tie[1] != 0.0 {
        return Err(err(format!(
            "{}: unexpected tiepoint {tie:?}",
            path.display()
        )));
    }
    let image = d
        .read_image()
        .map_err(|e| err(format!("{}: {e}", path.display())))?;
    Ok((w as usize, h as usize, [tie[3], tie[4]], image))
}

impl SourceTile {
    fn load(dir: &Path, lat: i32, lon: i32) -> Result<Option<SourceTile>, Glo30Error> {
        let name = tile_name(lat, lon);
        let dem_path = dir.join(format!("{name}_DEM.tif"));
        if !dem_path.exists() {
            return Ok(None);
        }
        let (w, h, [west, north], dem) = read_tiff(&dem_path)?;
        let DecodingResult::F32(dem) = dem else {
            return Err(err(format!("{}: not f32", dem_path.display())));
        };
        // Some files store the corner a rounding step off a whole degree.
        let (lon_w, lat_n) = (f64::from(lon), f64::from(lat + 1));
        if (west - lon_w).abs() > 1e-6 || (north - lat_n).abs() > 1e-6 {
            return Err(err(format!(
                "{}: tiepoint {west}, {north} is not the tile's corner",
                dem_path.display()
            )));
        }
        let (west, north) = (lon_w, lat_n);
        let wbm_path = dir.join(format!("{name}_WBM.tif"));
        let (ww, wh, _, wbm) = read_tiff(&wbm_path)?;
        let DecodingResult::U8(wbm) = wbm else {
            return Err(err(format!("{}: not u8", wbm_path.display())));
        };
        if (ww, wh) != (w, h) || dem.len() != w * h || wbm.len() != w * h {
            return Err(err(format!("{name}: DEM and WBM shapes differ")));
        }
        Ok(Some(SourceTile {
            north,
            west,
            width: w,
            height: h,
            dem,
            wbm,
        }))
    }
}

/// The GLO-30 tiles of one band, by `(south edge, west edge)` degrees.
struct Sources {
    tiles: BTreeMap<(i32, i32), SourceTile>,
    /// Window tiles that have no raw file (all ocean).
    missing: BTreeSet<(i32, i32)>,
}

impl Sources {
    /// Keeps exactly the band's tiles from longitude `west` to `east`
    /// (degrees, both included, wrapped), loading those not yet held from
    /// `raw`.
    fn load_window(
        &mut self,
        raw: &Path,
        lats: &[i32],
        west: i32,
        east: i32,
        threads: usize,
    ) -> Result<(), Glo30Error> {
        let wrap = |lon: i32| (lon + 180).rem_euclid(360) - 180;
        let lons: BTreeSet<i32> = (west..=east).map(wrap).collect();
        self.tiles.retain(|k, _| lons.contains(&k.1));
        self.missing.retain(|k| lons.contains(&k.1));
        let names: Vec<(i32, i32)> = lats
            .iter()
            .flat_map(|&lat| lons.iter().map(move |&lon| (lat, lon)))
            .filter(|k| !self.tiles.contains_key(k) && !self.missing.contains(k))
            .collect();
        let loaded = parallel(&names, threads, |&(lat, lon)| {
            SourceTile::load(raw, lat, lon)
        });
        for (&key, t) in names.iter().zip(loaded) {
            match t? {
                Some(t) => {
                    self.tiles.insert(key, t);
                }
                None => {
                    self.missing.insert(key);
                }
            }
        }
        Ok(())
    }

    fn get(&self, lat: i32, lon: i32) -> Option<&SourceTile> {
        let lon = (lon + 180).rem_euclid(360) - 180;
        self.tiles.get(&(lat, lon))
    }

    /// The tile and row holding pixel row `row` (may be `height`, the first
    /// row of the tile to the south) of tile `(lat, lon)`, clamped to the
    /// tile when the southern one is not loaded.
    fn row(&self, lat: i32, lon: i32, t: &SourceTile, row: usize) -> (i32, usize) {
        if row < t.height {
            return (lat, row);
        }
        match self.get(lat - 1, lon) {
            Some(_) => (lat - 1, row - t.height),
            None => (lat, t.height - 1),
        }
    }

    /// The height and ocean flag of the pixel at `col` (may be `width`, the
    /// first column of the tile to the east) of row `row` of tile `(lat,
    /// lon)`; clamped when the eastern tile is not loaded.
    fn pixel(&self, lat: i32, lon: i32, row: usize, col: usize) -> (f32, u8) {
        let t = self.get(lat, lon).expect("a loaded tile");
        if col < t.width {
            let i = row * t.width + col;
            return (t.dem[i], t.wbm[i]);
        }
        match self.get(lat, lon + 1) {
            Some(e) => {
                let i = row * e.width + (col - t.width);
                (e.dem[i], e.wbm[i])
            }
            None => {
                let i = row * t.width + t.width - 1;
                (t.dem[i], t.wbm[i])
            }
        }
    }

    /// The water body mask of the nearest GLO-30 pixel to `lat`, `lon`
    /// (degrees), or `None` when no tile covers it.
    fn mask(&self, lat: f64, lon: f64) -> Option<u8> {
        let (la, lo) = (lat.floor() as i32, lon.floor() as i32);
        let t = self.get(la, lo)?;
        let y = (t.north - lat) * t.height as f64;
        let x = (lon - t.west) * t.width as f64;
        let (nr, nc) = (y.round() as usize, x.round() as usize);
        let (nla, nrow) = self.row(la, lo, t, nr);
        let near = self.get(nla, lo).expect("a loaded tile");
        let nx = if nla == la {
            nc
        } else {
            ((lon - near.west) * near.width as f64).round() as usize
        };
        Some(self.pixel(nla, lo, nrow, nx).1)
    }

    /// The bilinear GLO-30 height at `lat`, `lon` (degrees), or `None` when
    /// no tile covers it, its nearest pixel is ocean, or a pixel has no
    /// data.
    fn height(&self, lat: f64, lon: f64) -> Option<f64> {
        // The nearest pixel decides land or water.
        if self.mask(lat, lon)? == 1 {
            return None;
        }
        let (la, lo) = (lat.floor() as i32, lon.floor() as i32);
        let t = self.get(la, lo)?;
        let y = (t.north - lat) * t.height as f64;
        let (y0, fy) = (y.floor(), y - y.floor());
        let mut rows = [0.0f64; 2];
        for (k, value) in rows.iter_mut().enumerate() {
            let (rla, rrow) = self.row(la, lo, t, y0 as usize + k);
            let rt = self.get(rla, lo).expect("a loaded tile");
            let rx = (lon - rt.west) * rt.width as f64;
            let (x0, fx) = (rx.floor(), rx - rx.floor());
            let (a, _) = self.pixel(rla, lo, rrow, x0 as usize);
            let (b, _) = self.pixel(rla, lo, rrow, x0 as usize + 1);
            if a <= NO_DATA_BELOW || b <= NO_DATA_BELOW {
                return None;
            }
            *value = f64::from(a) + fx * (f64::from(b) - f64::from(a));
        }
        Some(rows[0] + fy * (rows[1] - rows[0]))
    }
}

/// The GEBCO rows of one band, with a row of margin on each side.
struct Gebco {
    first_row: u32,
    rows: u32,
    cols: u32,
    data: Vec<i16>,
}

impl Gebco {
    fn read(file: &mut dyn RowSource, band: u32) -> Result<Gebco, Glo30Error> {
        let g = Grid::GEBCO;
        let first = (band * 960).saturating_sub(1);
        let last = ((band + 1) * 960).min(g.rows() - 1);
        let rows = last - first + 1;
        let data = file.read_rows(first, rows).map_err(err)?;
        Ok(Gebco {
            first_row: first,
            rows,
            cols: g.cols(),
            data,
        })
    }

    /// The GEBCO sample at data row `r` (clamped to the band's rows) and
    /// column `c` (wrapped).
    fn at(&self, r: i64, c: i64) -> f64 {
        let r = (r - i64::from(self.first_row)).clamp(0, i64::from(self.rows) - 1) as usize;
        let c = c.rem_euclid(i64::from(self.cols)) as usize;
        f64::from(self.data[r * self.cols as usize + c])
    }

    /// The bilinear GEBCO height at `lat`, `lon` (degrees).
    fn height(&self, lat: f64, lon: f64) -> f64 {
        let y = (90.0 - lat) * GEBCO_PER_DEGREE - 0.5;
        let x = (lon + 180.0) * GEBCO_PER_DEGREE - 0.5;
        let (y0, x0) = (y.floor(), x.floor());
        let (fy, fx) = (y - y0, x - x0);
        let (r, c) = (y0 as i64, x0 as i64);
        let top = self.at(r, c) + fx * (self.at(r, c + 1) - self.at(r, c));
        let bottom = self.at(r + 1, c) + fx * (self.at(r + 1, c + 1) - self.at(r + 1, c));
        top + fy * (bottom - top)
    }
}

/// Depth of a lake or river whose depth the water tiles do not know yet,
/// meters.
pub const UNKNOWN_DEPTH: f64 = 3.0;

/// How far below the mean sea surface the sea floor is at least, meters.
pub const SEA_FLOOR_MARGIN: f64 = 1.0;

/// The ocean bed at `lat`, `lon` (degrees): GEBCO bilinear plus the geoid,
/// never higher than [`SEA_FLOOR_MARGIN`] below the mean sea surface.
fn ocean_bed(gebco: &Gebco, water: &Water, lat: f64, lon: f64) -> f64 {
    let bed = gebco.height(lat, lon) + water.geoid(lat, lon);
    bed.min(water.sea(lat, lon) - SEA_FLOOR_MARGIN)
}

/// The level 4 sample `(r, c)` where no fine tile exists: the GEBCO sample
/// there (level 4 has GEBCO's spacing exactly) plus the geoid, never higher
/// than [`SEA_FLOOR_MARGIN`] below the mean sea surface.
fn level4_ocean(gebco: &Gebco, water: &Water, r: u32, c: u32) -> u16 {
    let lat = 90.0 - (f64::from(r) + 0.5) / GEBCO_PER_DEGREE;
    let lon = -180.0 + (f64::from(c) + 0.5) / GEBCO_PER_DEGREE;
    let bed = gebco.at(i64::from(r), i64::from(c)) + water.geoid(lat, lon);
    v2_value(bed.min(water.sea(lat, lon) - SEA_FLOOR_MARGIN))
}

/// The largest version 2 value whose height is at or below `mm`
/// millimeters above the ellipsoid, in integer arithmetic: the rounding of
/// a height bounded by ice (the rock under its top, the floor under its
/// underside), which never rises above the bound.
fn v2_at_or_below_mm(mm: i64) -> u16 {
    (mm + 12_000_000)
        .div_euclid(500)
        .clamp(0, i64::from(u16::MAX)) as u16
}

/// The ice in water sample `w`: its top and its underside above the
/// ellipsoid, millimeters (the underside is the top where the thickness
/// is not known).
fn ice_mm(w: Stored) -> (i64, i64) {
    let top = i64::from(w.surface);
    (top, top - i64::from(w.depth) * 100)
}

/// [`SEA_FLOOR_MARGIN`] in millimeters.
const MARGIN_MM: i64 = 1000;

/// The version 2 height of one level 0 sample at `lat`, `lon` (degrees)
/// whose water sample is `w` (module documentation, values), and whether
/// it is not ocean.
fn level0_value(
    sources: &Sources,
    gebco: &Gebco,
    water: &Water,
    w: Stored,
    lat: f64,
    lon: f64,
) -> (u16, bool) {
    let dry = || match sources.height(lat, lon) {
        Some(h) => (v2_value(h + water.geoid(lat, lon)), true),
        None => (v2_value(ocean_bed(gebco, water, lat, lon)), false),
    };
    match w.class {
        class::OCEAN => (v2_value(ocean_bed(gebco, water, lat, lon)), false),
        class::LAKE | class::RIVER => {
            let d = if w.depth == 0 {
                UNKNOWN_DEPTH
            } else {
                f64::from(w.depth) * DEPTH_STEP
            };
            (v2_value(f64::from(w.surface) * SURFACE_STEP - d), true)
        }
        // Land ice of known thickness: the rock under it.
        class::LAND_ICE if w.depth != 0 => (v2_at_or_below_mm(ice_mm(w).1), true),
        // Floating ice: the sea floor, at least 1 m below the underside.
        class::FLOATING_ICE => {
            let bed = v2_value(ocean_bed(gebco, water, lat, lon));
            (bed.min(v2_at_or_below_mm(ice_mm(w).1 - MARGIN_MM)), true)
        }
        // Dry land; streams and land ice of unknown thickness are dry land.
        _ => dry(),
    }
}

/// The level 4 sample `(r, c)` in a coarse place, from the water
/// compiler's level 4 sample `w` there (module documentation, coarse
/// places): the rock under land ice of known thickness; under floating
/// ice the GEBCO sample plus the geoid, capped below the mean sea surface
/// and below the underside; under ocean that capped GEBCO sample alone; a
/// lake or river bed as at level 0; anything else (land ice of unknown
/// thickness, dry land, streams) the GEBCO sample plus the geoid, never
/// above the top of any ice there.
fn level4_coarse(gebco: &Gebco, water: &Water, w: Stored, r: u32, c: u32) -> u16 {
    let lat = 90.0 - (f64::from(r) + 0.5) / GEBCO_PER_DEGREE;
    let lon = -180.0 + (f64::from(c) + 0.5) / GEBCO_PER_DEGREE;
    let land = gebco.at(i64::from(r), i64::from(c)) + water.geoid(lat, lon);
    match w.class {
        class::OCEAN => level4_ocean(gebco, water, r, c),
        class::LAKE | class::RIVER => {
            let d = if w.depth == 0 {
                UNKNOWN_DEPTH
            } else {
                f64::from(w.depth) * DEPTH_STEP
            };
            v2_value(f64::from(w.surface) * SURFACE_STEP - d)
        }
        class::LAND_ICE if w.depth != 0 => v2_at_or_below_mm(ice_mm(w).1),
        class::FLOATING_ICE => {
            level4_ocean(gebco, water, r, c).min(v2_at_or_below_mm(ice_mm(w).1 - MARGIN_MM))
        }
        class::LAND_ICE => v2_value(land).min(v2_at_or_below_mm(ice_mm(w).0)),
        _ => v2_value(land),
    }
}

/// One level 0 tile, version 2 values: its samples and whether any is not
/// ocean.
fn level0_tile(
    sources: &Sources,
    gebco: &Gebco,
    water: &Water,
    fine: &Level0,
    row: u32,
    col: u32,
) -> (Vec<u16>, bool) {
    let n = GRID.tile_size();
    let mut samples = Vec::with_capacity(GRID.tile_samples());
    let mut land = false;
    for i in 0..n {
        let lat = 90.0 - (f64::from(row * n + i) + 0.5) / PER_DEGREE;
        for j in 0..n {
            let lon = -180.0 + (f64::from(col * n + j) + 0.5) / PER_DEGREE;
            let w = match fine {
                Level0::Uniform(s) => *s,
                Level0::Tile(t) => t.get((i * n + j) as usize),
                Level0::Unknown | Level0::Coarse => match sources.mask(lat, lon) {
                    None | Some(1) => Stored::OCEAN,
                    Some(_) => Stored::default(),
                },
            };
            let (v, l) = level0_value(sources, gebco, water, w, lat, lon);
            land |= l;
            samples.push(v);
        }
    }
    (samples, land)
}

/// The terrain level 4 samples of the coarse places under level 4 tile
/// `(band, block)`, by sample index in that tile (0 elsewhere, never
/// read), from the water compiler's level 4 tile there; `None` when the
/// block has no coarse place.
fn coarse_level4(
    gebco: &Gebco,
    water: &Water,
    coarse: &BTreeSet<(u32, u32)>,
    band: u32,
    block: u32,
) -> Result<Option<Vec<u16>>, Glo30Error> {
    if coarse.is_empty() {
        return Ok(None);
    }
    let n = GRID.tile_size();
    let per = 1u32 << FINE_LEVELS;
    let m = n / per;
    let w4 = water.level4(band, block)?;
    let mut s = vec![0u16; GRID.tile_samples()];
    for &(r0, c0) in coarse {
        let (i, j) = (r0 - band * per, c0 - block * per);
        for a in i * m..(i + 1) * m {
            for b in j * m..(j + 1) * m {
                let k = (a * n + b) as usize;
                s[k] = level4_coarse(gebco, water, w4.get(k), band * n + a, block * n + b);
            }
        }
    }
    Ok(Some(s))
}

/// Sample `(r, c)` (lattice) of a level `level` tile in a coarse place:
/// the terrain level 4 sample `(r >> (4 - level), c >> (4 - level))`, the
/// rule the water compiler's sampler uses there.
fn coarse_at(coarse4: &[u16], band: u32, block: u32, level: u8, r: u32, c: u32) -> u16 {
    let n = GRID.tile_size();
    let d = FINE_LEVELS - level;
    let (a, b) = ((r >> d) - band * n, (c >> d) - block * n);
    coarse4[(a * n + b) as usize]
}

/// Level `level` tile `(row, col)` from its four children of `level - 1`,
/// each `Vec` of [`Grid::tile_samples`] (all inside one block, so the grid's
/// wrap and clamp rules never apply below level 4).
fn coarsen(children: [&[u16]; 4]) -> Vec<u16> {
    let n = GRID.tile_size() as usize;
    let half = n / 2;
    let mut out = Vec::with_capacity(n * n);
    for i in 0..n {
        for j in 0..n {
            let child = children[(i / half) * 2 + j / half];
            let (ci, cj) = (2 * (i % half), 2 * (j % half));
            out.push(mean4_v2(
                child[ci * n + cj],
                child[ci * n + cj + 1],
                child[(ci + 1) * n + cj],
                child[(ci + 1) * n + cj + 1],
            ));
        }
    }
    out
}

/// What a band or a level wrote: manifest entries, kept level 0 tiles, and
/// the elevation range.
#[derive(Clone, Debug, Default)]
pub struct Written {
    /// Manifest entries of every tile kept.
    pub entries: Vec<Entry>,
    /// Level 0 tiles kept, `(row, col)`.
    pub level0: Vec<(u32, u32)>,
    /// Level 0 tiles cut, kept or not, `(row, col)`: only a cut of a box
    /// records them (every one is on disk, for [`box_finish`]).
    pub cut: Vec<(u32, u32)>,
    /// Lowest and highest elevation, version 2 values.
    pub range: Option<(u16, u16)>,
}

impl Written {
    fn add(&mut self, key: TileKey, samples: Vec<u16>, out: &Path) -> Result<(), Glo30Error> {
        self.widen(&samples);
        self.entries.push(write_tile(out, key, samples)?);
        Ok(())
    }

    fn widen(&mut self, samples: &[u16]) {
        for &v in samples {
            self.range = Some(match self.range {
                None => (v, v),
                Some((lo, hi)) => (lo.min(v), hi.max(v)),
            });
        }
    }

    fn merge(&mut self, w: Written) {
        self.entries.extend(w.entries);
        self.level0.extend(w.level0);
        self.cut.extend(w.cut);
        if let Some((lo, hi)) = w.range {
            self.range = Some(match self.range {
                None => (lo, hi),
                Some((a, b)) => (a.min(lo), b.max(hi)),
            });
        }
    }

    fn encode(&self) -> String {
        let mut s = String::new();
        let (lo, hi) = self.range.unwrap_or((0, 0));
        s.push_str(&format!("range {lo} {hi}\n"));
        for &(r, c) in &self.level0 {
            s.push_str(&format!("land {r} {c}\n"));
        }
        for &(r, c) in &self.cut {
            s.push_str(&format!("cut {r} {c}\n"));
        }
        for e in &self.entries {
            s.push_str(&format!(
                "tile {} {} {}\n",
                e.id,
                to_hex(&e.sha256),
                e.length
            ));
        }
        s
    }

    fn decode(text: &str) -> Result<Written, Glo30Error> {
        let mut w = Written::default();
        for line in text.lines() {
            let f: Vec<&str> = line.split(' ').collect();
            let num = |i: usize| -> Result<i64, Glo30Error> {
                f.get(i)
                    .and_then(|v| v.parse().ok())
                    .ok_or_else(|| err(format!("bad line {line:?}")))
            };
            match f[0] {
                "range" => w.range = Some((num(1)? as u16, num(2)? as u16)),
                "land" => w.level0.push((num(1)? as u32, num(2)? as u32)),
                "cut" => w.cut.push((num(1)? as u32, num(2)? as u32)),
                "tile" => {
                    let hex = f.get(2).ok_or_else(|| err(format!("bad line {line:?}")))?;
                    let mut sha = [0u8; DIGEST_LEN];
                    for (k, b) in sha.iter_mut().enumerate() {
                        let pair = hex
                            .get(2 * k..2 * k + 2)
                            .ok_or_else(|| err(format!("bad line {line:?}")))?;
                        *b = u8::from_str_radix(pair, 16).map_err(err)?;
                    }
                    w.entries.push(Entry {
                        id: f[1].parse().map_err(err)?,
                        sha256: sha,
                        length: num(3)? as u64,
                    });
                }
                _ => return Err(err(format!("bad line {line:?}"))),
            }
        }
        Ok(w)
    }
}

/// Encodes and writes one version 2 tile unless its file already holds
/// these bytes.
fn write_tile(out: &Path, key: TileKey, samples: Vec<u16>) -> Result<Entry, Glo30Error> {
    let tile = Tile::new_v2(key, samples).map_err(err)?;
    let bytes = tile.encode();
    let hash = sha256(&bytes);
    let path = tile_path(out, key);
    let same = fs::read(&path).map(|e| sha256(&e) == hash).unwrap_or(false);
    if !same {
        write_atomic(&path, &bytes).map_err(err)?;
    }
    Ok(Entry {
        id: key.id(),
        sha256: hash,
        length: bytes.len() as u64,
    })
}

/// Reads the version 2 values of a tile written to `out`.
fn read_values(out: &Path, key: TileKey) -> Result<Vec<u16>, Glo30Error> {
    let bytes = fs::read(tile_path(out, key)).map_err(|e| err(format!("{key}: {e}")))?;
    let t = Tile::decode_id(key.id(), &bytes).map_err(err)?;
    if t.version() != VERSION {
        return Err(err(format!(
            "{key}: tile version {} is not {VERSION}",
            t.version()
        )));
    }
    Ok(t.values().into_iter().map(|v| v as u16).collect())
}

fn band_file(out: &Path, band: u32) -> PathBuf {
    out.join("bands").join(format!("{band}.entries"))
}

fn box_band_file(out: &Path, band: u32) -> PathBuf {
    out.join("box-bands").join(format!("{band}.entries"))
}

/// Whether band `band` is done in `out`.
pub fn band_done(out: &Path, band: u32) -> bool {
    band_file(out, band).exists()
}

/// A box of latitudes and longitudes, degrees.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct LatLonBox {
    /// Southern edge.
    pub lat_min: f64,
    /// Northern edge.
    pub lat_max: f64,
    /// Western edge.
    pub lon_min: f64,
    /// Eastern edge.
    pub lon_max: f64,
}

impl LatLonBox {
    /// Parses `LAT_MIN,LAT_MAX,LON_MIN,LON_MAX` (degrees).
    pub fn parse(s: &str) -> Result<LatLonBox, String> {
        let v: Vec<f64> = s
            .split(',')
            .map(|x| x.trim().parse::<f64>())
            .collect::<Result<_, _>>()
            .map_err(|_| format!("--box: {s}"))?;
        let [lat_min, lat_max, lon_min, lon_max] = v[..] else {
            return Err(format!("--box: {s} is not four numbers"));
        };
        if !(lat_min < lat_max && lon_min < lon_max) {
            return Err(format!("--box: {s} is empty"));
        }
        Ok(LatLonBox {
            lat_min,
            lat_max,
            lon_min,
            lon_max,
        })
    }

    /// Whether tile `(row, col)` of `level` touches the box.
    pub fn touches(&self, level: u8, row: u32, col: u32) -> bool {
        let deg = 0.25 * f64::from(1u32 << level);
        let north = 90.0 - deg * f64::from(row);
        let west = -180.0 + deg * f64::from(col);
        north - deg <= self.lat_max
            && north >= self.lat_min
            && west <= self.lon_max
            && west + deg >= self.lon_min
    }
}

/// Cuts band `band` (0 northernmost, [`BANDS`] in all) into `out` from the
/// raw GLO-30 tiles in `raw` (`{name}_DEM.tif` and `{name}_WBM.tif`, flat),
/// the GEBCO grid `gebco`, and the water tiler's directory `water`
/// ([`crate::water`]), on `threads` threads (module documentation).
/// Returns what it wrote.
///
/// With `bbox` only the level 0 tiles touching the box are cut, all of
/// them written (kept or not, so [`box_finish`] can build their parents),
/// and the band is not marked done: `box-bands/{band}.entries` records
/// them instead.
pub fn cut_band(
    band: u32,
    raw: &Path,
    gebco: &mut dyn RowSource,
    water: &Path,
    out: &Path,
    threads: usize,
    bbox: Option<LatLonBox>,
) -> Result<Written, Glo30Error> {
    if band >= BANDS {
        return Err(err(format!("band {band}: there are {BANDS}")));
    }
    let water = Water::open(water, band, bbox.is_some())?;
    let mut sources = Sources {
        tiles: BTreeMap::new(),
        missing: BTreeSet::new(),
    };
    let lats = band_latitudes(band);
    let gebco = Gebco::read(gebco, band)?;
    if bbox.is_none() {
        // A coarse place reads the water compiler's level 4 tile, written
        // only by its land-water-finish: fail before any work without it.
        for block in 0..GRID.tile_cols(4) {
            let coarse = (0..16).any(|i| {
                (0..16).any(|j| {
                    matches!(
                        water.state(band * 16 + i, block * 16 + j),
                        Ok(Some(TileState::Coarse))
                    )
                })
            });
            if coarse {
                water.level4(band, block)?;
            }
        }
    }

    let mut written = Written::default();
    let n = GRID.tile_size();
    for block in 0..GRID.tile_cols(4) {
        let west = -180 + 4 * block as i32;
        let key4 = TileKey {
            level: 4,
            row: band,
            col: block,
        };
        if bbox.is_some_and(|b| !b.touches(4, band, block)) {
            continue;
        }
        // Only this block's raw tiles and the column east of it (the
        // bilinear reads one pixel past a tile's east edge) are in memory:
        // a whole band does not fit.
        sources.load_window(raw, &lats, west, west + 4, threads)?;
        let any = lats
            .iter()
            .any(|&lat| (west..west + 4).any(|lon| sources.get(lat, lon).is_some()));
        // The block's level 0 tiles and their water states.
        let all0: Vec<(u32, u32)> = (0..16)
            .flat_map(|i| (0..16).map(move |j| (band * 16 + i, block * 16 + j)))
            .collect();
        let mut coarse = BTreeSet::new();
        let mut wet = false;
        for &(r, c) in &all0 {
            match water.state(r, c)? {
                Some(TileState::Coarse) => {
                    coarse.insert((r, c));
                }
                Some(TileState::Stored) => wet = true,
                _ => {}
            }
        }
        if !any && !wet && coarse.is_empty() && bbox.is_none() {
            // Open ocean: no fine tiles; level 4 is GEBCO sample for sample.
            let mut s = Vec::with_capacity(GRID.tile_samples());
            for i in 0..n {
                for j in 0..n {
                    s.push(level4_ocean(&gebco, &water, band * n + i, block * n + j));
                }
            }
            written.add(key4, s, out)?;
            continue;
        }
        // Level 0: 16 x 16 tiles; a coarse one is not cut.
        let keys0: Vec<(u32, u32)> = all0
            .iter()
            .copied()
            .filter(|&(r, c)| bbox.is_none_or(|b| b.touches(0, r, c)))
            .collect();
        let tiles0 = parallel(&keys0, threads, |&(r, c)| {
            let fine = water.level0(r, c)?;
            if let Level0::Coarse = fine {
                return Ok::<_, Glo30Error>(None);
            }
            Ok(Some(level0_tile(&sources, &gebco, &water, &fine, r, c)))
        });
        // (row, col, samples or None in a coarse place, kept).
        let mut level: Vec<(u32, u32, Option<Vec<u16>>, bool)> = Vec::with_capacity(keys0.len());
        for (&(r, c), t) in keys0.iter().zip(tiles0) {
            match t? {
                Some((s, land)) => level.push((r, c, Some(s), land)),
                None => level.push((r, c, None, false)),
            }
        }
        for (r, c, s, land) in &level {
            let Some(s) = s else { continue };
            let key = TileKey {
                level: 0,
                row: *r,
                col: *c,
            };
            if *land {
                written.level0.push((*r, *c));
                written.add(key, s.clone(), out)?;
            } else if bbox.is_some() {
                written.widen(s);
                write_tile(out, key, s.clone())?;
            }
            if bbox.is_some() {
                written.cut.push((*r, *c));
            }
        }
        if bbox.is_some() {
            continue;
        }
        let coarse4 = coarse_level4(&gebco, &water, &coarse, band, block)?;
        // Levels 1 to 3, and level 4.
        let half = (n / 2) as usize;
        // Level 4 samples per level 0 tile edge.
        let m4 = n >> FINE_LEVELS;
        for k in 1..=FINE_LEVELS {
            let side = 16 >> k;
            let (r0, c0) = (band * side, block * side);
            let mut next = Vec::new();
            for i in 0..side {
                for j in 0..side {
                    let (r, c) = (r0 + i, c0 + j);
                    let child = |a: u32, b: u32| {
                        level
                            .iter()
                            .find(|t| t.0 == 2 * r + a && t.1 == 2 * c + b)
                            .expect("a child in the block")
                    };
                    let kids = [child(0, 0), child(0, 1), child(1, 0), child(1, 1)];
                    let land = kids.iter().any(|t| t.3);
                    if k < FINE_LEVELS && kids.iter().all(|t| t.2.is_none()) {
                        // Four coarse children: a coarse tile.
                        next.push((r, c, None, false));
                        continue;
                    }
                    // Each quarter: the mean of four of a cut child, or
                    // the level 4 values of a coarse place.
                    let mut out_s = Vec::with_capacity(GRID.tile_samples());
                    for ii in 0..n as usize {
                        for jj in 0..n as usize {
                            let kid = kids[(ii / half) * 2 + jj / half];
                            let (lr, lc) = (r * n + ii as u32, c * n + jj as u32);
                            let in_coarse = kid.2.is_none()
                                || (k == FINE_LEVELS && coarse.contains(&(lr / m4, lc / m4)));
                            let v = if in_coarse {
                                let c4 = coarse4.as_deref().expect("coarse places");
                                coarse_at(c4, band, block, k, lr, lc)
                            } else if k == FINE_LEVELS && !kid.3 {
                                // Level 4 under a level 3 tile not kept.
                                level4_ocean(&gebco, &water, lr, lc)
                            } else {
                                let cs = kid.2.as_ref().expect("a cut child");
                                let (ci, cj) = (2 * (ii % half), 2 * (jj % half));
                                mean4_v2(
                                    cs[ci * n as usize + cj],
                                    cs[ci * n as usize + cj + 1],
                                    cs[(ci + 1) * n as usize + cj],
                                    cs[(ci + 1) * n as usize + cj + 1],
                                )
                            };
                            out_s.push(v);
                        }
                    }
                    next.push((r, c, Some(out_s), land));
                }
            }
            for (r, c, s, land) in &next {
                if let (Some(s), true) = (s, k == FINE_LEVELS || *land) {
                    written.add(
                        TileKey {
                            level: k,
                            row: *r,
                            col: *c,
                        },
                        s.clone(),
                        out,
                    )?;
                }
            }
            level = next;
        }
    }
    let path = if bbox.is_some() {
        box_band_file(out, band)
    } else {
        band_file(out, band)
    };
    write_atomic(&path, written.encode().as_bytes()).map_err(err)?;
    Ok(written)
}

/// The file [`box_finish`] writes: the manifest entries of every tile a
/// cut of a box kept.
pub const BOX_ENTRIES_FILE: &str = "box.entries";

/// After cutting a box band by band (`cut_band` with a box): builds levels
/// 1 to 3 for every tile touching `bbox` whose four children were all
/// cut, keeping those with a kept child, and writes [`BOX_ENTRIES_FILE`]:
/// the entries of the kept level 0 tiles and of those levels. Levels 4 and
/// up are not built.
pub fn box_finish(out: &Path, bbox: LatLonBox) -> Result<Written, Glo30Error> {
    let mut all = Written::default();
    for band in 0..BANDS {
        if let Ok(text) = fs::read_to_string(box_band_file(out, band)) {
            all.merge(Written::decode(&text)?);
        }
    }
    all.cut.retain(|&(r, c)| bbox.touches(0, r, c));
    let kept0: BTreeSet<(u32, u32)> = all.level0.iter().copied().collect();
    all.entries.retain(|e| {
        let k = TileKey::from_id(e.id).expect("a tile id");
        k.level == 0 && kept0.contains(&(k.row, k.col)) && bbox.touches(0, k.row, k.col)
    });
    let mut done: BTreeMap<(u32, u32), bool> = all
        .cut
        .iter()
        .map(|&rc| (rc, kept0.contains(&rc)))
        .collect();
    for level in 1..FINE_LEVELS {
        let parents: BTreeSet<(u32, u32)> = done.keys().map(|&(r, c)| (r / 2, c / 2)).collect();
        let mut next = BTreeMap::new();
        for (r, c) in parents {
            let kids = [
                (2 * r, 2 * c),
                (2 * r, 2 * c + 1),
                (2 * r + 1, 2 * c),
                (2 * r + 1, 2 * c + 1),
            ];
            if !kids.iter().all(|k| done.contains_key(k)) || !bbox.touches(level, r, c) {
                continue;
            }
            let land = kids.iter().any(|k| done[k]);
            next.insert((r, c), land);
            if !land {
                continue;
            }
            let mut v = Vec::with_capacity(4);
            for &(kr, kc) in &kids {
                v.push(read_values(
                    out,
                    TileKey {
                        level: level - 1,
                        row: kr,
                        col: kc,
                    },
                )?);
            }
            let s = coarsen([&v[0], &v[1], &v[2], &v[3]]);
            all.add(
                TileKey {
                    level,
                    row: r,
                    col: c,
                },
                s,
                out,
            )?;
        }
        // A parent of children that were not kept is not on disk, so it
        // cannot be read by the next level up: build it in memory.
        for (&(r, c), &land) in &next {
            if land {
                continue;
            }
            let key = TileKey {
                level,
                row: r,
                col: c,
            };
            let mut v = Vec::with_capacity(4);
            for (kr, kc) in [
                (2 * r, 2 * c),
                (2 * r, 2 * c + 1),
                (2 * r + 1, 2 * c),
                (2 * r + 1, 2 * c + 1),
            ] {
                v.push(read_values(
                    out,
                    TileKey {
                        level: level - 1,
                        row: kr,
                        col: kc,
                    },
                )?);
            }
            write_tile(out, key, coarsen([&v[0], &v[1], &v[2], &v[3]]))?;
        }
        done = next;
    }
    write_atomic(&out.join(BOX_ENTRIES_FILE), all.encode().as_bytes()).map_err(err)?;
    Ok(all)
}

/// Writes to `new` the manifest `base` with the entries of
/// [`BOX_ENTRIES_FILE`] in `out` replacing those of the same ids or added.
/// Returns the new manifest's hash.
pub fn merge_manifest(base: &Path, out: &Path, new: &Path) -> Result<[u8; DIGEST_LEN], Glo30Error> {
    let bytes = fs::read(base).map_err(|e| err(format!("{}: {e}", base.display())))?;
    let m = manifest::decode(&bytes).map_err(|e| err(format!("{}: {e}", base.display())))?;
    let text = fs::read_to_string(out.join(BOX_ENTRIES_FILE))
        .map_err(|e| err(format!("{}: {e}", out.join(BOX_ENTRIES_FILE).display())))?;
    let mut by_id: BTreeMap<u64, Entry> = m.entries().iter().map(|e| (e.id, *e)).collect();
    for e in Written::decode(&text)?.entries {
        by_id.insert(e.id, e);
    }
    let merged = Manifest::new(by_id.into_values().collect()).map_err(err)?;
    let mbytes = manifest::encode(&merged);
    write_atomic(new, &mbytes).map_err(err)?;
    Ok(manifest::manifest_hash(&mbytes))
}

/// Runs `f` over `items` on `threads` threads, results in item order.
fn parallel<T: Sync, R: Send>(items: &[T], threads: usize, f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let threads = threads.clamp(1, items.len().max(1));
    let per = items.len().div_ceil(threads);
    std::thread::scope(|s| {
        let handles: Vec<_> = items
            .chunks(per.max(1))
            .map(|chunk| {
                let f = &f;
                s.spawn(move || chunk.iter().map(f).collect::<Vec<R>>())
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|h| h.join().expect("a worker thread does not panic"))
            .collect()
    })
}

/// What [`finish`] produced.
#[derive(Clone, Debug)]
pub struct Finished {
    /// Tiles in all levels.
    pub tiles: u64,
    /// Bytes of all tiles.
    pub bytes: u64,
    /// Level 0 tiles kept.
    pub level0: u64,
    /// SHA-256 of the manifest.
    pub manifest_hash: [u8; DIGEST_LEN],
    /// Bytes of the manifest.
    pub manifest_bytes: u64,
}

/// Once every band is done: builds levels 5 to the top from level 4, writes
/// the presence map, the manifest, and the summary.
pub fn finish(out: &Path) -> Result<Finished, Glo30Error> {
    let mut all = Written::default();
    for band in 0..BANDS {
        let text = fs::read_to_string(band_file(out, band))
            .map_err(|e| err(format!("band {band} is not done: {e}")))?;
        all.merge(Written::decode(&text)?);
    }
    // Levels 5 and up, from the level below on disk. Only the rows of
    // source tiles one output row reads are held.
    let n = GRID.tile_size();
    for level in (FINE_LEVELS + 1)..=GRID.top_level() {
        let below = level - 1;
        let mut cache: BTreeMap<(u32, u32), Vec<u16>> = BTreeMap::new();
        for row in 0..GRID.tile_rows(level) {
            let src_rows: BTreeSet<u32> = (row * n..(row + 1) * n)
                .flat_map(|r| {
                    [
                        GRID.finer_row(level, r, 0) / n,
                        GRID.finer_row(level, r, 1) / n,
                    ]
                })
                .collect();
            cache.retain(|k, _| src_rows.contains(&k.0));
            for &sr in &src_rows {
                for sc in 0..GRID.tile_cols(below) {
                    if cache.contains_key(&(sr, sc)) {
                        continue;
                    }
                    let key = TileKey {
                        level: below,
                        row: sr,
                        col: sc,
                    };
                    cache.insert((sr, sc), read_values(out, key)?);
                }
            }
            for col in 0..GRID.tile_cols(level) {
                let mut s = Vec::with_capacity(GRID.tile_samples());
                for i in 0..n {
                    let r = row * n + i;
                    let src_r = [GRID.finer_row(level, r, 0), GRID.finer_row(level, r, 1)];
                    for j in 0..n {
                        let c = col * n + j;
                        let src_c = [GRID.finer_col(level, c, 0), GRID.finer_col(level, c, 1)];
                        let mut v = [0u16; 4];
                        for (k, value) in v.iter_mut().enumerate() {
                            let (sr, sc) = (src_r[k / 2], src_c[k % 2]);
                            let t = &cache[&(sr / n, sc / n)];
                            *value = t[((sr % n) * n + sc % n) as usize];
                        }
                        s.push(mean4_v2(v[0], v[1], v[2], v[3]));
                    }
                }
                all.add(TileKey { level, row, col }, s, out)?;
            }
        }
    }
    let present: BTreeSet<(u32, u32)> = all.level0.iter().copied().collect();
    let presence = Presence::from_level0(&GRID, &present);
    write_atomic(&out.join(PRESENCE_FILE), &presence.encode()).map_err(err)?;
    let tiles = all.entries.len() as u64;
    let bytes: u64 = all.entries.iter().map(|e| e.length).sum();
    let m = Manifest::new(all.entries).map_err(err)?;
    let mbytes = manifest::encode(&m);
    write_atomic(&out.join(MANIFEST_FILE), &mbytes).map_err(err)?;
    let hash = manifest::manifest_hash(&mbytes);
    let (lo, hi) = all.range.unwrap_or((0, 0));
    let (lo, hi) = (
        meters(VERSION, i32::from(lo)),
        meters(VERSION, i32::from(hi)),
    );
    let summary = format!(
        "{{\n  \"grid\": {{ \"rows\": {}, \"cols\": {}, \"tileSize\": {} }},\n  \"tiles\": {tiles},\n  \"level0Tiles\": {},\n  \"tileBytes\": {bytes},\n  \"manifestBytes\": {},\n  \"manifestHash\": \"{}\",\n  \"elevationMinMeters\": {lo},\n  \"elevationMaxMeters\": {hi}\n}}\n",
        GRID.rows(),
        GRID.cols(),
        GRID.tile_size(),
        present.len(),
        mbytes.len(),
        to_hex(&hash)
    );
    write_atomic(&out.join(SUMMARY_FILE), summary.as_bytes()).map_err(err)?;
    Ok(Finished {
        tiles,
        bytes,
        level0: present.len() as u64,
        manifest_hash: hash,
        manifest_bytes: mbytes.len() as u64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_bands() {
        assert_eq!(tile_name(46, 7), "Copernicus_DSM_COG_10_N46_00_E007_00");
        assert_eq!(tile_name(-1, -180), "Copernicus_DSM_COG_10_S01_00_W180_00");
        assert_eq!(band_latitudes(0), [89, 88, 87, 86]);
        assert_eq!(band_latitudes(44), [-87, -88, -89, -90]);
        assert_eq!(GRID.tile_rows(4), BANDS);
        assert_eq!(GRID.tile_cols(4), 90);
        assert_eq!(GRID.spacing(4), Grid::GEBCO.spacing(0));
    }

    #[test]
    fn coarsen_is_the_mean_of_four() {
        let n = GRID.tile_samples();
        let a = vec![4u16; n];
        let b = vec![8u16; n];
        let out = coarsen([&a, &b, &a, &b]);
        let w = GRID.tile_size() as usize;
        assert_eq!(out[0], 4);
        assert_eq!(out[w - 1], 8);
    }
}
