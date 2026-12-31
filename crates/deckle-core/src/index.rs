//! Human- and machine-readable Index Sheet (`DKLI1`) for multi-page jobs.
//!
//! Large multi-page archives and mass print batches need a cover sheet readable
//! both by eye (file directory, SHA-256 checksums, physical sheet checklist
//! grouped by print batch) and by machine (`DKLI1:` Deflate + Base45 QR tiles
//! plus sidecar `index.json` / `index.txt`).
//!
//! Index sheets are printed in archival black-only ink (`K`) at conservative QR
//! density (`0.4 mm` target modules), cleanly skipped by data-page decoders, and
//! redact filenames automatically when encryption or `redact_filenames` is set.

use crate::base45;
use crate::bitmap::Gray;
use crate::crc::crc32c;
use crate::descriptor::{
    Descriptor, COMPRESSION_DEFLATE, COMPRESSION_LZMA, COMPRESSION_NONE, ENCRYPTION_AGE_SCRYPT,
    ENCRYPTION_NONE,
};
use crate::doc::{deflate, inflate, DocPlan, FileEntry};
use crate::font;
use crate::layout::{sequence_block_map, InkPlanes, PageGeometry};
use crate::sha256::{hex, sha256};
use qrcodegen::{Mask, QrCode, QrCodeEcc, QrSegment, Version};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const INDEX_SCHEMA: &str = "deckle.index.v1";
pub const BATCH_SCHEMA: &str = "deckle.batch.v1";
pub const INDEX_QR_PREFIX: &str = "DKLI1:";
pub const BATCH_QR_PREFIX: &str = "DKLB1:";

const QR_QUIET: i32 = 4;
const TARGET_MODULE_MM: f64 = 0.4;
const MIN_MODULE_MM: f64 = 0.25;

/// Controls when an Index Sheet is emitted alongside data pages.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IndexMode {
    /// Emit automatically for multi-page (`data_sheets >= 2`) or multi-file (`files > 1`) jobs.
    #[default]
    Auto,
    /// Always emit an Index Sheet, even for a single-sheet, single-file archive.
    Always,
    /// Never emit an Index Sheet.
    Never,
}

impl IndexMode {
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "always" | "on" | "yes" => Some(Self::Always),
            "never" | "off" | "no" | "none" => Some(Self::Never),
            _ => None,
        }
    }

    pub fn should_emit(self, data_sheets: usize, file_count: usize) -> bool {
        match self {
            Self::Auto => data_sheets >= 2 || file_count > 1,
            Self::Always => true,
            Self::Never => false,
        }
    }
}

/// Optional metadata attached to an archive's Index Sheet.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct IndexOptions {
    pub title: Option<String>,
    pub job_id: Option<String>,
    pub volume_index: u16,
    pub volume_total: u16,
    /// Sheets per print batch on the physical checklist (e.g. 25 sheets/batch).
    pub batch_size: usize,
    /// Omit plaintext filenames and per-file hashes from the Index Sheet.
    pub redact_filenames: bool,
}

impl Default for IndexOptions {
    fn default() -> Self {
        Self {
            title: None,
            job_id: None,
            volume_index: 1,
            volume_total: 1,
            batch_size: 25,
            redact_filenames: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexSheetEntry {
    /// 1-based data sheet number (`1..=data_sheets`).
    pub page: u16,
    pub seq_start: u32,
    pub block_count: u16,
    /// Lowercase hex CRC-32C of this sheet's 96-byte `DKLP` descriptor.
    pub desc_crc32c: String,
    /// 1-based print batch index (computed from `batch_size`).
    pub batch: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexFileEntry {
    pub path: String,
    pub bytes: u64,
    pub sha256: String,
    pub stream_offset: u64,
    /// Exact 1-based data sheet span `[first, last]` when uncompressed & unencrypted;
    /// `None` when compression or encryption spans the whole stream.
    pub sheet_range: Option<(u16, u16)>,
}

/// Canonical machine-readable index carried in `DKLI1` QR tiles and `index.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveIndex {
    pub schema: String,
    pub doc_uuid: String,
    pub job_id: String,
    pub title: String,
    pub volume_index: u16,
    pub volume_total: u16,
    pub format_version: String,
    pub ink: String,
    pub archival_class: String,
    pub compression: String,
    pub encryption: String,
    pub plain_sha256: String,
    pub compressed_bytes: usize,
    pub paper_w_mm: u32,
    pub paper_h_mm: u32,
    pub cell_um: u32,
    pub render_dpi: u32,
    pub ecc: String,
    pub grid_cols: usize,
    pub grid_rows: usize,
    pub fec_groups: usize,
    pub group_data: usize,
    pub group_parity: usize,
    pub sheet_loss_tolerance: usize,
    pub index_sheets: usize,
    pub data_sheets: usize,
    pub bootstrap_sheets: usize,
    pub batch_size: usize,
    pub redacted: bool,
    pub file_count: usize,
    pub total_input_bytes: u64,
    pub sheets: Vec<IndexSheetEntry>,
    pub files: Vec<IndexFileEntry>,
}

/// Placement record for one QR tile on an Index Sheet (used by tests & diagnostics).
#[derive(Clone, Debug)]
pub struct IndexTilePlacement {
    pub sheet: usize,
    pub x: usize,
    pub y: usize,
    pub px: usize,
    pub index: usize,
    pub count: usize,
    pub text: String,
}

/// Rendered Index Sheet images plus machine-readable artifacts.
pub struct IndexRender {
    pub sheets: Vec<Gray>,
    pub tiles: Vec<IndexTilePlacement>,
    pub qr_payload: String,
    pub json_sha256: String,
    pub text_summary: String,
}

/// One entry in a Master Batch Index covering a multi-archive mass print run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchJobSummary {
    pub job_id: String,
    pub title: String,
    pub doc_uuid: String,
    pub format_version: String,
    pub ink: String,
    pub data_sheets: usize,
    pub index_sheets: usize,
    pub bootstrap_sheets: usize,
    pub total_sheets: usize,
    pub plain_sha256_pre: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchIndex {
    pub schema: String,
    pub batch_id: String,
    pub title: String,
    pub printer: String,
    pub total_jobs: usize,
    pub total_sheets: usize,
    pub jobs: Vec<BatchJobSummary>,
}

fn compression_label(code: u8) -> &'static str {
    match code {
        COMPRESSION_NONE => "none",
        COMPRESSION_DEFLATE => "deflate",
        COMPRESSION_LZMA => "lzma",
        _ => "unknown",
    }
}

fn encryption_label(code: u8) -> &'static str {
    match code {
        ENCRYPTION_NONE => "none",
        ENCRYPTION_AGE_SCRYPT => "age-scrypt",
        _ => "unknown",
    }
}

fn ink_label(ink: InkPlanes) -> &'static str {
    match ink {
        InkPlanes::K => "k",
        InkPlanes::Cm => "cm",
        InkPlanes::Cmy => "cmy",
    }
}

fn archival_class_for(ink: InkPlanes) -> &'static str {
    match ink {
        InkPlanes::K => "archival",
        InkPlanes::Cm | InkPlanes::Cmy => "capacity",
    }
}

/// Build an [`ArchiveIndex`] from the planned/encoded archive metadata and input files.
pub fn build_archive_index(
    plan: &DocPlan,
    descriptors: &[Descriptor],
    doc_uuid: &[u8; 16],
    plain_sha256: &[u8; 32],
    files: &[FileEntry],
    bootstrap_sheets: usize,
    opts: &IndexOptions,
) -> ArchiveIndex {
    let first = descriptors.first();
    let comp = first.map(|d| d.compression).unwrap_or(COMPRESSION_NONE);
    let enc = first.map(|d| d.encryption).unwrap_or(ENCRYPTION_NONE);
    let fmt_ver = first.map(|d| d.format_version).unwrap_or(0x0200);
    let batch_size = opts.batch_size.max(1);
    let redacted = opts.redact_filenames || enc != ENCRYPTION_NONE;

    // Map each data block index to its 1-based physical sheet number so uncompressed
    // unencrypted archives can report exact per-file sheet ranges.
    let block_to_sheet: Option<Vec<u16>> = if comp == COMPRESSION_NONE && enc == ENCRYPTION_NONE {
        let seq = sequence_block_map(plan.data_blocks, plan.group_data, plan.group_parity);
        let mut map = vec![1u16; plan.data_blocks];
        for pi in 0..plan.pages {
            let (s, e) = plan.sheet_block_range(pi);
            for &(idx, flags) in &seq[s..e.min(seq.len())] {
                if flags == 0 && (idx as usize) < map.len() {
                    map[idx as usize] = (pi + 1) as u16;
                }
            }
        }
        Some(map)
    } else {
        None
    };

    // Stream offsets in `DKL1`: 32-byte header + N * (2 + name_len + 8 + 32) metadata.
    let mut header_len: u64 = 32;
    for f in files {
        header_len += 2 + f.name.len() as u64 + 8 + 32;
    }

    let mut cur_off = header_len;
    let mut total_input_bytes = 0u64;
    let mut file_entries = Vec::with_capacity(if redacted { 0 } else { files.len() });
    for f in files {
        let len = f.data.len() as u64;
        total_input_bytes += len;
        if !redacted {
            let sheet_range = block_to_sheet.as_ref().map(|bmap| {
                let per = plan.payload_per_block.max(1) as u64;
                let b0 = (cur_off / per) as usize;
                let b1 = if len == 0 {
                    b0
                } else {
                    ((cur_off + len - 1) / per) as usize
                };
                let mut lo = u16::MAX;
                let mut hi = 0u16;
                for b in b0..=b1.min(bmap.len().saturating_sub(1)) {
                    lo = lo.min(bmap[b]);
                    hi = hi.max(bmap[b]);
                }
                if lo == u16::MAX {
                    (1, 1)
                } else {
                    (lo, hi)
                }
            });
            file_entries.push(IndexFileEntry {
                path: f.name.clone(),
                bytes: len,
                sha256: hex(&sha256(&f.data)),
                stream_offset: cur_off,
                sheet_range,
            });
        }
        cur_off += len;
    }

    let sheets: Vec<IndexSheetEntry> = descriptors
        .iter()
        .enumerate()
        .map(|(i, d)| {
            let raw = d.encode();
            IndexSheetEntry {
                page: (i + 1) as u16,
                seq_start: d.seq_start,
                block_count: d.block_count,
                desc_crc32c: format!("{:08x}", crc32c(&raw)),
                batch: i / batch_size + 1,
            }
        })
        .collect();

    let uuid_hex = hex(doc_uuid);
    let default_title = if redacted {
        format!("Encrypted Archive {}", &uuid_hex[..8])
    } else if files.len() == 1 {
        files[0].name.clone()
    } else {
        format!("{} files ({})", files.len(), &uuid_hex[..8])
    };
    let title = opts
        .title
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(default_title);
    let job_id = opts
        .job_id
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("dkl-{}", &uuid_hex[..12]));

    ArchiveIndex {
        schema: INDEX_SCHEMA.into(),
        doc_uuid: uuid_hex,
        job_id,
        title,
        volume_index: opts.volume_index.max(1),
        volume_total: opts.volume_total.max(opts.volume_index.max(1)),
        format_version: format!("0x{fmt_ver:04X}"),
        ink: ink_label(plan.geo.ink).into(),
        archival_class: archival_class_for(plan.geo.ink).into(),
        compression: compression_label(comp).into(),
        encryption: encryption_label(enc).into(),
        plain_sha256: hex(plain_sha256),
        compressed_bytes: plan.payload_len,
        paper_w_mm: plan.geo.page_w_mm.round() as u32,
        paper_h_mm: plan.geo.page_h_mm.round() as u32,
        cell_um: (plan.geo.cell_mm * 1000.0).round() as u32,
        render_dpi: plan.geo.render_dpi,
        ecc: plan.geo.ecc.to_string(),
        grid_cols: plan.geo.cols,
        grid_rows: plan.geo.rows,
        fec_groups: plan.groups,
        group_data: plan.group_data,
        group_parity: plan.group_parity,
        sheet_loss_tolerance: plan.sheet_loss_tolerance(),
        index_sheets: 1,
        data_sheets: plan.pages,
        bootstrap_sheets,
        batch_size,
        redacted,
        file_count: files.len(),
        total_input_bytes,
        sheets,
        files: file_entries,
    }
}

impl ArchiveIndex {
    pub fn to_json(&self) -> Result<String, String> {
        serde_json::to_string_pretty(self).map_err(|e| format!("serialize index json: {e}"))
    }

    pub fn to_compact_json(&self) -> Result<String, String> {
        serde_json::to_string(self).map_err(|e| format!("serialize compact index json: {e}"))
    }

    pub fn from_json(s: &str) -> Result<Self, String> {
        let idx: Self = serde_json::from_str(s).map_err(|e| format!("parse index json: {e}"))?;
        if idx.schema != INDEX_SCHEMA {
            return Err(format!(
                "unsupported index schema '{}' (expected '{INDEX_SCHEMA}')",
                idx.schema
            ));
        }
        Ok(idx)
    }

    /// Plain-text human-readable summary suitable for sidecar `index.txt`.
    pub fn to_text_summary(&self) -> String {
        let mut s = String::new();
        s.push_str(&format!("DECKLE ARCHIVE INDEX ({})\n", self.schema));
        s.push_str(&format!("Title            {}\n", self.title));
        s.push_str(&format!("Job ID           {}\n", self.job_id));
        s.push_str(&format!(
            "Volume           {} of {}\n",
            self.volume_index, self.volume_total
        ));
        s.push_str(&format!("Document UUID    {}\n", self.doc_uuid));
        s.push_str(&format!("Plaintext SHA256 {}\n", self.plain_sha256));
        s.push_str(&format!(
            "Format           {} | ink={} ({}) | {}um ECC-{} | {}x{} @ {} dpi\n",
            self.format_version,
            self.ink,
            self.archival_class,
            self.cell_um,
            self.ecc,
            self.grid_cols,
            self.grid_rows,
            self.render_dpi
        ));
        s.push_str(&format!(
            "Codec            compression={} encryption={} payload={} B\n",
            self.compression, self.encryption, self.compressed_bytes
        ));
        s.push_str(&format!(
            "Sheets           index={} data={} bootstrap={} (total={})\n",
            self.index_sheets,
            self.data_sheets,
            self.bootstrap_sheets,
            self.index_sheets + self.data_sheets + self.bootstrap_sheets
        ));
        s.push_str(&format!(
            "Loss tolerance   any {} of {} data sheets may be lost\n\n",
            self.sheet_loss_tolerance, self.data_sheets
        ));
        if self.redacted {
            s.push_str(&format!(
                "FILES ({} files, {} bytes total) — REDACTED (encrypted/private)\n\n",
                self.file_count, self.total_input_bytes
            ));
        } else {
            s.push_str(&format!(
                "FILES ({} files, {} bytes total)\n",
                self.file_count, self.total_input_bytes
            ));
            for (i, f) in self.files.iter().enumerate() {
                let sh = match f.sheet_range {
                    Some((a, b)) if a == b => format!("S{a:03}"),
                    Some((a, b)) => format!("S{a:03}-S{b:03}"),
                    None => "stream".into(),
                };
                s.push_str(&format!(
                    "  {:>4}. {:<36} {:>10} B  {}  [{}]\n",
                    i + 1,
                    f.path,
                    f.bytes,
                    &f.sha256[..16],
                    sh
                ));
            }
            s.push('\n');
        }
        s.push_str(&format!(
            "PHYSICAL SHEET CHECKLIST (batch size {})\n",
            self.batch_size
        ));
        for sh in &self.sheets {
            s.push_str(&format!(
                "  [ ] Sheet {:03}/{:03}  batch {:02}  seq {:>6}..{:<6} ({:>4} blk)  crc {}\n",
                sh.page,
                self.data_sheets,
                sh.batch,
                sh.seq_start,
                sh.seq_start + sh.block_count as u32,
                sh.block_count,
                sh.desc_crc32c
            ));
        }
        s
    }
}

/// Compress and Base45-encode an [`ArchiveIndex`] for QR transport.
/// Returns `(raw_base45_payload, json_sha256_hex)`.
pub fn encode_qr_payload(index: &ArchiveIndex) -> Result<(String, String), String> {
    let json = index.to_compact_json()?;
    let digest = hex(&sha256(json.as_bytes()));
    let deflated = deflate(json.as_bytes());
    let b45 = base45::encode(&deflated);
    Ok((b45, digest))
}

/// Decode one or more `DKLI1:` QR tile strings (in any order) back into an [`ArchiveIndex`].
pub fn decode_qr_tiles(tiles: &[String]) -> Result<ArchiveIndex, String> {
    if tiles.is_empty() {
        return Err("no DKLI1 index QR tiles found".into());
    }
    // Check if tiles use the indexed multi-tile framing `DKLI1:<i>/<n>:<chunk>`.
    let mut numbered: BTreeMap<usize, String> = BTreeMap::new();
    let mut expected_count: Option<usize> = None;
    let mut raw_joined = String::new();

    for raw in tiles {
        let cleaned: String = raw.chars().filter(|&c| c != '\r' && c != '\n').collect();
        let Some(rest) = cleaned.strip_prefix(INDEX_QR_PREFIX) else {
            continue;
        };
        if let Some((hdr, body)) = rest.split_once(':') {
            if let Some((i_s, n_s)) = hdr.split_once('/') {
                if let (Ok(idx), Ok(cnt)) = (i_s.parse::<usize>(), n_s.parse::<usize>()) {
                    if idx >= 1 && idx <= cnt {
                        if let Some(prev) = expected_count {
                            if prev != cnt {
                                return Err(format!(
                                    "conflicting DKLI1 tile counts ({prev} vs {cnt})"
                                ));
                            }
                        }
                        expected_count = Some(cnt);
                        numbered.insert(idx, body.to_string());
                        continue;
                    }
                }
            }
        }
        raw_joined.push_str(rest);
    }

    let b45 = if let Some(cnt) = expected_count {
        if numbered.len() != cnt {
            let missing: Vec<String> = (1..=cnt)
                .filter(|i| !numbered.contains_key(i))
                .map(|i| i.to_string())
                .collect();
            return Err(format!(
                "incomplete DKLI1 index: got {} of {cnt} QR tiles (missing: {})",
                numbered.len(),
                missing.join(", ")
            ));
        }
        let mut combined = String::new();
        for i in 1..=cnt {
            combined.push_str(&numbered[&i]);
        }
        combined
    } else if !raw_joined.is_empty() {
        raw_joined
    } else {
        return Err("no valid DKLI1: QR payload found".into());
    };

    let deflated = base45::decode(&b45).ok_or_else(|| "invalid Base45 in DKLI1 QR".to_string())?;
    let json_bytes =
        inflate(&deflated).ok_or_else(|| "invalid deflate stream in DKLI1 QR".to_string())?;
    let json_str = String::from_utf8(json_bytes)
        .map_err(|_| "DKLI1 payload is not valid UTF-8".to_string())?;
    ArchiveIndex::from_json(&json_str)
}

/// Scan one or more greyscale images for `DKLI1:` QR tiles and decode the [`ArchiveIndex`].
pub fn decode_index_images(sheets: &[&Gray]) -> Result<ArchiveIndex, String> {
    let mut found = Vec::new();
    for sheet in sheets {
        let mut prep =
            rqrr::PreparedImage::prepare_from_greyscale(sheet.w, sheet.h, |x, y| sheet.get(x, y));
        for grid in prep.detect_grids() {
            if let Ok((_meta, content)) = grid.decode() {
                if content.starts_with(INDEX_QR_PREFIX) {
                    found.push(content);
                }
            }
        }
    }
    decode_qr_tiles(&found)
}

/// Render human- and machine-readable Index Sheet(s) for an archive.
pub fn render(geo: &PageGeometry, index: &ArchiveIndex, tool_version: &str) -> IndexRender {
    // Render twice if multi-page index changes `index.index_sheets`, so the QR payload
    // and printed sheet count always match the exact rendered sheet count.
    let mut idx = index.clone();
    let pass1 = render_pass(geo, &idx, tool_version);
    if pass1.sheets.len() != idx.index_sheets {
        idx.index_sheets = pass1.sheets.len();
        return render_pass(geo, &idx, tool_version);
    }
    pass1
}

fn render_pass(geo: &PageGeometry, index: &ArchiveIndex, tool_version: &str) -> IndexRender {
    let (b45, json_sha256) = encode_qr_payload(index).expect("valid index json");
    let dpi = geo.render_dpi as f64;
    let mm2px = |mm: f64| (mm * dpi / 25.4).round() as usize;
    let page_w = mm2px(geo.page_w_mm);
    let page_h = mm2px(geo.page_h_mm);
    let margin = mm2px(geo.margin_mm);
    let text_w = page_w.saturating_sub(2 * margin).max(100);

    let body = ((dpi / 85.0).round() as usize).max(2);
    let small = ((dpi / 105.0).round() as usize).max(1);
    let head = (body * 3 / 2).max(3);
    let mast = (body * 5 / 2).max(4);
    let y_limit = page_h.saturating_sub(margin + font::line_height(body) * 2);

    let (qr_ver, module) = choose_qr_symbol(text_w, dpi, b45.len());
    let (qr_codes, qr_chunks) = split_index_qr(&b45, INDEX_QR_PREFIX, qr_ver);

    let mut sheets: Vec<Gray> = Vec::new();
    let mut tiles: Vec<IndexTilePlacement> = Vec::new();
    let mut img = Gray::new(page_w, page_h, 255);
    let mut y = margin;
    let mut sheet_no = 1usize;

    macro_rules! newpage {
        () => {{
            sheets.push(std::mem::replace(&mut img, Gray::new(page_w, page_h, 255)));
            sheet_no += 1;
            y = margin;
            heading(
                &mut img,
                margin,
                &mut y,
                text_w,
                head,
                &format!("ARCHIVE INDEX, CONTINUED (INDEX SHEET {sheet_no})"),
            );
        }};
    }
    macro_rules! need {
        ($h:expr) => {
            if y + $h > y_limit {
                newpage!();
            }
        };
    }

    // ---- Masthead
    font::draw(&mut img, margin, y, mast, "DECKLE ARCHIVE INDEX");
    y += font::line_height(mast);
    font::draw(
        &mut img,
        margin,
        y,
        head,
        &format!(
            "COVER & SHEET MANIFEST - VOL {}/{}",
            index.volume_index, index.volume_total
        ),
    );
    y += font::line_height(head) + mm2px(2.0);
    rule(&mut img, margin, y, text_w);
    y += mm2px(3.0);

    // ---- Archive Summary
    heading(&mut img, margin, &mut y, text_w, head, "JOB SUMMARY");
    let facts = [
        format!("Title            {}", truncate_ascii(&index.title, 54)),
        format!("Job ID           {}", truncate_ascii(&index.job_id, 54)),
        format!("Document UUID    {}", index.doc_uuid),
        format!("Plaintext SHA256 {}", &index.plain_sha256[..32]),
        format!("                 {}", &index.plain_sha256[32..]),
        format!(
            "Format           {} | ink={} ({}) | {} um ECC-{}",
            index.format_version, index.ink, index.archival_class, index.cell_um, index.ecc
        ),
        format!(
            "Codec            compression={} | encryption={} | {} B stream",
            index.compression, index.encryption, index.compressed_bytes
        ),
        format!(
            "Sheet counts     {} index + {} data + {} bootstrap = {} total",
            index.index_sheets,
            index.data_sheets,
            index.bootstrap_sheets,
            index.index_sheets + index.data_sheets + index.bootstrap_sheets
        ),
        format!(
            "Loss tolerance   any {} of {} data sheets may be destroyed or missing",
            index.sheet_loss_tolerance, index.data_sheets
        ),
        format!("Generated by     deckle {tool_version}"),
    ];
    for line in &facts {
        need!(font::line_height(body));
        font::draw(&mut img, margin, y, body, line);
        y += font::line_height(body);
    }
    y += mm2px(3.0);

    // ---- Machine-Readable QR Index (on front sheet when space allows, so phones can scan Sheet 0 immediately)
    let tile_px = (qr_size(qr_ver) + 2 * QR_QUIET) as usize * module;
    let cols = (text_w / tile_px.max(1)).max(1);
    need!(font::line_height(head) + font::line_height(body) * 3 + tile_px);
    heading(
        &mut img,
        margin,
        &mut y,
        text_w,
        head,
        "MACHINE-READABLE INDEX (DKLI1 QR)",
    );
    for line in [
        format!(
            "Scan with Deckle (mobile/desktop) or any QR reader ({} tile(s)).",
            qr_codes.len()
        ),
        format!("JSON SHA-256     {}", &json_sha256[..32]),
        format!("                 {}", &json_sha256[32..]),
    ] {
        font::draw(&mut img, margin, y, small, &line);
        y += font::line_height(small);
    }
    y += mm2px(1.5);

    let col_step = text_w / cols;
    let mut row_y = y;
    for (i, (qr, text)) in qr_codes.iter().zip(&qr_chunks).enumerate() {
        let col = i % cols;
        if col == 0 && i > 0 {
            row_y += tile_px + font::line_height(small) + mm2px(2.0);
        }
        if row_y + tile_px + font::line_height(small) > y_limit {
            newpage!();
            row_y = y;
        }
        let x = margin + col * col_step;
        draw_qr(&mut img, x, row_y, module, qr);
        font::draw(
            &mut img,
            x,
            row_y + tile_px + 2,
            small,
            &format!("DKLI1 tile {}/{}", i + 1, qr_codes.len()),
        );
        tiles.push(IndexTilePlacement {
            sheet: sheets.len(),
            x,
            y: row_y,
            px: tile_px,
            index: i,
            count: qr_codes.len(),
            text: text.clone(),
        });
    }
    y = row_y + tile_px + font::line_height(small) + mm2px(4.0);

    // ---- File Directory
    need!(font::line_height(head) + font::line_height(small) * 3);
    heading(
        &mut img,
        margin,
        &mut y,
        text_w,
        head,
        &format!(
            "FILE DIRECTORY ({} FILES, {} BYTES)",
            index.file_count, index.total_input_bytes
        ),
    );
    if index.redacted {
        for line in font::wrap(
            "ENCRYPTED / PRIVATE ARCHIVE: filenames and per-file checksums are intentionally \
             redacted from the Index Sheet. Decrypt the archive to recover the manifest.",
            body,
            text_w,
        ) {
            need!(font::line_height(body));
            font::draw(&mut img, margin, y, body, &line);
            y += font::line_height(body);
        }
    } else {
        let char_px = (font::W + 1) * small;
        let max_cols = (text_w / char_px.max(1)).max(40);
        let path_w = max_cols.saturating_sub(36).clamp(14, 48);
        font::draw(
            &mut img,
            margin,
            y,
            small,
            &format!(
                "{:>3}  {:<path_w$} {:>9}  {:<12} {}",
                "#", "PATH", "BYTES", "SHA256", "SHEETS"
            ),
        );
        y += font::line_height(small);
        for (i, f) in index.files.iter().enumerate() {
            need!(font::line_height(small));
            let sh = match f.sheet_range {
                Some((a, b)) if a == b => format!("S{a:03}"),
                Some((a, b)) => format!("S{a:03}-{b:03}"),
                None => "stream".into(),
            };
            let line = format!(
                "{:>3}  {:<path_w$} {:>9}  {:<12} {}",
                i + 1,
                truncate_ascii(&f.path, path_w),
                f.bytes,
                &f.sha256[..12],
                sh
            );
            font::draw(&mut img, margin, y, small, &line);
            y += font::line_height(small);
        }
    }
    y += mm2px(3.0);

    // ---- Physical Sheet Checklist (2-column compact grid grouped by print batch)
    need!(font::line_height(head) + font::line_height(small) * 3);
    heading(
        &mut img,
        margin,
        &mut y,
        text_w,
        head,
        &format!(
            "SHEET CHECKLIST ({} DATA SHEETS, BATCH SIZE {})",
            index.data_sheets, index.batch_size
        ),
    );
    let entry_chars = 36usize;
    let char_px = (font::W + 1) * small;
    let grid_cols = (text_w / (entry_chars * char_px).max(1)).clamp(1, 3);
    let cell_w = text_w / grid_cols;
    let mut col_i = 0usize;
    let mut cur_batch = 0usize;
    for sh in &index.sheets {
        if sh.batch != cur_batch {
            if col_i != 0 {
                y += font::line_height(small);
                col_i = 0;
            }
            cur_batch = sh.batch;
            need!(font::line_height(small) * 2);
            let b_start = (cur_batch - 1) * index.batch_size + 1;
            let b_end = (cur_batch * index.batch_size).min(index.data_sheets);
            font::draw(
                &mut img,
                margin,
                y,
                small,
                &format!("-- Batch {cur_batch:02} (Sheets {b_start:03}..{b_end:03}) --"),
            );
            y += font::line_height(small);
        }
        if col_i == 0 {
            need!(font::line_height(small));
        }
        let label = format!(
            "[ ] S{:03} ({:>4}b) {}",
            sh.page, sh.block_count, sh.desc_crc32c
        );
        font::draw(&mut img, margin + col_i * cell_w, y, small, &label);
        col_i += 1;
        if col_i == grid_cols {
            col_i = 0;
            y += font::line_height(small);
        }
    }
    if col_i != 0 {
        y += font::line_height(small);
    }
    let _ = y;

    sheets.push(img);

    // Stamp page footers onto every Index Sheet.
    let total = sheets.len();
    for (i, s) in sheets.iter_mut().enumerate() {
        let foot = format!(
            "DECKLE INDEX SHEET {} OF {} | DOC {} | DATA SHEETS: {} | DO NOT DISCARD",
            i + 1,
            total,
            &index.doc_uuid[..12],
            index.data_sheets
        );
        font::draw(
            s,
            margin,
            page_h.saturating_sub(margin + font::line_height(small)),
            small,
            &foot,
        );
    }

    IndexRender {
        sheets,
        tiles,
        qr_payload: format!("{INDEX_QR_PREFIX}{b45}"),
        json_sha256,
        text_summary: index.to_text_summary(),
    }
}

/// Render a black-only Master Batch Cover Sheet for a multi-archive mass print run.
pub fn render_batch_cover(geo: &PageGeometry, batch: &BatchIndex, tool_version: &str) -> Gray {
    let dpi = geo.render_dpi as f64;
    let mm2px = |mm: f64| (mm * dpi / 25.4).round() as usize;
    let page_w = mm2px(geo.page_w_mm);
    let page_h = mm2px(geo.page_h_mm);
    let margin = mm2px(geo.margin_mm);
    let text_w = page_w.saturating_sub(2 * margin).max(100);
    let body = ((dpi / 85.0).round() as usize).max(2);
    let small = ((dpi / 105.0).round() as usize).max(1);
    let head = (body * 3 / 2).max(3);
    let mast = (body * 5 / 2).max(4);

    let mut img = Gray::new(page_w, page_h, 255);
    let mut y = margin;
    font::draw(&mut img, margin, y, mast, "DECKLE MASS PRINT BATCH");
    y += font::line_height(mast);
    font::draw(
        &mut img,
        margin,
        y,
        head,
        &format!(
            "BATCH COVER - {} JOBS / {} SHEETS",
            batch.total_jobs, batch.total_sheets
        ),
    );
    y += font::line_height(head) + mm2px(2.0);
    rule(&mut img, margin, y, text_w);
    y += mm2px(3.0);

    for line in [
        format!("Batch ID         {}", truncate_ascii(&batch.batch_id, 52)),
        format!("Title            {}", truncate_ascii(&batch.title, 52)),
        format!("Target Printer   {}", truncate_ascii(&batch.printer, 52)),
        format!("Generated by     deckle {tool_version}"),
    ] {
        font::draw(&mut img, margin, y, body, &line);
        y += font::line_height(body);
    }
    y += mm2px(3.0);

    if let Ok(json) = serde_json::to_string(batch) {
        let b45 = base45::encode(&deflate(json.as_bytes()));
        let (ver, module) = choose_qr_symbol(text_w, dpi, b45.len());
        let (codes, _) = split_index_qr(&b45, BATCH_QR_PREFIX, ver);
        if let Some(qr) = codes.first() {
            let tile_px = (qr_size(ver) + 2 * QR_QUIET) as usize * module;
            draw_qr(&mut img, margin, y, module, qr);
            y += tile_px + mm2px(3.0);
        }
    }

    heading(&mut img, margin, &mut y, text_w, head, "QUEUED JOBS");
    let y_limit = page_h.saturating_sub(margin + font::line_height(small) * 2);
    for (i, j) in batch.jobs.iter().enumerate() {
        if y + font::line_height(small) > y_limit {
            break;
        }
        let line = format!(
            "[ ] {:>2}. {:<14} {:<24} {} {:>3}sh (I{} D{} B{})",
            i + 1,
            truncate_ascii(&j.job_id, 14),
            truncate_ascii(&j.title, 24),
            j.ink,
            j.total_sheets,
            j.index_sheets,
            j.data_sheets,
            j.bootstrap_sheets
        );
        font::draw(&mut img, margin, y, small, &line);
        y += font::line_height(small);
    }
    img
}

// ------------------------------------------------------------------ QR & draw helpers

fn qr_size(v: Version) -> i32 {
    v.value() as i32 * 4 + 17
}

fn qr_alnum_capacity(v: Version) -> usize {
    let mut lo = 1usize;
    let mut hi = 4_296usize;
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let probe = "A".repeat(mid);
        let segs = [QrSegment::make_alphanumeric(&probe)];
        if QrCode::encode_segments_advanced(&segs, QrCodeEcc::Low, v, v, None, false).is_ok() {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    lo
}

fn choose_qr_symbol(text_w: usize, dpi: f64, b45_len: usize) -> (Version, usize) {
    let want = ((TARGET_MODULE_MM * dpi / 25.4).round() as usize).max(2);
    let floor = ((MIN_MODULE_MM * dpi / 25.4).ceil() as usize).max(2);
    // Pick the smallest QR version that holds the whole payload in 1 tile cleanly at
    // comfortable module size; fall back to multi-tile v25/v40 for huge file lists.
    let need = b45_len + INDEX_QR_PREFIX.len() + 8;
    for &v_num in &[10u8, 15, 20, 25, 32, 40] {
        let v = Version::new(v_num);
        let units = (qr_size(v) + 2 * QR_QUIET) as usize;
        let max_mod = text_w / units;
        if max_mod >= floor && qr_alnum_capacity(v) >= need {
            return (v, want.min(max_mod).max(floor));
        }
    }
    // Multi-tile fallback: pick largest version that fits >= 2 columns.
    for &v_num in &[40u8, 32, 25, 20, 15] {
        let v = Version::new(v_num);
        let units = (qr_size(v) + 2 * QR_QUIET) as usize;
        let m = (text_w / (2 * units)).min(want);
        if m >= floor {
            return (v, m);
        }
    }
    (Version::new(15), floor)
}

fn split_index_qr(b45: &str, prefix: &str, ver: Version) -> (Vec<QrCode>, Vec<String>) {
    let cap = qr_alnum_capacity(ver);
    let overhead = prefix.len() + 10; // e.g. "DKLI1:123/123:"
    let chunk_max = cap.saturating_sub(overhead).max(32);
    let bytes = b45.as_bytes();
    let count = bytes.len().div_ceil(chunk_max).max(1);
    let mut codes = Vec::with_capacity(count);
    let mut texts = Vec::with_capacity(count);
    for i in 0..count {
        let s = i * chunk_max;
        let e = ((i + 1) * chunk_max).min(bytes.len());
        let body = if s < bytes.len() { &b45[s..e] } else { "" };
        let full = format!("{prefix}{}/{count}:{body}", i + 1);
        let segs = [QrSegment::make_alphanumeric(&full)];
        let qr = QrCode::encode_segments_advanced(
            &segs,
            QrCodeEcc::Low,
            Version::MIN,
            ver,
            Some(Mask::new(0)),
            false,
        )
        .or_else(|_| {
            QrCode::encode_segments_advanced(&segs, QrCodeEcc::Low, Version::MIN, ver, None, false)
        })
        .expect("index QR fits capacity");
        codes.push(qr);
        texts.push(full);
    }
    (codes, texts)
}

fn draw_qr(img: &mut Gray, x0: usize, y0: usize, module: usize, qr: &QrCode) {
    let n = qr.size();
    for my in 0..n {
        for mx in 0..n {
            if !qr.get_module(mx, my) {
                continue;
            }
            let px0 = x0 + (mx + QR_QUIET) as usize * module;
            let py0 = y0 + (my + QR_QUIET) as usize * module;
            for dy in 0..module {
                for dx in 0..module {
                    if px0 + dx < img.w && py0 + dy < img.h {
                        img.set(px0 + dx, py0 + dy, 0);
                    }
                }
            }
        }
    }
}

fn rule(img: &mut Gray, x: usize, y: usize, w: usize) {
    let t = (img.h / 800).max(2);
    for dy in 0..t {
        for dx in 0..w {
            if x + dx < img.w && y + dy < img.h {
                img.set(x + dx, y + dy, 0);
            }
        }
    }
}

fn heading(img: &mut Gray, x: usize, y: &mut usize, w: usize, scale: usize, text: &str) {
    font::draw(img, x, *y, scale, text);
    *y += font::line_height(scale);
    rule(img, x, *y, w);
    *y += (img.h / 500).max(3) + 4;
}

fn truncate_ascii(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_string()
    } else if max_chars <= 3 {
        s.chars().take(max_chars).collect()
    } else {
        let mut out: String = s.chars().take(max_chars - 3).collect();
        out.push_str("...");
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doc;
    use crate::layout::{CompressionMode, Config, Paper};

    #[test]
    fn index_sheet_round_trips_via_rqrr_and_tracks_exact_sheet_ranges() {
        let cfg = Config {
            paper: Paper::parse("105x148").unwrap(),
            compression: CompressionMode::None,
            parity_ratio: 0.2,
            ..Config::default()
        };
        let files = vec![
            FileEntry {
                name: "docs/alpha.txt".into(),
                data: vec![b'A'; 9_000],
            },
            FileEntry {
                name: "keys/beta.bin".into(),
                data: vec![b'B'; 9_000],
            },
        ];
        let enc = doc::encode(&cfg, &files).unwrap();
        let descs: Vec<Descriptor> = enc.pages.iter().map(|p| p.descriptor.clone()).collect();
        let idx = build_archive_index(
            &enc.plan,
            &descs,
            &enc.doc_uuid,
            &enc.plain_sha256,
            &files,
            2,
            &IndexOptions {
                title: Some("Multi-File Test".into()),
                batch_size: 2,
                ..IndexOptions::default()
            },
        );
        assert_eq!(idx.files.len(), 2);
        assert!(idx.files[0].sheet_range.is_some());
        assert!(idx.files[1].sheet_range.is_some());

        let rendered = render(&enc.plan.geo, &idx, "0.1.0");
        assert!(!rendered.sheets.is_empty());
        assert!(!rendered.tiles.is_empty());

        let refs: Vec<&Gray> = rendered.sheets.iter().collect();
        let decoded = decode_index_images(&refs).expect("rqrr should decode DKLI1 index sheet");
        assert_eq!(decoded.doc_uuid, idx.doc_uuid);
        assert_eq!(decoded.plain_sha256, idx.plain_sha256);
        assert_eq!(decoded.files, idx.files);
        assert_eq!(decoded.sheets, idx.sheets);

        // Index sheets must never decode as data pages.
        for s in &rendered.sheets {
            assert!(crate::raster::decode_page(s).is_err());
        }
    }

    #[test]
    fn redacted_index_omits_filenames() {
        let cfg = Config {
            paper: Paper::parse("105x148").unwrap(),
            ..Config::default()
        };
        let files = vec![FileEntry {
            name: "secret-seed-phrase.txt".into(),
            data: b"super secret".to_vec(),
        }];
        let enc = doc::encode(&cfg, &files).unwrap();
        let descs: Vec<Descriptor> = enc.pages.iter().map(|p| p.descriptor.clone()).collect();
        let idx = build_archive_index(
            &enc.plan,
            &descs,
            &enc.doc_uuid,
            &enc.plain_sha256,
            &files,
            2,
            &IndexOptions {
                redact_filenames: true,
                ..IndexOptions::default()
            },
        );
        assert!(idx.redacted);
        assert!(idx.files.is_empty());
        assert!(!idx.to_text_summary().contains("secret-seed-phrase"));
    }
}
