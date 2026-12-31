//! Tauri v2 desktop backend for Deckle (macOS & Windows).
//!
//! Bridges `deckle-core` and `deckle-queue` directly into the React/TypeScript
//! UI with zero external daemon processes and zero outbound network access.

use deckle_core::bitmap::Scan;
use deckle_core::bootstrap;
use deckle_core::descriptor::{COMPRESSION_DEFLATE, COMPRESSION_LZMA, COMPRESSION_NONE};
use deckle_core::doc::{
    self, EncodeSession, FileEntry, PageScanOutcome, RecoverySession, RecoveryStatus,
};
use deckle_core::index::{self, ArchiveIndex};
use deckle_core::pdf::{self, PdfWriter};
use deckle_core::raster;
use deckle_core::sha256::hex;
use deckle_queue::{
    default_os_backend, JobConfig, PreflightReport, PrintBatch, PrintChunk, PrintJob, PrinterInfo,
    QueueManager, QueueState, VirtualPrintBackend,
};
use serde::Serialize;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tauri::{Manager, State};

struct AppState {
    state_dir: PathBuf,
    queue: Mutex<QueueManager>,
    recovery: Mutex<RecoverySession>,
    virtual_mode: Mutex<bool>,
}

#[derive(Serialize)]
struct EstimateDto {
    input_bytes: usize,
    compressed_bytes: usize,
    compression: String,
    usable_bytes_per_sheet: usize,
    cells_per_sheet: usize,
    structural_overhead: f64,
    data_sheets: usize,
    parity_sheets: usize,
    total_sheets: usize,
    sheet_loss_tolerance: usize,
    grid_cols: usize,
    grid_rows: usize,
    warnings: Vec<String>,
}

#[derive(Serialize)]
struct ExportResultDto {
    out_dir: String,
    doc_uuid: String,
    plain_sha256: String,
    index_sheets: usize,
    data_sheets: usize,
    bootstrap_sheets: usize,
    pdf_path: String,
    index_json_path: Option<String>,
}

#[derive(Serialize)]
struct ScanBatchResultDto {
    added: Vec<String>,
    index_loaded: bool,
    errors: Vec<String>,
    status: RecoveryStatus,
}

#[derive(Serialize)]
struct FinishRecoveryDto {
    out_dir: String,
    pages_read: usize,
    blocks_recovered: usize,
    blocks_from_parity: usize,
    worst_margin: f64,
    mean_margin: f64,
    margin_band: String,
    hash_ok: bool,
    files: Vec<RecoveredFileDto>,
    verified_in_queue: usize,
}

#[derive(Serialize)]
struct RecoveredFileDto {
    name: String,
    bytes: usize,
}

#[derive(Serialize)]
struct SheetInspectDto {
    kind: String,
    doc_uuid: String,
    page: u32,
    page_count: u32,
    cell_um: u32,
    grid: String,
    blocks_read: usize,
    erased: usize,
    worst_margin: f64,
    geometry_residual: f64,
    index: Option<ArchiveIndex>,
}

fn walk_dir_sorted(
    root: &Path,
    dir: &Path,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<(), String> {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?
        .filter_map(|r| r.ok().map(|e| e.path()))
        .collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            walk_dir_sorted(root, &p, out)?;
        } else if p.is_file() {
            let rel = p
                .strip_prefix(root)
                .map_err(|e| format!("{}: {e}", p.display()))?;
            let rel_str = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            let clean = doc::sanitize_rel_path(&rel_str)
                .ok_or_else(|| format!("refusing unsafe relative path '{rel_str}'"))?;
            out.push((clean, p));
        }
    }
    Ok(())
}

fn read_input_paths(paths: &[String]) -> Result<Vec<FileEntry>, String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw_path in paths {
        let p = PathBuf::from(raw_path);
        if p.is_dir() {
            let prefix = p
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            let mut found = Vec::new();
            walk_dir_sorted(&p, &p, &mut found)?;
            for (rel, full) in found {
                let stored = if paths.len() > 1 && !prefix.is_empty() {
                    doc::sanitize_rel_path(&format!("{prefix}/{rel}")).unwrap_or(rel)
                } else {
                    rel
                };
                if !seen.insert(stored.clone()) {
                    return Err(format!("duplicate input path '{stored}'"));
                }
                let data = std::fs::read(&full).map_err(|e| format!("{}: {e}", full.display()))?;
                out.push(FileEntry { name: stored, data });
            }
        } else {
            let name = p
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "unnamed".into());
            let clean = doc::sanitize_rel_path(&name)
                .ok_or_else(|| format!("refusing unsafe filename '{name}'"))?;
            if !seen.insert(clean.clone()) {
                return Err(format!("duplicate input filename '{clean}'"));
            }
            let data = std::fs::read(&p).map_err(|e| format!("{}: {e}", p.display()))?;
            out.push(FileEntry { name: clean, data });
        }
    }
    if out.is_empty() {
        return Err("select at least one input file or folder".into());
    }
    Ok(out)
}

#[tauri::command]
fn list_printers(state: State<'_, AppState>) -> Result<Vec<PrinterInfo>, String> {
    state.queue.lock().unwrap().list_printers()
}

#[tauri::command]
fn get_virtual_printer_mode(state: State<'_, AppState>) -> bool {
    *state.virtual_mode.lock().unwrap()
}

#[tauri::command]
fn set_virtual_printer_mode(
    state: State<'_, AppState>,
    enabled: bool,
) -> Result<Vec<PrinterInfo>, String> {
    let backend = if enabled {
        Box::new(VirtualPrintBackend::new_default_fleet())
    } else {
        default_os_backend()
    };
    let qm = QueueManager::open(&state.state_dir, backend)?;
    let printers = qm.list_printers()?;
    *state.queue.lock().unwrap() = qm;
    *state.virtual_mode.lock().unwrap() = enabled;
    Ok(printers)
}

#[tauri::command]
fn preflight_job(
    state: State<'_, AppState>,
    printer: String,
    cfg: JobConfig,
) -> Result<PreflightReport, String> {
    state.queue.lock().unwrap().preflight(&printer, &cfg)
}

#[tauri::command]
fn estimate_paths(paths: Vec<String>, cfg: JobConfig) -> Result<EstimateDto, String> {
    let core_cfg = cfg.to_core_config()?;
    let files = read_input_paths(&paths)?;
    let est = doc::estimate(&core_cfg, &files).map_err(|e| e.to_string())?;
    let comp = match est.compression {
        COMPRESSION_NONE => "none",
        COMPRESSION_DEFLATE => "deflate",
        COMPRESSION_LZMA => "lzma",
        _ => "unknown",
    };
    Ok(EstimateDto {
        input_bytes: est.input_bytes,
        compressed_bytes: est.compressed_bytes,
        compression: comp.into(),
        usable_bytes_per_sheet: est.usable_bytes_per_sheet,
        cells_per_sheet: est.cells_per_sheet,
        structural_overhead: est.structural_overhead,
        data_sheets: est.data_sheets(),
        parity_sheets: est.parity_sheets(),
        total_sheets: est.plan.pages,
        sheet_loss_tolerance: est.plan.sheet_loss_tolerance(),
        grid_cols: est.plan.geo.cols,
        grid_rows: est.plan.geo.rows,
        warnings: est.warnings,
    })
}

#[tauri::command]
fn export_archive(
    title: String,
    paths: Vec<String>,
    passphrase: Option<String>,
    cfg: JobConfig,
    out_dir: String,
) -> Result<ExportResultDto, String> {
    let core_cfg = cfg.to_core_config()?;
    let files = read_input_paths(&paths)?;
    let out = PathBuf::from(&out_dir);
    std::fs::create_dir_all(&out).map_err(|e| format!("{out_dir}: {e}"))?;

    let pass = passphrase.filter(|s| !s.is_empty());
    let session =
        EncodeSession::new(&core_cfg, &files, pass.as_deref()).map_err(|e| e.to_string())?;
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
        .map_err(|e| format!("create archive.pdf: {e}"))?;

    let mut index_sheets = 0usize;
    let mut index_json_path = None;
    if cfg.index_mode.should_emit(n_pages, files.len()) {
        let idx_opts = cfg.index_options(&title, "export");
        let mut idx = session.build_index(&files, boot_len, &idx_opts);
        let rendered = index::render(geo, &idx, tool_ver);
        idx.index_sheets = rendered.sheets.len();
        index_sheets = rendered.sheets.len();

        let jp = out.join("index.json");
        std::fs::write(&jp, idx.to_json()?).map_err(|e| format!("write index.json: {e}"))?;
        std::fs::write(out.join("index.txt"), idx.to_text_summary())
            .map_err(|e| format!("write index.txt: {e}"))?;
        index_json_path = Some(jp.to_string_lossy().into_owned());

        for (i, sheet) in rendered.sheets.into_iter().enumerate() {
            let p = out.join(format!("index-{:03}.png", i + 1));
            sheet
                .write_png(&p)
                .map_err(|e| format!("{}: {e}", p.display()))?;
            writer
                .push_page(&pdf::Page::Mono(sheet))
                .map_err(|e| format!("write index pdf page: {e}"))?;
        }
    }

    for pi in 0..n_pages {
        let page = session.encode_page(pi);
        let (scan, black) = page.render_masked_titled(geo, Some(&title));
        let p = out.join(format!("page-{:03}.png", pi + 1));
        match &scan.rgb {
            Some(rgb) => rgb.write_png(&p),
            None => scan.structure.write_png(&p),
        }
        .map_err(|e| format!("{}: {e}", p.display()))?;
        let pdf_page = match (&scan.rgb, &black) {
            (Some(rgb), Some(k)) => pdf::Page::indexed_cmyk(rgb, k),
            _ => pdf::Page::Mono(scan.structure),
        };
        writer
            .push_page(&pdf_page)
            .map_err(|e| format!("write data pdf page: {e}"))?;
    }

    for (i, img) in boot.into_iter().enumerate() {
        let p = out.join(format!("bootstrap-{:03}.png", i + 1));
        img.write_png(&p)
            .map_err(|e| format!("{}: {e}", p.display()))?;
        writer
            .push_page(&pdf::Page::Mono(img))
            .map_err(|e| format!("write bootstrap pdf page: {e}"))?;
    }
    writer
        .finish()
        .map_err(|e| format!("finish archive.pdf: {e}"))?;

    Ok(ExportResultDto {
        out_dir,
        doc_uuid: hex(&session.doc_uuid),
        plain_sha256: hex(&session.plain_sha256),
        index_sheets,
        data_sheets: n_pages,
        bootstrap_sheets: boot_len,
        pdf_path: pdf_path.to_string_lossy().into_owned(),
        index_json_path,
    })
}

#[tauri::command]
fn enqueue_print_job(
    state: State<'_, AppState>,
    title: String,
    paths: Vec<String>,
    passphrase: Option<String>,
    cfg: JobConfig,
) -> Result<PrintJob, String> {
    let files = read_input_paths(&paths)?;
    let pass = passphrase.filter(|s| !s.is_empty());
    let mut qm = state.queue.lock().unwrap();
    let job = qm.enqueue_job(&title, &files, pass.as_deref(), cfg)?;
    // Persist the source path list in the staging directory so selective jam
    // reprints can re-render any sheet without re-selecting source files.
    let src_path = PathBuf::from(&job.staging_dir).join("source_paths.json");
    let _ = std::fs::write(
        src_path,
        serde_json::to_string_pretty(&paths).unwrap_or_default(),
    );
    Ok(job)
}

#[tauri::command]
fn create_print_batch(
    state: State<'_, AppState>,
    title: String,
    job_ids: Vec<String>,
    printer_override: Option<String>,
) -> Result<PrintBatch, String> {
    state
        .queue
        .lock()
        .unwrap()
        .create_batch(&title, &job_ids, printer_override.as_deref())
}

#[tauri::command]
fn get_queue_state(state: State<'_, AppState>) -> QueueState {
    state.queue.lock().unwrap().state().clone()
}

#[tauri::command]
fn route_job(
    state: State<'_, AppState>,
    job_id: String,
    printer_name: String,
) -> Result<(), String> {
    state
        .queue
        .lock()
        .unwrap()
        .route_job(&job_id, &printer_name)
}

#[tauri::command]
fn pause_job(state: State<'_, AppState>, job_id: String) -> Result<(), String> {
    state.queue.lock().unwrap().pause_job(&job_id)
}

#[tauri::command]
fn resume_job(state: State<'_, AppState>, job_id: String) -> Result<(), String> {
    state.queue.lock().unwrap().resume_job(&job_id)
}

#[tauri::command]
fn cancel_job(state: State<'_, AppState>, job_id: String) -> Result<(), String> {
    state.queue.lock().unwrap().cancel_job(&job_id)
}

#[tauri::command]
fn tick_queue(state: State<'_, AppState>) -> Result<QueueState, String> {
    let mut qm = state.queue.lock().unwrap();
    qm.tick()?;
    Ok(qm.state().clone())
}

#[tauri::command]
fn reprint_jammed_sheets(
    state: State<'_, AppState>,
    job_id: String,
    sheet_seqs: Vec<usize>,
    passphrase: Option<String>,
) -> Result<PrintChunk, String> {
    let mut qm = state.queue.lock().unwrap();
    let staging = qm
        .get_job(&job_id)
        .ok_or_else(|| format!("unknown job '{job_id}'"))?
        .staging_dir
        .clone();
    let src_file = PathBuf::from(staging).join("source_paths.json");
    let raw = std::fs::read_to_string(&src_file).map_err(|e| {
        format!(
            "source manifest missing for reprint ({}): {e}",
            src_file.display()
        )
    })?;
    let paths: Vec<String> =
        serde_json::from_str(&raw).map_err(|e| format!("parse source_paths.json: {e}"))?;
    let files = read_input_paths(&paths)?;
    let pass = passphrase.filter(|s| !s.is_empty());
    qm.report_jam_and_reprint(&job_id, &sheet_seqs, &files, pass.as_deref())
}

#[tauri::command]
fn reset_recovery_session(state: State<'_, AppState>) -> RecoveryStatus {
    let mut rec = state.recovery.lock().unwrap();
    *rec = RecoverySession::new();
    rec.status()
}

#[tauri::command]
fn get_recovery_status(state: State<'_, AppState>) -> RecoveryStatus {
    state.recovery.lock().unwrap().status()
}

#[tauri::command]
fn add_recovery_scans(
    state: State<'_, AppState>,
    paths: Vec<String>,
) -> Result<ScanBatchResultDto, String> {
    let mut pngs = Vec::new();
    for raw in paths {
        let p = PathBuf::from(&raw);
        if p.is_dir() {
            let mut entries: Vec<PathBuf> = std::fs::read_dir(&p)
                .map_err(|e| format!("{raw}: {e}"))?
                .filter_map(|r| r.ok().map(|e| e.path()))
                .filter(|x| {
                    x.extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("png"))
                })
                .collect();
            entries.sort();
            pngs.extend(entries);
        } else {
            pngs.push(p);
        }
    }

    let mut rec = state.recovery.lock().unwrap();
    let mut added = Vec::new();
    let mut errors = Vec::new();
    let mut index_loaded = false;

    for p in pngs {
        match Scan::read_png(&p) {
            Err(e) => errors.push(format!("{}: {e}", p.display())),
            Ok(scan) => match rec.add_scan(&scan) {
                Ok(PageScanOutcome::IndexLoaded { title, .. }) => {
                    index_loaded = true;
                    added.push(format!("Index loaded: {title}"));
                }
                Ok(PageScanOutcome::DataPage {
                    page_index,
                    page_count,
                    worst_margin,
                    ..
                }) => {
                    added.push(format!(
                        "Sheet {}/{} (margin {:.0}%)",
                        page_index + 1,
                        page_count,
                        worst_margin * 100.0
                    ));
                }
                Err(e) => errors.push(format!("{}: {e}", p.display())),
            },
        }
    }
    let status = rec.status();
    Ok(ScanBatchResultDto {
        added,
        index_loaded,
        errors,
        status,
    })
}

#[tauri::command]
fn finish_recovery(
    state: State<'_, AppState>,
    out_dir: String,
    passphrase: Option<String>,
    mark_verified: bool,
) -> Result<FinishRecoveryDto, String> {
    let pass = passphrase.filter(|s| !s.is_empty());
    let (rec, status) = {
        let sess = state.recovery.lock().unwrap();
        (sess.finish(pass.as_deref())?, sess.status())
    };
    let out = PathBuf::from(&out_dir);
    if rec.hash_ok {
        std::fs::create_dir_all(&out).map_err(|e| format!("{out_dir}: {e}"))?;
        for f in &rec.files {
            let clean = doc::sanitize_rel_path(&f.name)
                .ok_or_else(|| format!("refusing suspicious filename '{}'", f.name))?;
            let target = out.join(clean);
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("{}: {e}", parent.display()))?;
            }
            std::fs::write(&target, &f.data).map_err(|e| format!("{}: {e}", target.display()))?;
        }
    }

    let mut verified_in_queue = 0usize;
    if mark_verified && rec.hash_ok {
        if let Some(doc_uuid) = status.doc_uuid.as_deref() {
            let mut qm = state.queue.lock().unwrap();
            for sheet in &status.sheets {
                if qm
                    .mark_sheet_verified(doc_uuid, sheet.page, sheet.best_worst_margin)
                    .unwrap_or(false)
                {
                    verified_in_queue += 1;
                }
            }
        }
    }

    Ok(FinishRecoveryDto {
        out_dir,
        pages_read: rec.pages_read,
        blocks_recovered: rec.blocks_recovered,
        blocks_from_parity: rec.blocks_from_parity,
        worst_margin: rec.worst_margin,
        mean_margin: rec.mean_margin,
        margin_band: rec.margin_band().into(),
        hash_ok: rec.hash_ok,
        files: rec
            .files
            .into_iter()
            .map(|f| RecoveredFileDto {
                name: f.name,
                bytes: f.data.len(),
            })
            .collect(),
        verified_in_queue,
    })
}

#[tauri::command]
fn inspect_sheet_path(path: String) -> Result<SheetInspectDto, String> {
    let scan = Scan::read_png(Path::new(&path)).map_err(|e| e.to_string())?;
    match raster::decode_scan(&scan) {
        Ok(d) => {
            let de = &d.descriptor;
            Ok(SheetInspectDto {
                kind: "data".into(),
                doc_uuid: hex(&de.doc_uuid),
                page: de.page_index as u32 + 1,
                page_count: de.page_count as u32,
                cell_um: de.cell_um as u32,
                grid: format!("{}x{}", de.grid_cols, de.grid_rows),
                blocks_read: d.blocks.len(),
                erased: d.erased,
                worst_margin: d.worst_margin,
                geometry_residual: d.geometry_residual,
                index: None,
            })
        }
        Err(data_err) => {
            if let Ok(idx) = index::decode_index_images(&[&scan.structure]) {
                return Ok(SheetInspectDto {
                    kind: "index".into(),
                    doc_uuid: idx.doc_uuid.clone(),
                    page: 1,
                    page_count: idx.index_sheets as u32,
                    cell_um: idx.cell_um,
                    grid: format!("{}x{}", idx.grid_cols, idx.grid_rows),
                    blocks_read: 0,
                    erased: 0,
                    worst_margin: 0.0,
                    geometry_residual: 0.0,
                    index: Some(idx),
                });
            }
            Err(data_err.to_string())
        }
    }
}

#[tauri::command]
fn load_index_file(path: String) -> Result<ArchiveIndex, String> {
    let p = Path::new(&path);
    if p.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("json"))
    {
        let raw = std::fs::read_to_string(p).map_err(|e| format!("{path}: {e}"))?;
        return ArchiveIndex::from_json(&raw);
    }
    let scan = Scan::read_png(p).map_err(|e| format!("{path}: {e}"))?;
    index::decode_index_images(&[&scan.structure])
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            let state_dir = app
                .path()
                .app_data_dir()
                .unwrap_or_else(|_| std::env::temp_dir().join("deckle-desktop"))
                .join("print-queue");
            let backend = default_os_backend();
            let (qm, is_virtual) = match QueueManager::open(&state_dir, backend) {
                Ok(q) if !q.list_printers().unwrap_or_default().is_empty() => (q, false),
                _ => (
                    QueueManager::open(
                        &state_dir,
                        Box::new(VirtualPrintBackend::new_default_fleet()),
                    )
                    .expect("initialize fallback virtual print queue"),
                    true,
                ),
            };
            app.manage(AppState {
                state_dir,
                queue: Mutex::new(qm),
                recovery: Mutex::new(RecoverySession::new()),
                virtual_mode: Mutex::new(is_virtual),
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            list_printers,
            get_virtual_printer_mode,
            set_virtual_printer_mode,
            preflight_job,
            estimate_paths,
            export_archive,
            enqueue_print_job,
            create_print_batch,
            get_queue_state,
            route_job,
            pause_job,
            resume_job,
            cancel_job,
            tick_queue,
            reprint_jammed_sheets,
            reset_recovery_session,
            get_recovery_status,
            add_recovery_scans,
            finish_recovery,
            inspect_sheet_path,
            load_index_file,
        ])
        .run(tauri::generate_context!())
        .expect("error while running deckle desktop application");
}
