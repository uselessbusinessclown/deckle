//! Persistent data models for deckle's mass print queue.

use deckle_core::index::{IndexMode, IndexOptions};
use deckle_core::layout::{CompressionMode, Config, Ecc, FormatVersion, InkPlanes, Paper};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const QUEUE_SCHEMA: &str = "deckle.queue.v1";

/// Serializable job configuration combining `deckle_core::layout::Config` with
/// Index Sheet, encryption, and mass print queue chunking settings.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JobConfig {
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
    pub index_mode: IndexMode,
    pub batch_size: usize,
    pub redact_index: bool,
    pub chunk_size: usize,
    pub printer_name: String,
    pub copies: u32,
    /// When true, also emit per-sheet PNGs alongside chunk PDFs so Windows GDI+
    /// direct printing can bypass PDF viewer scaling entirely.
    pub emit_sheet_pngs: bool,
}

impl Default for JobConfig {
    fn default() -> Self {
        Self {
            paper: "A4".into(),
            landscape: false,
            margin_mm: 12.7,
            cell_um: 254,
            render_dpi: 600,
            ecc: "Q".into(),
            parity_ratio: 0.20,
            compression: "auto".into(),
            ink_planes: "k".into(),
            format_version: 2,
            include_bootstrap: true,
            index_mode: IndexMode::Auto,
            batch_size: 25,
            redact_index: false,
            chunk_size: 25,
            printer_name: String::new(),
            copies: 1,
            emit_sheet_pngs: cfg!(windows),
        }
    }
}

impl JobConfig {
    pub fn to_core_config(&self) -> Result<Config, String> {
        let paper =
            Paper::parse(&self.paper).ok_or_else(|| format!("unknown paper '{}'", self.paper))?;
        let ecc = Ecc::parse(&self.ecc).ok_or_else(|| format!("unknown ECC '{}'", self.ecc))?;
        let compression = CompressionMode::parse(&self.compression)
            .ok_or_else(|| format!("unknown compression '{}'", self.compression))?;
        let ink_planes = InkPlanes::parse(&self.ink_planes)
            .ok_or_else(|| format!("unknown ink mode '{}'", self.ink_planes))?;
        let format_version = match self.format_version {
            1 => FormatVersion::V1,
            2 => FormatVersion::V2,
            v => return Err(format!("unknown format version {v}")),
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

    pub fn index_options(&self, title: &str, job_id: &str) -> IndexOptions {
        IndexOptions {
            title: Some(title.to_string()),
            job_id: Some(job_id.to_string()),
            volume_index: 1,
            volume_total: 1,
            batch_size: self.batch_size.max(1),
            redact_filenames: self.redact_index,
        }
    }

    pub fn is_colour(&self) -> bool {
        !self.ink_planes.eq_ignore_ascii_case("k")
    }
}

/// Physical sheet role inside a print job.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SheetKind {
    Index { page: u16 },
    Data { page: u16 },
    Bootstrap { page: u16 },
}

impl SheetKind {
    pub fn label(self) -> String {
        match self {
            Self::Index { page } => format!("Index {page}"),
            Self::Data { page } => format!("Data {page}"),
            Self::Bootstrap { page } => format!("Bootstrap {page}"),
        }
    }
}

/// Lifecycle state of an individual physical sheet.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SheetStatus {
    Queued,
    Spooling,
    Printed,
    Jammed,
    Verified,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SheetRecord {
    /// 1-based physical position in the job's full sheet stack.
    pub sheet_seq: usize,
    pub kind: SheetKind,
    pub chunk_index: usize,
    pub status: SheetStatus,
    pub reprint_count: u32,
    pub verified_margin: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChunkStatus {
    Pending,
    Submitted,
    Printing,
    Completed,
    Paused,
    Failed,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PrintChunk {
    pub chunk_index: usize,
    pub label: String,
    pub is_reprint: bool,
    /// 1-based `sheet_seq` values carried in this chunk PDF.
    pub sheet_seqs: Vec<usize>,
    pub pdf_path: String,
    pub sheet_pngs: Vec<String>,
    pub printer_name: String,
    pub os_job_id: Option<String>,
    pub status: ChunkStatus,
    pub error: Option<String>,
}

/// Concrete files handed to a [`crate::backend::PrintBackend`] for one spool chunk.
#[derive(Clone, Debug)]
pub struct ChunkArtifact {
    pub title: String,
    pub pdf_path: PathBuf,
    pub sheet_pngs: Vec<PathBuf>,
    pub paper_w_mm: f64,
    pub paper_h_mm: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Pending,
    Spooling,
    Printing,
    Paused,
    Completed,
    PartiallyFailed,
    Cancelled,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PrintJob {
    pub job_id: String,
    pub batch_id: Option<String>,
    pub title: String,
    pub doc_uuid: String,
    pub plain_sha256: String,
    pub created_unix: u64,
    pub encrypted: bool,
    pub staging_dir: String,
    pub index_json_path: Option<String>,
    pub config: JobConfig,
    pub paper_w_mm: f64,
    pub paper_h_mm: f64,
    pub index_sheets: usize,
    pub data_sheets: usize,
    pub bootstrap_sheets: usize,
    pub total_sheets: usize,
    pub status: JobStatus,
    pub chunks: Vec<PrintChunk>,
    pub sheets: Vec<SheetRecord>,
    pub error: Option<String>,
}

impl PrintJob {
    pub fn printed_sheets(&self) -> usize {
        self.sheets
            .iter()
            .filter(|s| matches!(s.status, SheetStatus::Printed | SheetStatus::Verified))
            .count()
    }

    pub fn verified_sheets(&self) -> usize {
        self.sheets
            .iter()
            .filter(|s| s.status == SheetStatus::Verified)
            .count()
    }

    pub fn jammed_sheets(&self) -> Vec<usize> {
        self.sheets
            .iter()
            .filter(|s| s.status == SheetStatus::Jammed)
            .map(|s| s.sheet_seq)
            .collect()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BatchStatus {
    Pending,
    Active,
    Completed,
    PartiallyFailed,
    Cancelled,
}

/// A mass print run grouping multiple [`PrintJob`]s under one Master Batch Cover (`DKLB1`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PrintBatch {
    pub batch_id: String,
    pub title: String,
    pub created_unix: u64,
    pub printer_name: String,
    pub job_ids: Vec<String>,
    pub total_sheets: usize,
    pub master_cover_pdf: Option<String>,
    pub master_cover_json: Option<String>,
    pub status: BatchStatus,
}

/// Capabilities and live state of a system or virtual printer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrinterInfo {
    pub name: String,
    pub display_name: String,
    pub backend: String,
    pub is_default: bool,
    pub is_online: bool,
    pub status_text: String,
    pub supports_colour: bool,
    pub supports_600_dpi: bool,
    pub media_sizes: Vec<String>,
    pub warnings: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OsJobState {
    Queued,
    Printing,
    Completed,
    Paused,
    Failed,
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreflightSeverity {
    Ok,
    Warning,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreflightCheck {
    pub code: String,
    pub severity: PreflightSeverity,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreflightReport {
    pub ok: bool,
    pub printer_name: String,
    pub checks: Vec<PreflightCheck>,
}

/// Top-level crash-safe persisted queue state (`queue.json`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QueueState {
    pub schema: String,
    pub next_seq: u64,
    pub batches: Vec<PrintBatch>,
    pub jobs: Vec<PrintJob>,
}

impl Default for QueueState {
    fn default() -> Self {
        Self {
            schema: QUEUE_SCHEMA.into(),
            next_seq: 1,
            batches: Vec::new(),
            jobs: Vec::new(),
        }
    }
}
