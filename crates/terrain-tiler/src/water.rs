//! The water compiler's tiles a GLO-30 band reads: the geoid (coarse kind
//! 1), the mean sea surface (coarse kind 2), and the fine tiles of water on
//! land with their states.
//!
//! The directory is one the water tiler wrote (`3gix-water-compiler`,
//! `water-tiler geoid`, `sea-surface`, and `land-water-band`):
//!
//! - `tiles/geoid/{level}/{row}/{col}.3gwc` and
//!   `tiles/sea-surface/{level}/{row}/{col}.3gwc`, read on their base levels
//!   (bilinear, [`water_tiles::bilinear`]);
//! - `tiles/fine/0/{row}/{col}.3gwf`, the stored level 0 fine tiles;
//! - `tiles/fine/4/{row}/{col}.3gwf`, the level 4 fine tiles, read only
//!   where the band has a coarse place (a level 0 tile in the coarse state,
//!   the inside of an ice sheet: nothing is stored below level 4 there).
//!   They exist only after the water tiler's `land-water-finish`, so a band
//!   with coarse places needs the water directory finished
//!   ([`Water::level4`] fails with that message);
//! - the state of every level 0 fine tile of the band: the state map
//!   `tiles/fine/state.3gwm` when the water directory is finished, else the
//!   band's `fine-bands/{band}.entries` (lines `state ROW COL CODE`), which
//!   `land-water-band` writes last, when the band is done.
//!
//! A cut of a box (`--box`) may read a water directory whose band was cut
//! only in a box too, so its states are not written: there a fine tile on
//! disk is stored and one that is not is uniform, dry where the nearest raw
//! GLO-30 pixel is land and ocean elsewhere (the rule the water tiler
//! itself applies to a level 0 sample, [`Level0::Unknown`]).
//!
//! The fine grid is the terrain's GLO-30 grid exactly: a fine tile and an
//! elevation tile with the same level, row, and column cover the same
//! samples.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use water_tiles::coarse::{Kind, Tile, TileKey, GEOID, SEA_SURFACE};
use water_tiles::fine::{FineKey, FineTile, Stored};
use water_tiles::state::{StateMap, TileState};
use water_tiles::Grid;

use crate::glo30::{Glo30Error, BANDS};

/// The state map of a finished water directory.
pub const STATE_FILE: &str = "tiles/fine/state.3gwm";

fn err(e: impl std::fmt::Display) -> Glo30Error {
    Glo30Error(e.to_string())
}

/// The path of a coarse tile under the water directory `dir`.
pub fn coarse_path(dir: &Path, kind: &Kind, key: TileKey) -> PathBuf {
    dir.join("tiles")
        .join(kind.name)
        .join(key.level.to_string())
        .join(key.row.to_string())
        .join(format!("{}.3gwc", key.col))
}

/// The path of a fine tile under the water directory `dir`.
pub fn fine_path(dir: &Path, key: FineKey) -> PathBuf {
    dir.join("tiles")
        .join("fine")
        .join(key.level.to_string())
        .join(key.row.to_string())
        .join(format!("{}.3gwf", key.col))
}

/// The path of band `band`'s entries file under the water directory `dir`.
pub fn band_path(dir: &Path, band: u32) -> PathBuf {
    dir.join("fine-bands").join(format!("{band}.entries"))
}

/// One coarse kind's base level tiles over a band.
struct Coarse {
    kind: &'static Kind,
    level: u8,
    tiles: BTreeMap<u64, Tile>,
}

impl Coarse {
    /// Loads the base level tiles of `kind` covering latitudes `lat_min`
    /// to `lat_max` (degrees), every column.
    fn load(
        dir: &Path,
        kind: &'static Kind,
        lat_min: f64,
        lat_max: f64,
    ) -> Result<Coarse, Glo30Error> {
        let grid = Grid::WATER;
        let level = grid.base_level(kind.base_level);
        let d = core::f64::consts::PI / 180.0;
        let ids = grid.tiles_for_region(
            kind.id,
            level,
            lat_min * d,
            lat_max * d,
            -core::f64::consts::PI,
            core::f64::consts::PI * 3.0,
        );
        let mut tiles = BTreeMap::new();
        for id in ids {
            let path = coarse_path(dir, kind, TileKey::from_id(id));
            let bytes = fs::read(&path).map_err(|e| err(format!("{}: {e}", path.display())))?;
            let t =
                Tile::decode_id(id, &bytes).map_err(|e| err(format!("{}: {e}", path.display())))?;
            tiles.insert(id, t);
        }
        Ok(Coarse { kind, level, tiles })
    }

    /// The bilinear value at `lat`, `lon` (degrees), meters.
    fn at(&self, lat: f64, lon: f64) -> f64 {
        water_tiles::bilinear(
            &Grid::WATER,
            self.kind,
            self.level,
            lat.to_radians(),
            lon.to_radians(),
            0,
            &self.tiles,
        )
        .expect("the band's coarse tiles are loaded")
    }
}

/// What the water directory says about one level 0 fine tile.
pub enum Level0 {
    /// Every sample is this one (all dry or all ocean).
    Uniform(Stored),
    /// The stored tile.
    Tile(Box<FineTile>),
    /// A cut of a box without states: not on disk, so uniform, of a kind
    /// the caller decides from the raw mask.
    Unknown,
    /// The coarse state: not stored, what is there is what the level 4
    /// fine tile says.
    Coarse,
}

/// The water directory, opened for one band.
pub struct Water {
    dir: PathBuf,
    geoid: Coarse,
    sea: Coarse,
    states: Option<BTreeMap<(u32, u32), TileState>>,
    map: Option<StateMap>,
}

impl Water {
    /// Opens `dir` for band `band` (four degrees, 0 northernmost). Without
    /// `allow_unknown` the band's states must be known: the directory is
    /// finished or the band is done there.
    pub fn open(dir: &Path, band: u32, allow_unknown: bool) -> Result<Water, Glo30Error> {
        if band >= BANDS {
            return Err(err(format!("band {band}: there are {BANDS}")));
        }
        let north = 90.0 - 4.0 * f64::from(band);
        let (lo, hi) = ((north - 4.0 - 0.5).max(-90.0), (north + 0.5).min(90.0));
        let geoid = Coarse::load(dir, &GEOID, lo, hi)?;
        let sea = Coarse::load(dir, &SEA_SURFACE, lo, hi)?;
        let map_path = dir.join(STATE_FILE);
        let mut water = Water {
            dir: dir.to_path_buf(),
            geoid,
            sea,
            states: None,
            map: None,
        };
        if map_path.exists() {
            let bytes = fs::read(&map_path).map_err(err)?;
            let map = StateMap::decode(&bytes)
                .map_err(|e| err(format!("{}: {e}", map_path.display())))?;
            let g = map.grid();
            if (g.rows(), g.cols())
                != (
                    water_tiles::fine::GRID.rows(),
                    water_tiles::fine::GRID.cols(),
                )
            {
                return Err(err(format!("{}: not the GLO-30 grid", map_path.display())));
            }
            water.map = Some(map);
        } else if let Ok(text) = fs::read_to_string(band_path(dir, band)) {
            water.states = Some(parse_states(&text)?);
        } else if !allow_unknown {
            return Err(err(format!(
                "{}: no state map and band {band} is not done there (run the water tiler's land-water-band {band} first)",
                dir.display()
            )));
        }
        Ok(water)
    }

    /// The geoid height above the ellipsoid at `lat`, `lon` (degrees),
    /// meters.
    pub fn geoid(&self, lat: f64, lon: f64) -> f64 {
        self.geoid.at(lat, lon)
    }

    /// The mean sea surface above the ellipsoid at `lat`, `lon` (degrees),
    /// meters.
    pub fn sea(&self, lat: f64, lon: f64) -> f64 {
        self.sea.at(lat, lon)
    }

    /// The state of level 0 fine tile `(row, col)`, or `None` in a cut of
    /// a box whose states are not written.
    pub fn state(&self, row: u32, col: u32) -> Result<Option<TileState>, Glo30Error> {
        Ok(if let Some(map) = &self.map {
            Some(map.state(0, row, col))
        } else if let Some(states) = &self.states {
            Some(*states.get(&(row, col)).ok_or_else(|| {
                err(format!(
                    "water: band file has no state for level 0 tile {row} {col}"
                ))
            })?)
        } else {
            None
        })
    }

    /// The level 0 fine tile `(row, col)`.
    pub fn level0(&self, row: u32, col: u32) -> Result<Level0, Glo30Error> {
        let state = self.state(row, col)?;
        let key = FineKey { level: 0, row, col };
        let path = fine_path(&self.dir, key);
        match state {
            Some(TileState::Dry) => Ok(Level0::Uniform(Stored::default())),
            Some(TileState::Ocean) => Ok(Level0::Uniform(Stored::OCEAN)),
            Some(TileState::Coarse) => Ok(Level0::Coarse),
            Some(TileState::Stored) => read_fine(&path, key).map(|t| Level0::Tile(Box::new(t))),
            None if path.exists() => read_fine(&path, key).map(|t| Level0::Tile(Box::new(t))),
            None => Ok(Level0::Unknown),
        }
    }
}

impl Water {
    /// The level 4 fine tile `(row, col)`, read where the band has a coarse
    /// place. It exists only once the water directory is finished
    /// (`land-water-finish`); a missing one is an error that says so.
    pub fn level4(&self, row: u32, col: u32) -> Result<FineTile, Glo30Error> {
        level4(&self.dir, row, col)
    }
}

/// The level 4 fine tile `(row, col)` of the water directory `dir`
/// ([`Water::level4`]).
pub fn level4(dir: &Path, row: u32, col: u32) -> Result<FineTile, Glo30Error> {
    let key = FineKey { level: 4, row, col };
    let path = fine_path(dir, key);
    if !path.exists() {
        return Err(err(format!(
            "{}: missing level 4 water tile {row} {col}, needed for the coarse places (ice sheet inside) under it: finish the water directory (water-tiler land-water-finish) before cutting this band",
            path.display()
        )));
    }
    read_fine(&path, key)
}

fn read_fine(path: &Path, key: FineKey) -> Result<FineTile, Glo30Error> {
    let bytes = fs::read(path).map_err(|e| err(format!("{}: {e}", path.display())))?;
    FineTile::decode_id(key.id(), &bytes).map_err(|e| err(format!("{}: {e}", path.display())))
}

/// The `state ROW COL CODE` lines of a water band's entries file.
fn parse_states(text: &str) -> Result<BTreeMap<(u32, u32), TileState>, Glo30Error> {
    let mut out = BTreeMap::new();
    for line in text.lines() {
        let f: Vec<&str> = line.split(' ').collect();
        if f[0] != "state" {
            continue;
        }
        let bad = || err(format!("water band file: bad line {line:?}"));
        let num = |i: usize| f.get(i).and_then(|v| v.parse::<u32>().ok()).ok_or_else(bad);
        let code = u8::try_from(num(3)?).map_err(|_| bad())?;
        let st = TileState::from_code(code).ok_or_else(bad)?;
        out.insert((num(1)?, num(2)?), st);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::glo30::GRID;

    #[test]
    fn the_fine_grid_is_the_elevation_grid() {
        let f = water_tiles::fine::GRID;
        assert_eq!((f.rows(), f.cols()), (GRID.rows(), GRID.cols()));
        assert_eq!(f.tile_size(), GRID.tile_size());
        assert_eq!(f.top_level(), GRID.top_level());
        for &(level, r, c) in &[
            (0u8, 0u32, 0u32),
            (0, 345_416, 691_400),
            (4, 1000, 2000),
            (10, 3, 5),
        ] {
            assert_eq!(
                f.center(level, r, c),
                GRID.center(level, r, c),
                "{level} {r} {c}"
            );
            let (wk, wi) = f.locate(0, level, r, c);
            let (tk, ti) = GRID.locate(level, r, c);
            assert_eq!(
                (wk.level, wk.row, wk.col, wi),
                (tk.level, tk.row, tk.col, ti)
            );
        }
    }

    #[test]
    fn parses_band_states() {
        let s = parse_states("state 4 7 2\nstate 4 8 1\nstate 4 9 3\ntile 1 ab 3\n").unwrap();
        assert_eq!(s[&(4, 7)], TileState::Stored);
        assert_eq!(s[&(4, 8)], TileState::Ocean);
        assert_eq!(s[&(4, 9)], TileState::Coarse);
        assert!(parse_states("state 1 2 4\n").is_err());
    }
}
