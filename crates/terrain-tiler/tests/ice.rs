//! A whole GLO-30 band cut over a synthetic water directory with ice (W4b
//! brief item 4): dry land, a lake, a glacier of known thickness, an ice
//! sheet edge of stored tiles next to coarse places, floating ice over a
//! sea floor GEBCO puts above the ice's underside, and open ocean. Every
//! level 0 to 4 sample written is checked against an independent
//! computation; coarse tiles are absent from disk, the entries, and the
//! presence map; the module compiles a cell across the border between a
//! cut tile and a coarse place; 1 and 4 threads give the same bytes; a
//! missing level 4 water tile is a clear error.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use gx_core::key::ChunkKey;
use terrain_module::geodesy::{frame_point, Geodetic};
use terrain_module::{compile, fixture, plan};
use terrain_tiler::glo30::{self, GRID};
use terrain_tiler::source::{RowSource, SourceError};
use terrain_tiler::water::{band_path, coarse_path, fine_path};
use terrain_tiles::tile::v2_value;
use terrain_tiles::{Presence, Tile, TileKey};
use tiff::encoder::{colortype, TiffEncoder};
use tiff::tags::Tag;
use water_tiles::coarse::{Kind, GEOID, SEA_SURFACE};
use water_tiles::fine::{class, FineKey, FineTile, Stored, FINE_TILE_SAMPLES};
use water_tiles::grid::TILE_SAMPLES;
use water_tiles::Grid as WaterGrid;

/// Band 11 (46 to 42 degrees) and its level 4 block 46 (4 to 8 degrees
/// east): level 0 rows 176 to 191, columns 736 to 751.
const BAND: u32 = 11;
const BLOCK: u32 = 46;
/// The one raw GLO-30 tile: south edge 44, west edge 7 (block tiles rows
/// 4 to 7, columns 12 to 15).
const RAW: (i32, i32) = (44, 7);
const RAW_SIZE: usize = 360;
/// The raw tile's height everywhere, meters above the geoid.
const DEM: f32 = 500.25;
const GEOID_M: f64 = 47.0;
const SEA_M: f64 = 45.0;
/// GEBCO everywhere, meters: the open ocean bed is -53 m on the
/// ellipsoid, above the underside of the thick floating ice.
const GEBCO_M: i16 = -100;
const N: usize = 960;

/// The block's level 0 tiles, local `(i, j)`, with stored water.
const GLACIER: (u32, u32) = (6, 12);
const EDGE: (u32, u32) = (7, 12);
/// The coarse place next to the edge tile.
const SHELF: (u32, u32) = (7, 13);

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum St {
    Dry,
    Ocean,
    Stored,
    Coarse,
}

/// The water state of block tile `(i, j)`.
fn state(i: u32, j: u32) -> St {
    if i >= 8 || (i, j) == SHELF {
        St::Coarse
    } else if (i, j) == GLACIER || (i, j) == EDGE {
        St::Stored
    } else if (4..8).contains(&i) && (12..16).contains(&j) {
        St::Dry
    } else {
        St::Ocean
    }
}

/// The stored water sample `(a, b)` of a stored block tile.
fn wet(tile: (u32, u32), a: usize, b: usize) -> Stored {
    let ice = |class, surface: i64, depth: u64| Stored {
        class,
        fraction: 255,
        surface: surface as i32,
        depth: depth as u16,
    };
    if tile == GLACIER {
        match b {
            0..200 => Stored::default(),
            200..400 => ice(class::LAKE, 520_000, 20),
            400..600 => ice(
                class::LAND_ICE,
                900_123 + (b as i64 % 13) * 37,
                3000 + a as u64 % 7,
            ),
            600..700 => ice(class::STREAM, 510_000, 0),
            700..800 => ice(class::LAND_ICE, 560_000, 0),
            _ => Stored::OCEAN,
        }
    } else {
        match b {
            0..300 => ice(
                class::LAND_ICE,
                300_000 + b as i64 * 7,
                2500 + (a as u64 % 11) * 3,
            ),
            300..700 => ice(
                class::FLOATING_ICE,
                30_000 + (a as i64 % 5) * 111,
                if a < 480 { 2000 } else { 500 },
            ),
            _ => Stored::OCEAN,
        }
    }
}

/// The water compiler's level 4 sample at block level 4 sample `(a, b)`:
/// ice in the coarse places, nothing elsewhere.
fn wet4(a: u32, b: u32) -> Stored {
    let t = (a / 60, b / 60);
    match state(t.0, t.1) {
        St::Coarse if t == SHELF => Stored {
            class: class::FLOATING_ICE,
            fraction: 255,
            surface: 30_000,
            depth: 2000,
        },
        St::Coarse => Stored {
            class: class::LAND_ICE,
            fraction: 255,
            surface: 2_000_000 + b as i32 * 3,
            depth: 15_000,
        },
        _ => Stored::default(),
    }
}

/// The highest version 2 value at or below `mm` millimeters.
fn floor_mm(mm: i64) -> u16 {
    (mm + 12_000_000).div_euclid(500) as u16
}

fn ocean() -> u16 {
    v2_value((f64::from(GEBCO_M) + GEOID_M).min(SEA_M - 1.0))
}

fn dry() -> u16 {
    v2_value(f64::from(DEM) + GEOID_M)
}

/// The expected value of a water sample `w` at level 0 (brief item 2).
fn expect0(w: Stored) -> u16 {
    let (top, d) = (i64::from(w.surface), i64::from(w.depth) * 100);
    match w.class {
        class::OCEAN => ocean(),
        class::LAKE => v2_value(f64::from(w.surface) / 1000.0 - f64::from(w.depth) / 10.0),
        class::LAND_ICE if d != 0 => floor_mm(top - d),
        class::FLOATING_ICE => ocean().min(floor_mm(top - d - 1000)),
        _ => dry(),
    }
}

/// The expected level 4 value of a coarse place (brief item 3).
fn expect4_coarse(a: u32, b: u32) -> u16 {
    expect0(wet4(a, b))
}

/// The expected sample `(a, b)` (block local lattice) of level `k`.
fn expect(k: u8, a: u32, b: u32) -> u16 {
    let n = N as u32;
    let (ti, tj) = ((a << k) / n, (b << k) / n);
    let st = state(ti, tj);
    if st == St::Coarse {
        let d = 4 - k;
        return expect4_coarse(a >> d, b >> d);
    }
    if k == 0 {
        return match st {
            St::Dry => dry(),
            St::Ocean => ocean(),
            _ => expect0(wet((ti, tj), (a % n) as usize, (b % n) as usize)),
        };
    }
    if k == 4 {
        // Level 4 under a level 3 tile not kept is GEBCO.
        let (i3, j3) = ((a << 4) / n / 8, (b << 4) / n / 8);
        if !level3_kept(i3, j3) {
            return ocean();
        }
    }
    let s: u32 = [(0, 0), (0, 1), (1, 0), (1, 1)]
        .iter()
        .map(|&(x, y)| u32::from(expect(k - 1, 2 * a + x, 2 * b + y)))
        .sum();
    ((s + 2) / 4) as u16
}

/// Whether some level 0 tile under block level `k` tile `(i, j)` is
/// kept (has a sample that is not ocean).
fn kept(k: u8, i: u32, j: u32) -> bool {
    let s = 1u32 << k;
    (i * s..(i + 1) * s)
        .any(|a| (j * s..(j + 1) * s).any(|b| matches!(state(a, b), St::Dry | St::Stored)))
}

fn level3_kept(i: u32, j: u32) -> bool {
    kept(3, i, j)
}

/// Whether every level 0 tile under block level `k` tile `(i, j)` is
/// coarse.
fn all_coarse(k: u8, i: u32, j: u32) -> bool {
    let s = 1u32 << k;
    (i * s..(i + 1) * s).all(|a| (j * s..(j + 1) * s).all(|b| state(a, b) == St::Coarse))
}

fn scratch(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("terrain-ice-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

struct Gebco;

impl RowSource for Gebco {
    fn read_rows(&mut self, _start: u32, count: u32) -> Result<Vec<i16>, SourceError> {
        let cols = terrain_tiles::Grid::GEBCO.cols() as usize;
        Ok(vec![GEBCO_M; count as usize * cols])
    }
}

fn write_raw(dir: &Path) {
    let (lat, lon) = RAW;
    let tie = [0.0, 0.0, 0.0, f64::from(lon), f64::from(lat + 1), 0.0];
    let name = glo30::tile_name(lat, lon);
    let f = fs::File::create(dir.join(format!("{name}_DEM.tif"))).unwrap();
    let mut enc = TiffEncoder::new(f).unwrap();
    let mut img = enc
        .new_image::<colortype::Gray32Float>(RAW_SIZE as u32, RAW_SIZE as u32)
        .unwrap();
    img.encoder()
        .write_tag(Tag::ModelTiepointTag, &tie[..])
        .unwrap();
    img.write_data(&vec![DEM; RAW_SIZE * RAW_SIZE]).unwrap();
    let f = fs::File::create(dir.join(format!("{name}_WBM.tif"))).unwrap();
    let mut enc = TiffEncoder::new(f).unwrap();
    let mut img = enc
        .new_image::<colortype::Gray8>(RAW_SIZE as u32, RAW_SIZE as u32)
        .unwrap();
    img.encoder()
        .write_tag(Tag::ModelTiepointTag, &tie[..])
        .unwrap();
    img.write_data(&vec![0u8; RAW_SIZE * RAW_SIZE]).unwrap();
}

/// Constant base level tiles of `kind` over tile rows `rows`, every column.
fn write_coarse(dir: &Path, kind: &Kind, rows: std::ops::RangeInclusive<u32>, meters: f64) {
    let g = WaterGrid::WATER;
    let level = g.base_level(kind.base_level);
    let values = vec![kind.channels[0].from_si(meters); TILE_SAMPLES];
    let cols = g.cols() / (g.tile_size() << level);
    for row in rows {
        for col in 0..cols {
            let key = water_tiles::TileKey {
                kind: kind.id,
                level,
                row,
                col,
            };
            let t = water_tiles::Tile::from_values(key, &values).unwrap();
            let p = coarse_path(dir, kind, key);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, t.encode()).unwrap();
        }
    }
}

fn write_fine(dir: &Path, t: &FineTile) {
    let p = fine_path(dir, t.key);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, t.encode()).unwrap();
}

/// The water directory: geoid, sea surface, the band's states, its two
/// stored level 0 tiles, and (with `level4`) the block's level 4 tile.
fn write_water(dir: &Path, level4: bool) {
    write_coarse(dir, &GEOID, 4..=6, GEOID_M);
    write_coarse(dir, &SEA_SURFACE, 9..=13, SEA_M);
    let mut text = String::new();
    for r in BAND * 16..(BAND + 1) * 16 {
        for c in 0..GRID.tile_cols(0) {
            let local = (r - BAND * 16, c.wrapping_sub(BLOCK * 16));
            let st = if local.1 < 16 {
                state(local.0, local.1)
            } else {
                St::Ocean
            };
            let code = match st {
                St::Dry => 0,
                St::Ocean => 1,
                St::Stored => 2,
                St::Coarse => 3,
            };
            text.push_str(&format!("state {r} {c} {code}\n"));
        }
    }
    let p = band_path(dir, BAND);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, text).unwrap();
    for t in [GLACIER, EDGE] {
        let key = FineKey {
            level: 0,
            row: BAND * 16 + t.0,
            col: BLOCK * 16 + t.1,
        };
        let s: Vec<Stored> = (0..FINE_TILE_SAMPLES)
            .map(|k| wet(t, k / N, k % N))
            .collect();
        write_fine(dir, &FineTile::from_samples(key, &s));
    }
    if level4 {
        let key = FineKey {
            level: 4,
            row: BAND,
            col: BLOCK,
        };
        let s: Vec<Stored> = (0..FINE_TILE_SAMPLES)
            .map(|k| wet4((k / N) as u32, (k % N) as u32))
            .collect();
        write_fine(dir, &FineTile::from_samples(key, &s));
    }
}

fn tile_file(out: &Path, key: TileKey) -> PathBuf {
    out.join("tiles")
        .join(key.level.to_string())
        .join(key.row.to_string())
        .join(format!("{}.3gte", key.col))
}

fn read(out: &Path, key: TileKey) -> Option<Tile> {
    let bytes = fs::read(tile_file(out, key)).ok()?;
    Some(Tile::decode_id(key.id(), &bytes).unwrap())
}

/// Every file under `dir`, relative path to bytes.
fn files(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else {
                out.insert(
                    p.strip_prefix(dir).unwrap().to_path_buf(),
                    fs::read(&p).unwrap(),
                );
            }
        }
    }
    out
}

#[test]
fn rock_under_the_ice() {
    let root = scratch("band");
    let (raw, water, bare) = (root.join("raw"), root.join("water"), root.join("bare"));
    for d in [&raw, &water, &bare] {
        fs::create_dir_all(d).unwrap();
    }
    write_raw(&raw);

    // Without the level 4 water tile the band fails before any work, and
    // says what to do.
    write_water(&bare, false);
    let e = glo30::cut_band(BAND, &raw, &mut Gebco, &bare, &root.join("o0"), 2, None)
        .unwrap_err()
        .to_string();
    assert!(e.contains("missing level 4 water tile 11 46"), "{e}");
    assert!(e.contains("land-water-finish"), "{e}");

    write_water(&water, true);
    let (out1, out4) = (root.join("o1"), root.join("o4"));
    let w = glo30::cut_band(BAND, &raw, &mut Gebco, &water, &out1, 1, None).unwrap();
    glo30::cut_band(BAND, &raw, &mut Gebco, &water, &out4, 4, None).unwrap();
    assert_eq!(files(&out1), files(&out4), "1 and 4 threads");
    let out = &out1;

    let ids: BTreeSet<u64> = w.entries.iter().map(|e| e.id).collect();
    let present: BTreeSet<(u32, u32)> = w.level0.iter().copied().collect();
    let presence = Presence::from_level0(&GRID, &present);
    let (r0, c0) = (BAND * 16, BLOCK * 16);
    let (mut cut, mut coarse, mut absent) = (0, 0, 0);
    let n = N as u32;

    // Levels 0 to 3: a tile is written when kept, absent when coarse or
    // all ocean; every written sample is the independent value.
    for k in 0..4u8 {
        let side = 16 >> k;
        for i in 0..side {
            for j in 0..side {
                let key = TileKey {
                    level: k,
                    row: (r0 >> k) + i,
                    col: (c0 >> k) + j,
                };
                let t = read(out, key);
                if all_coarse(k, i, j) {
                    assert!(t.is_none() && !ids.contains(&key.id()), "coarse {key}");
                    assert!(!presence.contains(key), "coarse {key}");
                    if k == 0 {
                        coarse += 1;
                    }
                    continue;
                }
                if !kept(k, i, j) {
                    assert!(t.is_none() && !ids.contains(&key.id()), "ocean {key}");
                    if k == 0 {
                        absent += 1;
                    }
                    continue;
                }
                let t = t.unwrap_or_else(|| panic!("kept {key}"));
                assert!(ids.contains(&key.id()) && presence.contains(key), "{key}");
                if k == 0 {
                    cut += 1;
                }
                for a in 0..n {
                    for b in 0..n {
                        let v = t.value((a * n + b) as usize) as u16;
                        let want = expect(k, i * n + a, j * n + b);
                        assert_eq!(v, want, "{key} sample {a} {b}");
                    }
                }
            }
        }
    }
    assert_eq!((cut, coarse, absent), (15, 129, 112));

    // The rock is never above the top of the ice, and the floor under
    // floating ice is at least 1 m below its underside, at every level 0
    // sample.
    for t in [GLACIER, EDGE] {
        let key = TileKey {
            level: 0,
            row: r0 + t.0,
            col: c0 + t.1,
        };
        let tile = read(out, key).unwrap();
        for k in 0..FINE_TILE_SAMPLES {
            let wv = wet(t, k / N, k % N);
            let m = tile.meters(k);
            let top = f64::from(wv.surface) / 1000.0;
            let under = top - f64::from(wv.depth) / 10.0;
            match wv.class {
                class::LAND_ICE => assert!(m <= top, "{key} {k}: {m} above {top}"),
                class::FLOATING_ICE => assert!(m <= under - 1.0, "{key} {k}"),
                _ => {}
            }
        }
    }

    // Level 4, every sample, and the same bounds at its coarse places.
    let key4 = TileKey {
        level: 4,
        row: BAND,
        col: BLOCK,
    };
    let t4 = read(out, key4).unwrap();
    assert!(ids.contains(&key4.id()));
    for a in 0..n {
        for b in 0..n {
            let k = (a * n + b) as usize;
            assert_eq!(t4.value(k) as u16, expect(4, a, b), "level 4 {a} {b}");
            let wv = wet4(a, b);
            let top = f64::from(wv.surface) / 1000.0;
            let under = top - f64::from(wv.depth) / 10.0;
            match wv.class {
                class::LAND_ICE => assert!(t4.meters(k) <= top),
                class::FLOATING_ICE => assert!(t4.meters(k) <= under - 1.0),
                _ => {}
            }
        }
    }

    // The module compiles a cell across the border between the cut edge
    // tile and the coarse place east of it (7.25 degrees east).
    let frame = fixture::frame();
    let p = frame_point(Geodetic {
        lat: 44.125f64.to_radians(),
        lon: 7.25f64.to_radians(),
        h: -100.0,
    });
    let cell = plan::cell_at(&frame, 17, p).unwrap();
    let key = ChunkKey::Cell(cell);
    let src = compile::sources_with(&frame, &key, &presence);
    let edge = TileKey {
        level: 0,
        row: r0 + EDGE.0,
        col: c0 + EDGE.1,
    };
    let shelf = TileKey {
        level: 0,
        row: r0 + SHELF.0,
        col: c0 + SHELF.1,
    };
    assert!(src.contains(&edge.id()), "{src:?}");
    assert!(!src.contains(&shelf.id()));
    let mut tiles = BTreeMap::new();
    for id in src {
        let k = TileKey::from_id(id).unwrap();
        tiles.insert(id, read(out, k).unwrap_or_else(|| panic!("source {k}")));
    }
    let bytes = compile::compile_with(&frame, &key, &tiles, &presence).unwrap();
    assert!(!bytes.is_empty());
    let _ = fs::remove_dir_all(&root);
}
