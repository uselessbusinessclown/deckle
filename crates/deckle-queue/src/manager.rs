//! Crash-safe persistent mass print queue orchestrator.
//!
//! Responsibilities:
//! - Stream large multi-page archives into bounded chunk PDFs (default 25 sheets/chunk)
//!   via `deckle_core::doc::EncodeSession` + `deckle_core::pdf::PdfWriter` (O(1) RAM).
//! - Persist full queue, batch, chunk, and sheet state atomically in `<state_dir>/queue.json`.
//! - Route jobs across multiple printers (at most one active chunk per printer at a time
//!   so OS print spoolers never saturate on 500-sheet runs).
//! - Emit `DKLB1` Master Batch Cover Sheets covering multi-job mass print runs.
//! - Recover from paper jams by re-rendering and re-spooling ONLY the affected sheet numbers.
//! - Record closed-loop post-print scan verification margins per physical sheet.

use crate::backend::PrintBackend;
use crate::model::{
    BatchStatus, ChunkArtifact, ChunkStatus, JobConfig, JobStatus, OsJobState, PreflightReport,
    PrintBatch, PrintChunk, PrintJob, PrinterInfo, QueueState, SheetKind, SheetRecord, SheetStatus,
    QUEUE_SCHEMA,
};
use deckle_core::bootstrap;
use deckle_core::doc::{EncodeSession, FileEntry};
use deckle_core::index::{self, ArchiveIndex, BatchIndex, BatchJobSummary, BATCH_SCHEMA};
use deckle_core::pdf::{self, PdfWriter};
use deckle_core::sha256::hex;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Persistent mass print queue manager backed by an atomic JSON journal and an
/// interchangeable [`PrintBackend`].
pub struct QueueManager {
    state_dir: PathBuf,
    state_file: PathBuf,
    state: QueueState,
    backend: Box<dyn PrintBackend>,
}

impl QueueManager {
    /// Open or initialize a persistent queue in `state_dir`.
    pub fn open(
        state_dir: impl AsRef<Path>,
        backend: Box<dyn PrintBackend>,
    ) -> Result<Self, String> {
        let state_dir = state_dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&state_dir)
            .map_err(|e| format!("create queue state dir {}: {e}", state_dir.display()))?;
        let state_file = state_dir.join("queue.json");
        let state = if state_file.exists() {
            let raw = std::fs::read_to_string(&state_file)
                .map_err(|e| format!("read {}: {e}", state_file.display()))?;
            let parsed: QueueState = serde_json::from_str(&raw)
                .map_err(|e| format!("parse {}: {e}", state_file.display()))?;
            if parsed.schema != QUEUE_SCHEMA {
                return Err(format!(
                    "unsupported queue schema '{}' (expected '{QUEUE_SCHEMA}')",
                    parsed.schema
                ));
            }
            parsed
        } else {
            QueueState::default()
        };
        Ok(Self {
            state_dir,
            state_file,
            state,
            backend,
        })
    }

    pub fn backend_id(&self) -> &'static str {
        self.backend.backend_id()
    }

    pub fn state(&self) -> &QueueState {
        &self.state
    }

    pub fn list_printers(&self) -> Result<Vec<PrinterInfo>, String> {
        self.backend.list_printers()
    }

    pub fn preflight(&self, printer: &str, cfg: &JobConfig) -> Result<PreflightReport, String> {
        self.backend.preflight(printer, cfg)
    }

    pub fn list_jobs(&self) -> &[PrintJob] {
        &self.state.jobs
    }

    pub fn list_batches(&self) -> &[PrintBatch] {
        &self.state.batches
    }

    pub fn get_job(&self, job_id: &str) -> Option<&PrintJob> {
        self.state.jobs.iter().find(|j| j.job_id == job_id)
    }

    /// Atomically persist `queue.json` using write-to-temp + rename.
    fn save(&self) -> Result<(), String> {
        let tmp = self.state_dir.join("queue.json.tmp");
        let payload = serde_json::to_string_pretty(&self.state)
            .map_err(|e| format!("serialize queue state: {e}"))?;
        std::fs::write(&tmp, payload).map_err(|e| format!("write {}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, &self.state_file)
            .map_err(|e| format!("replace {}: {e}", self.state_file.display()))?;
        Ok(())
    }

    fn alloc_id(&mut self, prefix: &str) -> String {
        let n = self.state.next_seq;
        self.state.next_seq += 1;
        format!("{prefix}-{n:04}")
    }

    /// Resolve an explicit printer name, or fall back to the backend's default printer.
    fn resolve_printer(&self, requested: &str) -> Result<String, String> {
        if !requested.trim().is_empty() {
            return Ok(requested.trim().to_string());
        }
        let printers = self.backend.list_printers()?;
        if let Some(def) = printers.iter().find(|p| p.is_default) {
            return Ok(def.name.clone());
        }
        if let Some(first) = printers.first() {
            return Ok(first.name.clone());
        }
        Ok("UNASSIGNED".into())
    }

    /// Stage and enqueue a single archive into chunked, stream-written print PDFs.
    pub fn enqueue_job(
        &mut self,
        title: &str,
        files: &[FileEntry],
        passphrase: Option<&str>,
        mut cfg: JobConfig,
    ) -> Result<PrintJob, String> {
        let core_cfg = cfg.to_core_config()?;
        let printer_name = self.resolve_printer(&cfg.printer_name)?;
        cfg.printer_name = printer_name.clone();
        let chunk_size = cfg.chunk_size.max(1);
        cfg.chunk_size = chunk_size;

        let job_id = self.alloc_id("job");
        let staging_dir = self.state_dir.join("jobs").join(&job_id);
        std::fs::create_dir_all(&staging_dir)
            .map_err(|e| format!("create staging dir {}: {e}", staging_dir.display()))?;

        let session =
            EncodeSession::new(&core_cfg, files, passphrase).map_err(|e| e.to_string())?;
        let geo = &session.plan.geo;
        let data_sheets = session.page_count();
        let tool_ver = env!("CARGO_PKG_VERSION");

        let boot_imgs = if cfg.include_bootstrap {
            let first_desc = session.descriptor(0);
            bootstrap::render_sheets(
                geo,
                &first_desc,
                data_sheets,
                &session.plain_sha256,
                tool_ver,
            )
        } else {
            Vec::new()
        };
        let bootstrap_sheets = boot_imgs.len();

        let emit_index = cfg.index_mode.should_emit(data_sheets, files.len());
        let (index_imgs, index_json_path) = if emit_index {
            let idx_opts = cfg.index_options(title, &job_id);
            let mut idx: ArchiveIndex = session.build_index(files, bootstrap_sheets, &idx_opts);
            let rendered = index::render(geo, &idx, tool_ver);
            idx.index_sheets = rendered.sheets.len();
            let json_path = staging_dir.join("index.json");
            std::fs::write(&json_path, idx.to_json()?)
                .map_err(|e| format!("write {}: {e}", json_path.display()))?;
            let txt_path = staging_dir.join("index.txt");
            std::fs::write(&txt_path, idx.to_text_summary())
                .map_err(|e| format!("write {}: {e}", txt_path.display()))?;
            (
                rendered.sheets,
                Some(json_path.to_string_lossy().into_owned()),
            )
        } else {
            (Vec::new(), None)
        };
        let index_sheets = index_imgs.len();

        // Build the ordered physical sheet schedule: Index -> Data -> Bootstrap.
        let mut schedule: Vec<SheetKind> =
            Vec::with_capacity(index_sheets + data_sheets + bootstrap_sheets);
        for i in 0..index_sheets {
            schedule.push(SheetKind::Index {
                page: (i + 1) as u16,
            });
        }
        for i in 0..data_sheets {
            schedule.push(SheetKind::Data {
                page: (i + 1) as u16,
            });
        }
        for i in 0..bootstrap_sheets {
            schedule.push(SheetKind::Bootstrap {
                page: (i + 1) as u16,
            });
        }
        let total_sheets = schedule.len();

        // Stream sheets into bounded chunk PDFs (O(1) RAM per sheet).
        let mut chunks: Vec<PrintChunk> = Vec::new();
        let mut sheets: Vec<SheetRecord> = Vec::with_capacity(total_sheets);
        let chunk_total = total_sheets.div_ceil(chunk_size);

        for (ci, slice) in schedule.chunks(chunk_size).enumerate() {
            let pdf_path = staging_dir.join(format!("chunk-{:03}.pdf", ci + 1));
            let mut writer = PdfWriter::create(&pdf_path, geo.page_w_mm, geo.page_h_mm)
                .map_err(|e| format!("create {}: {e}", pdf_path.display()))?;
            let mut sheet_seqs = Vec::with_capacity(slice.len());
            let mut sheet_pngs = Vec::new();

            for (offset, &kind) in slice.iter().enumerate() {
                let seq = ci * chunk_size + offset + 1;
                sheet_seqs.push(seq);
                sheets.push(SheetRecord {
                    sheet_seq: seq,
                    kind,
                    chunk_index: ci,
                    status: SheetStatus::Queued,
                    reprint_count: 0,
                    verified_margin: None,
                });

                let png_out = if cfg.emit_sheet_pngs {
                    Some(staging_dir.join(format!("sheet-{seq:04}.png")))
                } else {
                    None
                };

                match kind {
                    SheetKind::Index { page } => {
                        let img = &index_imgs[(page - 1) as usize];
                        if let Some(p) = &png_out {
                            img.write_png(p)
                                .map_err(|e| format!("write {}: {e}", p.display()))?;
                            sheet_pngs.push(p.to_string_lossy().into_owned());
                        }
                        writer
                            .push_page(&pdf::Page::Mono(img.clone()))
                            .map_err(|e| format!("push index page to PDF: {e}"))?;
                    }
                    SheetKind::Data { page } => {
                        let enc_page = session.encode_page((page - 1) as usize);
                        let (scan, black) = enc_page.render_masked_titled(geo, Some(title));
                        if let Some(p) = &png_out {
                            match &scan.rgb {
                                Some(rgb) => rgb.write_png(p),
                                None => scan.structure.write_png(p),
                            }
                            .map_err(|e| format!("write {}: {e}", p.display()))?;
                            sheet_pngs.push(p.to_string_lossy().into_owned());
                        }
                        let pdf_page = match (&scan.rgb, &black) {
                            (Some(rgb), Some(k)) => pdf::Page::indexed_cmyk(rgb, k),
                            _ => pdf::Page::Mono(scan.structure),
                        };
                        writer
                            .push_page(&pdf_page)
                            .map_err(|e| format!("push data page to PDF: {e}"))?;
                    }
                    SheetKind::Bootstrap { page } => {
                        let img = &boot_imgs[(page - 1) as usize];
                        if let Some(p) = &png_out {
                            img.write_png(p)
                                .map_err(|e| format!("write {}: {e}", p.display()))?;
                            sheet_pngs.push(p.to_string_lossy().into_owned());
                        }
                        writer
                            .push_page(&pdf::Page::Mono(img.clone()))
                            .map_err(|e| format!("push bootstrap page to PDF: {e}"))?;
                    }
                }
            }
            writer
                .finish()
                .map_err(|e| format!("finish {}: {e}", pdf_path.display()))?;

            let first_seq = sheet_seqs.first().copied().unwrap_or(1);
            let last_seq = sheet_seqs.last().copied().unwrap_or(first_seq);
            chunks.push(PrintChunk {
                chunk_index: ci,
                label: format!(
                    "{title} [chunk {}/{chunk_total}, sheets {first_seq}-{last_seq}]",
                    ci + 1
                ),
                is_reprint: false,
                sheet_seqs,
                pdf_path: pdf_path.to_string_lossy().into_owned(),
                sheet_pngs,
                printer_name: printer_name.clone(),
                os_job_id: None,
                status: ChunkStatus::Pending,
                error: None,
            });
        }

        let job = PrintJob {
            job_id: job_id.clone(),
            batch_id: None,
            title: title.to_string(),
            doc_uuid: hex(&session.doc_uuid),
            plain_sha256: hex(&session.plain_sha256),
            created_unix: now_unix(),
            encrypted: passphrase.is_some(),
            staging_dir: staging_dir.to_string_lossy().into_owned(),
            index_json_path,
            paper_w_mm: geo.page_w_mm,
            paper_h_mm: geo.page_h_mm,
            config: cfg,
            index_sheets,
            data_sheets,
            bootstrap_sheets,
            total_sheets,
            status: JobStatus::Pending,
            chunks,
            sheets,
            error: None,
        };
        self.state.jobs.push(job.clone());
        self.save()?;
        Ok(job)
    }

    /// Group existing queued jobs into a named [`PrintBatch`] and emit a human +
    /// QR Master Batch Cover Sheet (`DKLB1`, `batch-cover.pdf`, `batch.json`).
    pub fn create_batch(
        &mut self,
        title: &str,
        job_ids: &[String],
        printer_override: Option<&str>,
    ) -> Result<PrintBatch, String> {
        if job_ids.is_empty() {
            return Err("batch requires at least one job".into());
        }
        let batch_id = self.alloc_id("batch");
        let batch_dir = self.state_dir.join("batches").join(&batch_id);
        std::fs::create_dir_all(&batch_dir)
            .map_err(|e| format!("create batch dir {}: {e}", batch_dir.display()))?;

        let mut summaries = Vec::with_capacity(job_ids.len());
        let mut total_sheets = 0usize;
        let mut first_cfg: Option<JobConfig> = None;
        let mut printer = printer_override.unwrap_or("").trim().to_string();

        for jid in job_ids {
            let job = self
                .state
                .jobs
                .iter_mut()
                .find(|j| &j.job_id == jid)
                .ok_or_else(|| format!("unknown job '{jid}'"))?;
            if let Some(p) = printer_override.filter(|s| !s.trim().is_empty()) {
                job.config.printer_name = p.trim().to_string();
                for ch in &mut job.chunks {
                    if ch.status == ChunkStatus::Pending {
                        ch.printer_name = p.trim().to_string();
                    }
                }
            }
            if printer.is_empty() {
                printer = job.config.printer_name.clone();
            }
            if first_cfg.is_none() {
                first_cfg = Some(job.config.clone());
            }
            job.batch_id = Some(batch_id.clone());
            total_sheets += job.total_sheets;
            summaries.push(BatchJobSummary {
                job_id: job.job_id.clone(),
                title: job.title.clone(),
                doc_uuid: job.doc_uuid.clone(),
                format_version: format!("v{}", job.config.format_version),
                ink: job.config.ink_planes.clone(),
                data_sheets: job.data_sheets,
                index_sheets: job.index_sheets,
                bootstrap_sheets: job.bootstrap_sheets,
                total_sheets: job.total_sheets,
                plain_sha256_pre: job.plain_sha256.chars().take(16).collect(),
            });
        }

        let batch_index = BatchIndex {
            schema: BATCH_SCHEMA.into(),
            batch_id: batch_id.clone(),
            title: title.to_string(),
            printer: printer.clone(),
            total_jobs: summaries.len(),
            total_sheets,
            jobs: summaries,
        };

        let json_path = batch_dir.join("batch.json");
        let json_str = serde_json::to_string_pretty(&batch_index)
            .map_err(|e| format!("serialize batch.json: {e}"))?;
        std::fs::write(&json_path, json_str)
            .map_err(|e| format!("write {}: {e}", json_path.display()))?;

        let cover_pdf_path = batch_dir.join("batch-cover.pdf");
        if let Some(cfg) = first_cfg {
            let core_cfg = cfg.to_core_config()?;
            let geo =
                deckle_core::layout::PageGeometry::plan(&core_cfg).map_err(|e| e.to_string())?;
            let cover_img =
                index::render_batch_cover(&geo, &batch_index, env!("CARGO_PKG_VERSION"));
            let cover_png = batch_dir.join("batch-cover.png");
            cover_img
                .write_png(&cover_png)
                .map_err(|e| format!("write {}: {e}", cover_png.display()))?;
            let mut w = PdfWriter::create(&cover_pdf_path, geo.page_w_mm, geo.page_h_mm)
                .map_err(|e| format!("create {}: {e}", cover_pdf_path.display()))?;
            w.push_page(&pdf::Page::Mono(cover_img))
                .map_err(|e| format!("push batch cover: {e}"))?;
            w.finish().map_err(|e| format!("finish batch cover: {e}"))?;
        }

        let batch = PrintBatch {
            batch_id: batch_id.clone(),
            title: title.to_string(),
            created_unix: now_unix(),
            printer_name: printer,
            job_ids: job_ids.to_vec(),
            total_sheets,
            master_cover_pdf: Some(cover_pdf_path.to_string_lossy().into_owned()),
            master_cover_json: Some(json_path.to_string_lossy().into_owned()),
            status: BatchStatus::Pending,
        };
        self.state.batches.push(batch.clone());
        self.save()?;
        Ok(batch)
    }

    /// Re-route a job's pending chunks to a different printer (multi-printer workflows).
    pub fn route_job(&mut self, job_id: &str, printer_name: &str) -> Result<(), String> {
        let job = self
            .state
            .jobs
            .iter_mut()
            .find(|j| j.job_id == job_id)
            .ok_or_else(|| format!("unknown job '{job_id}'"))?;
        job.config.printer_name = printer_name.to_string();
        for ch in &mut job.chunks {
            if matches!(ch.status, ChunkStatus::Pending | ChunkStatus::Paused) {
                ch.printer_name = printer_name.to_string();
            }
        }
        self.save()
    }

    pub fn pause_job(&mut self, job_id: &str) -> Result<(), String> {
        let job = self
            .state
            .jobs
            .iter_mut()
            .find(|j| j.job_id == job_id)
            .ok_or_else(|| format!("unknown job '{job_id}'"))?;
        if matches!(
            job.status,
            JobStatus::Pending | JobStatus::Spooling | JobStatus::Printing
        ) {
            job.status = JobStatus::Paused;
            for ch in &mut job.chunks {
                if ch.status == ChunkStatus::Pending {
                    ch.status = ChunkStatus::Paused;
                }
            }
        }
        self.save()
    }

    pub fn resume_job(&mut self, job_id: &str) -> Result<(), String> {
        let job = self
            .state
            .jobs
            .iter_mut()
            .find(|j| j.job_id == job_id)
            .ok_or_else(|| format!("unknown job '{job_id}'"))?;
        if matches!(job.status, JobStatus::Paused | JobStatus::PartiallyFailed) {
            for ch in &mut job.chunks {
                if ch.status == ChunkStatus::Paused {
                    ch.status = ChunkStatus::Pending;
                }
            }
            job.status = JobStatus::Pending;
        }
        self.save()
    }

    pub fn cancel_job(&mut self, job_id: &str) -> Result<(), String> {
        let mut to_cancel: Vec<(String, String)> = Vec::new();
        {
            let job = self
                .state
                .jobs
                .iter_mut()
                .find(|j| j.job_id == job_id)
                .ok_or_else(|| format!("unknown job '{job_id}'"))?;
            for ch in &mut job.chunks {
                if matches!(ch.status, ChunkStatus::Submitted | ChunkStatus::Printing) {
                    if let Some(os_id) = ch.os_job_id.clone() {
                        to_cancel.push((ch.printer_name.clone(), os_id));
                    }
                    ch.status = ChunkStatus::Cancelled;
                } else if matches!(ch.status, ChunkStatus::Pending | ChunkStatus::Paused) {
                    ch.status = ChunkStatus::Cancelled;
                }
            }
            job.status = JobStatus::Cancelled;
        }
        for (printer, os_id) in to_cancel {
            let _ = self.backend.cancel_job(&printer, &os_id);
        }
        self.refresh_batch_statuses();
        self.save()
    }

    /// Poll all active OS print chunks and dispatch at most one next pending
    /// chunk per idle printer (backpressure preventing OS spooler exhaustion).
    pub fn tick(&mut self) -> Result<usize, String> {
        let mut changes = 0usize;

        // 1. Poll currently active chunks.
        for job in &mut self.state.jobs {
            if matches!(job.status, JobStatus::Cancelled | JobStatus::Completed) {
                continue;
            }
            for ch in &mut job.chunks {
                if !matches!(ch.status, ChunkStatus::Submitted | ChunkStatus::Printing) {
                    continue;
                }
                let Some(os_id) = ch.os_job_id.as_deref() else {
                    continue;
                };
                match self.backend.poll_job(&ch.printer_name, os_id) {
                    Ok(OsJobState::Queued) => {}
                    Ok(OsJobState::Printing) => {
                        if ch.status != ChunkStatus::Printing {
                            ch.status = ChunkStatus::Printing;
                            changes += 1;
                        }
                    }
                    Ok(OsJobState::Paused) => {
                        ch.status = ChunkStatus::Paused;
                        changes += 1;
                    }
                    Ok(OsJobState::Completed) => {
                        ch.status = ChunkStatus::Completed;
                        for &seq in &ch.sheet_seqs {
                            if let Some(s) = job.sheets.iter_mut().find(|s| s.sheet_seq == seq) {
                                if s.status != SheetStatus::Verified {
                                    s.status = SheetStatus::Printed;
                                }
                            }
                        }
                        changes += 1;
                    }
                    Ok(OsJobState::Failed) => {
                        ch.status = ChunkStatus::Failed;
                        ch.error = Some("OS spooler reported print error or jam".into());
                        for &seq in &ch.sheet_seqs {
                            if let Some(s) = job.sheets.iter_mut().find(|s| s.sheet_seq == seq) {
                                if s.status == SheetStatus::Spooling {
                                    s.status = SheetStatus::Jammed;
                                }
                            }
                        }
                        changes += 1;
                    }
                    Ok(OsJobState::Cancelled) => {
                        ch.status = ChunkStatus::Cancelled;
                        changes += 1;
                    }
                    Err(e) => {
                        ch.error = Some(e);
                    }
                }
            }
            recompute_job_status(job);
        }

        // 2. Determine which printers currently have an in-flight chunk.
        let mut busy_printers: HashSet<String> = HashSet::new();
        for job in &self.state.jobs {
            for ch in &job.chunks {
                if matches!(ch.status, ChunkStatus::Submitted | ChunkStatus::Printing) {
                    busy_printers.insert(ch.printer_name.clone());
                }
            }
        }

        // 3. Dispatch next pending chunk for each idle printer (reprint chunks first).
        for job in &mut self.state.jobs {
            if matches!(
                job.status,
                JobStatus::Paused | JobStatus::Cancelled | JobStatus::Completed
            ) {
                continue;
            }
            let next_idx = job
                .chunks
                .iter()
                .position(|c| c.status == ChunkStatus::Pending && c.is_reprint)
                .or_else(|| {
                    job.chunks
                        .iter()
                        .position(|c| c.status == ChunkStatus::Pending)
                });
            let Some(ci) = next_idx else { continue };
            let printer = job.chunks[ci].printer_name.clone();
            if busy_printers.contains(&printer) || printer == "UNASSIGNED" {
                continue;
            }
            let artifact = ChunkArtifact {
                title: job.chunks[ci].label.clone(),
                pdf_path: PathBuf::from(&job.chunks[ci].pdf_path),
                sheet_pngs: job.chunks[ci]
                    .sheet_pngs
                    .iter()
                    .map(PathBuf::from)
                    .collect(),
                paper_w_mm: job.paper_w_mm,
                paper_h_mm: job.paper_h_mm,
            };
            match self.backend.submit_chunk(&printer, &artifact, &job.config) {
                Ok(os_id) => {
                    job.chunks[ci].os_job_id = Some(os_id);
                    job.chunks[ci].status = ChunkStatus::Submitted;
                    job.chunks[ci].error = None;
                    for &seq in &job.chunks[ci].sheet_seqs {
                        if let Some(s) = job.sheets.iter_mut().find(|s| s.sheet_seq == seq) {
                            s.status = SheetStatus::Spooling;
                        }
                    }
                    busy_printers.insert(printer);
                    changes += 1;
                }
                Err(e) => {
                    job.chunks[ci].status = ChunkStatus::Failed;
                    job.chunks[ci].error = Some(e.clone());
                    job.error = Some(e);
                    changes += 1;
                }
            }
            recompute_job_status(job);
        }

        self.refresh_batch_statuses();
        if changes > 0 {
            self.save()?;
        }
        Ok(changes)
    }

    /// Jam recovery & selective sheet reprint: marks `jammed_sheet_seqs` as
    /// `Jammed`, re-renders ONLY those exact physical sheets into a dedicated
    /// `reprint-<n>.pdf` chunk, and queues it ahead of remaining work.
    pub fn report_jam_and_reprint(
        &mut self,
        job_id: &str,
        jammed_sheet_seqs: &[usize],
        files: &[FileEntry],
        passphrase: Option<&str>,
    ) -> Result<PrintChunk, String> {
        if jammed_sheet_seqs.is_empty() {
            return Err("no sheet numbers specified for reprint".into());
        }
        let job_idx = self
            .state
            .jobs
            .iter()
            .position(|j| j.job_id == job_id)
            .ok_or_else(|| format!("unknown job '{job_id}'"))?;

        let (cfg, title, staging_dir, printer_name, targets) = {
            let job = &self.state.jobs[job_idx];
            let mut targets = Vec::new();
            let mut seen = HashSet::new();
            for &seq in jammed_sheet_seqs {
                if !seen.insert(seq) {
                    continue;
                }
                let rec = job
                    .sheets
                    .iter()
                    .find(|s| s.sheet_seq == seq)
                    .ok_or_else(|| {
                        format!(
                            "sheet {seq} out of range (job has {} sheets)",
                            job.total_sheets
                        )
                    })?;
                targets.push((seq, rec.kind));
            }
            targets.sort_by_key(|(seq, _)| *seq);
            (
                job.config.clone(),
                job.title.clone(),
                PathBuf::from(&job.staging_dir),
                job.config.printer_name.clone(),
                targets,
            )
        };

        let core_cfg = cfg.to_core_config()?;
        let session =
            EncodeSession::new(&core_cfg, files, passphrase).map_err(|e| e.to_string())?;
        let geo = &session.plan.geo;
        let tool_ver = env!("CARGO_PKG_VERSION");

        let need_boot = targets
            .iter()
            .any(|(_, k)| matches!(k, SheetKind::Bootstrap { .. }));
        let boot_imgs = if need_boot {
            let first_desc = session.descriptor(0);
            bootstrap::render_sheets(
                geo,
                &first_desc,
                session.page_count(),
                &session.plain_sha256,
                tool_ver,
            )
        } else {
            Vec::new()
        };

        let need_index = targets
            .iter()
            .any(|(_, k)| matches!(k, SheetKind::Index { .. }));
        let index_imgs = if need_index {
            let idx_opts = cfg.index_options(&title, job_id);
            let idx = session.build_index(files, boot_imgs.len(), &idx_opts);
            index::render(geo, &idx, tool_ver).sheets
        } else {
            Vec::new()
        };

        let chunk_index = self.state.jobs[job_idx].chunks.len();
        let reprint_num = self.state.jobs[job_idx]
            .chunks
            .iter()
            .filter(|c| c.is_reprint)
            .count()
            + 1;
        let pdf_path = staging_dir.join(format!("reprint-{reprint_num:03}.pdf"));
        let mut writer = PdfWriter::create(&pdf_path, geo.page_w_mm, geo.page_h_mm)
            .map_err(|e| format!("create {}: {e}", pdf_path.display()))?;
        let mut sheet_pngs = Vec::new();
        let mut seqs = Vec::with_capacity(targets.len());

        for &(seq, kind) in &targets {
            seqs.push(seq);
            let png_out = if cfg.emit_sheet_pngs {
                Some(staging_dir.join(format!("reprint-{reprint_num:03}-sheet-{seq:04}.png")))
            } else {
                None
            };
            match kind {
                SheetKind::Index { page } => {
                    let img = index_imgs
                        .get((page - 1) as usize)
                        .ok_or_else(|| format!("index page {page} missing"))?;
                    if let Some(p) = &png_out {
                        img.write_png(p)
                            .map_err(|e| format!("write {}: {e}", p.display()))?;
                        sheet_pngs.push(p.to_string_lossy().into_owned());
                    }
                    writer
                        .push_page(&pdf::Page::Mono(img.clone()))
                        .map_err(|e| format!("push index reprint: {e}"))?;
                }
                SheetKind::Data { page } => {
                    let enc_page = session.encode_page((page - 1) as usize);
                    let (scan, black) = enc_page.render_masked_titled(geo, Some(&title));
                    if let Some(p) = &png_out {
                        match &scan.rgb {
                            Some(rgb) => rgb.write_png(p),
                            None => scan.structure.write_png(p),
                        }
                        .map_err(|e| format!("write {}: {e}", p.display()))?;
                        sheet_pngs.push(p.to_string_lossy().into_owned());
                    }
                    let pdf_page = match (&scan.rgb, &black) {
                        (Some(rgb), Some(k)) => pdf::Page::indexed_cmyk(rgb, k),
                        _ => pdf::Page::Mono(scan.structure),
                    };
                    writer
                        .push_page(&pdf_page)
                        .map_err(|e| format!("push data reprint: {e}"))?;
                }
                SheetKind::Bootstrap { page } => {
                    let img = boot_imgs
                        .get((page - 1) as usize)
                        .ok_or_else(|| format!("bootstrap page {page} missing"))?;
                    if let Some(p) = &png_out {
                        img.write_png(p)
                            .map_err(|e| format!("write {}: {e}", p.display()))?;
                        sheet_pngs.push(p.to_string_lossy().into_owned());
                    }
                    writer
                        .push_page(&pdf::Page::Mono(img.clone()))
                        .map_err(|e| format!("push bootstrap reprint: {e}"))?;
                }
            }
        }
        writer
            .finish()
            .map_err(|e| format!("finish {}: {e}", pdf_path.display()))?;

        let label = format!(
            "{title} [REPRINT #{reprint_num}, sheets {}]",
            seqs.iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>()
                .join(",")
        );
        let chunk = PrintChunk {
            chunk_index,
            label,
            is_reprint: true,
            sheet_seqs: seqs.clone(),
            pdf_path: pdf_path.to_string_lossy().into_owned(),
            sheet_pngs,
            printer_name,
            os_job_id: None,
            status: ChunkStatus::Pending,
            error: None,
        };

        let job = &mut self.state.jobs[job_idx];
        for &seq in &seqs {
            if let Some(s) = job.sheets.iter_mut().find(|s| s.sheet_seq == seq) {
                s.status = SheetStatus::Jammed;
                s.reprint_count += 1;
            }
        }
        job.chunks.push(chunk.clone());
        if matches!(
            job.status,
            JobStatus::Completed | JobStatus::PartiallyFailed | JobStatus::Failed
        ) {
            job.status = JobStatus::Pending;
        }
        self.refresh_batch_statuses();
        self.save()?;
        Ok(chunk)
    }

    /// Closed-loop post-print scan verification: record that data sheet `page_1based`
    /// of document `doc_uuid_hex` scanned back cleanly with `worst_margin`.
    pub fn mark_sheet_verified(
        &mut self,
        doc_uuid_hex: &str,
        page_1based: u16,
        worst_margin: f64,
    ) -> Result<bool, String> {
        let mut updated = false;
        for job in &mut self.state.jobs {
            if !job.doc_uuid.eq_ignore_ascii_case(doc_uuid_hex) {
                continue;
            }
            for s in &mut job.sheets {
                if s.kind == (SheetKind::Data { page: page_1based }) {
                    s.status = SheetStatus::Verified;
                    s.verified_margin = Some(
                        s.verified_margin
                            .map_or(worst_margin, |old| old.min(worst_margin)),
                    );
                    updated = true;
                }
            }
        }
        if updated {
            self.save()?;
        }
        Ok(updated)
    }

    fn refresh_batch_statuses(&mut self) {
        for batch in &mut self.state.batches {
            let mut any_active = false;
            let mut any_failed = false;
            let mut all_done = true;
            let mut all_cancelled = true;
            for jid in &batch.job_ids {
                if let Some(j) = self.state.jobs.iter().find(|x| &x.job_id == jid) {
                    if j.status != JobStatus::Completed {
                        all_done = false;
                    }
                    if j.status != JobStatus::Cancelled {
                        all_cancelled = false;
                    }
                    if matches!(j.status, JobStatus::Spooling | JobStatus::Printing) {
                        any_active = true;
                    }
                    if matches!(j.status, JobStatus::Failed | JobStatus::PartiallyFailed) {
                        any_failed = true;
                    }
                }
            }
            batch.status = if all_cancelled {
                BatchStatus::Cancelled
            } else if all_done {
                BatchStatus::Completed
            } else if any_failed {
                BatchStatus::PartiallyFailed
            } else if any_active {
                BatchStatus::Active
            } else {
                BatchStatus::Pending
            };
        }
    }
}

fn recompute_job_status(job: &mut PrintJob) {
    if job.status == JobStatus::Cancelled {
        return;
    }
    let any_active = job
        .chunks
        .iter()
        .any(|c| matches!(c.status, ChunkStatus::Submitted | ChunkStatus::Printing));
    let any_pending = job.chunks.iter().any(|c| c.status == ChunkStatus::Pending);
    let any_paused = job.chunks.iter().any(|c| c.status == ChunkStatus::Paused);
    let any_failed = job.chunks.iter().any(|c| c.status == ChunkStatus::Failed);
    let any_jammed = job.sheets.iter().any(|s| s.status == SheetStatus::Jammed);
    let all_sheets_done = job
        .sheets
        .iter()
        .all(|s| matches!(s.status, SheetStatus::Printed | SheetStatus::Verified));

    job.status = if any_active {
        JobStatus::Printing
    } else if any_paused && !any_pending {
        JobStatus::Paused
    } else if any_pending {
        JobStatus::Pending
    } else if all_sheets_done && !any_jammed {
        JobStatus::Completed
    } else if any_failed || any_jammed {
        JobStatus::PartiallyFailed
    } else {
        JobStatus::Completed
    };
}
