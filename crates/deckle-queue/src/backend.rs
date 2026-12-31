//! OS-native print backend trait and hardware preflight verification.

use crate::model::{
    ChunkArtifact, JobConfig, OsJobState, PreflightCheck, PreflightReport, PreflightSeverity,
    PrinterInfo,
};

/// Abstraction over OS print spoolers (CUPS on macOS/Linux, WinSpool/GDI+ on
/// Windows, and deterministic virtual spoolers for tests & dry-run previews).
pub trait PrintBackend: Send + Sync {
    fn backend_id(&self) -> &'static str;
    fn list_printers(&self) -> Result<Vec<PrinterInfo>, String>;
    fn preflight(&self, printer: &str, cfg: &JobConfig) -> Result<PreflightReport, String> {
        let printers = self.list_printers()?;
        let info = printers
            .iter()
            .find(|p| p.name == printer)
            .ok_or_else(|| format!("printer '{printer}' not found"))?;
        Ok(build_preflight_report(info, cfg))
    }
    fn submit_chunk(
        &self,
        printer: &str,
        chunk: &ChunkArtifact,
        cfg: &JobConfig,
    ) -> Result<String, String>;
    fn poll_job(&self, printer: &str, os_job_id: &str) -> Result<OsJobState, String>;
    fn cancel_job(&self, printer: &str, os_job_id: &str) -> Result<(), String>;
}

/// Evaluate printer capabilities and job settings against deckle's print
/// invariants (1:1 scale, simplex, DPI, ink mode compatibility).
pub fn build_preflight_report(printer: &PrinterInfo, cfg: &JobConfig) -> PreflightReport {
    let mut checks = Vec::new();
    let mut has_error = false;

    if printer.is_online {
        checks.push(PreflightCheck {
            code: "printer_online".into(),
            severity: PreflightSeverity::Ok,
            message: format!(
                "Printer '{}' is ready ({})",
                printer.display_name, printer.status_text
            ),
        });
    } else {
        has_error = true;
        checks.push(PreflightCheck {
            code: "printer_offline".into(),
            severity: PreflightSeverity::Error,
            message: format!(
                "Printer '{}' is not ready ({})",
                printer.display_name, printer.status_text
            ),
        });
    }

    checks.push(PreflightCheck {
        code: "scaling_disabled".into(),
        severity: PreflightSeverity::Ok,
        message: "1:1 native scale enforced (fit-to-page disabled)".into(),
    });

    checks.push(PreflightCheck {
        code: "simplex_enforced".into(),
        severity: PreflightSeverity::Ok,
        message: "Simplex (one-sided) printing enforced to prevent show-through".into(),
    });

    if cfg.render_dpi >= 600 && !printer.supports_600_dpi {
        checks.push(PreflightCheck {
            code: "dpi_unconfirmed".into(),
            severity: PreflightSeverity::Warning,
            message: format!(
                "Printer did not advertise {} dpi; verify physical cell crispness on first sheet",
                cfg.render_dpi
            ),
        });
    } else {
        checks.push(PreflightCheck {
            code: "dpi_match".into(),
            severity: PreflightSeverity::Ok,
            message: format!("Native {} dpi raster geometry supported", cfg.render_dpi),
        });
    }

    if cfg.is_colour() {
        if !printer.supports_colour {
            has_error = true;
            checks.push(PreflightCheck {
                code: "colour_unsupported".into(),
                severity: PreflightSeverity::Error,
                message: format!(
                    "Job uses '{}' colour ink planes, but '{}' is monochrome-only",
                    cfg.ink_planes, printer.display_name
                ),
            });
        } else {
            checks.push(PreflightCheck {
                code: "colour_archival_notice".into(),
                severity: PreflightSeverity::Warning,
                message: format!(
                    "Colour ink mode ('{}') is for short-term transport only — not rated for long-term archival storage",
                    cfg.ink_planes
                ),
            });
        }
    } else {
        checks.push(PreflightCheck {
            code: "archival_mono".into(),
            severity: PreflightSeverity::Ok,
            message: "Archival black-only (K) ink mode".into(),
        });
    }

    if !printer.media_sizes.is_empty() {
        let target = cfg.paper.to_ascii_lowercase();
        let matched = printer
            .media_sizes
            .iter()
            .any(|m| m.to_ascii_lowercase().contains(&target));
        if !matched && !target.contains('x') {
            checks.push(PreflightCheck {
                code: "paper_size_check".into(),
                severity: PreflightSeverity::Warning,
                message: format!(
                    "Confirm '{}' paper is loaded in '{}' (reported: {})",
                    cfg.paper,
                    printer.display_name,
                    printer.media_sizes.join(", ")
                ),
            });
        }
    }

    for w in &printer.warnings {
        checks.push(PreflightCheck {
            code: "printer_warning".into(),
            severity: PreflightSeverity::Warning,
            message: w.clone(),
        });
    }

    PreflightReport {
        ok: !has_error,
        printer_name: printer.name.clone(),
        checks,
    }
}

/// Construct the default OS-native print backend for the current platform.
pub fn default_os_backend() -> Box<dyn PrintBackend> {
    #[cfg(windows)]
    {
        Box::new(crate::windows_spool::WinSpoolBackend::new())
    }
    #[cfg(not(windows))]
    {
        Box::new(crate::cups::CupsBackend::new())
    }
}
