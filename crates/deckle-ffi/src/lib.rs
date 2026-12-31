//! UniFFI foreign-language bindings for `deckle-core`.
//!
//! Targets Android (Kotlin/JNI via `cargo-ndk`) and other foreign hosts with an
//! ergonomic, zero-copy-friendly API covering:
//! - Archive size estimation (`estimate_archive`)
//! - Streaming PDF + Index Sheet generation (`encode_archive_to_dir`)
//! - Live camera viewfinder guidance (`detect_frame_hint`)
//! - Stateful incremental multi-page recovery (`FfiRecoverySession`) supporting
//!   raw camera luma/RGB frames, PNG bytes, and `DKLI1` Index Sheets
//! - Instant offline binder lookup (`parse_index_qr_tiles`, `decode_index_png_bytes`)

use deckle_core::bitmap::{Gray, Rgb, Scan};
use deckle_core::bootstrap;
use deckle_core::descriptor::{
    COMPRESSION_DEFLATE, COMPRESSION_LZMA, COMPRESSION_NONE, ENCRYPTION_NONE,
};
use deckle_core::doc::{self, EncodeSession, FileEntry, PageScanOutcome, RecoverySession};
use deckle_core::index::{self, ArchiveIndex, IndexOptions};
use deckle_core::layout::{CompressionMode, Config, Ecc, FormatVersion, InkPlanes, Paper};
use deckle_core::pdf::{self, PdfWriter};
use deckle_core::raster;
use deckle_core::sha256::hex;
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

uniffi::setup_scaffolding!();

#[derive(Debug, uniffi::Error)]
pub enum FfiError {
    Message { message: String },
}

impl fmt::Display for FfiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FfiError::Message { message } => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for FfiError {}

impl From<String> for FfiError {
    fn from(message: String) -> Self {
        Self::Message { message }
    }
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct FfiFileInput {
    pub name: String,
    pub data: Vec<u8>,
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct FfiEncodeConfig {
    pub paper: String,
    pub landscape: bool,
    pub margin_mm: f64,
    pub cell_um: u32,
    pub render_dpi: u32,
    pub ecc: String,
    pub parity_ratio: f64,
    pub compression: String,
    pub ink_planes: String,
    pub format_version: u8,
    pub include_bootstrap: bool,
    pub emit_index: bool,
    pub title: Option<String>,
    pub redact_index: bool,
    pub batch_size: u32,
}

impl FfiEncodeConfig {
    fn to_core(&self) -> Result<Config, FfiError> {
        let paper = Paper::parse(&self.paper)
            .ok_or_else(|| FfiError::from(format!("unknown paper '{}'", self.paper)))?;
        let ecc = Ecc::parse(&self.ecc)
            .ok_or_else(|| FfiError::from(format!("unknown ECC '{}'", self.ecc)))?;
        let compression = CompressionMode::parse(&self.compression)
            .ok_or_else(|| FfiError::from(format!("unknown compression '{}'", self.compression)))?;
        let ink_planes = InkPlanes::parse(&self.ink_planes)
            .ok_or_else(|| FfiError::from(format!("unknown ink '{}'", self.ink_planes)))?;
        let format_version = match self.format_version {
            1 => FormatVersion::V1,
            2 => FormatVersion::V2,
            v => return Err(FfiError::from(format!("unknown format version {v}"))),
        };
        Ok(Config {
            paper,
            landscape: self.landscape,
            margin_mm: self.margin_mm,
            cell_um: self.cell_um,
            render_dpi: self.render_dpi,
            ecc,
            parity_ratio: self.parity_ratio,
            compression,
            ink_planes,
            format_version,
        })
    }
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct FfiEstimate {
    pub input_bytes: u64,
    pub compressed_bytes: u64,
    pub compression: String,
    pub usable_bytes_per_sheet: u64,
    pub data_sheets: u32,
    pub parity_sheets: u32,
    pub total_sheets: u32,
    pub sheet_loss_tolerance: u32,
    pub grid_cols: u32,
    pub grid_rows: u32,
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct FfiEncodeResult {
    pub doc_uuid: String,
    pub plain_sha256: String,
    pub index_pages: u32,
    pub data_pages: u32,
    pub bootstrap_pages: u32,
    pub encrypted: bool,
    pub pdf_path: String,
    pub index_json: Option<String>,
    pub index_txt: Option<String>,
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct FfiSheetInspection {
    /// `"data"` or `"index"`.
    pub kind: String,
    pub doc_uuid: String,
    pub page: u32,
    pub page_count: u32,
    pub cell_um: u32,
    pub grid_cols: u32,
    pub grid_rows: u32,
    pub blocks_read: u32,
    pub erased: u32,
    pub worst_margin: f64,
    pub geometry_residual: f64,
    pub index_json: Option<String>,
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct FfiScanOutcome {
    /// `"data_page"` or `"index_loaded"`.
    pub kind: String,
    pub doc_uuid: Option<String>,
    pub title: Option<String>,
    pub page: u32,
    pub page_count: u32,
    pub blocks_read: u32,
    pub erased: u32,
    pub worst_margin: f64,
    pub improved_blocks: u32,
    pub redacted: bool,
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct FfiRecoveryStatus {
    pub doc_uuid: Option<String>,
    pub title: Option<String>,
    pub index_loaded: bool,
    pub encrypted: bool,
    pub pages_expected: u32,
    pub pages_seen: Vec<u32>,
    pub pages_missing: Vec<u32>,
    pub total_scans: u32,
    pub data_blocks_have: u32,
    pub data_blocks_total: u32,
    pub parity_blocks_have: u32,
    pub can_reconstruct: bool,
    pub worst_margin: f64,
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct FfiRecoveredArchive {
    pub pages_read: u32,
    pub blocks_recovered: u32,
    pub blocks_from_parity: u32,
    pub worst_margin: f64,
    pub mean_margin: f64,
    pub margin_band: String,
    pub hash_ok: bool,
    pub files: Vec<FfiFileInput>,
}

/// Real-time viewfinder telemetry for Android CameraX preview frames.
#[derive(Clone, Debug, uniffi::Record)]
pub struct FfiFrameHint {
    pub finder_count: u32,
    pub corners_locked: bool,
    pub descriptor_readable: bool,
    pub mean_luma: f64,
    pub low_light: bool,
    pub message: String,
}

fn comp_str(code: u8) -> String {
    match code {
        COMPRESSION_NONE => "none",
        COMPRESSION_DEFLATE => "deflate",
        COMPRESSION_LZMA => "lzma",
        _ => "unknown",
    }
    .into()
}

fn convert_files(files: Vec<FfiFileInput>) -> Result<Vec<FileEntry>, FfiError> {
    if files.is_empty() {
        return Err(FfiError::from("no input files provided".to_string()));
    }
    let mut out = Vec::with_capacity(files.len());
    for f in files {
        let name = doc::sanitize_rel_path(&f.name)
            .ok_or_else(|| FfiError::from(format!("unsafe filename '{}'", f.name)))?;
        out.push(FileEntry { name, data: f.data });
    }
    Ok(out)
}

#[uniffi::export]
pub fn estimate_archive(
    cfg: FfiEncodeConfig,
    files: Vec<FfiFileInput>,
) -> Result<FfiEstimate, FfiError> {
    let core_cfg = cfg.to_core()?;
    let entries = convert_files(files)?;
    let est = doc::estimate(&core_cfg, &entries).map_err(|e| FfiError::from(e.to_string()))?;
    Ok(FfiEstimate {
        input_bytes: est.input_bytes as u64,
        compressed_bytes: est.compressed_bytes as u64,
        compression: comp_str(est.compression),
        usable_bytes_per_sheet: est.usable_bytes_per_sheet as u64,
        data_sheets: est.data_sheets() as u32,
        parity_sheets: est.parity_sheets() as u32,
        total_sheets: est.plan.pages as u32,
        sheet_loss_tolerance: est.plan.sheet_loss_tolerance() as u32,
        grid_cols: est.plan.geo.cols as u32,
        grid_rows: est.plan.geo.rows as u32,
        warnings: est.warnings,
    })
}

#[uniffi::export]
pub fn encode_archive_to_dir(
    cfg: FfiEncodeConfig,
    files: Vec<FfiFileInput>,
    passphrase: Option<String>,
    out_dir: String,
) -> Result<FfiEncodeResult, FfiError> {
    let core_cfg = cfg.to_core()?;
    let entries = convert_files(files)?;
    let out = PathBuf::from(&out_dir);
    std::fs::create_dir_all(&out).map_err(|e| FfiError::from(format!("{out_dir}: {e}")))?;

    let session = EncodeSession::new(&core_cfg, &entries, passphrase.as_deref())
        .map_err(|e| FfiError::from(e.to_string()))?;
    let geo = &session.plan.geo;
    let n_pages = session.page_count();
    let tool_ver = env!("CARGO_PKG_VERSION");

    let boot = if cfg.include_bootstrap {
        let first_desc = session.descriptor(0);
        bootstrap::render_sheets(geo, &first_desc, n_pages, &session.plain_sha256, tool_ver)
    } else {
        Vec::new()
    };
    let boot_len = boot.len();

    let pdf_path = out.join("archive.pdf");
    let mut writer = PdfWriter::create(&pdf_path, geo.page_w_mm, geo.page_h_mm)
        .map_err(|e| FfiError::from(format!("create archive.pdf: {e}")))?;

    let mut index_pages = 0usize;
    let mut index_json_out = None;
    let mut index_txt_out = None;
    if cfg.emit_index {
        let idx_opts = IndexOptions {
            title: cfg.title.clone(),
            job_id: None,
            volume_index: 1,
            volume_total: 1,
            batch_size: cfg.batch_size.max(1) as usize,
            redact_filenames: cfg.redact_index,
        };
        let mut idx = session.build_index(&entries, boot_len, &idx_opts);
        let rendered = index::render(geo, &idx, tool_ver);
        idx.index_sheets = rendered.sheets.len();
        index_pages = rendered.sheets.len();

        let jstr = idx.to_json().map_err(FfiError::from)?;
        let tstr = idx.to_text_summary();
        std::fs::write(out.join("index.json"), &jstr)
            .map_err(|e| FfiError::from(format!("write index.json: {e}")))?;
        std::fs::write(out.join("index.txt"), &tstr)
            .map_err(|e| FfiError::from(format!("write index.txt: {e}")))?;
        index_json_out = Some(jstr);
        index_txt_out = Some(tstr);

        for sheet in rendered.sheets {
            writer
                .push_page(&pdf::Page::Mono(sheet))
                .map_err(|e| FfiError::from(format!("write index pdf page: {e}")))?;
        }
    }

    for pi in 0..n_pages {
        let page = session.encode_page(pi);
        let (scan, black) = page.render_masked_titled(geo, cfg.title.as_deref());
        let pdf_page = match (&scan.rgb, &black) {
            (Some(rgb), Some(k)) => pdf::Page::indexed_cmyk(rgb, k),
            _ => pdf::Page::Mono(scan.structure),
        };
        writer
            .push_page(&pdf_page)
            .map_err(|e| FfiError::from(format!("write data pdf page: {e}")))?;
    }

    for img in boot {
        writer
            .push_page(&pdf::Page::Mono(img))
            .map_err(|e| FfiError::from(format!("write bootstrap pdf page: {e}")))?;
    }
    writer
        .finish()
        .map_err(|e| FfiError::from(format!("finish archive.pdf: {e}")))?;

    Ok(FfiEncodeResult {
        doc_uuid: hex(&session.doc_uuid),
        plain_sha256: hex(&session.plain_sha256),
        index_pages: index_pages as u32,
        data_pages: n_pages as u32,
        bootstrap_pages: boot_len as u32,
        encrypted: session.encryption != ENCRYPTION_NONE,
        pdf_path: pdf_path.to_string_lossy().into_owned(),
        index_json: index_json_out,
        index_txt: index_txt_out,
    })
}

fn scan_from_png_bytes(png_bytes: &[u8]) -> Result<Scan, FfiError> {
    let tmp = std::env::temp_dir().join(format!(
        "deckle_ffi_{}_{}.png",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::write(&tmp, png_bytes).map_err(|e| FfiError::from(format!("stage png: {e}")))?;
    let res = Scan::read_png(&tmp).map_err(|e| FfiError::from(e.to_string()));
    let _ = std::fs::remove_file(&tmp);
    res
}

#[uniffi::export]
pub fn inspect_png_bytes(png_bytes: Vec<u8>) -> Result<FfiSheetInspection, FfiError> {
    let scan = scan_from_png_bytes(&png_bytes)?;
    match raster::decode_scan(&scan) {
        Ok(d) => {
            let de = &d.descriptor;
            Ok(FfiSheetInspection {
                kind: "data".into(),
                doc_uuid: hex(&de.doc_uuid),
                page: de.page_index as u32 + 1,
                page_count: de.page_count as u32,
                cell_um: de.cell_um as u32,
                grid_cols: de.grid_cols as u32,
                grid_rows: de.grid_rows as u32,
                blocks_read: d.blocks.len() as u32,
                erased: d.erased as u32,
                worst_margin: d.worst_margin,
                geometry_residual: d.geometry_residual,
                index_json: None,
            })
        }
        Err(data_err) => {
            if let Ok(idx) = index::decode_index_images(&[&scan.structure]) {
                let json = idx.to_json().map_err(FfiError::from)?;
                return Ok(FfiSheetInspection {
                    kind: "index".into(),
                    doc_uuid: idx.doc_uuid,
                    page: 1,
                    page_count: idx.index_sheets as u32,
                    cell_um: idx.cell_um,
                    grid_cols: idx.grid_cols as u32,
                    grid_rows: idx.grid_rows as u32,
                    blocks_read: 0,
                    erased: 0,
                    worst_margin: 0.0,
                    geometry_residual: 0.0,
                    index_json: Some(json),
                });
            }
            Err(FfiError::from(data_err.to_string()))
        }
    }
}

#[uniffi::export]
pub fn parse_index_qr_tiles(tiles: Vec<String>) -> Result<String, FfiError> {
    let idx = index::decode_qr_tiles(&tiles).map_err(FfiError::from)?;
    idx.to_json().map_err(FfiError::from)
}

#[uniffi::export]
pub fn decode_index_png_bytes(png_bytes: Vec<u8>) -> Result<String, FfiError> {
    let scan = scan_from_png_bytes(&png_bytes)?;
    let idx = index::decode_index_images(&[&scan.structure]).map_err(FfiError::from)?;
    idx.to_json().map_err(FfiError::from)
}

#[uniffi::export]
pub fn detect_frame_hint(luma_bytes: Vec<u8>, width: u32, height: u32) -> FfiFrameHint {
    let (w, h) = (width as usize, height as usize);
    if w == 0 || h == 0 || luma_bytes.len() < w * h {
        return FfiFrameHint {
            finder_count: 0,
            corners_locked: false,
            descriptor_readable: false,
            mean_luma: 0.0,
            low_light: true,
            message: "Invalid camera frame dimensions".into(),
        };
    }
    let px = luma_bytes[..w * h].to_vec();
    let mean_luma = px.iter().step_by(16).map(|&v| v as f64).sum::<f64>()
        / (px.len().div_ceil(16).max(1) as f64);
    let low_light = mean_luma < 85.0;
    let img = Gray { w, h, px };
    let probe = raster::probe(&img);
    let finder_count = probe.finders.len() as u32;
    let corners_locked = probe.corners.is_some();
    let message = if low_light {
        "Low light — turn on torch or move under bright light".into()
    } else if probe.desc_ok {
        "Sheet locked — hold steady to capture".into()
    } else if corners_locked {
        "Corners detected — flatten page and hold steady".into()
    } else if finder_count >= 1 {
        format!("Found {finder_count}/3 corner targets — back up to frame full page")
    } else {
        "Frame the entire sheet so all 4 corners are visible".into()
    };
    FfiFrameHint {
        finder_count,
        corners_locked,
        descriptor_readable: probe.desc_ok,
        mean_luma,
        low_light,
        message,
    }
}

#[derive(uniffi::Object)]
pub struct FfiRecoverySession {
    inner: Mutex<RecoverySession>,
}

fn map_outcome(outcome: PageScanOutcome) -> FfiScanOutcome {
    match outcome {
        PageScanOutcome::DataPage {
            page_index,
            page_count,
            blocks_read,
            erased,
            worst_margin,
            improved_blocks,
        } => FfiScanOutcome {
            kind: "data_page".into(),
            doc_uuid: None,
            title: None,
            page: page_index as u32 + 1,
            page_count: page_count as u32,
            blocks_read: blocks_read as u32,
            erased: erased as u32,
            worst_margin,
            improved_blocks: improved_blocks as u32,
            redacted: false,
        },
        PageScanOutcome::IndexLoaded {
            doc_uuid,
            title,
            data_sheets,
            file_count,
            redacted,
        } => FfiScanOutcome {
            kind: "index_loaded".into(),
            doc_uuid: Some(doc_uuid),
            title: Some(title),
            page: 0,
            page_count: data_sheets as u32,
            blocks_read: file_count as u32,
            erased: 0,
            worst_margin: 0.0,
            improved_blocks: 0,
            redacted,
        },
    }
}

#[uniffi::export]
impl FfiRecoverySession {
    #[uniffi::constructor]
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(RecoverySession::new()),
        })
    }

    pub fn set_index_json(&self, index_json: String) -> Result<(), FfiError> {
        let idx = ArchiveIndex::from_json(&index_json).map_err(FfiError::from)?;
        self.inner
            .lock()
            .unwrap()
            .set_index(idx)
            .map_err(FfiError::from)
    }

    pub fn add_png_bytes(&self, png_bytes: Vec<u8>) -> Result<FfiScanOutcome, FfiError> {
        let scan = scan_from_png_bytes(&png_bytes)?;
        let out = self
            .inner
            .lock()
            .unwrap()
            .add_scan(&scan)
            .map_err(FfiError::from)?;
        Ok(map_outcome(out))
    }

    pub fn add_png_file(&self, path: String) -> Result<FfiScanOutcome, FfiError> {
        let scan = Scan::read_png(&PathBuf::from(&path))
            .map_err(|e| FfiError::from(format!("{path}: {e}")))?;
        let out = self
            .inner
            .lock()
            .unwrap()
            .add_scan(&scan)
            .map_err(FfiError::from)?;
        Ok(map_outcome(out))
    }

    pub fn add_luma_frame(
        &self,
        luma: Vec<u8>,
        width: u32,
        height: u32,
    ) -> Result<FfiScanOutcome, FfiError> {
        let (w, h) = (width as usize, height as usize);
        if w == 0 || h == 0 || luma.len() < w * h {
            return Err(FfiError::from("invalid luma frame size".to_string()));
        }
        let scan = Scan::grey(Gray {
            w,
            h,
            px: luma[..w * h].to_vec(),
        });
        let out = self
            .inner
            .lock()
            .unwrap()
            .add_scan(&scan)
            .map_err(FfiError::from)?;
        Ok(map_outcome(out))
    }

    pub fn add_rgb_frame(
        &self,
        rgb: Vec<u8>,
        width: u32,
        height: u32,
    ) -> Result<FfiScanOutcome, FfiError> {
        let (w, h) = (width as usize, height as usize);
        if w == 0 || h == 0 || rgb.len() < w * h * 3 {
            return Err(FfiError::from("invalid RGB frame size".to_string()));
        }
        let scan = Scan::colour(Rgb {
            w,
            h,
            px: rgb[..w * h * 3].to_vec(),
        });
        let out = self
            .inner
            .lock()
            .unwrap()
            .add_scan(&scan)
            .map_err(FfiError::from)?;
        Ok(map_outcome(out))
    }

    pub fn can_reconstruct(&self) -> bool {
        self.inner.lock().unwrap().can_reconstruct()
    }

    pub fn status(&self) -> FfiRecoveryStatus {
        let st = self.inner.lock().unwrap().status();
        FfiRecoveryStatus {
            doc_uuid: st.doc_uuid,
            title: st.title,
            index_loaded: st.index_loaded,
            encrypted: st.encrypted,
            pages_expected: st.pages_expected as u32,
            pages_seen: st.pages_seen.into_iter().map(u32::from).collect(),
            pages_missing: st.pages_missing.into_iter().map(u32::from).collect(),
            total_scans: st.total_scans as u32,
            data_blocks_have: st.data_blocks_have as u32,
            data_blocks_total: st.data_blocks_total as u32,
            parity_blocks_have: st.parity_blocks_have as u32,
            can_reconstruct: st.can_reconstruct,
            worst_margin: st.worst_margin,
        }
    }

    pub fn finish(&self, passphrase: Option<String>) -> Result<FfiRecoveredArchive, FfiError> {
        let rec = self
            .inner
            .lock()
            .unwrap()
            .finish(passphrase.as_deref())
            .map_err(FfiError::from)?;
        Ok(FfiRecoveredArchive {
            pages_read: rec.pages_read as u32,
            blocks_recovered: rec.blocks_recovered as u32,
            blocks_from_parity: rec.blocks_from_parity as u32,
            worst_margin: rec.worst_margin,
            mean_margin: rec.mean_margin,
            margin_band: rec.margin_band().to_string(),
            hash_ok: rec.hash_ok,
            files: rec
                .files
                .into_iter()
                .map(|f| FfiFileInput {
                    name: f.name,
                    data: f.data,
                })
                .collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_cfg() -> FfiEncodeConfig {
        FfiEncodeConfig {
            paper: "105x148".into(),
            landscape: false,
            margin_mm: 12.7,
            cell_um: 254,
            render_dpi: 600,
            ecc: "Q".into(),
            parity_ratio: 0.20,
            compression: "auto".into(),
            ink_planes: "k".into(),
            format_version: 2,
            include_bootstrap: false,
            emit_index: true,
            title: Some("FFI Vault".into()),
            redact_index: false,
            batch_size: 10,
        }
    }

    #[test]
    fn ffi_round_trip_estimate_encode_frame_hint_and_recovery_session() {
        let files = vec![FfiFileInput {
            name: "docs/secret.txt".into(),
            data: b"Android & desktop UniFFI round-trip test!\n".repeat(40),
        }];
        let est = estimate_archive(test_cfg(), files.clone()).expect("estimate");
        assert!(est.total_sheets >= 1);

        let out_dir = std::env::temp_dir().join(format!("deckle_ffi_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&out_dir);
        let enc_res = encode_archive_to_dir(
            test_cfg(),
            files.clone(),
            Some("ffi-pass-123".into()),
            out_dir.to_string_lossy().into_owned(),
        )
        .expect("encode");
        assert!(enc_res.encrypted);
        assert!(enc_res.index_pages >= 1);
        assert!(PathBuf::from(&enc_res.pdf_path).exists());
        assert!(enc_res.index_json.is_some());

        // Also test live luma frame ingestion directly into FfiRecoverySession.
        let core_cfg = test_cfg().to_core().unwrap();
        let core_files = convert_files(files.clone()).unwrap();
        let core_enc =
            doc::encode_with_options(&core_cfg, &core_files, Some("ffi-pass-123")).unwrap();
        let geo = &core_enc.plan.geo;

        let rec_sess = FfiRecoverySession::new();
        for p in &core_enc.pages {
            let scan = p.render(geo);
            let hint = detect_frame_hint(
                scan.structure.px.clone(),
                scan.structure.w as u32,
                scan.structure.h as u32,
            );
            assert!(hint.corners_locked);
            assert!(hint.descriptor_readable);
            let outcome = rec_sess
                .add_luma_frame(
                    scan.structure.px.clone(),
                    scan.structure.w as u32,
                    scan.structure.h as u32,
                )
                .expect("ingest luma frame");
            assert_eq!(outcome.kind, "data_page");
        }
        assert!(rec_sess.can_reconstruct());
        let recovered = rec_sess
            .finish(Some("ffi-pass-123".into()))
            .expect("finish");
        assert!(recovered.hash_ok);
        assert_eq!(recovered.files.len(), 1);
        assert_eq!(recovered.files[0].name, "docs/secret.txt");
        assert_eq!(recovered.files[0].data, files[0].data);

        let _ = std::fs::remove_dir_all(&out_dir);
    }
}
