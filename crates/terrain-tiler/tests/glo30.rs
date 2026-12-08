//! A GLO-30 box cut from synthetic raw tiles, a synthetic GEBCO grid, and a
//! synthetic water directory written through `water-tiles`; then
//! `box_finish` and `merge_manifest`.

use std::fs;
use std::path::{Path, PathBuf};

use gx_core::manifest::{self, Entry, Manifest};
use terrain_tiler::glo30::{self, LatLonBox, BOX_ENTRIES_FILE, GRID};
use terrain_tiler::source::{RowSource, SourceError};
use terrain_tiler::water::{coarse_path, fine_path};
use terrain_tiles::grid::mean4_v2;
use terrain_tiles::tile::v2_value;
use terrain_tiles::{Tile, TileKey};
use tiff::encoder::{colortype, TiffEncoder};
use tiff::tags::Tag;
use water_tiles::coarse::{Kind, GEOID, SEA_SURFACE};
use water_tiles::fine::{class, FineKey, FineTile, Stored, FINE_TILE_SAMPLES};
use water_tiles::grid::TILE_SAMPLES;
use water_tiles::Grid as WaterGrid;

/// Band 11: latitudes 46 to 42 degrees.
const BAND: u32 = 11;
/// The one raw GLO-30 tile: south edge 44, west edge 7.
const RAW: (i32, i32) = (44, 7);
/// Pixels per edge of the synthetic raw tile (the reader takes any size).
const RAW_SIZE: usize = 360;
/// The raw tile's height everywhere, meters above the geoid.
const DEM: f32 = 500.25;
/// The geoid and the mean sea surface everywhere, meters.
const GEOID_M: f64 = 47.0;
const SEA_M: f64 = 45.0;
/// The lake's surface above the ellipsoid, meters, and its known depth.
const LAKE_TOP: f64 = 520.0;
const LAKE_DEPTH: u16 = 20; // 2 m in steps of 0.1 m
/// GEBCO: +10 m north of this data row, -100 m from it on.
const GEBCO_SPLIT: u32 = 10890;
/// The level 0 tile with water: rows 180 and 181, columns 748 and 749 are
/// the box's four tiles.
const WET: (u32, u32) = (181, 749);

fn scratch(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("terrain-glo30-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

struct Gebco;

impl RowSource for Gebco {
    fn read_rows(&mut self, start: u32, count: u32) -> Result<Vec<i16>, SourceError> {
        let cols = terrain_tiles::Grid::GEBCO.cols() as usize;
        let mut out = Vec::with_capacity(count as usize * cols);
        for r in start..start + count {
            let v = if r < GEBCO_SPLIT { 10 } else { -100 };
            out.extend(std::iter::repeat_n(v, cols));
        }
        Ok(out)
    }
}

fn write_raw(dir: &Path) {
    let (lat, lon) = RAW;
    let dem = vec![DEM; RAW_SIZE * RAW_SIZE];
    let wbm = vec![0u8; RAW_SIZE * RAW_SIZE];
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
    img.write_data(&dem).unwrap();
    let f = fs::File::create(dir.join(format!("{name}_WBM.tif"))).unwrap();
    let mut enc = TiffEncoder::new(f).unwrap();
    let mut img = enc
        .new_image::<colortype::Gray8>(RAW_SIZE as u32, RAW_SIZE as u32)
        .unwrap();
    img.encoder()
        .write_tag(Tag::ModelTiepointTag, &tie[..])
        .unwrap();
    img.write_data(&wbm).unwrap();
}

/// Constant base level tiles of `kind` over tile rows `rows`, every column.
fn write_coarse(dir: &Path, kind: &Kind, rows: std::ops::RangeInclusive<u32>, meters: f64) {
    let g = WaterGrid::WATER;
    let level = g.base_level(kind.base_level);
    let v = kind.channels[0].from_si(meters);
    let values = vec![v; TILE_SAMPLES];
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

/// The water sample of level 0 sample `(i, j)` of the wet tile: dry west
/// of column 300, lake to column 600 (depth known in the north half,
/// unknown in the south), ocean east of it.
fn wet_sample(i: usize, j: usize) -> Stored {
    if j < 300 {
        Stored::default()
    } else if j < 600 {
        Stored {
            class: class::LAKE,
            fraction: 255,
            surface: (LAKE_TOP * 1000.0) as i32,
            depth: if i < 480 { LAKE_DEPTH } else { 0 },
        }
    } else {
        Stored::OCEAN
    }
}

fn write_water(dir: &Path) {
    write_coarse(dir, &GEOID, 4..=6, GEOID_M);
    write_coarse(dir, &SEA_SURFACE, 9..=13, SEA_M);
    let n = GRID.tile_size() as usize;
    let samples: Vec<Stored> = (0..FINE_TILE_SAMPLES)
        .map(|k| wet_sample(k / n, k % n))
        .collect();
    let key = FineKey {
        level: 0,
        row: WET.0,
        col: WET.1,
    };
    let t = FineTile::from_samples(key, &samples);
    let p = fine_path(dir, key);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, t.encode()).unwrap();
}

fn read(out: &Path, key: TileKey) -> Tile {
    let p = out
        .join("tiles")
        .join(key.level.to_string())
        .join(key.row.to_string())
        .join(format!("{}.3gte", key.col));
    Tile::decode_id(key.id(), &fs::read(p).unwrap()).unwrap()
}

#[test]
fn box_cut_digs_beds_under_the_water_on_the_ellipsoid() {
    let root = scratch("box");
    let (raw, water, out) = (root.join("raw"), root.join("water"), root.join("out"));
    for d in [&raw, &water, &out] {
        fs::create_dir_all(d).unwrap();
    }
    write_raw(&raw);
    write_water(&water);
    // Without the band's states and without a box, the band refuses.
    assert!(glo30::cut_band(BAND, &raw, &mut Gebco, &water, &out, 2, None).is_err());

    let bbox = LatLonBox::parse("44.55,44.95,7.05,7.45").unwrap();
    let w = glo30::cut_band(BAND, &raw, &mut Gebco, &water, &out, 2, Some(bbox)).unwrap();
    assert!(!glo30::band_done(&out, BAND));
    let mut cut = w.cut.clone();
    cut.sort();
    assert_eq!(cut, vec![(180, 748), (180, 749), (181, 748), (181, 749)]);

    let key = TileKey {
        level: 0,
        row: WET.0,
        col: WET.1,
    };
    let t = read(&out, key);
    assert_eq!(t.version(), 2);
    let n = GRID.tile_size() as usize;
    let dry = v2_value(f64::from(DEM) + GEOID_M);
    let (mut seen_cap, mut seen_deep) = (false, false);
    for i in 0..n {
        for j in 0..n {
            let v = t.value(i * n + j) as u16;
            let m = t.meters(i * n + j);
            let w = wet_sample(i, j);
            match w.class {
                class::NONE => assert_eq!(v, dry, "dry {i} {j}"),
                class::LAKE => {
                    let d = if w.depth == 0 { 3.0 } else { 2.0 };
                    assert_eq!(m, LAKE_TOP - d, "lake {i} {j}");
                    assert!(m < LAKE_TOP);
                }
                _ => {
                    assert!(m < SEA_M, "ocean {i} {j}: {m}");
                    // GEBCO says land (+10 m) in the north: capped 1 m
                    // below the sea surface. Deep (-100 m) in the south.
                    if i < 400 {
                        assert_eq!(m, SEA_M - 1.0, "capped {i} {j}");
                        seen_cap = true;
                    } else if i >= 600 {
                        assert_eq!(m, -100.0 + GEOID_M, "deep {i} {j}");
                        seen_deep = true;
                    }
                }
            }
        }
    }
    assert!(seen_cap && seen_deep);
    // The dry neighbours, read through the raw mask (no states in a box).
    let t = read(
        &out,
        TileKey {
            level: 0,
            row: 180,
            col: 748,
        },
    );
    assert!(t.values().iter().all(|&v| v as u16 == dry));

    // box-finish: the level 1 parent of the four, the mean of four.
    let fin = glo30::box_finish(&out, bbox).unwrap();
    let p = TileKey {
        level: 1,
        row: 90,
        col: 374,
    };
    assert!(fin.entries.iter().any(|e| e.id == p.id()));
    assert_eq!(fin.entries.len(), 5);
    let parent = read(&out, p);
    let child = read(&out, key);
    // Parent sample (i, j) in the south east quarter is the mean of child
    // samples (2i - n, 2j - n) and their three neighbours.
    for &(i, j) in &[(480usize, 480usize), (700, 800), (959, 959)] {
        let (ci, cj) = (2 * i - n, 2 * j - n);
        let c = |a: usize, b: usize| child.value(a * n + b) as u16;
        let want = mean4_v2(c(ci, cj), c(ci, cj + 1), c(ci + 1, cj), c(ci + 1, cj + 1));
        assert_eq!(parent.value(i * n + j) as u16, want);
    }
    let text = fs::read_to_string(out.join(BOX_ENTRIES_FILE)).unwrap();
    assert_eq!(text.lines().filter(|l| l.starts_with("tile ")).count(), 5);

    // merge-manifest: the base's entry for the wet tile is replaced, an
    // entry the box did not touch stays, the others are added.
    let other = TileKey {
        level: 5,
        row: 1,
        col: 1,
    }
    .id();
    let base = Manifest::new(vec![
        Entry {
            id: key.id(),
            sha256: [7; 32],
            length: 9,
        },
        Entry {
            id: other,
            sha256: [8; 32],
            length: 10,
        },
    ])
    .unwrap();
    fs::write(root.join("base.bin"), manifest::encode(&base)).unwrap();
    let hash = glo30::merge_manifest(&root.join("base.bin"), &out, &root.join("new.bin")).unwrap();
    let bytes = fs::read(root.join("new.bin")).unwrap();
    assert_eq!(manifest::manifest_hash(&bytes), hash);
    let m = manifest::decode(&bytes).unwrap();
    assert_eq!(m.entries().len(), 6);
    assert_eq!(m.lookup(other), Some(([8; 32], 10)));
    let wet = fin.entries.iter().find(|e| e.id == key.id()).unwrap();
    assert_eq!(m.lookup(key.id()), Some((wet.sha256, wet.length)));
    let _ = fs::remove_dir_all(&root);
}
