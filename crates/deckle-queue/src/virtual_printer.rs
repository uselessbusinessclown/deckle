//! Deterministic in-memory virtual print spooler for tests and UI dry-run mode.

use crate::backend::PrintBackend;
use crate::model::{ChunkArtifact, JobConfig, OsJobState, PrinterInfo};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug)]
pub struct SubmittedVirtualJob {
    pub os_job_id: String,
    pub printer: String,
    pub title: String,
    pub pdf_path: String,
    pub sheet_png_count: usize,
    pub state: OsJobState,
    pub polls_remaining: u32,
}

#[derive(Default, Debug)]
struct VirtualInner {
    printers: Vec<PrinterInfo>,
    next_id: u64,
    jobs: HashMap<String, SubmittedVirtualJob>,
    /// If set, jobs whose title contains this substring transition to `Failed` (simulating a jam).
    fail_on_title_substr: Option<String>,
    /// Number of `poll_job` calls before transitioning from `Printing` -> `Completed`.
    polls_to_complete: u32,
}

/// Thread-safe virtual print spooler with multi-printer simulation and jam injection.
#[derive(Clone, Debug)]
pub struct VirtualPrintBackend {
    inner: Arc<Mutex<VirtualInner>>,
}

impl Default for VirtualPrintBackend {
    fn default() -> Self {
        Self::new_default_fleet()
    }
}

impl VirtualPrintBackend {
    pub fn new(printers: Vec<PrinterInfo>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(VirtualInner {
                printers,
                next_id: 1,
                jobs: HashMap::new(),
                fail_on_title_substr: None,
                polls_to_complete: 1,
            })),
        }
    }

    /// Two-printer test fleet: an archival 600 DPI mono laser + a 600 DPI colour inkjet.
    pub fn new_default_fleet() -> Self {
        Self::new(vec![
            PrinterInfo {
                name: "Virtual_Mono_Laser_600".into(),
                display_name: "Virtual Mono Laser 600dpi".into(),
                backend: "virtual".into(),
                is_default: true,
                is_online: true,
                status_text: "Ready (Simulated)".into(),
                supports_colour: false,
                supports_600_dpi: true,
                media_sizes: vec!["A4".into(), "Letter".into(), "Legal".into()],
                warnings: Vec::new(),
            },
            PrinterInfo {
                name: "Virtual_Colour_Pro_600".into(),
                display_name: "Virtual Colour Pro 600dpi".into(),
                backend: "virtual".into(),
                is_default: false,
                is_online: true,
                status_text: "Ready (Simulated)".into(),
                supports_colour: true,
                supports_600_dpi: true,
                media_sizes: vec!["A4".into(), "Letter".into(), "A3".into()],
                warnings: Vec::new(),
            },
        ])
    }

    pub fn set_fail_on_title(&self, substr: Option<String>) {
        self.inner.lock().unwrap().fail_on_title_substr = substr;
    }

    pub fn set_polls_to_complete(&self, polls: u32) {
        self.inner.lock().unwrap().polls_to_complete = polls;
    }

    pub fn submitted_jobs(&self) -> Vec<SubmittedVirtualJob> {
        let g = self.inner.lock().unwrap();
        let mut out: Vec<_> = g.jobs.values().cloned().collect();
        out.sort_by(|a, b| a.os_job_id.cmp(&b.os_job_id));
        out
    }
}

impl PrintBackend for VirtualPrintBackend {
    fn backend_id(&self) -> &'static str {
        "virtual"
    }

    fn list_printers(&self) -> Result<Vec<PrinterInfo>, String> {
        Ok(self.inner.lock().unwrap().printers.clone())
    }

    fn submit_chunk(
        &self,
        printer: &str,
        chunk: &ChunkArtifact,
        _cfg: &JobConfig,
    ) -> Result<String, String> {
        if !chunk.pdf_path.exists() {
            return Err(format!("chunk PDF missing: {}", chunk.pdf_path.display()));
        }
        let mut g = self.inner.lock().unwrap();
        if !g.printers.iter().any(|p| p.name == printer) {
            return Err(format!("virtual printer '{printer}' not found"));
        }
        let id = format!("vjob-{:04}", g.next_id);
        g.next_id += 1;
        let polls = g.polls_to_complete;
        let fail = g
            .fail_on_title_substr
            .as_deref()
            .is_some_and(|s| chunk.title.contains(s));
        let initial_state = if fail {
            OsJobState::Failed
        } else if polls == 0 {
            OsJobState::Completed
        } else {
            OsJobState::Printing
        };
        g.jobs.insert(
            id.clone(),
            SubmittedVirtualJob {
                os_job_id: id.clone(),
                printer: printer.to_string(),
                title: chunk.title.clone(),
                pdf_path: chunk.pdf_path.to_string_lossy().into_owned(),
                sheet_png_count: chunk.sheet_pngs.len(),
                state: initial_state,
                polls_remaining: polls,
            },
        );
        Ok(id)
    }

    fn poll_job(&self, _printer: &str, os_job_id: &str) -> Result<OsJobState, String> {
        let mut g = self.inner.lock().unwrap();
        let job = g
            .jobs
            .get_mut(os_job_id)
            .ok_or_else(|| format!("unknown virtual job '{os_job_id}'"))?;
        if job.state == OsJobState::Printing {
            if job.polls_remaining <= 1 {
                job.polls_remaining = 0;
                job.state = OsJobState::Completed;
            } else {
                job.polls_remaining -= 1;
            }
        }
        Ok(job.state)
    }

    fn cancel_job(&self, _printer: &str, os_job_id: &str) -> Result<(), String> {
        let mut g = self.inner.lock().unwrap();
        let job = g
            .jobs
            .get_mut(os_job_id)
            .ok_or_else(|| format!("unknown virtual job '{os_job_id}'"))?;
        job.state = OsJobState::Cancelled;
        Ok(())
    }
}
