//! macOS and Linux CUPS / IPP print spooler backend.
//!
//! Enforces Deckle's critical physical print options on every submission:
//! - `print-scaling=none` & `fit-to-page=false` (never rescale cells)
//! - `sides=one-sided` (prevent show-through on duplex drums)
//! - `ColorModel=Gray` for archival black-only (`K`) or `ColorModel=CMYK` for colour
//! - Explicit physical media name (`iso_a4_210x297mm`, `na_letter_8.5x11in`, etc.)

use crate::backend::PrintBackend;
use crate::model::{ChunkArtifact, JobConfig, OsJobState, PrinterInfo};
use std::process::Command;

#[derive(Default, Debug)]
pub struct CupsBackend;

impl CupsBackend {
    pub fn new() -> Self {
        Self
    }
}

/// Map a deckle paper name to an IPP/CUPS standard media keyword.
pub fn cups_media_keyword(paper: &str) -> String {
    match paper.to_ascii_lowercase().as_str() {
        "a4" => "iso_a4_210x297mm".into(),
        "letter" => "na_letter_8.5x11in".into(),
        "legal" => "na_legal_8.5x14in".into(),
        "a3" => "iso_a3_297x420mm".into(),
        other => other.to_string(),
    }
}

/// Build the exact `lp` argument vector for a deckle chunk PDF.
pub fn build_lp_args(printer: &str, chunk: &ChunkArtifact, cfg: &JobConfig) -> Vec<String> {
    let mut args = vec![
        "-d".into(),
        printer.to_string(),
        "-t".into(),
        chunk.title.clone(),
        "-n".into(),
        cfg.copies.max(1).to_string(),
        "-o".into(),
        "print-scaling=none".into(),
        "-o".into(),
        "fit-to-page=false".into(),
        "-o".into(),
        "sides=one-sided".into(),
        "-o".into(),
        format!("media={}", cups_media_keyword(&cfg.paper)),
    ];
    if cfg.landscape {
        args.push("-o".into());
        args.push("orientation-requested=4".into());
    } else {
        args.push("-o".into());
        args.push("orientation-requested=3".into());
    }
    if cfg.is_colour() {
        args.push("-o".into());
        args.push("ColorModel=CMYK".into());
        args.push("-o".into());
        args.push("print-color-mode=color".into());
    } else {
        args.push("-o".into());
        args.push("ColorModel=Gray".into());
        args.push("-o".into());
        args.push("print-color-mode=monochrome".into());
    }
    args.push("-o".into());
    args.push(format!("printer-resolution={}dpi", cfg.render_dpi));
    args.push("--".into());
    args.push(chunk.pdf_path.to_string_lossy().into_owned());
    args
}

/// Parse `lpstat -p -d` stdout into [`PrinterInfo`] records.
pub fn parse_lpstat_printers(stdout: &str) -> Vec<PrinterInfo> {
    let mut default_printer: Option<String> = None;
    for line in stdout.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("system default destination:") {
            default_printer = Some(rest.trim().to_string());
        }
    }

    let mut printers = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("printer ") {
            let mut parts = rest.split_whitespace();
            let Some(name) = parts.next() else { continue };
            let status_text = rest[name.len()..].trim().to_string();
            let lower = status_text.to_ascii_lowercase();
            let is_online = !lower.contains("disabled") && !lower.contains("stopped");
            let mut warnings = Vec::new();
            if lower.contains("paused") {
                warnings.push("Printer queue is paused in OS spooler".into());
            }
            printers.push(PrinterInfo {
                name: name.to_string(),
                display_name: name.replace('_', " "),
                backend: "cups".into(),
                is_default: default_printer.as_deref() == Some(name),
                is_online,
                status_text,
                supports_colour: true,
                supports_600_dpi: true,
                media_sizes: vec!["A4".into(), "Letter".into()],
                warnings,
            });
        }
    }
    printers
}

/// Enrich a [`PrinterInfo`] using `lpoptions -p <name> -l` output.
pub fn apply_lpoptions_capabilities(info: &mut PrinterInfo, lpoptions_out: &str) {
    for line in lpoptions_out.lines() {
        let Some((key, raw_vals)) = line.split_once(':') else {
            continue;
        };
        let key_lower = key.trim().to_ascii_lowercase();
        let vals_lower = raw_vals.to_ascii_lowercase();
        if key_lower.starts_with("colormodel/") || key_lower.starts_with("print-color-mode/") {
            info.supports_colour = vals_lower.contains("cmyk")
                || vals_lower.contains("rgb")
                || vals_lower.contains("color");
        } else if key_lower.starts_with("resolution/")
            || key_lower.starts_with("printer-resolution/")
        {
            info.supports_600_dpi = vals_lower.contains("600") || vals_lower.contains("1200");
        } else if key_lower.starts_with("pagesize/") || key_lower.starts_with("media/") {
            let sizes: Vec<String> = raw_vals
                .split_whitespace()
                .map(|s| s.trim_start_matches('*').to_string())
                .filter(|s| !s.is_empty())
                .take(12)
                .collect();
            if !sizes.is_empty() {
                info.media_sizes = sizes;
            }
        }
    }
}

/// Extract the CUPS request ID from `lp` stdout (e.g. `"request id is Laser-42 (1 file(s))"`).
pub fn parse_lp_job_id(stdout: &str) -> Option<String> {
    for line in stdout.lines() {
        if let Some(rest) = line.trim().strip_prefix("request id is ") {
            return rest.split_whitespace().next().map(str::to_string);
        }
    }
    None
}

impl PrintBackend for CupsBackend {
    fn backend_id(&self) -> &'static str {
        "cups"
    }

    fn list_printers(&self) -> Result<Vec<PrinterInfo>, String> {
        let out = Command::new("lpstat")
            .args(["-p", "-d"])
            .output()
            .map_err(|e| format!("failed to run lpstat: {e}"))?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        let mut printers = parse_lpstat_printers(&stdout);
        for p in &mut printers {
            if let Ok(opt) = Command::new("lpoptions")
                .args(["-p", &p.name, "-l"])
                .output()
            {
                if opt.status.success() {
                    apply_lpoptions_capabilities(p, &String::from_utf8_lossy(&opt.stdout));
                }
            }
        }
        Ok(printers)
    }

    fn submit_chunk(
        &self,
        printer: &str,
        chunk: &ChunkArtifact,
        cfg: &JobConfig,
    ) -> Result<String, String> {
        let args = build_lp_args(printer, chunk, cfg);
        let out = Command::new("lp")
            .args(&args)
            .output()
            .map_err(|e| format!("failed to invoke lp: {e}"))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(format!("lp failed: {}", err.trim()));
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        Ok(parse_lp_job_id(&stdout).unwrap_or_else(|| format!("cups-{}", chunk.title)))
    }

    fn poll_job(&self, printer: &str, os_job_id: &str) -> Result<OsJobState, String> {
        let active = Command::new("lpstat")
            .args(["-o", printer])
            .output()
            .map_err(|e| format!("lpstat -o failed: {e}"))?;
        let active_out = String::from_utf8_lossy(&active.stdout);
        if active_out
            .lines()
            .any(|l| l.split_whitespace().next() == Some(os_job_id))
        {
            return Ok(OsJobState::Printing);
        }

        let done = Command::new("lpstat")
            .args(["-W", "completed", "-o", printer])
            .output()
            .map_err(|e| format!("lpstat -W completed failed: {e}"))?;
        let done_out = String::from_utf8_lossy(&done.stdout);
        if done_out
            .lines()
            .any(|l| l.split_whitespace().next() == Some(os_job_id))
        {
            return Ok(OsJobState::Completed);
        }
        Ok(OsJobState::Completed)
    }

    fn cancel_job(&self, _printer: &str, os_job_id: &str) -> Result<(), String> {
        let out = Command::new("cancel")
            .arg(os_job_id)
            .output()
            .map_err(|e| format!("failed to invoke cancel: {e}"))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(format!("cancel failed: {}", err.trim()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn parses_lpstat_and_lpoptions_accurately() {
        let sample = "\
printer Brother_HL_L2350DW is idle.  enabled since Thu 31 Dec 2026 10:00:00 AM
printer Epson_EcoTank disabled since Thu 31 Dec 2026 09:00:00 AM -
\tPaused
system default destination: Brother_HL_L2350DW
";
        let mut list = parse_lpstat_printers(sample);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].name, "Brother_HL_L2350DW");
        assert!(list[0].is_default);
        assert!(list[0].is_online);
        assert!(!list[1].is_online);

        let lpopt = "\
ColorModel/Color Mode: *Gray
Resolution/Resolution: 300dpi *600dpi 1200dpi
PageSize/Media Size: *A4 Letter Legal
";
        apply_lpoptions_capabilities(&mut list[0], lpopt);
        assert!(!list[0].supports_colour);
        assert!(list[0].supports_600_dpi);
        assert_eq!(list[0].media_sizes, vec!["A4", "Letter", "Legal"]);
    }

    #[test]
    fn builds_safe_1to1_simplex_lp_args_and_extracts_job_id() {
        let cfg = JobConfig::default();
        let art = ChunkArtifact {
            title: "deckle-chunk-1".into(),
            pdf_path: PathBuf::from("/tmp/chunk-001.pdf"),
            sheet_pngs: Vec::new(),
            paper_w_mm: 210.0,
            paper_h_mm: 297.0,
        };
        let args = build_lp_args("Brother_HL", &art, &cfg);
        assert!(args.contains(&"print-scaling=none".to_string()));
        assert!(args.contains(&"fit-to-page=false".to_string()));
        assert!(args.contains(&"sides=one-sided".to_string()));
        assert!(args.contains(&"ColorModel=Gray".to_string()));
        assert!(args.contains(&"media=iso_a4_210x297mm".to_string()));
        assert_eq!(
            parse_lp_job_id("request id is Brother_HL-148 (1 file(s))\n").as_deref(),
            Some("Brother_HL-148")
        );
    }
}
