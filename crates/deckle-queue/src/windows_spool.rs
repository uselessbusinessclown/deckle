//! Windows native WinSpool / GDI+ print backend.
//!
//! Uses Windows Print Management (`Get-Printer`, `Get-PrintJob`, `Remove-PrintJob`)
//! and native `.NET` `System.Drawing.Printing.PrintDocument` (which talks directly
//! to WinSpool/GDI `StartDoc`/`StartPage`/`StretchDIBits` without any PDF viewer
//! fit-to-page scaling):
//! - `Duplex.Simplex` enforced
//! - Zero margins, exact physical paper size in hundredths of an inch
//! - `InterpolationMode.NearestNeighbor` so 600 DPI cells map 1:1 to device dots

use crate::backend::PrintBackend;
use crate::model::{ChunkArtifact, JobConfig, OsJobState, PrinterInfo};
use std::process::Command;

#[derive(Default, Debug)]
pub struct WinSpoolBackend;

impl WinSpoolBackend {
    pub fn new() -> Self {
        Self
    }
}

/// Convert millimetre page size to hundredths of an inch (Windows GDI `PaperSize` units).
pub fn mm_to_hundredths_inch(mm: f64) -> i32 {
    (mm / 25.4 * 100.0).round() as i32
}

fn ps_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// Build the self-contained Windows PowerShell + GDI+ `PrintDocument` script
/// that prints a chunk's 1:1 PNG sheets directly to the target Windows printer
/// driver with simplex, zero margins, and nearest-neighbour pixel placement.
pub fn build_win_gdi_print_script(printer: &str, chunk: &ChunkArtifact, cfg: &JobConfig) -> String {
    let w_h = mm_to_hundredths_inch(chunk.paper_w_mm);
    let h_h = mm_to_hundredths_inch(chunk.paper_h_mm);
    let files_lit = chunk
        .sheet_pngs
        .iter()
        .map(|p| ps_quote(&p.to_string_lossy()))
        .collect::<Vec<_>>()
        .join(", ");
    let color_flag = if cfg.is_colour() { "$true" } else { "$false" };
    let landscape_flag = if cfg.landscape { "$true" } else { "$false" };
    let copies = cfg.copies.max(1);

    format!(
        r#"$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing
$files = @({files_lit})
if ($files.Count -eq 0) {{ throw 'No rendered sheet PNGs provided for Windows GDI printing' }}
$doc = New-Object System.Drawing.Printing.PrintDocument
$doc.DocumentName = {title}
$doc.PrinterSettings.PrinterName = {printer}
if (-not $doc.PrinterSettings.IsValid) {{ throw 'Invalid Windows printer name' }}
$doc.PrinterSettings.Copies = {copies}
$doc.PrinterSettings.Duplex = [System.Drawing.Printing.Duplex]::Simplex
$doc.DefaultPageSettings.Color = {color_flag}
$doc.DefaultPageSettings.Landscape = {landscape_flag}
$doc.DefaultPageSettings.Margins = New-Object System.Drawing.Printing.Margins(0, 0, 0, 0)
$doc.DefaultPageSettings.PaperSize = New-Object System.Drawing.Printing.PaperSize('DeckleExact', {w_h}, {h_h})
$doc.OriginAtMargins = $false
$script:idx = 0
$doc.add_PrintPage({{
    param($sender, $e)
    $img = [System.Drawing.Image]::FromFile($files[$script:idx])
    try {{
        $e.Graphics.InterpolationMode = [System.Drawing.Drawing2D.InterpolationMode]::NearestNeighbor
        $e.Graphics.PixelOffsetMode = [System.Drawing.Drawing2D.PixelOffsetMode]::Half
        $rect = New-Object System.Drawing.RectangleF(0, 0, {w_h}, {h_h})
        $e.Graphics.DrawImage($img, $rect)
    }} finally {{
        $img.Dispose()
    }}
    $script:idx++
    $e.HasMorePages = ($script:idx -lt $files.Count)
}})
$doc.Print()
Write-Output ("WINSPOOL-" + [Guid]::NewGuid().ToString('N').Substring(0, 12))
"#,
        title = ps_quote(&chunk.title),
        printer = ps_quote(printer),
    )
}

/// Parse JSON output from Windows `Get-Printer | Select-Object ... | ConvertTo-Json`.
pub fn parse_windows_printers_json(json_str: &str) -> Vec<PrinterInfo> {
    let trimmed = json_str.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let val: serde_json::Value = match serde_json::from_str(trimmed) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let arr: Vec<&serde_json::Value> = match &val {
        serde_json::Value::Array(a) => a.iter().collect(),
        obj @ serde_json::Value::Object(_) => vec![obj],
        _ => return Vec::new(),
    };
    arr.into_iter()
        .filter_map(|item| {
            let name = item.get("Name")?.as_str()?.to_string();
            let status_text = item
                .get("PrinterStatus")
                .and_then(|v| {
                    v.as_str()
                        .map(str::to_string)
                        .or_else(|| v.as_i64().map(|n| n.to_string()))
                })
                .unwrap_or_else(|| "Normal".into());
            let lower = status_text.to_ascii_lowercase();
            let is_online =
                lower == "normal" || lower == "0" || lower == "idle" || lower == "printing";
            let is_default = item
                .get("Default")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let supports_colour = item.get("Color").and_then(|v| v.as_bool()).unwrap_or(true);
            Some(PrinterInfo {
                display_name: name.clone(),
                name,
                backend: "winspool".into(),
                is_default,
                is_online,
                status_text,
                supports_colour,
                supports_600_dpi: true,
                media_sizes: vec!["A4".into(), "Letter".into()],
                warnings: Vec::new(),
            })
        })
        .collect()
}

impl PrintBackend for WinSpoolBackend {
    fn backend_id(&self) -> &'static str {
        "winspool"
    }

    fn list_printers(&self) -> Result<Vec<PrinterInfo>, String> {
        let script = r#"
$def = (Get-CimInstance -ClassName Win32_Printer -Filter "Default = True" -ErrorAction SilentlyContinue).Name
Get-Printer | ForEach-Object {
    $cfg = Get-PrintConfiguration -PrinterName $_.Name -ErrorAction SilentlyContinue
    [PSCustomObject]@{
        Name = $_.Name
        PrinterStatus = $_.PrinterStatus.ToString()
        Default = ($_.Name -eq $def)
        Color = if ($cfg) { [bool]$cfg.Color } else { $true }
    }
} | ConvertTo-Json -Compress
"#;
        let out = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .output()
            .map_err(|e| format!("failed to query Windows printers: {e}"))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(format!("Get-Printer failed: {}", err.trim()));
        }
        Ok(parse_windows_printers_json(&String::from_utf8_lossy(
            &out.stdout,
        )))
    }

    fn submit_chunk(
        &self,
        printer: &str,
        chunk: &ChunkArtifact,
        cfg: &JobConfig,
    ) -> Result<String, String> {
        let script = build_win_gdi_print_script(printer, chunk, cfg);
        let out = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .output()
            .map_err(|e| format!("failed to invoke Windows GDI print spooler: {e}"))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(format!("WinSpool print failed: {}", err.trim()));
        }
        let id = String::from_utf8_lossy(&out.stdout)
            .lines()
            .last()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("winspool-{}", chunk.title));
        Ok(id)
    }

    fn poll_job(&self, printer: &str, os_job_id: &str) -> Result<OsJobState, String> {
        let script = format!(
            "Get-PrintJob -PrinterName {} -ErrorAction SilentlyContinue | Where-Object {{ $_.DocumentName -eq {} -or $_.Id.ToString() -eq {} }} | Select-Object -First 1 -ExpandProperty JobStatus",
            ps_quote(printer),
            ps_quote(os_job_id),
            ps_quote(os_job_id)
        );
        let out = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .output()
            .map_err(|e| format!("Get-PrintJob failed: {e}"))?;
        let status = String::from_utf8_lossy(&out.stdout)
            .trim()
            .to_ascii_lowercase();
        if status.is_empty() || status.contains("complete") {
            Ok(OsJobState::Completed)
        } else if status.contains("error") || status.contains("paperout") || status.contains("jam")
        {
            Ok(OsJobState::Failed)
        } else if status.contains("paused") {
            Ok(OsJobState::Paused)
        } else {
            Ok(OsJobState::Printing)
        }
    }

    fn cancel_job(&self, printer: &str, os_job_id: &str) -> Result<(), String> {
        let script = format!(
            "Get-PrintJob -PrinterName {} -ErrorAction SilentlyContinue | Where-Object {{ $_.DocumentName -eq {} -or $_.Id.ToString() -eq {} }} | Remove-PrintJob",
            ps_quote(printer),
            ps_quote(os_job_id),
            ps_quote(os_job_id)
        );
        let out = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .output()
            .map_err(|e| format!("Remove-PrintJob failed: {e}"))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(format!("Remove-PrintJob failed: {}", err.trim()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn converts_a4_and_letter_to_exact_hundredths_inch() {
        assert_eq!(mm_to_hundredths_inch(210.0), 827);
        assert_eq!(mm_to_hundredths_inch(297.0), 1169);
        assert_eq!(mm_to_hundredths_inch(215.9), 850);
        assert_eq!(mm_to_hundredths_inch(279.4), 1100);
    }

    #[test]
    fn parses_windows_printer_json_single_and_array() {
        let single =
            r#"{"Name":"HP LaserJet Pro","PrinterStatus":"Normal","Default":true,"Color":false}"#;
        let p = parse_windows_printers_json(single);
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].name, "HP LaserJet Pro");
        assert!(p[0].is_default);
        assert!(p[0].is_online);
        assert!(!p[0].supports_colour);

        let arr = r#"[{"Name":"LaserA","PrinterStatus":"Normal","Default":false,"Color":false},{"Name":"InkjetB","PrinterStatus":"Offline","Default":false,"Color":true}]"#;
        let list = parse_windows_printers_json(arr);
        assert_eq!(list.len(), 2);
        assert!(list[0].is_online);
        assert!(!list[1].is_online);
        assert!(list[1].supports_colour);
    }

    #[test]
    fn generates_simplex_nearest_neighbor_gdi_script() {
        let cfg = JobConfig::default();
        let art = ChunkArtifact {
            title: "Vault Chunk 1".into(),
            pdf_path: PathBuf::from(r"C:\tmp\chunk-001.pdf"),
            sheet_pngs: vec![PathBuf::from(r"C:\tmp\sheet-001.png")],
            paper_w_mm: 210.0,
            paper_h_mm: 297.0,
        };
        let script = build_win_gdi_print_script("HP LaserJet", &art, &cfg);
        assert!(script.contains("Duplex]::Simplex"));
        assert!(script.contains("InterpolationMode]::NearestNeighbor"));
        assert!(script.contains("Margins(0, 0, 0, 0)"));
        assert!(script.contains("PaperSize('DeckleExact', 827, 1169)"));
    }
}
