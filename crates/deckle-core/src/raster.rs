//! The native raster symbology: cell layout, rendering, and decoding.
//!
//! Page anatomy (PLAN.md section 5.2), all of it black-only:
//!
//! ```text
//!   +--------------------------------------------------+
//!   |  header band: descriptor strip                   |
//!   +--------------------------------------------------+
//!   | [F]                                          [F] |
//!   |      data cells, sync marks every 32 cells        |
//!   | [F]                                          [B] |
//!   +--------------------------------------------------+
//! ```
//!
//! Three identical finder patterns and one distinct bottom-right marker resolve
//! rotation; a mirrored page is caught by the descriptor failing to decode and
//! retried flipped.

use crate::bitmap::{Gray, Integral, Scan};
use crate::block::{
    decode_codeword, decode_codeword_v2, Block, BlockDecode, FILLER_INDEX, FLAG_FILLER,
};
use crate::colour;
use crate::descriptor::Descriptor;
use crate::geom::{Homography, Point};
use crate::gf256::{rs_decode, rs_encode_parity};
use crate::layout::*;
use crate::rng::{Rng, Whitener};

pub const WHITEN_SEED_DESC: u64 = 0x0DEC_1E5C_0DE5_C001;
pub const WHITEN_SEED_DATA: u64 = 0x0DEC_1E5D_A7A0_0001;
const SAUVOLA_K: f64 = 0.2;
const SAUVOLA_R: f64 = 128.0;

// ---------------------------------------------------------------- encoding

/// Lay out one page's cells. `codewords` must hold `geo.codewords` entries of
/// 255 symbols each.
pub fn build_cells(
    geo: &PageGeometry,
    codewords: &[Vec<u8>],
    page_index: u16,
    seed: u32,
) -> Vec<bool> {
    assert_eq!(codewords.len(), geo.codewords);
    let (cols, rows, f) = (geo.cols, geo.rows, geo.fid_cells);
    let mut cells = vec![false; cols * rows];

    // Structure first; payload flows around it.
    draw_finders(&mut cells, cols, rows, f, geo.fid_unit);
    for &(bx, by) in &geo.sync_marks {
        draw_sync(&mut cells, cols, bx, by);
    }

    let mut wh = Whitener::new(WHITEN_SEED_DATA ^ page_index as u64);
    let mut filler = Rng::new(0xF111_E700 ^ page_index as u64);
    match geo.format_version {
        FormatVersion::V1 => {
            for (bi_idx, band) in geo.bands.iter().enumerate() {
                let (ba, bb) = band_interleave(band, bi_idx, seed);
                let used = band.codewords * RS_N * 8;
                let mut p: usize = 0;
                for y in band.row0..band.row1 {
                    for x in 0..cols {
                        if is_reserved_at(cols, rows, f, x, y) {
                            continue;
                        }
                        let pp = ((ba * p as u64 + bb) % band.cells as u64) as usize;
                        let bit = if pp < used && band.codewords > 0 {
                            let cw = band.first_cw + pp % band.codewords;
                            let bit_i = pp / band.codewords;
                            codewords[cw][bit_i / 8] >> (7 - (bit_i % 8)) & 1 != 0
                        } else {
                            // Cells past the band's last whole codeword carry noise, so
                            // the page stays uniform for the adaptive threshold.
                            filler.next_bool()
                        };
                        cells[y * cols + x] = bit ^ wh.next_bit();
                        p += 1;
                    }
                }
                debug_assert_eq!(p, band.cells);
            }
        }
        FormatVersion::V2 => {
            // Paint unreserved edge cells outside complete 2x4 tiles with 50/50
            // noise so Sauvola and equalization see uniform density right to the margins.
            for y in 0..rows {
                for x in 0..cols {
                    if !is_reserved_at(cols, rows, f, x, y) {
                        cells[y * cols + x] = filler.next_bool();
                    }
                }
            }
            for (bi_idx, band) in geo.bands.iter().enumerate() {
                let (ba, bb) = band_tile_interleave(band, bi_idx, seed);
                let used_tiles = band.codewords * RS_N;
                let mut ti: usize = 0;
                let mut ty = band.row0;
                while ty + TILE_H <= band.row1 {
                    let mut tx = 0usize;
                    while tx + TILE_W <= cols {
                        if tile_is_free(cols, rows, f, 0, InkPlanes::K, tx, ty) {
                            let pp = ((ba * ti as u64 + bb) % band.tiles as u64) as usize;
                            let byte = if pp < used_tiles && band.codewords > 0 {
                                let cw = band.first_cw + pp % band.codewords;
                                let sym = pp / band.codewords;
                                codewords[cw][sym]
                            } else {
                                filler.next_u32() as u8
                            };
                            for dy in 0..TILE_H {
                                for dx in 0..TILE_W {
                                    let bit_k = dy * TILE_W + dx;
                                    let bit = (byte >> (7 - bit_k)) & 1 != 0;
                                    cells[(ty + dy) * cols + tx + dx] = bit ^ wh.next_bit();
                                }
                            }
                            ti += 1;
                        }
                        tx += TILE_W;
                    }
                    ty += TILE_H;
                }
                debug_assert_eq!(ti, band.tiles);
            }
        }
    }
    cells
}

fn draw_finders(cells: &mut [bool], cols: usize, rows: usize, f: usize, u: usize) {
    let corners = [
        (0usize, 0usize),
        (cols - f, 0),
        (0, rows - f),
        (cols - f, rows - f),
    ];
    for (i, &(ox, oy)) in corners.iter().enumerate() {
        for uy in 0..9 {
            for ux in 0..9 {
                let on = if i == 3 {
                    // Distinct bottom-right marker: a solid five-unit square.
                    (2..7).contains(&ux) && (2..7).contains(&uy)
                } else {
                    // Seven-unit finder inside a one-unit white ring.
                    if !(1..8).contains(&ux) || !(1..8).contains(&uy) {
                        false
                    } else {
                        let (fx, fy) = (ux - 1, uy - 1);
                        fx == 0
                            || fx == 6
                            || fy == 0
                            || fy == 6
                            || ((2..=4).contains(&fx) && (2..=4).contains(&fy))
                    }
                };
                if on {
                    for dy in 0..u {
                        for dx in 0..u {
                            let (x, y) = (ox + ux * u + dx, oy + uy * u + dy);
                            cells[y * cols + x] = true;
                        }
                    }
                }
            }
        }
    }
}

/// Paint the black structure - finders and sync marks - into a cell buffer that
/// uses one byte per cell. Colour pages share exactly this structure, which is
/// what lets page location and orientation run before any colour calibration.
pub(crate) fn draw_structure(cells: &mut [u8], geo: &PageGeometry, ink: u8) {
    let mut tmp = vec![false; geo.cols * geo.rows];
    draw_finders(&mut tmp, geo.cols, geo.rows, geo.fid_cells, geo.fid_unit);
    for &(bx, by) in &geo.sync_marks {
        draw_sync(&mut tmp, geo.cols, bx, by);
    }
    for (i, on) in tmp.iter().enumerate() {
        if *on {
            cells[i] = ink;
        }
    }
}

fn draw_sync(cells: &mut [bool], cols: usize, bx: usize, by: usize) {
    for dy in 1..3 {
        for dx in 1..3 {
            cells[(by + dy) * cols + bx + dx] = true;
        }
    }
}

/// Descriptor strip cells, sized according to `desc`'s format version
/// (`91x30` for v1, `263x16` with midpoint curl markers for v2).
pub fn build_descriptor_strip(desc: &Descriptor) -> Vec<bool> {
    let spec = desc.version().unwrap_or(FormatVersion::V2).strip_spec();
    let msg = desc.to_message();
    let mut cw = msg.clone();
    cw.extend(rs_encode_parity(&msg, RS_N - DESC_RS_K));
    assert_eq!(cw.len(), RS_N);

    let mut g = vec![false; spec.block_cols * spec.block_rows];
    let mut markers = vec![
        (0usize, 0usize),
        (spec.block_cols - spec.marker, 0),
        (0, spec.block_rows - spec.marker),
        (spec.block_cols - spec.marker, spec.block_rows - spec.marker),
    ];
    if spec.has_mid_markers {
        let mid_x = (spec.block_cols - spec.marker) / 2;
        markers.push((mid_x, 0));
        markers.push((mid_x, spec.block_rows - spec.marker));
    }
    for (mx, my) in markers {
        for y in my..my + spec.marker {
            for x in mx..mx + spec.marker {
                g[y * spec.block_cols + x] = true;
            }
        }
    }
    let mut wh = Whitener::new(WHITEN_SEED_DESC);
    for r in 0..spec.data_rows {
        for c in 0..spec.data_cols {
            let i = r * spec.data_cols + c;
            let bit = cw[i / 8] >> (7 - (i % 8)) & 1 != 0;
            g[(r + spec.data_off) * spec.block_cols + c + spec.data_off] = bit ^ wh.next_bit();
        }
    }
    g
}

/// Filler block for the unused codewords of a partly-filled last page (v1).
pub fn filler_block(ecc: Ecc, seed: u64) -> Block {
    filler_block_for(ecc, FormatVersion::V1, seed)
}

/// Filler block for the unused codewords of a partly-filled page.
pub fn filler_block_for(ecc: Ecc, ver: FormatVersion, seed: u64) -> Block {
    let mut r = Rng::new(seed);
    Block {
        index: FILLER_INDEX,
        flags: FLAG_FILLER,
        payload: (0..ecc.payload_for(ver))
            .map(|_| r.next_u32() as u8)
            .collect(),
    }
}

// ---------------------------------------------------------------- rendering

/// Rasterise a page at the profile's nominal dpi.
///
/// Cell size is an integer number of device dots by construction, so this is the
/// 1:1 image-mask path of PLAN.md 4.1: no resampling happens anywhere.
pub fn render(geo: &PageGeometry, cells: &[bool], strip: &[bool]) -> Gray {
    let dpi = geo.render_dpi as f64;
    let mm2px = |mm: f64| mm * dpi / 25.4;
    let w = mm2px(geo.page_w_mm).round() as usize;
    let h = mm2px(geo.page_h_mm).round() as usize;
    let mut img = Gray::new(w, h, 255);

    let gx = mm2px(geo.grid_x_mm).round() as usize;
    let gy = mm2px(geo.grid_y_mm).round() as usize;
    let cd = geo.cell_dots as usize;
    for y in 0..geo.rows {
        for x in 0..geo.cols {
            if !cells[y * geo.cols + x] {
                continue;
            }
            for py in gy + y * cd..(gy + (y + 1) * cd).min(h) {
                for px in gx + x * cd..(gx + (x + 1) * cd).min(w) {
                    img.set(px, py, 0);
                }
            }
        }
    }

    let spec = geo.strip_spec();
    let ds = geo.desc_cell_mm();
    let left = geo.desc_left_mm();
    let top = geo.desc_top_mm();
    for y in 0..spec.block_rows {
        for x in 0..spec.block_cols {
            if !strip[y * spec.block_cols + x] {
                continue;
            }
            let x0 = mm2px(left + x as f64 * ds).round() as usize;
            let x1 = (mm2px(left + (x + 1) as f64 * ds).round() as usize).min(w);
            let y0 = mm2px(top + y as f64 * ds).round() as usize;
            let y1 = (mm2px(top + (y + 1) as f64 * ds).round() as usize).min(h);
            for py in y0..y1 {
                for px in x0..x1 {
                    img.set(px, py, 0);
                }
            }
        }
    }
    img
}

/// Format the single-line human-readable micro-footer printed in the bottom
/// margin of every data sheet (zero loss of data cell area).
pub fn format_page_footer(desc: &Descriptor, title: Option<&str>) -> String {
    let ver = if desc.is_v2() { "v2" } else { "v1" };
    let doc_pre = crate::sha256::hex(&desc.doc_uuid[..4]);
    let sha_pre = crate::sha256::hex(&desc.plain_sha256_pre[..4]);
    let ecc = desc
        .ecc()
        .map(|e| e.to_string())
        .unwrap_or_else(|| "?".into());
    let ink_tag = match desc.ink() {
        Some(InkPlanes::K) => "K",
        Some(InkPlanes::Cm) => "COLOUR (CM) - NOT FOR LONG-TERM ARCHIVE",
        Some(InkPlanes::Cmy) => "COLOUR (CMY) - NOT FOR LONG-TERM ARCHIVE",
        None => "?",
    };
    let enc_tag = if desc.encryption != 0 { " | ENC" } else { "" };
    let mut line = format!(
        "DECKLE {ver} | DOC {doc_pre} | SHEET {}/{} | {}um ECC-{ecc} {ink_tag}{enc_tag} | SHA:{sha_pre}",
        desc.page_index + 1,
        desc.page_count,
        desc.cell_um
    );
    if let Some(t) = title.map(str::trim).filter(|s| !s.is_empty()) {
        let short: String = t.chars().take(28).collect();
        line.push_str(" | ");
        line.push_str(&short);
    }
    line
}

/// Paint the human-readable black micro-footer in the bottom margin below the
/// cell grid, leaving a >= 3.5 mm white clearance below the bottom fiducials.
pub fn draw_page_footer(
    img: &mut Gray,
    geo: &PageGeometry,
    desc: &Descriptor,
    title: Option<&str>,
) {
    let dpi = geo.render_dpi as f64;
    let mm2px = |mm: f64| (mm * dpi / 25.4).round() as usize;
    let grid_bottom_mm = geo.grid_y_mm + geo.rows as f64 * geo.cell_mm;
    let footer_y_mm = grid_bottom_mm + 4.0;
    let scale = ((dpi / 120.0).round() as usize).max(1);
    let text_h = crate::font::H * scale;
    let fy = mm2px(footer_y_mm);
    if fy + text_h + mm2px(1.0) > img.h {
        return;
    }
    let gx = mm2px(geo.grid_x_mm);
    let max_w = mm2px(geo.cols as f64 * geo.cell_mm);
    let mut text = format_page_footer(desc, title);
    let char_px = (crate::font::W + 1) * scale;
    let max_chars = (max_w / char_px.max(1)).max(1);
    if text.chars().count() > max_chars {
        text = text.chars().take(max_chars).collect();
    }
    crate::font::draw(img, gx, fy, scale, &text);
}

// ---------------------------------------------------------------- decoding

#[derive(Debug)]
pub struct PageDecode {
    pub descriptor: Descriptor,
    /// Fraction of correction capacity consumed, per ink plane. Colour only.
    /// This is what makes a fading plane visible before it becomes loss.
    pub plane_margin: Option<[f64; 3]>,
    /// Mean measured registration offset per ink plane, in cells. Colour only.
    pub plane_registration: Option<[f64; 3]>,
    /// Ink planes whose density was too low to model - a plane that has faded
    /// away. Its codewords are handed to cross-block parity.
    pub dead_planes: Option<[bool; 3]>,
    pub blocks: Vec<BlockDecode>,
    /// Codewords on this page that no amount of retrying recovered.
    pub erased: usize,
    pub mirrored: bool,
    pub worst_margin: f64,
    pub mean_margin: f64,
    /// Mean displacement of the tracked sync marks from the corner-fitted
    /// geometry, in cells. Near zero on a flatbed; several cells on a photograph
    /// of a page that is not perfectly flat.
    pub geometry_residual: f64,
    /// Sync marks tracked, and how many there are.
    pub sync_tracked: (usize, usize),
}

#[derive(Debug)]
pub enum DecodeError {
    NoFinders(usize),
    NoDescriptor,
    BadDescriptor(String),
    ScannedInGreyscale,
    ColourFitFailed(&'static str),
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DecodeError::NoFinders(n) => write!(
                f,
                "found {n} finder patterns, need 3; the page may be cropped, \
                 badly lit, or scanned at too low a resolution"
            ),
            DecodeError::NoDescriptor => write!(
                f,
                "could not read the descriptor strip in either orientation"
            ),
            DecodeError::BadDescriptor(s) => write!(f, "descriptor rejected: {s}"),
            DecodeError::ScannedInGreyscale => write!(
                f,
                "this is a colour archive but the scan has no colour in it. Rescan in \
                 colour, 24-bit RGB, with colour correction and auto-tone off. A \
                 greyscale scan sums the three ink planes together and cannot be undone."
            ),
            DecodeError::ColourFitFailed(s) => write!(
                f,
                "could not fit the colour model: {s}. The calibration patches or the \
                 registration marks were not readable; check the scan is in colour, in \
                 focus, and not colour-managed into a different space."
            ),
        }
    }
}

/// Decode a page from a greyscale scan. Colour archives need `decode_scan`.
pub fn decode_page(img: &Gray) -> Result<PageDecode, DecodeError> {
    decode_scan(&Scan::grey(img.clone()))
}

pub fn decode_scan(scan: &Scan) -> Result<PageDecode, DecodeError> {
    match decode_oriented(scan, false) {
        Ok(d) => Ok(d),
        Err(DecodeError::NoDescriptor) | Err(DecodeError::NoFinders(_)) => {
            // A mirrored page still shows three finders but the descriptor is
            // unreadable, so the flip retry is the cheapest disambiguation.
            decode_oriented(&scan.mirrored(), true)
        }
        Err(e) => Err(e),
    }
}

fn decode_oriented(scan: &Scan, mirrored: bool) -> Result<PageDecode, DecodeError> {
    let img = &scan.structure;
    let hist = histogram(img);
    let thr = otsu_from_hist(&hist, img.px.len());
    let white = white_level_from_hist(&hist, img.px.len());
    let integral = Integral::new(img);
    let mut finders = find_finders(img, thr);
    if finders.len() < 3 {
        let local = find_finders_adaptive(img);
        if local.len() > finders.len() {
            finders = local;
        }
    }
    if finders.len() < 3 {
        return Err(DecodeError::NoFinders(finders.len()));
    }
    let uv = [
        Point::new(0.0, 0.0),
        Point::new(1.0, 0.0),
        Point::new(0.0, 1.0),
        Point::new(1.0, 1.0),
    ];
    let mut found = None;
    for (tl, tr, bl, unit_px) in orient_candidates(&finders) {
        let br_pred = Point::new(tr.x + bl.x - tl.x, tr.y + bl.y - tl.y);
        // If the marker cannot be found, still try the parallelogram prediction:
        // it is accurate on a flat page, and the descriptor's own CRC is the
        // real verifier, so a wrong corner simply fails to decode and the next
        // candidate is tried. Refusing to look was costing readable pages.
        let br = locate_br(img, &integral, br_pred, unit_px).unwrap_or(br_pred);
        let Some(h) = Homography::from_four(&uv, &[tl, tr, bl, br]) else {
            continue;
        };
        let span_x = tl.dist(tr);
        let span_y = tl.dist(bl);
        let aspect = if span_y > 0.0 { span_x / span_y } else { 1.0 };
        if let Some(d) = read_descriptor(img, &integral, &h, aspect, span_x, unit_px) {
            found = Some((d, h, span_x));
            break;
        }
    }
    let (desc, h_uv2img, span_x) = found.ok_or(DecodeError::NoDescriptor)?;
    let ecc = desc
        .ecc()
        .ok_or_else(|| DecodeError::BadDescriptor(format!("unknown RS(255,{})", desc.rs_k)))?;

    let (cols, rows, f) = (
        desc.grid_cols as usize,
        desc.grid_rows as usize,
        desc.fid_cells as usize,
    );
    let ink = desc
        .ink()
        .ok_or(DecodeError::BadDescriptor("unknown ink planes".into()))?;
    let unit = f / 9;
    if f < 9
        || f % 9 != 0
        || cols < 2 * f
        || rows < 2 * f
        || (ink != InkPlanes::K && cols < 2 * (f + REG_UNITS * unit))
        || desc.sync_period as usize != SYNC_PERIOD
    {
        return Err(DecodeError::BadDescriptor("implausible grid".into()));
    }

    let cell_px = span_x / (cols - f) as f64;
    let cell_uv = |cx: f64, cy: f64| {
        Point::new(
            (cx - f as f64 / 2.0) / (cols - f) as f64,
            (cy - f as f64 / 2.0) / (rows - f) as f64,
        )
    };

    // Local warp, tracked outward from the corners.
    //
    // A single homography maps a plane. A page photographed by hand is not one:
    // paper curl and lens distortion together displaced the true cell positions
    // by up to seven cells on a real photograph, while the corners still fitted
    // perfectly. Searching a fixed window around the homography's prediction
    // cannot follow that - so instead each sync mark is predicted from the
    // neighbours already found, which keeps every search local no matter how far
    // the page has wandered by the far corner.
    let marks = sync_marks_ink(cols, rows, f, unit, ink);
    let nx = cols.div_ceil(SYNC_PERIOD);
    let ny = rows.div_ceil(SYNC_PERIOD);
    let mut node_at: Vec<Option<(usize, usize)>> = vec![None; nx * ny];
    for &(bx, by) in &marks {
        node_at[(by / SYNC_PERIOD) * nx + bx / SYNC_PERIOD] = Some((bx, by));
    }
    let predict = |bx: usize, by: usize| h_uv2img.apply(cell_uv((bx + 2) as f64, (by + 2) as f64));
    let disp = track_sync_field(img, &integral, &node_at, nx, ny, &predict, cell_px, white);

    let resid_n = disp.iter().filter(|d| d.is_some()).count();
    let resid_sum: f64 = disp
        .iter()
        .flatten()
        .map(|d| (d.0 * d.0 + d.1 * d.1).sqrt() / cell_px.max(1e-9))
        .sum();

    let geometry_residual = if resid_n > 0 {
        resid_sum / resid_n as f64
    } else {
        0.0
    };
    let lookup = |cx: f64, cy: f64| lookup_disp(&disp, nx, ny, cx, cy);

    let ver = desc.version().ok_or_else(|| {
        DecodeError::BadDescriptor(format!("unknown format 0x{:04X}", desc.format_version))
    })?;

    // Sample every payload cell, keeping the soft value the retry ladder needs.
    let band_rows = if desc.band_rows == 0 {
        BAND_ROWS
    } else {
        desc.band_rows as usize
    };
    let bands = match ver {
        FormatVersion::V1 => bands_ink(cols, rows, f, unit, ink, band_rows),
        FormatVersion::V2 => bands_v2_ink(cols, rows, f, unit, ink, band_rows),
    };
    let n: usize = bands.iter().map(|b| b.codewords).sum();
    if n == 0 {
        return Err(DecodeError::BadDescriptor("no codewords fit".into()));
    }
    let planes = ink.count();

    // For v2, derive each codeword slot's (block_index, flags) from the page
    // descriptor so the 4-byte block index+flags header is omitted on paper.
    let slot_meta: Option<Vec<Option<(u32, u8)>>> = match ver {
        FormatVersion::V1 => None,
        FormatVersion::V2 => {
            let slot_order = codeword_order(&bands, planes);
            let seq_map = sequence_block_map(
                desc.total_data_blocks as usize,
                desc.fec_data_blocks as usize,
                desc.fec_parity_blocks as usize,
            );
            let seq_start = desc.seq_start as usize;
            let blk_cnt = desc.block_count as usize;
            if blk_cnt > slot_order.len() || seq_start.saturating_add(blk_cnt) > seq_map.len() {
                return Err(DecodeError::BadDescriptor(
                    "block_count or seq_start out of range".into(),
                ));
            }
            let mut meta = vec![None; n];
            for i in 0..blk_cnt {
                meta[slot_order[i]] = Some(seq_map[seq_start + i]);
            }
            Some(meta)
        }
    };

    let mut cws = vec![vec![0u8; RS_N]; n];
    let mut conf = vec![vec![f32::MAX; RS_N]; n];
    let mut weak_bits = vec![[(f32::MAX, u16::MAX); 4]; n];
    let mut wh = Whitener::new(WHITEN_SEED_DATA ^ desc.page_index as u64);
    let half = (cell_px * 2.0).max(2.0);

    // Colour mode needs a colour scan, per-plane geometry, and an ink model
    // fitted from the page's own calibration patches (PLAN.md 18.4-18.6).
    let colour_ctx = if ink != InkPlanes::K {
        let rgb = scan.rgb.as_ref().ok_or(DecodeError::ScannedInGreyscale)?;
        if rgb.channel_spread() < 4.0 {
            return Err(DecodeError::ScannedInGreyscale);
        }
        // Black geometry first, sync warp included; the ink planes are measured
        // as departures from it.
        let warped = |cx: f64, cy: f64| {
            let p = h_uv2img.apply(cell_uv(cx, cy));
            let d = lookup(cx, cy);
            Point::new(p.x + d.0, p.y + d.1)
        };
        let pw = colour::plane_warp(rgb, &warped, cols, rows, f, unit, planes, cell_px)
            .ok_or(DecodeError::ColourFitFailed("registration marks not found"))?;
        let white = colour::WhiteMap::new(rgb, (cell_px * 8.0).max(16.0) as usize);
        let patches = cal_patches_for(cols, rows, f, unit, ink);
        let pos = |plane: usize, cx: f64, cy: f64| {
            let base = warped(cx, cy);
            let d = pw.at(plane, cx, cy);
            Point::new(base.x + d.0, base.y + d.1)
        };
        let cal = colour::calibrate(rgb, planes, &patches, &pos, white, cell_px)
            .ok_or(DecodeError::ColourFitFailed("calibration patches unusable"))?;
        Some((rgb, pw, cal))
    } else {
        None
    };

    // Retain per-cell raw samples on the 2D grid so Pass-2 equalization can
    // invert optical blur and asymmetric dot gain without resampling the image
    // when Pass 1 hits marginal or erased blocks.
    let mut cell_raw: Vec<f32> = if colour_ctx.is_none() {
        vec![f32::NAN; cols * rows]
    } else {
        Vec::new()
    };
    let mut cell_rgb: Vec<[f32; 3]> = if colour_ctx.is_some() {
        vec![[f32::NAN; 3]; cols * rows]
    } else {
        Vec::new()
    };

    let mut sample_one = |x: usize, y: usize| -> ([bool; 3], [f32; 3]) {
        let (cx, cy) = (x as f64 + 0.5, y as f64 + 0.5);
        let base = cell_uv(cx, cy);
        let d = lookup(cx, cy);
        let mut bits = [false; 3];
        let mut strengths = [0.0f32; 3];
        match &colour_ctx {
            None => {
                let p0 = h_uv2img.apply(base);
                let (px, py) = (p0.x + d.0, p0.y + d.1);
                let (v, sp) = sample_cell(img, px, py, cell_px);
                cell_raw[y * cols + x] = v as f32;
                let (m, sd) = integral.stats(px, py, half);
                let t = m * (1.0 + SAUVOLA_K * (sd / SAUVOLA_R - 1.0));
                bits[0] = v < t;
                strengths[0] = ((v - t).abs() / sd.max(6.0)) as f32 - (sp / 64.0) as f32;
            }
            Some((rgb, pw, cal)) => {
                let p0 = h_uv2img.apply(base);
                let (bx, by) = (p0.x + d.0, p0.y + d.1);
                // Each active channel is read at its own plane's position.
                let at: [Point; 3] = std::array::from_fn(|c| {
                    let p = c.min(planes - 1);
                    let (dx, dy) = pw.at(p, cx, cy);
                    Point::new(bx + dx, by + dy)
                });
                let refl = cal.reflectance(rgb, &at, cell_px);
                cell_rgb[y * cols + x] = [refl[0] as f32, refl[1] as f32, refl[2] as f32];
                let (b, c) = cal.decide(refl);
                bits = b;
                for p in 0..planes {
                    strengths[p] = c[p] as f32;
                }
            }
        }
        (bits, strengths)
    };

    match ver {
        FormatVersion::V1 => {
            for (bi_idx, band) in bands.iter().enumerate() {
                let per_plane = band.codewords / planes;
                let used = per_plane * RS_N * 8;
                let a = choose_interleave_a(band.cells) as u64;
                let (ba, bb) = band_interleave(band, bi_idx, desc.interleave_seed);
                let mut i: usize = 0;
                for y in band.row0..band.row1 {
                    for x in 0..cols {
                        if is_reserved_ink(cols, rows, f, unit, ink, x, y) {
                            continue;
                        }
                        let idx = i;
                        i += 1;
                        let (bits, strengths) = sample_one(x, y);
                        for p in 0..planes {
                            let pp = if planes == 1 {
                                ((ba * idx as u64 + bb) % band.cells as u64) as usize
                            } else {
                                let off = colour::plane_offset_pub(
                                    desc.interleave_seed,
                                    bi_idx,
                                    p,
                                    band.cells,
                                );
                                ((a * idx as u64 + off) % band.cells as u64) as usize
                            };
                            let bit = bits[p] ^ wh.next_bit();
                            if pp >= used || per_plane == 0 {
                                continue;
                            }
                            let cw = band.first_cw + p * per_plane + pp % per_plane;
                            let bit_i = pp / per_plane;
                            if bit {
                                cws[cw][bit_i / 8] |= 1 << (7 - (bit_i % 8));
                            }
                            let e = &mut conf[cw][bit_i / 8];
                            if strengths[p] < *e {
                                *e = strengths[p];
                            }
                            record_weak_bit(&mut weak_bits[cw], strengths[p], bit_i as u16);
                        }
                    }
                }
            }
        }
        FormatVersion::V2 => {
            for (bi_idx, band) in bands.iter().enumerate() {
                let per_plane = band.codewords / planes;
                let used_tiles = per_plane * RS_N;
                let a = choose_interleave_a(band.tiles) as u64;
                let (ba, bb) = band_tile_interleave(band, bi_idx, desc.interleave_seed);
                let mut ti: usize = 0;
                let mut ty = band.row0;
                while ty + TILE_H <= band.row1 {
                    let mut tx = 0usize;
                    while tx + TILE_W <= cols {
                        if tile_is_free(cols, rows, f, unit, ink, tx, ty) {
                            let mut dest: [Option<(usize, usize)>; 3] = [None; 3];
                            for p in 0..planes {
                                let pp = if planes == 1 {
                                    ((ba * ti as u64 + bb) % band.tiles as u64) as usize
                                } else {
                                    let off = colour::plane_offset_pub(
                                        desc.interleave_seed,
                                        bi_idx,
                                        p,
                                        band.tiles,
                                    );
                                    ((a * ti as u64 + off) % band.tiles as u64) as usize
                                };
                                if pp < used_tiles && per_plane > 0 {
                                    dest[p] = Some((
                                        band.first_cw + p * per_plane + pp % per_plane,
                                        pp / per_plane,
                                    ));
                                }
                            }
                            for dy in 0..TILE_H {
                                for dx in 0..TILE_W {
                                    let bit_k = dy * TILE_W + dx;
                                    let (bits, strengths) = sample_one(tx + dx, ty + dy);
                                    for p in 0..planes {
                                        let bit = bits[p] ^ wh.next_bit();
                                        if let Some((cw, sym)) = dest[p] {
                                            if bit {
                                                cws[cw][sym] |= 1 << (7 - bit_k);
                                            }
                                            if strengths[p] < conf[cw][sym] {
                                                conf[cw][sym] = strengths[p];
                                            }
                                            record_weak_bit(
                                                &mut weak_bits[cw],
                                                strengths[p],
                                                (sym * 8 + bit_k) as u16,
                                            );
                                        }
                                    }
                                }
                            }
                            ti += 1;
                        }
                        tx += TILE_W;
                    }
                    ty += TILE_H;
                }
            }
        }
    }

    // Retry ladder (PLAN.md 5.8): hard decision -> GMD fine erasure sweep -> Chase-II bit flips.
    let mut decoded: Vec<Option<BlockDecode>> = Vec::with_capacity(n);
    let mut order: Vec<usize> = Vec::with_capacity(RS_N);
    for i in 0..n {
        match &slot_meta {
            None => decoded.push(decode_cw_with_ladder(
                &cws[i],
                &conf[i],
                &weak_bits[i],
                ecc,
                None,
                &mut order,
            )),
            Some(meta) => match meta[i] {
                None => decoded.push(None), // v2 page filler slot
                Some(im) => decoded.push(decode_cw_with_ladder(
                    &cws[i],
                    &conf[i],
                    &weak_bits[i],
                    ecc,
                    Some(im),
                    &mut order,
                )),
            },
        }
    }

    // Pass 2: 2D cell-grid equalization, triggered only when Pass 1 has erased
    // or marginal blocks (zero cost on clean scans). Cancels 2D scanner MTF
    // blur and asymmetric printer dot gain directly on the sampled cell lattice.
    let needs_eq = decoded.iter().enumerate().any(|(i, d)| {
        let active = slot_meta.as_ref().map_or(true, |m| m[i].is_some());
        active && d.as_ref().map_or(true, |b| b.margin > 0.40)
    });
    if needs_eq {
        let cell_xy = |x: usize, y: usize| -> Point {
            let (cx, cy) = (x as f64 + 0.5, y as f64 + 0.5);
            let p0 = h_uv2img.apply(cell_uv(cx, cy));
            let d = lookup(cx, cy);
            Point::new(p0.x + d.0, p0.y + d.1)
        };
        let eq_ctx = EqDecodeCtx {
            cols,
            rows,
            f,
            unit,
            ink,
            ver,
            bands: &bands,
            ecc,
            page_index: desc.page_index,
            seed: desc.interleave_seed,
            slot_meta: slot_meta.as_deref(),
        };
        match &colour_ctx {
            None => {
                equalize_mono_pass(
                    img,
                    &eq_ctx,
                    &cell_xy,
                    cell_px,
                    &mut cell_raw,
                    &mut decoded,
                    &mut order,
                );
            }
            Some((rgb, pw, cal)) => {
                equalize_colour_pass(
                    rgb,
                    pw,
                    cal,
                    &eq_ctx,
                    &cell_xy,
                    cell_px,
                    &mut cell_rgb,
                    &mut decoded,
                    &mut order,
                );
                // Pass 3: per-channel R/G/B sync-mark warp tracking for camera
                // lateral chromatic aberration (PROTOTYPE.md 4.17). Only runs
                // if Pass 1 + Pass 2 still leave erased or high-margin blocks.
                let needs_ca = decoded.iter().enumerate().any(|(i, d)| {
                    let active = slot_meta.as_ref().map_or(true, |m| m[i].is_some());
                    active && d.as_ref().map_or(true, |b| b.margin > 0.40)
                });
                if needs_ca {
                    chromatic_rgb_warp_pass(
                        rgb,
                        &eq_ctx,
                        &h_uv2img,
                        &cell_uv,
                        &node_at,
                        nx,
                        ny,
                        &disp,
                        cell_px,
                        &mut decoded,
                        &mut order,
                    );
                }
            }
        }
    }

    let mut blocks = Vec::new();
    let mut erased = 0usize;
    let mut plane_worst = [0.0f64; 3];
    let plane_of = |cw: usize| -> usize {
        if planes == 1 {
            return 0;
        }
        for band in &bands {
            if cw >= band.first_cw && cw < band.first_cw + band.codewords {
                let per = band.codewords / planes;
                return ((cw - band.first_cw) / per.max(1)).min(planes - 1);
            }
        }
        0
    };
    for (i, done) in decoded.into_iter().enumerate() {
        if slot_meta.as_ref().is_some_and(|m| m[i].is_none()) {
            continue;
        }
        match done {
            Some(d) => {
                let pl = plane_of(i);
                if d.margin > plane_worst[pl] {
                    plane_worst[pl] = d.margin;
                }
                if !d.block.is_filler() {
                    blocks.push(d);
                }
            }
            None => {
                erased += 1;
                plane_worst[plane_of(i)] = 1.0;
            }
        }
    }

    let worst = blocks.iter().map(|b| b.margin).fold(0.0f64, f64::max);
    let mean = if blocks.is_empty() {
        0.0
    } else {
        blocks.iter().map(|b| b.margin).sum::<f64>() / blocks.len() as f64
    };
    Ok(PageDecode {
        plane_margin: if planes > 1 { Some(plane_worst) } else { None },
        plane_registration: colour_ctx
            .as_ref()
            .map(|(_, pw, _)| pw.mean_offset_cells(cell_px)),
        dead_planes: colour_ctx.as_ref().map(|(_, _, c)| c.dead),
        descriptor: desc,
        blocks,
        erased,
        mirrored,
        worst_margin: worst,
        mean_margin: mean,
        geometry_residual,
        sync_tracked: (resid_n, marks.len()),
    })
}

/// Maintain the 4 lowest-confidence bit positions in a codeword (for Chase-II).
#[inline]
fn record_weak_bit(weak: &mut [(f32, u16); 4], strength: f32, bit_i: u16) {
    if strength >= weak[3].0 {
        return;
    }
    weak[3] = (strength, bit_i);
    let mut k = 3;
    while k > 0 && weak[k].0 < weak[k - 1].0 {
        weak.swap(k, k - 1);
        k -= 1;
    }
}

/// Hard-decision -> GMD fine erasure stepping -> Chase-II bit-flip retry ladder.
/// When `implicit` is `Some((index, flags))`, decodes a v2 codeword; otherwise v1.
fn decode_cw_with_ladder(
    cw: &[u8],
    byte_conf: &[f32],
    weak_bits: &[(f32, u16); 4],
    ecc: Ecc,
    implicit: Option<(u32, u8)>,
    order: &mut Vec<usize>,
) -> Option<BlockDecode> {
    let try_decode = |buf: &[u8], erasures: &[usize]| match implicit {
        None => decode_codeword(buf, ecc, erasures).ok(),
        Some((idx, flags)) => decode_codeword_v2(buf, ecc, erasures, idx, flags).ok(),
    };
    if let Some(d) = try_decode(cw, &[]) {
        return Some(d);
    }
    let nsym = ecc.nsym();
    order.clear();
    order.extend(0..RS_N);
    order.sort_by(|&x, &y| byte_conf[x].total_cmp(&byte_conf[y]));

    // GMD sweep: fine erasure counts up to nsym so soft confidence closes the
    // gap between t = nsym/2 unknown errors and nsym known erasures.
    let step = (nsym / 16).max(2);
    let mut tried_last = 0usize;
    let mut take = 2usize.min(nsym);
    loop {
        if take != tried_last {
            if let Some(d) = try_decode(cw, &order[..take]) {
                return Some(d);
            }
            tried_last = take;
        }
        if take >= nsym {
            break;
        }
        take = (take + step).min(nsym);
    }

    // Chase-II: exhaustively flip non-empty subsets of the 4 least-confident
    // individual bits, verified by the codeword's CRC-32C.
    let mut flips = [0u16; 4];
    let mut nf = 0usize;
    for &(_, pos) in weak_bits {
        if (pos as usize) < RS_N * 8 {
            flips[nf] = pos;
            nf += 1;
        }
    }
    if nf > 0 {
        let mut cand = [0u8; RS_N];
        let er_quarter = (nsym / 4).min(nsym);
        let er_half = (nsym / 2).min(nsym);
        for mask in 1u8..(1u8 << nf) {
            cand.copy_from_slice(cw);
            for b in 0..nf {
                if mask >> b & 1 != 0 {
                    let pos = flips[b] as usize;
                    cand[pos / 8] ^= 1 << (7 - (pos % 8));
                }
            }
            if let Some(d) = try_decode(&cand, &[]) {
                return Some(d);
            }
            if mask.count_ones() <= 2 {
                if let Some(d) = try_decode(&cand, &order[..er_quarter]) {
                    return Some(d);
                }
                if let Some(d) = try_decode(&cand, &order[..er_half]) {
                    return Some(d);
                }
            }
        }
    }
    None
}

struct EqDecodeCtx<'a> {
    cols: usize,
    rows: usize,
    f: usize,
    unit: usize,
    ink: InkPlanes,
    ver: FormatVersion,
    bands: &'a [Band],
    ecc: Ecc,
    page_index: u16,
    seed: u32,
    slot_meta: Option<&'a [Option<(u32, u8)>]>,
}

/// Coarse local paper-white tile map for mono equalization (removes
/// illumination gradients without being biased downward by dot gain).
struct GrayWhiteMap {
    tw: usize,
    th: usize,
    tile: usize,
    v: Vec<f32>,
}

impl GrayWhiteMap {
    fn new(img: &Gray, tile: usize) -> Self {
        let tile = tile.max(1);
        let tw = img.w.div_ceil(tile);
        let th = img.h.div_ceil(tile);
        let mut v = vec![1.0f32; tw * th];
        for y in (0..img.h).step_by(2) {
            let row = (y / tile) * tw;
            for x in (0..img.w).step_by(2) {
                let p = img.get(x, y) as f32;
                let i = row + x / tile;
                if p > v[i] {
                    v[i] = p;
                }
            }
        }
        GrayWhiteMap { tw, th, tile, v }
    }

    #[inline]
    fn at(&self, x: f64, y: f64) -> f64 {
        if self.tw == 0 || self.th == 0 || !x.is_finite() || !y.is_finite() {
            return 255.0;
        }
        let gx = (x / self.tile as f64 - 0.5).clamp(0.0, self.tw as f64 - 1.0);
        let gy = (y / self.tile as f64 - 0.5).clamp(0.0, self.th as f64 - 1.0);
        let (x0, y0) = (gx.floor() as usize, gy.floor() as usize);
        let (x1, y1) = ((x0 + 1).min(self.tw - 1), (y0 + 1).min(self.th - 1));
        let (fx, fy) = (gx - x0 as f64, gy - y0 as f64);
        let g = |xi: usize, yi: usize| self.v[yi * self.tw + xi] as f64;
        ((g(x0, y0) * (1.0 - fx) + g(x1, y0) * fx) * (1.0 - fy)
            + (g(x0, y1) * (1.0 - fx) + g(x1, y1) * fx) * fy)
            .max(16.0)
    }
}

/// Find the blind kurtosis-minimising 3x3 separable inverse-PSF weight `alpha`
/// for a 2D cell grid `vals` (a bimodal binary grid has minimum kurtosis).
fn blind_deconv_alpha(vals: &[f32], cols: usize, rows: usize, payload_mask: &[bool]) -> (f64, f64) {
    if cols < 4 || rows < 4 {
        return (0.0, 0.5);
    }
    let mut sum = 0.0f64;
    let mut cnt = 0usize;
    for y in 1..rows - 1 {
        let row = y * cols;
        for x in 1..cols - 1 {
            if payload_mask[row + x] {
                sum += vals[row + x] as f64;
                cnt += 1;
            }
        }
    }
    if cnt < 64 {
        return (0.0, 0.5);
    }
    let mv = sum / cnt as f64;

    // Subsample up to ~4096 interior payload cells for O(1) kurtosis search.
    let stride = ((cnt / 4096) as f64).sqrt().floor().max(1.0) as usize;
    let mut pts: Vec<usize> = Vec::with_capacity(4096);
    let mut y = 1;
    while y < rows - 1 {
        let row = y * cols;
        let mut x = 1;
        while x < cols - 1 {
            if payload_mask[row + x] {
                pts.push(row + x);
            }
            x += stride;
        }
        y += stride;
    }
    if pts.len() < 32 {
        return (0.0, mv);
    }

    let mut best_kurt = f64::MAX;
    let mut best_a = 0.0f64;
    for step in 0..=22 {
        let a = step as f64 * 0.015;
        let a2 = a * a;
        let mut s1 = 0.0;
        let mut buf_sum2 = 0.0;
        let mut buf_sum4 = 0.0;
        // Two-pass mean + central moments over the subsample.
        for &i in &pts {
            let n4 = vals[i - cols] as f64
                + vals[i + cols] as f64
                + vals[i - 1] as f64
                + vals[i + 1] as f64
                - 4.0 * mv;
            let nd = vals[i - cols - 1] as f64
                + vals[i - cols + 1] as f64
                + vals[i + cols - 1] as f64
                + vals[i + cols + 1] as f64
                - 4.0 * mv;
            s1 += vals[i] as f64 - a * n4 + a2 * nd;
        }
        let m = s1 / pts.len() as f64;
        for &i in &pts {
            let n4 = vals[i - cols] as f64
                + vals[i + cols] as f64
                + vals[i - 1] as f64
                + vals[i + 1] as f64
                - 4.0 * mv;
            let nd = vals[i - cols - 1] as f64
                + vals[i - cols + 1] as f64
                + vals[i + cols - 1] as f64
                + vals[i + cols + 1] as f64
                - 4.0 * mv;
            let d = (vals[i] as f64 - a * n4 + a2 * nd) - m;
            let d2 = d * d;
            buf_sum2 += d2;
            buf_sum4 += d2 * d2;
        }
        let v2 = buf_sum2 / pts.len() as f64;
        let v4 = buf_sum4 / pts.len() as f64;
        let kurt = v4 / (v2 * v2 + 1e-12);
        if kurt < best_kurt {
            best_kurt = kurt;
            best_a = a;
        }
    }
    (best_a, mv)
}

fn median_of_payload(vals: &[f32], payload_mask: &[bool]) -> f32 {
    let mut sample: Vec<f32> = vals
        .iter()
        .zip(payload_mask.iter())
        .filter_map(|(&v, &m)| if m && v.is_finite() { Some(v) } else { None })
        .collect();
    if sample.is_empty() {
        return 0.5;
    }
    sample.sort_by(|a, b| a.total_cmp(b));
    let n = sample.len();
    let lo = sample[n / 20];
    let hi = sample[n - 1 - n / 20];
    let med = sample[n / 2];
    if hi > lo + 1e-3 && (med <= lo + 1e-3 || med >= hi - 1e-3) {
        0.5 * (lo + hi)
    } else {
        med
    }
}

/// Apply 6 iterations of 4-neighbour nonlinear DFE on normalized mono cell
/// reflectance `grid_r`, cancelling both optical blur and asymmetric dot gain.
fn run_mono_dfe(
    grid_r: &[f32],
    init_bits: &[u8],
    known_struct: &[i8],
    payload_mask: &[bool],
    cols: usize,
    rows: usize,
    fallback_med: f32,
) -> (Vec<u8>, Vec<f32>) {
    let mut bits = init_bits.to_vec();
    let mut conf = vec![0.0f32; cols * rows];
    let mut mu = [[0.75f64; 5], [0.25f64; 5]];
    let mut valid = [false; 5];

    for _ in 0..6 {
        let mut sums = [[0.0f64; 5]; 2];
        let mut cnts = [[0usize; 5]; 2];
        for y in 1..rows - 1 {
            let row = y * cols;
            for x in 1..cols - 1 {
                let i = row + x;
                if !payload_mask[i] {
                    continue;
                }
                let n4 = (bits[i - cols] + bits[i + cols] + bits[i - 1] + bits[i + 1]) as usize;
                let c = bits[i] as usize;
                sums[c][n4] += grid_r[i] as f64;
                cnts[c][n4] += 1;
            }
        }
        for k in 0..5 {
            if cnts[0][k] >= 8 && cnts[1][k] >= 8 {
                let m0 = sums[0][k] / cnts[0][k] as f64;
                let m1 = sums[1][k] / cnts[1][k] as f64;
                if m0 > m1 + 0.02 {
                    mu[0][k] = m0;
                    mu[1][k] = m1;
                    valid[k] = true;
                } else {
                    valid[k] = false;
                }
            } else {
                valid[k] = false;
            }
        }
        let mut next = bits.clone();
        for y in 0..rows {
            let row = y * cols;
            for x in 0..cols {
                let i = row + x;
                if known_struct[i] >= 0 {
                    next[i] = known_struct[i] as u8;
                    continue;
                }
                let n4 = if y > 0 && y + 1 < rows && x > 0 && x + 1 < cols {
                    (bits[i - cols] + bits[i + cols] + bits[i - 1] + bits[i + 1]) as usize
                } else {
                    2
                };
                let (thr, span) = if valid[n4] {
                    (
                        0.5 * (mu[0][n4] + mu[1][n4]),
                        (mu[0][n4] - mu[1][n4]).max(0.05),
                    )
                } else {
                    (fallback_med as f64, 0.4)
                };
                let v = grid_r[i] as f64;
                next[i] = u8::from(v < thr);
                conf[i] = ((v - thr).abs() / span) as f32;
            }
        }
        bits = next;
    }
    (bits, conf)
}

/// Re-decode only previously erased or high-margin codewords from an equalized
/// mono bit/confidence grid, adopting improvements strictly.
fn merge_equalized_mono(
    ctx: &EqDecodeCtx<'_>,
    bits: &[u8],
    strengths: &[f32],
    decoded: &mut [Option<BlockDecode>],
    order: &mut Vec<usize>,
) {
    let n = decoded.len();
    let mut cws = vec![vec![0u8; RS_N]; n];
    let mut conf = vec![vec![f32::MAX; RS_N]; n];
    let mut weak = vec![[(f32::MAX, u16::MAX); 4]; n];
    let mut wh = Whitener::new(WHITEN_SEED_DATA ^ ctx.page_index as u64);

    match ctx.ver {
        FormatVersion::V1 => {
            for (bi_idx, band) in ctx.bands.iter().enumerate() {
                let used = band.codewords * RS_N * 8;
                let (ba, bb) = band_interleave(band, bi_idx, ctx.seed);
                let mut idx = 0usize;
                for y in band.row0..band.row1 {
                    let row = y * ctx.cols;
                    for x in 0..ctx.cols {
                        if is_reserved_at(ctx.cols, ctx.rows, ctx.f, x, y) {
                            continue;
                        }
                        let pp = ((ba * idx as u64 + bb) % band.cells as u64) as usize;
                        idx += 1;
                        let bit = (bits[row + x] != 0) ^ wh.next_bit();
                        if pp >= used || band.codewords == 0 {
                            continue;
                        }
                        let cw = band.first_cw + pp % band.codewords;
                        let bit_i = pp / band.codewords;
                        if bit {
                            cws[cw][bit_i / 8] |= 1 << (7 - (bit_i % 8));
                        }
                        let st = strengths[row + x];
                        if st < conf[cw][bit_i / 8] {
                            conf[cw][bit_i / 8] = st;
                        }
                        record_weak_bit(&mut weak[cw], st, bit_i as u16);
                    }
                }
            }
        }
        FormatVersion::V2 => {
            for (bi_idx, band) in ctx.bands.iter().enumerate() {
                let used_tiles = band.codewords * RS_N;
                let (ba, bb) = band_tile_interleave(band, bi_idx, ctx.seed);
                let mut ti = 0usize;
                let mut ty = band.row0;
                while ty + TILE_H <= band.row1 {
                    let mut tx = 0usize;
                    while tx + TILE_W <= ctx.cols {
                        if tile_is_free(ctx.cols, ctx.rows, ctx.f, 0, InkPlanes::K, tx, ty) {
                            let pp = ((ba * ti as u64 + bb) % band.tiles as u64) as usize;
                            let dest = if pp < used_tiles && band.codewords > 0 {
                                Some((band.first_cw + pp % band.codewords, pp / band.codewords))
                            } else {
                                None
                            };
                            for dy in 0..TILE_H {
                                let row = (ty + dy) * ctx.cols;
                                for dx in 0..TILE_W {
                                    let bit_k = dy * TILE_W + dx;
                                    let bit = (bits[row + tx + dx] != 0) ^ wh.next_bit();
                                    if let Some((cw, sym)) = dest {
                                        if bit {
                                            cws[cw][sym] |= 1 << (7 - bit_k);
                                        }
                                        let st = strengths[row + tx + dx];
                                        if st < conf[cw][sym] {
                                            conf[cw][sym] = st;
                                        }
                                        record_weak_bit(
                                            &mut weak[cw],
                                            st,
                                            (sym * 8 + bit_k) as u16,
                                        );
                                    }
                                }
                            }
                            ti += 1;
                        }
                        tx += TILE_W;
                    }
                    ty += TILE_H;
                }
            }
        }
    }

    for i in 0..n {
        let implicit = match ctx.slot_meta {
            None => None,
            Some(meta) => match meta[i] {
                None => continue,
                Some(im) => Some(im),
            },
        };
        let old_margin = decoded[i].as_ref().map(|d| d.margin);
        if old_margin.is_some_and(|m| m <= 0.35) {
            continue;
        }
        if let Some(d) =
            decode_cw_with_ladder(&cws[i], &conf[i], &weak[i], ctx.ecc, implicit, order)
        {
            if old_margin.map_or(true, |om| d.margin < om) {
                decoded[i] = Some(d);
            }
        }
    }
}

fn equalize_mono_pass(
    img: &Gray,
    ctx: &EqDecodeCtx<'_>,
    cell_xy: &dyn Fn(usize, usize) -> Point,
    cell_px: f64,
    cell_raw: &mut [f32],
    decoded: &mut [Option<BlockDecode>],
    order: &mut Vec<usize>,
) {
    let (cols, rows) = (ctx.cols, ctx.rows);
    let wmap = GrayWhiteMap::new(img, (cell_px * 8.0).max(16.0) as usize);

    // Known structural black/white pattern so borders near sync marks/finders
    // feed exact neighbour bits into DFE.
    let mut struct_cells = vec![false; cols * rows];
    draw_finders(&mut struct_cells, cols, rows, ctx.f, ctx.unit);
    for (bx, by) in sync_marks_for(cols, rows, ctx.f) {
        draw_sync(&mut struct_cells, cols, bx, by);
    }

    let mut grid_r = vec![0.5f32; cols * rows];
    let mut payload_mask = vec![false; cols * rows];
    let mut known_struct = vec![-1i8; cols * rows];
    for y in 0..rows {
        let row = y * cols;
        for x in 0..cols {
            let i = row + x;
            let p = cell_xy(x, y);
            let w = wmap.at(p.x, p.y);
            if is_reserved_at(cols, rows, ctx.f, x, y) {
                let (v, _) = sample_cell(img, p.x, p.y, cell_px);
                grid_r[i] = (v / w) as f32;
                known_struct[i] = i8::from(struct_cells[i]);
            } else {
                payload_mask[i] = true;
                let v = if cell_raw[i].is_finite() {
                    cell_raw[i] as f64
                } else {
                    sample_cell(img, p.x, p.y, cell_px).0
                };
                cell_raw[i] = v as f32;
                grid_r[i] = (v / w) as f32;
            }
        }
    }

    let (alpha, mv) = blind_deconv_alpha(&grid_r, cols, rows, &payload_mask);
    let med_r = median_of_payload(&grid_r, &payload_mask);
    let is_active = |i: usize| ctx.slot_meta.map_or(true, |m| m[i].is_some());

    // Candidate A: blind 3x3 separable deconvolution -> median split -> 4-nb DFE.
    if alpha > 0.0 {
        let a2 = alpha * alpha;
        let mut deconv = grid_r.clone();
        for y in 1..rows - 1 {
            let row = y * cols;
            for x in 1..cols - 1 {
                let i = row + x;
                let n4 = grid_r[i - cols] as f64
                    + grid_r[i + cols] as f64
                    + grid_r[i - 1] as f64
                    + grid_r[i + 1] as f64
                    - 4.0 * mv;
                let nd = grid_r[i - cols - 1] as f64
                    + grid_r[i - cols + 1] as f64
                    + grid_r[i + cols - 1] as f64
                    + grid_r[i + cols + 1] as f64
                    - 4.0 * mv;
                deconv[i] = (grid_r[i] as f64 - alpha * n4 + a2 * nd) as f32;
            }
        }
        let med_d = median_of_payload(&deconv, &payload_mask);
        let mut init_b = vec![0u8; cols * rows];
        let mut lin_conf = vec![0.0f32; cols * rows];
        for i in 0..cols * rows {
            if known_struct[i] >= 0 {
                init_b[i] = known_struct[i] as u8;
            } else {
                init_b[i] = u8::from(deconv[i] < med_d);
                lin_conf[i] = (deconv[i] - med_d).abs();
            }
        }
        // Try DFE seeded by linear deconvolution first (eliminates both blur and dot gain).
        let (dfe_b, dfe_c) = run_mono_dfe(
            &grid_r,
            &init_b,
            &known_struct,
            &payload_mask,
            cols,
            rows,
            med_r,
        );
        merge_equalized_mono(ctx, &dfe_b, &dfe_c, decoded, order);
        // Under extreme blur (>0.70 cells) linear deconvolution alone can beat DFE on a few blocks.
        if decoded
            .iter()
            .enumerate()
            .any(|(i, d)| is_active(i) && d.is_none())
        {
            merge_equalized_mono(ctx, &init_b, &lin_conf, decoded, order);
        }
    }

    // Candidate B: pure median-centred 4-nb DFE without linear pre-sharpening
    // (best for heavy asymmetric dot gain or high noise without blur).
    if decoded
        .iter()
        .enumerate()
        .any(|(i, d)| is_active(i) && d.as_ref().map_or(true, |b| b.margin > 0.35))
    {
        let mut init_b = vec![0u8; cols * rows];
        for i in 0..cols * rows {
            if known_struct[i] >= 0 {
                init_b[i] = known_struct[i] as u8;
            } else {
                init_b[i] = u8::from(grid_r[i] < med_r);
            }
        }
        let (dfe_b, dfe_c) = run_mono_dfe(
            &grid_r,
            &init_b,
            &known_struct,
            &payload_mask,
            cols,
            rows,
            med_r,
        );
        merge_equalized_mono(ctx, &dfe_b, &dfe_c, decoded, order);
    }
}

#[allow(clippy::too_many_arguments)]
fn equalize_colour_pass(
    rgb: &crate::bitmap::Rgb,
    pw: &colour::PlaneWarp,
    cal: &colour::Calibration,
    ctx: &EqDecodeCtx<'_>,
    cell_xy: &dyn Fn(usize, usize) -> Point,
    cell_px: f64,
    cell_rgb: &mut [[f32; 3]],
    decoded: &mut [Option<BlockDecode>],
    order: &mut Vec<usize>,
) {
    let (cols, rows, planes) = (ctx.cols, ctx.rows, ctx.ink.count());
    let mut payload_mask = vec![false; cols * rows];
    for y in 0..rows {
        let row = y * cols;
        for x in 0..cols {
            let i = row + x;
            let reserved = is_reserved_ink(cols, rows, ctx.f, ctx.unit, ctx.ink, x, y);
            if !reserved {
                payload_mask[i] = true;
            }
            if reserved || !cell_rgb[i][0].is_finite() {
                let b = cell_xy(x, y);
                let (cx, cy) = (x as f64 + 0.5, y as f64 + 0.5);
                let at: [Point; 3] = std::array::from_fn(|c| {
                    let p = c.min(planes - 1);
                    let (dx, dy) = pw.at(p, cx, cy);
                    Point::new(b.x + dx, b.y + dy)
                });
                let r = cal.reflectance(rgb, &at, cell_px);
                cell_rgb[i] = [r[0] as f32, r[1] as f32, r[2] as f32];
            }
        }
    }

    // Deconvolve each active channel's reflectance grid independently before
    // nearest-centroid classification (linear PSF commutes with ink crosstalk).
    let mut deconv_rgb = cell_rgb.to_vec();
    let mut any_deconv = false;
    for c in 0..planes {
        let chan: Vec<f32> = cell_rgb.iter().map(|v| v[c]).collect();
        let (alpha, mv) = blind_deconv_alpha(&chan, cols, rows, &payload_mask);
        if alpha <= 0.0 {
            continue;
        }
        any_deconv = true;
        let a2 = alpha * alpha;
        for y in 1..rows - 1 {
            let row = y * cols;
            for x in 1..cols - 1 {
                let i = row + x;
                let n4 = chan[i - cols] as f64
                    + chan[i + cols] as f64
                    + chan[i - 1] as f64
                    + chan[i + 1] as f64
                    - 4.0 * mv;
                let nd = chan[i - cols - 1] as f64
                    + chan[i - cols + 1] as f64
                    + chan[i + cols - 1] as f64
                    + chan[i + cols + 1] as f64
                    - 4.0 * mv;
                deconv_rgb[i][c] = (chan[i] as f64 - alpha * n4 + a2 * nd) as f32;
            }
        }
    }
    if !any_deconv {
        return;
    }

    merge_colour_reflectance(ctx, cal, &deconv_rgb, &payload_mask, decoded, order);
}

fn merge_colour_reflectance(
    ctx: &EqDecodeCtx<'_>,
    cal: &colour::Calibration,
    grid_rgb: &[[f32; 3]],
    payload_mask: &[bool],
    decoded: &mut [Option<BlockDecode>],
    order: &mut Vec<usize>,
) {
    let (cols, rows, planes) = (ctx.cols, ctx.rows, ctx.ink.count());
    let n = decoded.len();
    let mut cws = vec![vec![0u8; RS_N]; n];
    let mut conf = vec![vec![f32::MAX; RS_N]; n];
    let mut weak = vec![[(f32::MAX, u16::MAX); 4]; n];
    let mut wh = Whitener::new(WHITEN_SEED_DATA ^ ctx.page_index as u64);

    match ctx.ver {
        FormatVersion::V1 => {
            for (bi_idx, band) in ctx.bands.iter().enumerate() {
                let per_plane = band.codewords / planes;
                let used = per_plane * RS_N * 8;
                let a = choose_interleave_a(band.cells) as u64;
                let mut idx = 0usize;
                for y in band.row0..band.row1 {
                    let row = y * cols;
                    for x in 0..cols {
                        if !payload_mask[row + x] {
                            continue;
                        }
                        let r = grid_rgb[row + x];
                        let (bits, strengths) = cal.decide([r[0] as f64, r[1] as f64, r[2] as f64]);
                        for p in 0..planes {
                            let off = colour::plane_offset_pub(ctx.seed, bi_idx, p, band.cells);
                            let pp = ((a * idx as u64 + off) % band.cells as u64) as usize;
                            let bit = bits[p] ^ wh.next_bit();
                            if pp >= used || per_plane == 0 {
                                continue;
                            }
                            let cw = band.first_cw + p * per_plane + pp % per_plane;
                            let bit_i = pp / per_plane;
                            if bit {
                                cws[cw][bit_i / 8] |= 1 << (7 - (bit_i % 8));
                            }
                            let st = strengths[p] as f32;
                            if st < conf[cw][bit_i / 8] {
                                conf[cw][bit_i / 8] = st;
                            }
                            record_weak_bit(&mut weak[cw], st, bit_i as u16);
                        }
                        idx += 1;
                    }
                }
            }
        }
        FormatVersion::V2 => {
            for (bi_idx, band) in ctx.bands.iter().enumerate() {
                let per_plane = band.codewords / planes;
                let used_tiles = per_plane * RS_N;
                let a = choose_interleave_a(band.tiles) as u64;
                let mut ti = 0usize;
                let mut ty = band.row0;
                while ty + TILE_H <= band.row1 {
                    let mut tx = 0usize;
                    while tx + TILE_W <= cols {
                        if tile_is_free(cols, rows, ctx.f, ctx.unit, ctx.ink, tx, ty) {
                            let mut dest: [Option<(usize, usize)>; 3] = [None; 3];
                            for p in 0..planes {
                                let off = colour::plane_offset_pub(ctx.seed, bi_idx, p, band.tiles);
                                let pp = ((a * ti as u64 + off) % band.tiles as u64) as usize;
                                if pp < used_tiles && per_plane > 0 {
                                    dest[p] = Some((
                                        band.first_cw + p * per_plane + pp % per_plane,
                                        pp / per_plane,
                                    ));
                                }
                            }
                            for dy in 0..TILE_H {
                                let row = (ty + dy) * cols;
                                for dx in 0..TILE_W {
                                    let bit_k = dy * TILE_W + dx;
                                    let r = grid_rgb[row + tx + dx];
                                    let (bits, strengths) =
                                        cal.decide([r[0] as f64, r[1] as f64, r[2] as f64]);
                                    for p in 0..planes {
                                        let bit = bits[p] ^ wh.next_bit();
                                        if let Some((cw, sym)) = dest[p] {
                                            if bit {
                                                cws[cw][sym] |= 1 << (7 - bit_k);
                                            }
                                            let st = strengths[p] as f32;
                                            if st < conf[cw][sym] {
                                                conf[cw][sym] = st;
                                            }
                                            record_weak_bit(
                                                &mut weak[cw],
                                                st,
                                                (sym * 8 + bit_k) as u16,
                                            );
                                        }
                                    }
                                }
                            }
                            ti += 1;
                        }
                        tx += TILE_W;
                    }
                    ty += TILE_H;
                }
            }
        }
    }

    for i in 0..n {
        let implicit = match ctx.slot_meta {
            None => None,
            Some(meta) => match meta[i] {
                None => continue,
                Some(im) => Some(im),
            },
        };
        let old_margin = decoded[i].as_ref().map(|d| d.margin);
        if old_margin.is_some_and(|m| m <= 0.35) {
            continue;
        }
        if let Some(d) =
            decode_cw_with_ladder(&cws[i], &conf[i], &weak[i], ctx.ecc, implicit, order)
        {
            if old_margin.map_or(true, |om| d.margin < om) {
                decoded[i] = Some(d);
            }
        }
    }
}

/// Pass 3 for colour pages: track the K sync-mark grid independently in each
/// active RGB channel so nonlinear camera lateral chromatic aberration (radial
/// R/G/B magnification mismatch + lens distortion) is removed per channel, then
/// refit residual printer ink-to-K registration and calibration patches.
#[allow(clippy::too_many_arguments)]
fn chromatic_rgb_warp_pass(
    rgb: &crate::bitmap::Rgb,
    ctx: &EqDecodeCtx<'_>,
    h_uv2img: &Homography,
    cell_uv: &dyn Fn(f64, f64) -> Point,
    node_at: &[Option<(usize, usize)>],
    nx: usize,
    ny: usize,
    lum_disp: &[Option<(f64, f64)>],
    cell_px: f64,
    decoded: &mut [Option<BlockDecode>],
    order: &mut Vec<usize>,
) {
    let (cols, rows, planes) = (ctx.cols, ctx.rows, ctx.ink.count());
    let lum_tracked = lum_disp.iter().filter(|d| d.is_some()).count();
    let predict = |bx: usize, by: usize| h_uv2img.apply(cell_uv((bx + 2) as f64, (by + 2) as f64));

    let mut ch_disps: Vec<Vec<Option<(f64, f64)>>> = Vec::with_capacity(planes);
    let mut any_diverged = false;
    for p in 0..planes {
        let ch = colour::PLANE_CHANNEL[p];
        let mut px = Vec::with_capacity(rgb.w * rgb.h);
        for y in 0..rgb.h {
            for x in 0..rgb.w {
                px.push(rgb.get(x, y)[ch]);
            }
        }
        let ch_img = Gray {
            w: rgb.w,
            h: rgb.h,
            px,
        };
        let ch_int = Integral::new(&ch_img);
        let ch_white = white_level_from_hist(&histogram(&ch_img), ch_img.px.len());
        let d = track_sync_field(
            &ch_img, &ch_int, node_at, nx, ny, &predict, cell_px, ch_white,
        );
        let tracked = d.iter().filter(|x| x.is_some()).count();
        if tracked >= (lum_tracked / 2).max(4) {
            // Check whether this channel actually deviates from luminance sync.
            let max_diff = d
                .iter()
                .zip(lum_disp.iter())
                .filter_map(|(a, b)| Some(((*a)?, (*b)?)))
                .map(|(a, b)| ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt())
                .fold(0.0f64, f64::max);
            if max_diff > cell_px * 0.08 {
                any_diverged = true;
            }
            ch_disps.push(d);
        } else {
            ch_disps.push(lum_disp.to_vec());
        }
    }
    if !any_diverged {
        return;
    }

    let warped_ch = |plane: usize, cx: f64, cy: f64| -> Point {
        let p0 = h_uv2img.apply(cell_uv(cx, cy));
        let d = lookup_disp(&ch_disps[plane.min(planes - 1)], nx, ny, cx, cy);
        Point::new(p0.x + d.0, p0.y + d.1)
    };
    let Some(pw_ch) = colour::plane_warp_per_plane(
        rgb, &warped_ch, cols, rows, ctx.f, ctx.unit, planes, cell_px,
    ) else {
        return;
    };
    let white = colour::WhiteMap::new(rgb, (cell_px * 8.0).max(16.0) as usize);
    let patches = cal_patches_for(cols, rows, ctx.f, ctx.unit, ctx.ink);
    let pos_ch = |plane: usize, cx: f64, cy: f64| -> Point {
        let base = warped_ch(plane, cx, cy);
        let d = pw_ch.at(plane, cx, cy);
        Point::new(base.x + d.0, base.y + d.1)
    };
    let Some(cal_ch) = colour::calibrate(rgb, planes, &patches, &pos_ch, white, cell_px) else {
        return;
    };

    let mut payload_mask = vec![false; cols * rows];
    let mut grid_rgb = vec![[1.0f32; 3]; cols * rows];
    for y in 0..rows {
        let row = y * cols;
        for x in 0..cols {
            let i = row + x;
            payload_mask[i] = !is_reserved_ink(cols, rows, ctx.f, ctx.unit, ctx.ink, x, y);
            let (cx, cy) = (x as f64 + 0.5, y as f64 + 0.5);
            let at: [Point; 3] = std::array::from_fn(|c| pos_ch(c.min(planes - 1), cx, cy));
            let r = cal_ch.reflectance(rgb, &at, cell_px);
            grid_rgb[i] = [r[0] as f32, r[1] as f32, r[2] as f32];
        }
    }

    // First try direct per-channel-warped sampling.
    merge_colour_reflectance(ctx, &cal_ch, &grid_rgb, &payload_mask, decoded, order);

    // If blocks remain erased or marginal (e.g. chromatic aberration + lens blur),
    // follow up with 3x3 blind colour deconvolution on the aligned reflectance grid.
    let still_needs = decoded.iter().enumerate().any(|(i, d)| {
        let active = ctx.slot_meta.map_or(true, |m| m[i].is_some());
        active && d.as_ref().map_or(true, |b| b.margin > 0.40)
    });
    if still_needs {
        let mut deconv_rgb = grid_rgb.clone();
        let mut any_deconv = false;
        for c in 0..planes {
            let chan: Vec<f32> = grid_rgb.iter().map(|v| v[c]).collect();
            let (alpha, mv) = blind_deconv_alpha(&chan, cols, rows, &payload_mask);
            if alpha <= 0.0 {
                continue;
            }
            any_deconv = true;
            let a2 = alpha * alpha;
            for y in 1..rows - 1 {
                let row = y * cols;
                for x in 1..cols - 1 {
                    let i = row + x;
                    let n4 = chan[i - cols] as f64
                        + chan[i + cols] as f64
                        + chan[i - 1] as f64
                        + chan[i + 1] as f64
                        - 4.0 * mv;
                    let nd = chan[i - cols - 1] as f64
                        + chan[i - cols + 1] as f64
                        + chan[i + cols - 1] as f64
                        + chan[i + cols + 1] as f64
                        - 4.0 * mv;
                    deconv_rgb[i][c] = (chan[i] as f64 - alpha * n4 + a2 * nd) as f32;
                }
            }
        }
        if any_deconv {
            merge_colour_reflectance(ctx, &cal_ch, &deconv_rgb, &payload_mask, decoded, order);
        }
    }
}

/// Track the 2D sync-mark displacement field across a monochrome plane by
/// region-growing inward from the four corners with bounded linear extrapolation.
#[allow(clippy::too_many_arguments)]
fn track_sync_field(
    img: &Gray,
    integral: &Integral,
    node_at: &[Option<(usize, usize)>],
    nx: usize,
    ny: usize,
    predict: &dyn Fn(usize, usize) -> Point,
    cell_px: f64,
    white: f64,
) -> Vec<Option<(f64, f64)>> {
    let mut disp: Vec<Option<(f64, f64)>> = vec![None; nx * ny];
    let mut queue: std::collections::VecDeque<usize> = Default::default();
    for &(gx, gy) in &[(0usize, 0usize), (nx - 1, 0), (0, ny - 1), (nx - 1, ny - 1)] {
        for r in 0..6 {
            let mut done = false;
            for dy in 0..=r {
                for dx in 0..=r {
                    let (ix, iy) = (
                        if gx == 0 {
                            gx + dx
                        } else {
                            gx.saturating_sub(dx)
                        },
                        if gy == 0 {
                            gy + dy
                        } else {
                            gy.saturating_sub(dy)
                        },
                    );
                    if ix >= nx || iy >= ny {
                        continue;
                    }
                    let i = iy * nx + ix;
                    if disp[i].is_some() {
                        continue;
                    }
                    if let Some((bx, by)) = node_at[i] {
                        let p0 = predict(bx, by);
                        if let Some(q) =
                            locate_sync(img, integral, p0, cell_px, cell_px * 2.5, white)
                        {
                            disp[i] = Some((q.x - p0.x, q.y - p0.y));
                            queue.push_back(i);
                            done = true;
                        }
                    }
                }
            }
            if done {
                break;
            }
        }
    }

    while let Some(i) = queue.pop_front() {
        let (gx, gy) = (i % nx, i / nx);
        for (dx, dy) in [(1i32, 0i32), (-1, 0), (0, 1), (0, -1)] {
            let (jx, jy) = (gx as i32 + dx, gy as i32 + dy);
            if jx < 0 || jy < 0 || jx >= nx as i32 || jy >= ny as i32 {
                continue;
            }
            let j = jy as usize * nx + jx as usize;
            if disp[j].is_some() {
                continue;
            }
            let Some((bx, by)) = node_at[j] else { continue };
            let Some(d_here) = disp[i] else { continue };
            let (px2, py2) = (jx - 2 * dx, jy - 2 * dy);
            let guess = if px2 >= 0
                && py2 >= 0
                && px2 < nx as i32
                && py2 < ny as i32
                && disp[py2 as usize * nx + px2 as usize].is_some()
            {
                let d_prev = disp[py2 as usize * nx + px2 as usize].unwrap();
                let lim = cell_px * 2.0;
                (
                    d_here.0 + (d_here.0 - d_prev.0).clamp(-lim, lim),
                    d_here.1 + (d_here.1 - d_prev.1).clamp(-lim, lim),
                )
            } else {
                d_here
            };
            let p0 = predict(bx, by);
            let from = Point::new(p0.x + guess.0, p0.y + guess.1);
            if let Some(q) = locate_sync(img, integral, from, cell_px, cell_px * 2.2, white) {
                let d = (q.x - p0.x, q.y - p0.y);
                let step = ((d.0 - d_here.0).powi(2) + (d.1 - d_here.1).powi(2)).sqrt();
                if step < cell_px * 3.0 {
                    disp[j] = Some(d);
                    queue.push_back(j);
                }
            }
        }
    }
    disp
}

/// Bilinear interpolation of a tracked sync-mark displacement field at cell
/// coordinate `(cx, cy)`.
#[inline]
fn lookup_disp(disp: &[Option<(f64, f64)>], nx: usize, ny: usize, cx: f64, cy: f64) -> (f64, f64) {
    let gx = ((cx - 2.0) / SYNC_PERIOD as f64).clamp(0.0, (nx - 1) as f64);
    let gy = ((cy - 2.0) / SYNC_PERIOD as f64).clamp(0.0, (ny - 1) as f64);
    let (x0, y0) = (gx.floor() as usize, gy.floor() as usize);
    let (x1, y1) = ((x0 + 1).min(nx - 1), (y0 + 1).min(ny - 1));
    let (fx, fy) = (gx - x0 as f64, gy - y0 as f64);
    let mut acc = (0.0, 0.0);
    let mut wsum = 0.0;
    for (xi, yi, w) in [
        (x0, y0, (1.0 - fx) * (1.0 - fy)),
        (x1, y0, fx * (1.0 - fy)),
        (x0, y1, (1.0 - fx) * fy),
        (x1, y1, fx * fy),
    ] {
        if let Some(d) = disp[yi * nx + xi] {
            acc.0 += d.0 * w;
            acc.1 += d.1 * w;
            wsum += w;
        }
    }
    if wsum > 1e-6 {
        (acc.0 / wsum, acc.1 / wsum)
    } else {
        (0.0, 0.0)
    }
}

/// Mean of the central part of a cell, avoiding the edges where dot gain and
/// scanner MTF do their damage, plus the spread across those samples.
///
/// PLAN.md 5.8 proposed the central 50%. Measured, much tighter is better. The
/// synthetic degradations are indifferent between +/-0.13 and +/-0.08 cell, but
/// a real photograph at 3.6 pixels per cell is not: the wider aperture reaches
/// into the neighbours, and closing it was the difference between four blocks
/// short and a byte-identical recovery.
pub(crate) fn sample_cell(img: &Gray, px: f64, py: f64, cell_px: f64) -> (f64, f64) {
    let (sx, sy) = (px - 0.5, py - 0.5);
    let o = cell_px * 0.08;
    let pts = [(0.0, 0.0), (-o, -o), (o, -o), (-o, o), (o, o)];
    let mut vs = [0.0f64; 5];
    for (i, (dx, dy)) in pts.iter().enumerate() {
        vs[i] = img.sample(sx + dx, sy + dy);
    }
    let m = vs.iter().sum::<f64>() / 5.0;
    let var = vs.iter().map(|v| (v - m) * (v - m)).sum::<f64>() / 5.0;
    (m, var.sqrt())
}

fn read_descriptor(
    img: &Gray,
    integral: &Integral,
    h: &Homography,
    aspect: f64,
    span_x: f64,
    finder_unit_px: f64,
) -> Option<Descriptor> {
    if let Some(d) = read_descriptor_spec(
        img,
        integral,
        h,
        aspect,
        span_x,
        finder_unit_px,
        STRIP_V2,
        FormatVersion::V2,
    ) {
        return Some(d);
    }
    read_descriptor_spec(
        img,
        integral,
        h,
        aspect,
        span_x,
        finder_unit_px,
        STRIP_V1,
        FormatVersion::V1,
    )
}

#[allow(clippy::too_many_arguments)]
fn read_descriptor_spec(
    img: &Gray,
    integral: &Integral,
    h: &Homography,
    aspect: f64,
    span_x: f64,
    finder_unit_px: f64,
    spec: StripSpec,
    expected_ver: FormatVersion,
) -> Option<Descriptor> {
    let du = 1.0 / spec.units_across;
    let dv = aspect / spec.units_across;
    let ds_px = du * span_x;
    let top = -(spec.block_rows as f64 + desc_gap_cells(finder_unit_px / ds_px)) * dv;
    let mk = spec.marker as f64 / 2.0;
    let nominal = [
        (mk, mk),
        (spec.block_cols as f64 - mk, mk),
        (mk, spec.block_rows as f64 - mk),
        (spec.block_cols as f64 - mk, spec.block_rows as f64 - mk),
    ];
    let src = nominal.map(|(x, y)| Point::new(x, y));
    let predict = |cx: f64, cy: f64| h.apply(Point::new(cx * du, top + cy * dv));

    // Two ways to place the strip's corner markers, tried in turn. The matched
    // search is much better when the first prediction is well off, as it is on a
    // photograph; the plain centroid is better when the marker is clean and the
    // prediction is already close. Whichever produces a descriptor that passes
    // its CRC is the right one, so simply try both.
    let mut best_h: Option<Homography> = None;
    for strategy in 0..2 {
        let mut dst = [Point::new(0.0, 0.0); 4];
        for (i, &(cx, cy)) in nominal.iter().enumerate() {
            let p = predict(cx, cy);
            dst[i] = if strategy == 0 {
                locate_solid(img, integral, p, ds_px * 1.5, ds_px * 3.5).unwrap_or(p)
            } else {
                refine_dark(img, p, ds_px * 2.5).unwrap_or(p)
            };
        }
        let Some(mut m) = Homography::from_four(&src, &dst) else {
            continue;
        };
        if strategy == 0 {
            // Once there is a strip homography it predicts its own markers far
            // better than an extrapolation from the page corners can, so
            // re-locate from it and refit.
            for _ in 0..2 {
                for i in 0..4 {
                    let p = m.apply(src[i]);
                    if let Some(q) = locate_solid(img, integral, p, ds_px * 1.5, ds_px * 1.5) {
                        dst[i] = q;
                    }
                }
                let Some(m2) = Homography::from_four(&src, &dst) else {
                    break;
                };
                m = m2;
            }
            best_h = Some(m);
        }
        if let Some(d) = read_strip_spec(
            img,
            integral,
            |x, y| m.apply(Point::new(x, y)),
            ds_px,
            spec,
            expected_ver,
        ) {
            return Some(d);
        }
    }

    // For v2 full-width strips, fall back to a piecewise two-panel homography
    // anchored by the top and bottom midpoint markers to follow page curl.
    if spec.has_mid_markers {
        let mid_cx = ((spec.block_cols - spec.marker) / 2) as f64 + mk;
        let pts6 = [
            Point::new(mk, mk),
            Point::new(mid_cx, mk),
            Point::new(spec.block_cols as f64 - mk, mk),
            Point::new(mk, spec.block_rows as f64 - mk),
            Point::new(mid_cx, spec.block_rows as f64 - mk),
            Point::new(spec.block_cols as f64 - mk, spec.block_rows as f64 - mk),
        ];
        let mut dst6 = [Point::new(0.0, 0.0); 6];
        for (i, pt) in pts6.iter().enumerate() {
            let p = match best_h {
                Some(m) => m.apply(*pt),
                None => predict(pt.x, pt.y),
            };
            dst6[i] = locate_solid(img, integral, p, ds_px * 1.5, ds_px * 3.5).unwrap_or(p);
        }
        let src_l = [pts6[0], pts6[1], pts6[3], pts6[4]];
        let dst_l = [dst6[0], dst6[1], dst6[3], dst6[4]];
        let src_r = [pts6[1], pts6[2], pts6[4], pts6[5]];
        let dst_r = [dst6[1], dst6[2], dst6[4], dst6[5]];
        if let (Some(hl), Some(hr)) = (
            Homography::from_four(&src_l, &dst_l),
            Homography::from_four(&src_r, &dst_r),
        ) {
            if let Some(d) = read_strip_spec(
                img,
                integral,
                |x, y| {
                    if x < mid_cx {
                        hl.apply(Point::new(x, y))
                    } else {
                        hr.apply(Point::new(x, y))
                    }
                },
                ds_px,
                spec,
                expected_ver,
            ) {
                return Some(d);
            }
        }
    }
    None
}

/// Sample a descriptor strip through a coordinate map and decode it.
fn read_strip_spec<F: Fn(f64, f64) -> Point>(
    img: &Gray,
    integral: &Integral,
    map_pt: F,
    ds_px: f64,
    spec: StripSpec,
    expected_ver: FormatVersion,
) -> Option<Descriptor> {
    let decode_strip_cw = |cw: &[u8], conf: &[f32; RS_N]| -> Option<Descriptor> {
        let nsym = RS_N - DESC_RS_K;
        let mut cand = cw.to_vec();
        if rs_decode(&mut cand, nsym, &[]).is_ok() {
            if let Some(d) = Descriptor::from_message(&cand[..DESC_RS_K]) {
                if d.version() == Some(expected_ver) {
                    return Some(d);
                }
            }
        }
        let mut order: Vec<usize> = (0..RS_N).collect();
        order.sort_by(|&a, &b| conf[a].total_cmp(&conf[b]));
        for &take in &[4usize, 8, 16, 24, 32, 48, 64, 80, 96, 112, 128] {
            let take = take.min(nsym);
            cand.copy_from_slice(cw);
            if rs_decode(&mut cand, nsym, &order[..take]).is_ok() {
                if let Some(d) = Descriptor::from_message(&cand[..DESC_RS_K]) {
                    if d.version() == Some(expected_ver) {
                        return Some(d);
                    }
                }
            }
        }
        None
    };

    let mut cw = vec![0u8; RS_N];
    let mut conf = [f32::MAX; RS_N];
    let mut wh = Whitener::new(WHITEN_SEED_DESC);
    let half = (ds_px * 1.5).max(2.0);
    for r in 0..spec.data_rows {
        for c in 0..spec.data_cols {
            let p = map_pt(
                (c + spec.data_off) as f64 + 0.5,
                (r + spec.data_off) as f64 + 0.5,
            );
            let (v, sp) = sample_cell(img, p.x, p.y, ds_px);
            let (mm, sd) = integral.stats(p.x, p.y, half);
            let t = mm * (1.0 + SAUVOLA_K * (sd / SAUVOLA_R - 1.0));
            let bit = (v < t) ^ wh.next_bit();
            let i = r * spec.data_cols + c;
            if bit {
                cw[i / 8] |= 1 << (7 - (i % 8));
            }
            let st = ((v - t).abs() / sd.max(6.0)) as f32 - (sp / 64.0) as f32;
            if st < conf[i / 8] {
                conf[i / 8] = st;
            }
        }
    }
    if let Some(d) = decode_strip_cw(&cw, &conf) {
        return Some(d);
    }

    // Fallback for heavy optical blur or dot gain on the descriptor strip:
    // sample the full strip block (including markers/quiet border), normalize
    // illumination column-wise, and sweep a 3x3 separable inverse PSF.
    let mut raw = vec![0.0f64; spec.block_cols * spec.block_rows];
    let mut col_hi = vec![16.0f64; spec.block_cols];
    for r in 0..spec.block_rows {
        for c in 0..spec.block_cols {
            let p = map_pt(c as f64 + 0.5, r as f64 + 0.5);
            let (v, _) = sample_cell(img, p.x, p.y, ds_px);
            raw[r * spec.block_cols + c] = v;
            if v > col_hi[c] {
                col_hi[c] = v;
            }
        }
    }
    let mut grid = vec![0.5f64; spec.block_cols * spec.block_rows];
    for c in 0..spec.block_cols {
        let lo_c = c.saturating_sub(8);
        let hi_c = (c + 8).min(spec.block_cols - 1);
        let w = col_hi[lo_c..=hi_c].iter().copied().fold(16.0f64, f64::max);
        for r in 0..spec.block_rows {
            grid[r * spec.block_cols + c] = raw[r * spec.block_cols + c] / w;
        }
    }
    let mut mv = 0.0;
    for r in 0..spec.data_rows {
        for c in 0..spec.data_cols {
            mv += grid[(r + spec.data_off) * spec.block_cols + c + spec.data_off];
        }
    }
    mv /= (spec.data_rows * spec.data_cols) as f64;

    let mut deconv = vec![0.0f32; spec.data_rows * spec.data_cols];
    let mask = vec![true; spec.data_rows * spec.data_cols];
    for &alpha in &[0.0f64, 0.12, 0.20, 0.28] {
        let a2 = alpha * alpha;
        for r in 0..spec.data_rows {
            let gr = r + spec.data_off;
            for c in 0..spec.data_cols {
                let gc = c + spec.data_off;
                let idx = gr * spec.block_cols + gc;
                let n4 = grid[idx - spec.block_cols]
                    + grid[idx + spec.block_cols]
                    + grid[idx - 1]
                    + grid[idx + 1]
                    - 4.0 * mv;
                let nd = grid[idx - spec.block_cols - 1]
                    + grid[idx - spec.block_cols + 1]
                    + grid[idx + spec.block_cols - 1]
                    + grid[idx + spec.block_cols + 1]
                    - 4.0 * mv;
                deconv[r * spec.data_cols + c] = (grid[idx] - alpha * n4 + a2 * nd) as f32;
            }
        }
        let thr = median_of_payload(&deconv, &mask);
        cw.fill(0);
        conf.fill(f32::MAX);
        let mut wh2 = Whitener::new(WHITEN_SEED_DESC);
        for i in 0..(spec.data_rows * spec.data_cols) {
            let v = deconv[i];
            if (v < thr) ^ wh2.next_bit() {
                cw[i / 8] |= 1 << (7 - (i % 8));
            }
            let st = (v - thr).abs();
            if st < conf[i / 8] {
                conf[i / 8] = st;
            }
        }
        if let Some(d) = decode_strip_cw(&cw, &conf) {
            return Some(d);
        }
    }
    None
}

/// Find a sync mark: a two-cell dark core inside a four-cell block that is
/// otherwise white. Scoring the contrast between core and surround, rather than
/// darkness alone, is what separates it from the random dark clusters that
/// payload cells throw up constantly.
pub(crate) fn locate_sync(
    img: &Gray,
    integral: &Integral,
    at: Point,
    cell_px: f64,
    search: f64,
    white: f64,
) -> Option<Point> {
    let half = cell_px * 0.9;
    // The sync mark is a 2x2-cell dark square inside a 4x4-cell white square,
    // so the white annulus midline is the square of half-side 1.5 cells.
    // Sampling a circle at radius 1.5 puts the diagonals at ±1.06 cells -
    // right on the dark core corners, where any dot gain or blur turns the
    // true centre into a local minimum and pulls sync marks off by ~0.5 cells.
    let ring_r = cell_px * 1.5;
    let ring_offsets = [
        (ring_r, 0.0),
        (ring_r, ring_r),
        (0.0, ring_r),
        (-ring_r, ring_r),
        (-ring_r, 0.0),
        (-ring_r, -ring_r),
        (0.0, -ring_r),
        (ring_r, -ring_r),
    ];
    let step = (cell_px * 0.25).max(0.5);
    let score_at = |p: Point| -> Option<f64> {
        if !(p.x >= ring_r
            && p.y >= ring_r
            && p.x + ring_r < img.w as f64
            && p.y + ring_r < img.h as f64)
        {
            return None;
        }
        let (core, _) = integral.stats(p.x, p.y, half);
        let mut ring = 0.0;
        for &(ox, oy) in &ring_offsets {
            ring += img.sample(p.x - 0.5 + ox, p.y - 0.5 + oy);
        }
        Some(ring / 8.0 - core)
    };
    // Average across any flat maximum plateau (which occurs on clean or binary
    // dot-gained scans) instead of locking onto its top-left corner.
    let mut best_sc = f64::NEG_INFINITY;
    let (mut sum_x, mut sum_y, mut cnt) = (0.0, 0.0, 0usize);
    let mut dy = -search;
    while dy <= search {
        let mut dx = -search;
        while dx <= search {
            let p = Point::new(at.x + dx, at.y + dy);
            if let Some(sc) = score_at(p) {
                if sc > best_sc + 1e-3 {
                    best_sc = sc;
                    sum_x = p.x;
                    sum_y = p.y;
                    cnt = 1;
                } else if sc >= best_sc - 1e-3 {
                    sum_x += p.x;
                    sum_y += p.y;
                    cnt += 1;
                }
            }
            dx += step;
        }
        dy += step;
    }
    if cnt == 0 {
        return None;
    }
    let sc = best_sc;
    let p = Point::new(sum_x / cnt as f64, sum_y / cnt as f64);
    // Two bars, and a mark must clear both.
    //
    // What identifies a sync mark is not that its core is dark. On a colour page
    // the cyan-magenta overprint is as dark as black ink - measured on a real
    // print, structural black read (20,16,14) and the darkest payload (0,0,9) -
    // so no darkness test separates them. What is distinctive is that the mark
    // sits in twelve cells of bare paper, which random payload essentially never
    // produces. So the primary bar is a fraction of the full paper-to-ink swing.
    //
    // The local standard deviation is kept as a second bar because it adapts to a
    // shadowed corner, where everything is compressed and an absolute threshold
    // would stop the search exactly where the page is hardest to read. Set high
    // on purpose: a rejected mark leaves a hole its neighbours interpolate
    // across, which is nearly free on a smooth field, while an accepted *wrong*
    // one derails the region growing and takes the rest of the page with it.
    // Measured on a real photograph, raising it from 0.55 to 1.2 took the
    // recovered blocks from 78 to 167 and the cell error from 13% to 1.5%.
    let (_, sd) = integral.stats(p.x, p.y, cell_px * 4.0);
    if sc < (sd * 1.2).max(8.0) || sc < white * 0.35 {
        return None;
    }
    Some(p)
}

/// Find a solid dark square of known size near a predicted position.
///
/// A plain darkness centroid is not enough when the square has payload cells
/// immediately beside it, as the descriptor strip's corner markers do: any
/// window wide enough to hold the marker also holds data, and the data drags the
/// centroid. Searching for the *darkest box of the marker's own size* locks on
/// instead - a solid marker averages near black where half-inked payload
/// averages mid-grey - and only then is the centroid taken, inside that box.
pub(crate) fn locate_solid(
    img: &Gray,
    integral: &Integral,
    at: Point,
    half: f64,
    search: f64,
) -> Option<Point> {
    let step = (half / 3.0).max(1.0);
    let mut best_m = f64::INFINITY;
    let (mut sum_x, mut sum_y, mut cnt) = (0.0, 0.0, 0usize);
    let mut dy = -search;
    while dy <= search {
        let mut dx = -search;
        while dx <= search {
            let p = Point::new(at.x + dx, at.y + dy);
            if p.x >= half && p.y >= half && p.x + half < img.w as f64 && p.y + half < img.h as f64
            {
                let (m, _) = integral.stats(p.x, p.y, half);
                if m < best_m - 1e-3 {
                    best_m = m;
                    sum_x = p.x;
                    sum_y = p.y;
                    cnt = 1;
                } else if m <= best_m + 1e-3 {
                    sum_x += p.x;
                    sum_y += p.y;
                    cnt += 1;
                }
            }
            dx += step;
        }
        dy += step;
    }
    if cnt == 0 {
        return None;
    }
    let p = Point::new(sum_x / cnt as f64, sum_y / cnt as f64);
    Some(refine_dark(img, p, half).unwrap_or(p))
}

/// Darkness-weighted centroid inside a window; `None` if the window is blank.
pub(crate) fn refine_dark(img: &Gray, at: Point, radius: f64) -> Option<Point> {
    let r = radius.max(1.0);
    let x0 = ((at.x - r).floor().max(0.0)) as usize;
    let y0 = ((at.y - r).floor().max(0.0)) as usize;
    let x1 = ((at.x + r).ceil() as isize).clamp(0, img.w as isize) as usize;
    let y1 = ((at.y + r).ceil() as isize).clamp(0, img.h as isize) as usize;
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let mut lo = 255.0f64;
    let mut hi = 0.0f64;
    for y in y0..y1 {
        for x in x0..x1 {
            let v = img.get(x, y) as f64;
            lo = lo.min(v);
            hi = hi.max(v);
        }
    }
    if hi - lo < 24.0 {
        return None;
    }
    let cut = (lo + hi) * 0.5;
    let (mut sx, mut sy, mut sw) = (0.0, 0.0, 0.0);
    for y in y0..y1 {
        for x in x0..x1 {
            let v = img.get(x, y) as f64;
            if v < cut {
                let w = cut - v;
                sx += x as f64 * w;
                sy += y as f64 * w;
                sw += w;
            }
        }
    }
    if sw <= 0.0 {
        return None;
    }
    Some(Point::new(sx / sw + 0.5, sy / sw + 0.5))
}

fn histogram(img: &Gray) -> [u64; 256] {
    let mut hist = [0u64; 256];
    for &p in &img.px {
        hist[p as usize] += 1;
    }
    hist
}

/// Paper white, as a high percentile of the page. Robust to the ink covering
/// most of it and to a scan that is not brightly lit.
fn white_level_from_hist(hist: &[u64; 256], total: usize) -> f64 {
    let cut = (total as f64 * 0.92) as u64;
    let mut acc = 0u64;
    for (v, &n) in hist.iter().enumerate() {
        acc += n;
        if acc >= cut {
            return v as f64;
        }
    }
    255.0
}

fn otsu_from_hist(hist: &[u64; 256], total: usize) -> u8 {
    let total = total as u64;
    let sum: f64 = (0..256).map(|i| i as f64 * hist[i] as f64).sum();
    let (mut wb, mut sb, mut best, mut thr) = (0u64, 0.0f64, -1.0f64, 128u8);
    for t in 0..256 {
        wb += hist[t];
        if wb == 0 {
            continue;
        }
        let wf = total - wb;
        if wf == 0 {
            break;
        }
        sb += t as f64 * hist[t] as f64;
        let mb = sb / wb as f64;
        let mf = (sum - sb) / wf as f64;
        let v = wb as f64 * wf as f64 * (mb - mf) * (mb - mf);
        if v > best {
            best = v;
            thr = t as u8;
        }
    }
    thr
}

fn otsu(img: &Gray) -> u8 {
    let hist = histogram(img);
    otsu_from_hist(&hist, img.px.len())
}

/// Locate finder patterns by the 1:1:3:1:1 run-length signature, verified in
/// both axes and clustered. Candidates are restricted to the page corners,
/// which is what keeps random payload cells from producing false positives.
fn find_finders(img: &Gray, thr: u8) -> Vec<(Point, f64)> {
    find_finders_with(img, |x, y| img.get(x, y) <= thr)
}

/// Adaptive local-tile threshold fallback for finder detection when a heavy
/// shadow or illumination gradient pushes one corner past global Otsu.
fn find_finders_adaptive(img: &Gray) -> Vec<(Point, f64)> {
    if img.w == 0 || img.h == 0 {
        return Vec::new();
    }
    let tile = (img.w.min(img.h) / 16).clamp(32, 160);
    let tw = img.w.div_ceil(tile);
    let th = img.h.div_ceil(tile);
    let mut lo = vec![255u8; tw * th];
    let mut hi = vec![0u8; tw * th];
    for y in (0..img.h).step_by(2) {
        let ty = (y / tile) * tw;
        for x in (0..img.w).step_by(2) {
            let v = img.get(x, y);
            let i = ty + x / tile;
            if v < lo[i] {
                lo[i] = v;
            }
            if v > hi[i] {
                hi[i] = v;
            }
        }
    }
    let mid: Vec<u8> = (0..tw * th)
        .map(|i| {
            if hi[i] > lo[i].saturating_add(16) {
                ((lo[i] as u16 + hi[i] as u16) / 2) as u8
            } else {
                128
            }
        })
        .collect();
    find_finders_with(img, |x, y| img.get(x, y) <= mid[(y / tile) * tw + x / tile])
}

fn find_finders_with<F: Fn(usize, usize) -> bool>(img: &Gray, dark: F) -> Vec<(Point, f64)> {
    if img.w == 0 || img.h == 0 {
        return Vec::new();
    }
    let mut cands: Vec<(f64, f64, f64)> = Vec::new();
    let mut runs: Vec<(bool, usize, usize)> = Vec::new(); // colour, start, len

    for y in (0..img.h).step_by(2) {
        runs.clear();
        let mut cur = dark(0, y);
        let mut start = 0usize;
        for x in 1..=img.w {
            let d = if x < img.w { dark(x, y) } else { !cur };
            if d != cur {
                runs.push((cur, start, x - start));
                cur = d;
                start = x;
            }
        }
        for w in runs.windows(5) {
            if !(w[0].0 && !w[1].0 && w[2].0 && !w[3].0 && w[4].0) {
                continue;
            }
            let total: usize = w.iter().map(|r| r.2).sum();
            let m = total as f64 / 7.0;
            if m < 1.2 {
                continue;
            }
            let v = m * 0.6;
            let ok = (w[0].2 as f64 - m).abs() < v
                && (w[1].2 as f64 - m).abs() < v
                && (w[2].2 as f64 - 3.0 * m).abs() < 3.0 * v
                && (w[3].2 as f64 - m).abs() < v
                && (w[4].2 as f64 - m).abs() < v;
            if !ok {
                continue;
            }
            let cx = w[2].1 as f64 + w[2].2 as f64 / 2.0;
            if let Some(cy) = verify_vertical_with(img, &dark, cx.round() as usize, y, m) {
                cands.push((cx, cy, m));
            }
        }
    }

    // Cluster.
    let mut clusters: Vec<(f64, f64, f64, usize)> = Vec::new();
    for (x, y, m) in cands {
        let mut hit = false;
        for c in clusters.iter_mut() {
            if (c.0 / c.3 as f64 - x).abs() < m * 2.0 && (c.1 / c.3 as f64 - y).abs() < m * 2.0 {
                c.0 += x;
                c.1 += y;
                c.2 += m;
                c.3 += 1;
                hit = true;
                break;
            }
        }
        if !hit {
            clusters.push((x, y, m, 1));
        }
    }
    let mut out: Vec<(Point, f64, usize)> = clusters
        .into_iter()
        .filter(|c| c.3 >= 3)
        .map(|c| {
            let n = c.3 as f64;
            (Point::new(c.0 / n, c.1 / n), c.2 / n, c.3)
        })
        .collect();
    out.sort_by_key(|c| std::cmp::Reverse(c.2));
    if out.is_empty() {
        return Vec::new();
    }
    // Random payload cells occasionally produce a 1:1:3:1:1 run by chance, but
    // never with consistent support or a consistent module size. Real finders
    // are crossed by dozens of scan lines and all share one unit, so keep only
    // candidates agreeing with the best-supported one.
    let top = out[0].2 as f64;
    let unit0 = out[0].1;
    out.retain(|c| c.2 as f64 >= (top * 0.25).max(3.0) && (c.1 - unit0).abs() / unit0 < 0.25);
    out.truncate(12);
    out.into_iter().map(|c| (c.0, c.1)).collect()
}

fn verify_vertical_with<F: Fn(usize, usize) -> bool>(
    img: &Gray,
    dark_at: &F,
    x: usize,
    y: usize,
    m: f64,
) -> Option<f64> {
    if x >= img.w {
        return None;
    }
    let dark = |yy: usize| dark_at(x, yy);
    if !dark(y) {
        return None;
    }
    let mut up = y;
    let mut runs_up = [0usize; 3];
    let mut colour = true;
    for k in 0..3 {
        let mut n = 0;
        while up > 0 && dark(up - 1) == colour {
            up -= 1;
            n += 1;
            if n as f64 > m * 6.0 {
                return None;
            }
        }
        runs_up[k] = n;
        colour = !colour;
        if up == 0 {
            break;
        }
    }
    let mut down = y;
    let mut runs_dn = [0usize; 3];
    colour = true;
    for k in 0..3 {
        let mut n = 0;
        while down + 1 < img.h && dark(down + 1) == colour {
            down += 1;
            n += 1;
            if n as f64 > m * 6.0 {
                return None;
            }
        }
        runs_dn[k] = n;
        colour = !colour;
        if down + 1 >= img.h {
            break;
        }
    }
    let centre_run = (runs_up[0] + runs_dn[0] + 1) as f64;
    if (centre_run - 3.0 * m).abs() > 2.0 * m {
        return None;
    }
    for k in 1..3 {
        if (runs_up[k] as f64 - m).abs() > m * 0.8 || (runs_dn[k] as f64 - m).abs() > m * 0.8 {
            return None;
        }
    }
    Some((y as f64 - runs_up[0] as f64 + y as f64 + runs_dn[0] as f64) / 2.0 + 0.5)
}

/// Enumerate plausible finder triples, largest right-angled corner first.
///
/// Area alone is not enough: a stray candidate inside the page can form a
/// slightly larger triangle than the true corners. The caller verifies each
/// triple against the distinct bottom-right marker, so this returns candidates
/// rather than an answer. Rotation by any multiple of 90 degrees resolves here;
/// mirroring does not, and is left to the descriptor retry.
fn orient_candidates(f: &[(Point, f64)]) -> Vec<(Point, Point, Point, f64)> {
    let n = f.len();
    let mut scored: Vec<(f64, usize, usize, usize)> = Vec::new();
    for i in 0..n {
        for j in 0..n {
            for k in j + 1..n {
                if i == j || i == k {
                    continue;
                }
                let (a, b, c) = (f[i].0, f[j].0, f[k].0);
                let v1 = (b.x - a.x, b.y - a.y);
                let v2 = (c.x - a.x, c.y - a.y);
                let l1 = (v1.0 * v1.0 + v1.1 * v1.1).sqrt();
                let l2 = (v2.0 * v2.0 + v2.1 * v2.1).sqrt();
                if l1 < 1.0 || l2 < 1.0 {
                    continue;
                }
                let cos = (v1.0 * v2.0 + v1.1 * v2.1).abs() / (l1 * l2);
                if cos > 0.18 {
                    continue;
                }
                scored.push(((v1.0 * v2.1 - v1.1 * v2.0).abs(), i, j, k));
            }
        }
    }
    scored.sort_by(|a, b| b.0.total_cmp(&a.0));
    scored.truncate(24);
    scored
        .into_iter()
        .map(|(_, i, j, k)| {
            let tl = f[i].0;
            let (mut tr, mut bl) = (f[j].0, f[k].0);
            let cross = (tr.x - tl.x) * (bl.y - tl.y) - (tr.y - tl.y) * (bl.x - tl.x);
            if cross < 0.0 {
                std::mem::swap(&mut tr, &mut bl);
            }
            (tl, tr, bl, (f[i].1 + f[j].1 + f[k].1) / 3.0)
        })
        .collect()
}

/// Locate the solid bottom-right marker near a predicted position.
///
/// The prediction comes from the parallelogram TR + BL - TL, which a homography
/// does *not* preserve: under perspective the true corner drifts away from it.
/// So search a neighbourhood for the darkest three-unit box. A five-unit solid
/// square scores near zero there and random payload cells score near mid-grey,
/// which makes this both the search and the verification.
fn locate_br(img: &Gray, integral: &Integral, at: Point, unit: f64) -> Option<Point> {
    let half = (unit * 1.5).max(2.0);
    // The parallelogram prediction drifts with perspective, so search widely and
    // let the two-part test below reject everything that is not the marker.
    let search = (unit * 8.0).max(8.0);
    let step = (unit * 0.35).max(1.0);
    let mut best_m = f64::INFINITY;
    let (mut sum_x, mut sum_y, mut cnt) = (0.0, 0.0, 0usize);
    let mut dy = -search;
    while dy <= search {
        let mut dx = -search;
        while dx <= search {
            let p = Point::new(at.x + dx, at.y + dy);
            if p.x >= half && p.y >= half && p.x + half < img.w as f64 && p.y + half < img.h as f64
            {
                let (m, _) = integral.stats(p.x, p.y, half);
                if m < best_m - 1e-3 {
                    best_m = m;
                    sum_x = p.x;
                    sum_y = p.y;
                    cnt = 1;
                } else if m <= best_m + 1e-3 {
                    sum_x += p.x;
                    sum_y += p.y;
                    cnt += 1;
                }
            }
            dx += step;
        }
        dy += step;
    }
    if cnt == 0 {
        return None;
    }
    let core = best_m;
    let p = Point::new(sum_x / cnt as f64, sum_y / cnt as f64);
    // Two conditions, because a darkest-box search over a large window will
    // always find *something*. Both are relative, not absolute: an illumination
    // gradient scales the whole neighbourhood, so a fixed brightness threshold
    // would reject a perfectly good marker in a dim corner of the scan.
    let ring = ring_mean(img, p, unit)?;
    // Both tests are relative to the local white level, with nothing absolute in
    // them. A photograph of a real sheet can have half the page in shadow: at a
    // local white of 120 a perfectly good marker reads about 60, and a fixed
    // 90-grey-level contrast requirement threw that away.
    if ring < 40.0 || core > ring * 0.55 || ring - core < ring * 0.25 {
        return None;
    }
    Some(refine_dark(img, p, unit * 3.0).unwrap_or(p))
}

/// Mean brightness on a *square* ring inside the marker's white ring.
///
/// The white ring is the square annulus from 2.5 to 4.5 units; a circle of any
/// radius that fits along the axes clips the marker's corners at 45 degrees, so
/// sample the square instead. Every point below has one coordinate at 3.5 units
/// and the other within 2 units, which is inside the annulus by construction.
fn ring_mean(img: &Gray, at: Point, unit: f64) -> Option<f64> {
    let a = unit * 3.5;
    let mut sum = 0.0;
    let mut n = 0.0;
    for k in 0..5 {
        let t = unit * (k as f64 - 2.0);
        for (dx, dy) in [(a, t), (-a, t), (t, a), (t, -a)] {
            let (x, y) = (at.x + dx, at.y + dy);
            if !(x >= 0.0 && y >= 0.0 && x < img.w as f64 && y < img.h as f64) {
                return None;
            }
            sum += img.sample(x - 0.5, y - 0.5);
            n += 1.0;
        }
    }
    Some(sum / n)
}

// ---------------------------------------------------------------- diagnostics

/// Intermediate decoder state, for diagnosing pages that will not read.
pub struct Probe {
    pub otsu: u8,
    pub finders: Vec<(Point, f64)>,
    pub corners: Option<(Point, Point, Point, Point)>,
    pub aspect: f64,
    pub desc_predicted: Vec<Point>,
    pub desc_refined: Vec<Point>,
    pub desc_ok: bool,
}

pub fn probe(img: &Gray) -> Probe {
    let thr = otsu(img);
    let finders = find_finders(img, thr);
    let mut p = Probe {
        otsu: thr,
        finders: finders.clone(),
        corners: None,
        aspect: 0.0,
        desc_predicted: Vec::new(),
        desc_refined: Vec::new(),
        desc_ok: false,
    };
    let integral = Integral::new(img);
    let cands = orient_candidates(&finders);
    let Some(&(tl, tr, bl, unit)) = cands
        .iter()
        .find(|c| {
            locate_br(
                img,
                &integral,
                Point::new(c.1.x + c.2.x - c.0.x, c.1.y + c.2.y - c.0.y),
                c.3,
            )
            .is_some()
        })
        .or(cands.first())
    else {
        return p;
    };
    let br_pred = Point::new(tr.x + bl.x - tl.x, tr.y + bl.y - tl.y);
    let br = locate_br(img, &integral, br_pred, unit).unwrap_or(br_pred);
    p.corners = Some((tl, tr, bl, br));
    let uv = [
        Point::new(0.0, 0.0),
        Point::new(1.0, 0.0),
        Point::new(0.0, 1.0),
        Point::new(1.0, 1.0),
    ];
    let Some(h) = Homography::from_four(&uv, &[tl, tr, bl, br]) else {
        return p;
    };
    let span_x = tl.dist(tr);
    p.aspect = span_x / tl.dist(bl);
    let desc = read_descriptor(img, &integral, &h, p.aspect, span_x, unit);
    p.desc_ok = desc.is_some();
    let spec = desc
        .as_ref()
        .and_then(Descriptor::version)
        .unwrap_or(FormatVersion::V2)
        .strip_spec();
    let du = 1.0 / spec.units_across;
    let dv = p.aspect / spec.units_across;
    let ds_px = du * span_x;
    let top = -(spec.block_rows as f64 + desc_gap_cells(unit / ds_px)) * dv;
    let m = spec.marker as f64 / 2.0;
    let mut markers = vec![
        (m, m),
        (spec.block_cols as f64 - m, m),
        (m, spec.block_rows as f64 - m),
        (spec.block_cols as f64 - m, spec.block_rows as f64 - m),
    ];
    if spec.has_mid_markers {
        let mid_cx = ((spec.block_cols - spec.marker) / 2) as f64 + m;
        markers.push((mid_cx, m));
        markers.push((mid_cx, spec.block_rows as f64 - m));
    }
    for (cx, cy) in markers {
        let pr = h.apply(Point::new(cx * du, top + cy * dv));
        p.desc_predicted.push(pr);
        p.desc_refined
            .push(refine_dark(img, pr, ds_px * 2.5).unwrap_or(Point::new(f64::NAN, f64::NAN)));
    }
    p
}
