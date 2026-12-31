//! deckle - back up data to paper.
//!
//! Subcommands: estimate, encode, decode, inspect, simulate.
//! Every subcommand accepts --json and prints the same structure the GUI and the
//! tests consume, so there is only ever one code path (PLAN.md section 10).

use deckle_core::bitmap::Scan;
use deckle_core::bootstrap;
use deckle_core::degrade::{apply_scan_masked, Degradation};
use deckle_core::doc::{
    self, EncodeSession, Estimate, FileEntry, PageScanOutcome, RecoverySession,
};
use deckle_core::index::{self, IndexMode, IndexOptions};
use deckle_core::layout::{CompressionMode, Config, Ecc, FormatVersion, InkPlanes, Paper};
use deckle_core::pdf::{self, PdfWriter};
use deckle_core::raster;
use deckle_core::sha256::hex;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const USAGE: &str = "\
deckle - back up data to paper

USAGE
  deckle estimate  <file|dir>... [options]
  deckle encode    <file|dir>... --out <dir> [options]
  deckle decode    <page.png|dir>... --out <dir> [--passphrase-env VAR] [--json]
  deckle inspect   <page.png> [--json] [--verbose]
  deckle simulate  <file|dir>... [--degrade SPEC] [options]

OPTIONS
  --paper NAME          A4 | Letter | Legal | A3 | WxH in mm (default A4)
  --landscape
  --margin MM           margin on all four edges             (default 12.7)
  --cell UM             cell size in micrometres             (default 254)
  --dpi N               render resolution; cell must be a whole
                        number of dots at this resolution    (default 600)
  --ecc L|M|Q|H         symbol error correction              (default Q)
  --parity F            cross-block parity ratio, 0 disables (default 0.20)
  --compression M       auto | deflate | lzma | none         (default auto)
  --ink k|cm|cmy        ink planes carrying payload          (default k)
                        k   black only. The only mode rated for long-term
                            storage, and what you want on laser toner
                        cm  cyan + magenta, 2 bits per cell, about 2x.
                            Leaves out yellow, which fades first and is
                            read in the noisiest scanner channel
                        cmy all three, 3 bits per cell, about 3x. The most
                            capacity and the least durable
  --format-version 1|2  archive page format version          (default 2)
  --format png|pdf|both                                      (default both)
  --index auto|always|never
                        emit human + QR Index Sheet (DKLI1)  (default auto)
                        auto emits an Index Sheet when >=2 data sheets
                        or >1 input files, alongside index.json & index.txt
  --title TEXT          human-readable archive title on Index & footers
  --job-id ID           job/batch identifier printed on Index Sheet
  --batch-size N        sheets per print batch on Index      (default 25)
  --redact-index        omit plaintext filenames/hashes from Index Sheet
                        (automatically enabled when encrypted)
  --passphrase-env VAR  read age scrypt passphrase from environment variable
  --no-bootstrap        omit the decoding documentation      (default: on)
                        The bootstrap page carries the format, the procedure
                        and the reference decoder as QR. Without it the sheets
                        can only be read by deckle itself. Reasonable to drop
                        when the pages join an archive that already has one, or
                        when paper is scarcer than the tool.
  --out DIR             output directory
  --degrade SPEC        simulate only; comma-separated, e.g.
                        blur=0.6,noise=8,rotate=1.5,dotgain=0.15,
                        illum=0.3,blobs=200,folds=2,stain=0.05,
                        missing=0.05,scale=0.01,perspective=0.004,
                        quarters=1,mirror,invert,seed=7
  --json                machine-readable output
  --verbose             inspect only; dump decoder geometry for diagnosing
                        a page that will not read

DEGRADE SPEC UNITS
  blur and dotgain are in cell widths, so they mean the same
  thing at every density. noise is in grey levels.
";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || args.iter().any(|a| a == "-h" || a == "--help") {
        print!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("deckle: {e}");
            ExitCode::FAILURE
        }
    }
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

struct Opts {
    cfg: Config,
    out: Option<PathBuf>,
    json: bool,
    format: String,
    degrade: String,
    verbose: bool,
    bootstrap: bool,
    index_mode: IndexMode,
    index_opts: IndexOptions,
    passphrase_env: Option<String>,
    inputs: Vec<PathBuf>,
}

fn parse(args: &[String]) -> Result<Opts, String> {
    let mut o = Opts {
        cfg: Config::default(),
        out: None,
        json: false,
        format: "both".into(),
        degrade: String::new(),
        verbose: false,
        bootstrap: true,
        index_mode: IndexMode::Auto,
        index_opts: IndexOptions::default(),
        passphrase_env: None,
        inputs: Vec::new(),
    };
    let mut i = 1;
    while i < args.len() {
        let a = &args[i];
        let val = |i: &mut usize| -> Result<String, String> {
            *i += 1;
            args.get(*i)
                .cloned()
                .ok_or_else(|| format!("{a} needs a value"))
        };
        match a.as_str() {
            "--paper" => {
                let v = val(&mut i)?;
                o.cfg.paper = Paper::parse(&v).ok_or(format!("unknown paper size '{v}'"))?;
            }
            "--landscape" => o.cfg.landscape = true,
            "--margin" => {
                let v: f64 = val(&mut i)?.parse().map_err(|_| "bad --margin")?;
                if !v.is_finite() || v < 0.0 {
                    return Err("--margin must be a non-negative finite number".into());
                }
                o.cfg.margin_mm = v;
            }
            "--cell" => {
                let v: u32 = val(&mut i)?.parse().map_err(|_| "bad --cell")?;
                if v == 0 {
                    return Err("--cell must be positive".into());
                }
                o.cfg.cell_um = v;
            }
            "--dpi" => {
                let v: u32 = val(&mut i)?.parse().map_err(|_| "bad --dpi")?;
                if v == 0 {
                    return Err("--dpi must be positive".into());
                }
                o.cfg.render_dpi = v;
            }
            "--ecc" => {
                let v = val(&mut i)?;
                o.cfg.ecc = Ecc::parse(&v).ok_or(format!("bad --ecc '{v}', use L M Q or H"))?;
            }
            "--parity" => {
                let v: f64 = val(&mut i)?.parse().map_err(|_| "bad --parity")?;
                if !v.is_finite() || v < 0.0 {
                    return Err("--parity must be a non-negative finite number".into());
                }
                o.cfg.parity_ratio = v;
            }
            "--compression" => {
                let v = val(&mut i)?;
                o.cfg.compression = CompressionMode::parse(&v).ok_or(format!(
                    "bad --compression '{v}', use auto, deflate, lzma or none"
                ))?;
            }
            "--ink" => {
                let v = val(&mut i)?;
                o.cfg.ink_planes =
                    InkPlanes::parse(&v).ok_or(format!("bad --ink '{v}', use k, cm or cmy"))?;
            }
            "--format-version" => {
                let v = val(&mut i)?;
                o.cfg.format_version = FormatVersion::parse(&v)
                    .ok_or(format!("bad --format-version '{v}', use 1 or 2"))?;
            }
            "--format" => {
                let v = val(&mut i)?.to_ascii_lowercase();
                if !matches!(v.as_str(), "png" | "pdf" | "both") {
                    return Err(format!("bad --format '{v}', use png, pdf or both"));
                }
                o.format = v;
            }
            "--index" => {
                let v = val(&mut i)?;
                o.index_mode = IndexMode::parse(&v)
                    .ok_or(format!("bad --index '{v}', use auto, always or never"))?;
            }
            "--title" => {
                o.index_opts.title = Some(val(&mut i)?);
            }
            "--job-id" => {
                o.index_opts.job_id = Some(val(&mut i)?);
            }
            "--batch-size" => {
                let v: usize = val(&mut i)?.parse().map_err(|_| "bad --batch-size")?;
                if v == 0 {
                    return Err("--batch-size must be positive".into());
                }
                o.index_opts.batch_size = v;
            }
            "--redact-index" => o.index_opts.redact_filenames = true,
            "--passphrase-env" => o.passphrase_env = Some(val(&mut i)?),
            "--out" => o.out = Some(PathBuf::from(val(&mut i)?)),
            "--degrade" => o.degrade = val(&mut i)?,
            "--json" => o.json = true,
            "--verbose" => o.verbose = true,
            "--no-bootstrap" => o.bootstrap = false,
            s if s.starts_with('-') => return Err(format!("unknown option '{s}'")),
            s => o.inputs.push(PathBuf::from(s)),
        }
        i += 1;
    }
    if o.inputs.is_empty() {
        return Err("no input files".into());
    }
    Ok(o)
}

fn read_passphrase(env_var: Option<&str>) -> Result<Option<String>, String> {
    let Some(var) = env_var else {
        return Ok(None);
    };
    let val = std::env::var(var)
        .map_err(|_| format!("passphrase environment variable '{var}' is not set"))?;
    if val.is_empty() {
        return Err(format!("passphrase environment variable '{var}' is empty"));
    }
    Ok(Some(val))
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

fn read_files(paths: &[PathBuf]) -> Result<Vec<FileEntry>, String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for p in paths {
        if p.is_dir() {
            let prefix = p
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            let mut found = Vec::new();
            walk_dir_sorted(p, p, &mut found)?;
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
            let raw = p
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "unnamed".into());
            let name = doc::sanitize_rel_path(&raw)
                .ok_or_else(|| format!("refusing unsafe filename '{raw}'"))?;
            if !seen.insert(name.clone()) {
                return Err(format!("duplicate input filename '{name}'"));
            }
            let data = std::fs::read(p).map_err(|e| format!("{}: {e}", p.display()))?;
            out.push(FileEntry { name, data });
        }
    }
    if out.is_empty() {
        return Err("no input files found".into());
    }
    Ok(out)
}

fn collect_png_inputs(paths: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    let mut out = Vec::new();
    for p in paths {
        if p.is_dir() {
            let mut entries: Vec<PathBuf> = std::fs::read_dir(p)
                .map_err(|e| format!("{}: {e}", p.display()))?
                .filter_map(|r| r.ok().map(|e| e.path()))
                .filter(|x| {
                    x.is_file()
                        && x.extension()
                            .and_then(|e| e.to_str())
                            .is_some_and(|e| e.eq_ignore_ascii_case("png"))
                })
                .collect();
            entries.sort();
            out.extend(entries);
        } else {
            out.push(p.clone());
        }
    }
    if out.is_empty() {
        return Err("no PNG scan files found".into());
    }
    Ok(out)
}

fn run(args: &[String]) -> Result<(), String> {
    let o = parse(args)?;
    match args[0].as_str() {
        "estimate" => cmd_estimate(&o),
        "encode" => cmd_encode(&o),
        "decode" => cmd_decode(&o),
        "inspect" => cmd_inspect(&o),
        "simulate" => cmd_simulate(&o),
        other => Err(format!("unknown command '{other}'; try --help")),
    }
}

fn compression_name(code: u8) -> &'static str {
    match code {
        deckle_core::descriptor::COMPRESSION_NONE => "none",
        deckle_core::descriptor::COMPRESSION_DEFLATE => "deflate",
        deckle_core::descriptor::COMPRESSION_LZMA => "lzma",
        _ => "unknown",
    }
}

fn est_json(e: &Estimate) -> String {
    let p = &e.plan;
    format!(
        "{{\"input_bytes\":{},\"compressed_bytes\":{},\"compression\":\"{}\",\
\"usable_bytes_per_sheet\":{},\"cells_per_sheet\":{},\"structural_overhead\":{:.5},\
\"blocks_per_sheet\":{},\"payload_per_block\":{},\"data_blocks\":{},\"parity_blocks\":{},\
\"fec_groups\":{},\"group_data\":{},\"group_parity\":{},\"data_sheets\":{},\
\"parity_sheets\":{},\"total_sheets\":{},\"sheet_loss_tolerance\":{},\
\"grid\":\"{}x{}\",\"cell_um\":{},\"ecc\":\"{}\",\
\"provenance\":\"blind\",\"warnings\":[{}]}}",
        e.input_bytes,
        e.compressed_bytes,
        compression_name(e.compression),
        e.usable_bytes_per_sheet,
        e.cells_per_sheet,
        e.structural_overhead,
        p.blocks_per_page,
        p.payload_per_block,
        p.data_blocks,
        p.parity_blocks,
        p.groups,
        p.group_data,
        p.group_parity,
        e.data_sheets(),
        e.parity_sheets(),
        p.pages,
        p.sheet_loss_tolerance(),
        p.geo.cols,
        p.geo.rows,
        (p.geo.cell_mm * 1000.0).round() as u32,
        p.geo.ecc,
        e.warnings
            .iter()
            .map(|w| format!("\"{}\"", json_escape(w)))
            .collect::<Vec<_>>()
            .join(",")
    )
}

fn print_estimate(e: &Estimate, json: bool) {
    if json {
        println!("{}", est_json(e));
        return;
    }
    let p = &e.plan;
    let ratio = if e.input_bytes > 0 {
        e.compressed_bytes as f64 / e.input_bytes as f64
    } else {
        1.0
    };
    let comp_label = if e.compression == deckle_core::descriptor::COMPRESSION_NONE {
        "stored"
    } else {
        compression_name(e.compression)
    };
    println!("Input              {} bytes", e.input_bytes);
    println!(
        "Compressed         {} bytes  ({:.1}% of input, {})",
        e.compressed_bytes,
        ratio * 100.0,
        comp_label
    );
    println!(
        "Grid               {} x {} cells at {:.0} um  ({:.2}% structure)",
        p.geo.cols,
        p.geo.rows,
        p.geo.cell_mm * 1000.0,
        e.structural_overhead * 100.0
    );
    println!(
        "Per sheet          {} bytes  ({} blocks of {} at ECC {})",
        e.usable_bytes_per_sheet, p.blocks_per_page, p.payload_per_block, p.geo.ecc
    );
    println!(
        "Blocks             {} data + {} parity in {} group(s) of {}+{}",
        p.data_blocks, p.parity_blocks, p.groups, p.group_data, p.group_parity
    );
    println!(
        "Sheets             {} data + {} parity = {} total",
        e.data_sheets(),
        e.parity_sheets(),
        p.pages
    );
    if p.parity_blocks > 0 && p.pages > 1 {
        let tol = p.sheet_loss_tolerance();
        println!(
            "Loss tolerance     any {} of {} sheets may be destroyed or missing",
            tol, p.pages
        );
    }
    println!("Ink                {}", e.plan.geo.ink.label());
    println!("Density provenance UNVERIFIED (chosen blind)");
    for w in &e.warnings {
        println!("Warning            {w}");
    }
}

fn cmd_estimate(o: &Opts) -> Result<(), String> {
    let files = read_files(&o.inputs)?;
    let e = doc::estimate(&o.cfg, &files).map_err(|e| e.to_string())?;
    print_estimate(&e, o.json);
    Ok(())
}

fn cmd_encode(o: &Opts) -> Result<(), String> {
    let out = o.out.clone().ok_or("encode needs --out DIR")?;
    std::fs::create_dir_all(&out).map_err(|e| format!("{}: {e}", out.display()))?;
    let files = read_files(&o.inputs)?;
    let input_bytes: usize = files.iter().map(|f| f.data.len()).sum();
    let passphrase = read_passphrase(o.passphrase_env.as_deref())?;
    let session =
        EncodeSession::new(&o.cfg, &files, passphrase.as_deref()).map_err(|e| e.to_string())?;
    let geo = &session.plan.geo;
    let n_pages = session.page_count();
    let title = o.index_opts.title.as_deref();

    let want_png = o.format != "pdf";
    let want_pdf = o.format != "png";
    let mut pdf_writer = if want_pdf {
        let pdf_path = out.join("archive.pdf");
        Some(
            PdfWriter::create(&pdf_path, geo.page_w_mm, geo.page_h_mm)
                .map_err(|e| format!("{}: {e}", pdf_path.display()))?,
        )
    } else {
        None
    };

    let boot = if o.bootstrap {
        let first_desc = session.descriptor(0);
        bootstrap::render_sheets(
            geo,
            &first_desc,
            n_pages,
            &session.plain_sha256,
            env!("CARGO_PKG_VERSION"),
        )
    } else {
        Vec::new()
    };
    let boot_len = boot.len();

    // Emit Index Sheet(s) + index.json + index.txt first so they sit at the
    // front of archive.pdf and the printed stack.
    let emit_index = o.index_mode.should_emit(n_pages, files.len());
    let mut index_len = 0usize;
    if emit_index {
        let mut idx = session.build_index(&files, boot_len, &o.index_opts);
        let rendered = index::render(geo, &idx, env!("CARGO_PKG_VERSION"));
        idx.index_sheets = rendered.sheets.len();
        index_len = rendered.sheets.len();

        let json_path = out.join("index.json");
        let json_str = idx.to_json()?;
        std::fs::write(&json_path, json_str)
            .map_err(|e| format!("{}: {e}", json_path.display()))?;
        let txt_path = out.join("index.txt");
        std::fs::write(&txt_path, idx.to_text_summary())
            .map_err(|e| format!("{}: {e}", txt_path.display()))?;

        for (i, sheet) in rendered.sheets.into_iter().enumerate() {
            if want_png {
                let path = out.join(format!("index-{:03}.png", i + 1));
                sheet
                    .write_png(&path)
                    .map_err(|e| format!("{}: {e}", path.display()))?;
            }
            if let Some(w) = pdf_writer.as_mut() {
                w.push_page(&pdf::Page::Mono(sheet))
                    .map_err(|e| format!("write archive.pdf index page: {e}"))?;
            }
        }
    }

    // Stream data sheets one at a time (O(1) RAM per page).
    for pi in 0..n_pages {
        let page = session.encode_page(pi);
        let (scan, black) = page.render_masked_titled(geo, title);
        if want_png {
            let path = out.join(format!("page-{:03}.png", pi + 1));
            match &scan.rgb {
                Some(c) => c.write_png(&path),
                None => scan.structure.write_png(&path),
            }
            .map_err(|e| format!("{}: {e}", path.display()))?;
        }
        if let Some(w) = pdf_writer.as_mut() {
            let pdf_page = match (&scan.rgb, &black) {
                (Some(rgb), Some(k)) => pdf::Page::indexed_cmyk(rgb, k),
                _ => pdf::Page::Mono(scan.structure),
            };
            w.push_page(&pdf_page)
                .map_err(|e| format!("write archive.pdf page {}: {e}", pi + 1))?;
        }
    }

    if want_png {
        for (i, img) in boot.iter().enumerate() {
            let path = out.join(format!("bootstrap-{:03}.png", i + 1));
            img.write_png(&path)
                .map_err(|e| format!("{}: {e}", path.display()))?;
        }
    }
    if let Some(mut w) = pdf_writer {
        // Bootstrap sheets go last so they land on top when turned face up.
        for img in boot {
            w.push_page(&pdf::Page::Mono(img))
                .map_err(|e| format!("write archive.pdf bootstrap page: {e}"))?;
        }
        w.finish().map_err(|e| format!("finish archive.pdf: {e}"))?;
    }

    let e = session.estimate(input_bytes);
    let encrypted = session.encryption != deckle_core::descriptor::ENCRYPTION_NONE;
    if o.json {
        let out_str = out.to_string_lossy();
        println!(
            "{{\"pages\":{},\"index_pages\":{},\"bootstrap_pages\":{},\"encrypted\":{},\
\"doc_uuid\":\"{}\",\"plain_sha256\":\"{}\",\"out\":\"{}\",\"estimate\":{}}}",
            n_pages,
            index_len,
            boot_len,
            encrypted,
            hex(&session.doc_uuid),
            hex(&session.plain_sha256),
            json_escape(&out_str),
            est_json(&e)
        );
    } else {
        print_estimate(&e, false);
        println!();
        println!("Document           {}", hex(&session.doc_uuid[..8]));
        println!("Plaintext SHA-256  {}", hex(&session.plain_sha256));
        if encrypted {
            println!("Encryption         age-scrypt (passphrase required to decode)");
        }
        println!(
            "Wrote              {} index + {} data + {} bootstrap sheet(s) to {}",
            index_len,
            n_pages,
            boot_len,
            out.display()
        );
        if boot_len == 0 {
            println!();
            println!("WARNING: no bootstrap page. Without it these sheets can only be read");
            println!("         by deckle itself. Drop --no-bootstrap for a real archive.");
        }
    }
    Ok(())
}

fn cmd_decode(o: &Opts) -> Result<(), String> {
    let out = o.out.clone().ok_or("decode needs --out DIR")?;
    let passphrase = read_passphrase(o.passphrase_env.as_deref())?;
    let pngs = collect_png_inputs(&o.inputs)?;

    let mut session = RecoverySession::new();
    let mut failed = Vec::new();
    let mut index_sheets_seen = 0usize;

    for p in &pngs {
        match Scan::read_png(p) {
            Err(e) => failed.push(format!("{}: {e}", p.display())),
            Ok(scan) => match session.add_scan(&scan) {
                Ok(PageScanOutcome::DataPage { .. }) => {}
                Ok(PageScanOutcome::IndexLoaded { .. }) => {
                    index_sheets_seen += 1;
                }
                Err(e) => failed.push(format!("{}: {e}", p.display())),
            },
        }
    }

    let status = session.status();
    if status.total_scans == 0 {
        return Err(format!("no pages decoded.\n  {}", failed.join("\n  ")));
    }

    let mut rec = session.finish(passphrase.as_deref()).map_err(|e| {
        if failed.is_empty() {
            e
        } else {
            format!(
                "{e}\nPages that would not decode:\n  {}",
                failed.join("\n  ")
            )
        }
    })?;
    rec.pages_failed = failed;

    if rec.hash_ok {
        std::fs::create_dir_all(&out).map_err(|e| format!("{}: {e}", out.display()))?;
        for f in &rec.files {
            let clean = doc::sanitize_rel_path(&f.name)
                .ok_or_else(|| format!("refusing to write suspicious name '{}'", f.name))?;
            let path = out.join(&clean);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("{}: {e}", parent.display()))?;
            }
            std::fs::write(&path, &f.data).map_err(|e| format!("{}: {e}", path.display()))?;
        }
    }

    if o.json {
        println!(
            "{{\"pages_read\":{},\"index_sheets_read\":{},\"pages_failed\":{},\"blocks_recovered\":{},\
\"blocks_from_parity\":{},\"worst_margin\":{:.4},\"mean_margin\":{:.4},\"band\":\"{}\",\
\"hash_ok\":{},\"files\":[{}]}}",
            rec.pages_read,
            index_sheets_seen,
            rec.pages_failed.len(),
            rec.blocks_recovered,
            rec.blocks_from_parity,
            rec.worst_margin,
            rec.mean_margin,
            rec.margin_band(),
            rec.hash_ok,
            rec.files
                .iter()
                .map(|f| format!(
                    "{{\"name\":\"{}\",\"bytes\":{}}}",
                    json_escape(&f.name),
                    f.data.len()
                ))
                .collect::<Vec<_>>()
                .join(",")
        );
    } else {
        println!("Pages read         {}", rec.pages_read);
        if index_sheets_seen > 0 {
            println!("Index sheets read  {}", index_sheets_seen);
        }
        if !rec.pages_failed.is_empty() {
            println!("Pages failed       {}", rec.pages_failed.len());
            for f in &rec.pages_failed {
                println!("                   {f}");
            }
        }
        println!("Blocks recovered   {}", rec.blocks_recovered);
        if rec.blocks_from_parity > 0 {
            println!("Rebuilt by parity  {}", rec.blocks_from_parity);
        }
        println!(
            "Correction margin  worst {:.0}%, mean {:.0}% of capacity - {}",
            rec.worst_margin * 100.0,
            rec.mean_margin * 100.0,
            rec.margin_band()
        );
        println!(
            "Plaintext hash     {}",
            if rec.hash_ok { "verified" } else { "MISMATCH" }
        );
        if rec.hash_ok {
            for f in &rec.files {
                println!("Wrote              {} ({} bytes)", f.name, f.data.len());
            }
        }
    }
    if !rec.hash_ok {
        return Err("recovered data did not match the document hash".into());
    }
    Ok(())
}

fn cmd_inspect(o: &Opts) -> Result<(), String> {
    let scan = Scan::read_png(&o.inputs[0]).map_err(|e| e.to_string())?;
    let img = &scan.structure;
    if o.verbose {
        let p = raster::probe(img);
        println!("Image              {} x {} px", img.w, img.h);
        println!("Global threshold   {}", p.otsu);
        println!("Finder candidates  {}", p.finders.len());
        for (pt, u) in &p.finders {
            println!(
                "                   ({:8.1}, {:8.1})  unit {:.2} px",
                pt.x, pt.y, u
            );
        }
        match p.corners {
            None => println!("Corners            not resolved"),
            Some((tl, tr, bl, br)) => {
                println!(
                    "Corners            TL ({:.1},{:.1})  TR ({:.1},{:.1})",
                    tl.x, tl.y, tr.x, tr.y
                );
                println!(
                    "                   BL ({:.1},{:.1})  BR ({:.1},{:.1})",
                    bl.x, bl.y, br.x, br.y
                );
                println!("Fiducial aspect    {:.5}", p.aspect);
            }
        }
        for i in 0..p.desc_predicted.len() {
            println!(
                "Strip marker {i}     predicted ({:8.1},{:8.1})  found ({:8.1},{:8.1})",
                p.desc_predicted[i].x,
                p.desc_predicted[i].y,
                p.desc_refined[i].x,
                p.desc_refined[i].y
            );
        }
        println!(
            "Descriptor         {}",
            if p.desc_ok { "read" } else { "UNREADABLE" }
        );
        println!();
    }

    match raster::decode_scan(&scan) {
        Ok(d) => {
            let de = &d.descriptor;
            if o.json {
                println!(
                    "{{\"kind\":\"data\",\"doc_uuid\":\"{}\",\"page\":{},\"of\":{},\"cell_um\":{},\"grid\":\"{}x{}\",\
\"ecc_k\":{},\"blocks\":{},\"erased\":{},\"mirrored\":{},\"worst_margin\":{:.4},\
\"geometry_residual\":{:.4}}}",
                    hex(&de.doc_uuid),
                    de.page_index + 1,
                    de.page_count,
                    de.cell_um,
                    de.grid_cols,
                    de.grid_rows,
                    de.rs_k,
                    d.blocks.len(),
                    d.erased,
                    d.mirrored,
                    d.worst_margin,
                    d.geometry_residual
                );
            } else {
                println!("Document           {}", hex(&de.doc_uuid[..8]));
                println!(
                    "Page               {} of {}",
                    de.page_index + 1,
                    de.page_count
                );
                println!(
                    "Grid               {} x {} at {} um",
                    de.grid_cols, de.grid_rows, de.cell_um
                );
                println!(
                    "Coding             RS(255,{}), {} byte blocks",
                    de.rs_k, de.block_payload
                );
                println!(
                    "Blocks on page     {} read, {} unreadable",
                    d.blocks.len(),
                    d.erased
                );
                println!(
                    "Worst margin       {:.0}% of capacity",
                    d.worst_margin * 100.0
                );
                println!(
                    "Page warp          {:.2} cells mean, from {} of {} sync marks",
                    d.geometry_residual, d.sync_tracked.0, d.sync_tracked.1
                );
                if d.geometry_residual > 1.0 {
                    println!(
                        "                   (large - a photograph of a page that is not flat,"
                    );
                    println!(
                        "                    or lens distortion. A flatbed scan reads near zero.)"
                    );
                }
                if let Some(reg) = d.plane_registration {
                    let m = d.plane_margin.unwrap_or([0.0; 3]);
                    let dead = d.dead_planes.unwrap_or([false; 3]);
                    let names = de
                        .ink()
                        .map(|i| i.plane_names())
                        .unwrap_or(&["cyan", "magenta", "yellow"]);
                    println!("Ink planes         {}", names.join(", "));
                    for (i, name) in names.iter().enumerate() {
                        println!(
                            "  {name:<16} registration {:.2} cells, margin {:.0}% of capacity{}",
                            reg[i],
                            m[i] * 100.0,
                            if dead[i] { "  - FADED BEYOND USE" } else { "" }
                        );
                    }
                }
                if d.mirrored {
                    println!("Orientation        page was mirrored; decoded flipped");
                }
            }
            Ok(())
        }
        Err(data_err) => {
            if let Ok(idx) = index::decode_index_images(&[&scan.structure]) {
                if o.json {
                    println!("{}", idx.to_json()?);
                } else {
                    print!("{}", idx.to_text_summary());
                }
                return Ok(());
            }
            Err(data_err.to_string())
        }
    }
}

fn cmd_simulate(o: &Opts) -> Result<(), String> {
    let files = read_files(&o.inputs)?;
    let passphrase = read_passphrase(o.passphrase_env.as_deref())?;
    let enc = doc::encode_with_options(&o.cfg, &files, passphrase.as_deref())
        .map_err(|e| e.to_string())?;
    let geo = &enc.plan.geo;
    let deg = Degradation::parse(&o.degrade)?;
    let cell_px = geo.cell_dots as f64;

    let mut decoded = Vec::new();
    let mut failed = Vec::new();
    for (i, p) in enc.pages.iter().enumerate() {
        let (clean, black) = p.render_masked_titled(geo, o.index_opts.title.as_deref());
        let dirty = apply_scan_masked(&clean, black.as_ref(), &deg, cell_px);
        match raster::decode_scan(&dirty) {
            Ok(d) => decoded.push(d),
            Err(e) => failed.push(format!("page {}: {e}", i + 1)),
        }
    }
    let n_pages = enc.pages.len();
    let result = if decoded.is_empty() {
        Err("no pages decoded".to_string())
    } else {
        doc::reassemble_with_passphrase(decoded, passphrase.as_deref())
    };

    match result {
        Ok(rec) => {
            let ok = rec.hash_ok
                && rec.files.len() == files.len()
                && rec.files.iter().zip(&files).all(|(a, b)| a.data == b.data);
            if o.json {
                println!(
                    "{{\"ok\":{},\"pages\":{},\"pages_failed\":{},\"blocks_from_parity\":{},\
\"worst_margin\":{:.4},\"mean_margin\":{:.4},\"band\":\"{}\"}}",
                    ok,
                    n_pages,
                    failed.len(),
                    rec.blocks_from_parity,
                    rec.worst_margin,
                    rec.mean_margin,
                    rec.margin_band()
                );
            } else {
                println!(
                    "Pages              {} rendered, {} failed to decode",
                    n_pages,
                    failed.len()
                );
                for f in &failed {
                    println!("                   {f}");
                }
                if rec.blocks_from_parity > 0 {
                    println!("Rebuilt by parity  {} blocks", rec.blocks_from_parity);
                }
                println!(
                    "Correction margin  worst {:.0}%, mean {:.0}% - {}",
                    rec.worst_margin * 100.0,
                    rec.mean_margin * 100.0,
                    rec.margin_band()
                );
                println!(
                    "Round trip         {}",
                    if ok { "EXACT" } else { "MISMATCH" }
                );
            }
            if !ok {
                return Err("round trip did not reproduce the input".into());
            }
            Ok(())
        }
        Err(e) => {
            if o.json {
                println!(
                    "{{\"ok\":false,\"pages\":{},\"pages_failed\":{},\"error\":\"{}\"}}",
                    n_pages,
                    failed.len(),
                    json_escape(&e)
                );
            }
            for f in &failed {
                eprintln!("  {f}");
            }
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| (*a).to_string()).collect()
    }

    #[test]
    fn json_escape_handles_special_chars() {
        assert_eq!(json_escape(r#"a"b\c"#), r#"a\"b\\c"#);
        assert_eq!(json_escape("line1\nline2\t\x00"), "line1\\nline2\\t\\u0000");
    }

    #[test]
    fn parse_validates_format_ink_and_numeric_bounds() {
        assert!(parse(&s(&["encode", "a.bin", "--format", "jpg"])).is_err());
        assert!(parse(&s(&["encode", "a.bin", "--format", "PDF"])).is_ok());
        assert!(parse(&s(&["encode", "a.bin", "--margin", "-1"])).is_err());
        assert!(parse(&s(&["encode", "a.bin", "--margin", "NaN"])).is_err());
        assert!(parse(&s(&["encode", "a.bin", "--parity", "-0.1"])).is_err());
        assert!(parse(&s(&["encode", "a.bin", "--parity", "NaN"])).is_err());
        assert!(parse(&s(&["encode", "a.bin", "--dpi", "0"])).is_err());
        assert!(parse(&s(&["encode", "a.bin", "--cell", "0"])).is_err());
        let ink_err = parse(&s(&["encode", "a.bin", "--ink", "rgb"]))
            .err()
            .unwrap();
        assert!(ink_err.contains("cm"), "expected cm in error: {ink_err}");
        assert_eq!(
            parse(&s(&["encode", "a.bin", "--compression", "lzma"]))
                .unwrap()
                .cfg
                .compression,
            CompressionMode::Lzma
        );
        assert_eq!(
            parse(&s(&["encode", "a.bin", "--compression", "deflate"]))
                .unwrap()
                .cfg
                .compression,
            CompressionMode::Deflate
        );
        assert_eq!(
            parse(&s(&["encode", "a.bin", "--compression", "none"]))
                .unwrap()
                .cfg
                .compression,
            CompressionMode::None
        );
        assert!(parse(&s(&["encode", "a.bin", "--compression", "zstd"])).is_err());
        assert_eq!(
            parse(&s(&["encode", "a.bin", "--format-version", "1"]))
                .unwrap()
                .cfg
                .format_version,
            FormatVersion::V1
        );
        assert_eq!(
            parse(&s(&["encode", "a.bin", "--format-version", "2"]))
                .unwrap()
                .cfg
                .format_version,
            FormatVersion::V2
        );
        assert!(parse(&s(&["encode", "a.bin", "--format-version", "3"])).is_err());

        let idx_opts = parse(&s(&[
            "encode",
            "a.bin",
            "--index",
            "always",
            "--title",
            "Vault 2026",
            "--job-id",
            "job-42",
            "--batch-size",
            "20",
            "--redact-index",
            "--passphrase-env",
            "DECKLE_PASS",
        ]))
        .unwrap();
        assert_eq!(idx_opts.index_mode, IndexMode::Always);
        assert_eq!(idx_opts.index_opts.title.as_deref(), Some("Vault 2026"));
        assert_eq!(idx_opts.index_opts.job_id.as_deref(), Some("job-42"));
        assert_eq!(idx_opts.index_opts.batch_size, 20);
        assert!(idx_opts.index_opts.redact_filenames);
        assert_eq!(idx_opts.passphrase_env.as_deref(), Some("DECKLE_PASS"));
        assert!(parse(&s(&["encode", "a.bin", "--index", "maybe"])).is_err());
        assert!(parse(&s(&["encode", "a.bin", "--batch-size", "0"])).is_err());
    }
}
