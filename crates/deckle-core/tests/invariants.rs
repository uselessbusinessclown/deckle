//! The invariant tests of PLAN.md section 15.2.
//!
//! These are the tests that catch the failures that would be worst: an estimator
//! that drifts from the encoder, a silent mis-correction, a page from another
//! document being folded into a recovery.

use deckle_core::degrade::{apply, Degradation};
use deckle_core::doc::{self, FileEntry};
use deckle_core::layout::{Config, Ecc, InkPlanes, Paper};
use deckle_core::raster;
use deckle_core::rng::Rng;

/// A6 at 600 dpi keeps pages small enough for CI while staying at a real density.
fn cfg(cell_um: u32, ecc: Ecc, parity: f64) -> Config {
    Config {
        paper: Paper::parse("105x148").unwrap(),
        cell_um,
        ecc,
        parity_ratio: parity,
        ..Config::default()
    }
}

fn payload(n: usize, seed: u64) -> Vec<FileEntry> {
    let mut r = Rng::new(seed);
    vec![FileEntry {
        name: "payload.bin".into(),
        // Incompressible, so the sheet count is not accidentally trivial.
        data: (0..n).map(|_| r.next_u32() as u8).collect(),
    }]
}

fn round_trip(cfg: &Config, files: &[FileEntry], deg: &Degradation, drop: &[usize]) -> String {
    let enc = doc::encode(cfg, files).expect("encode");
    let geo = &enc.plan.geo;
    let mut decoded = Vec::new();
    let mut failed = Vec::new();
    for (i, p) in enc.pages.iter().enumerate() {
        if drop.contains(&i) {
            continue;
        }
        let img = apply(&p.render(geo).structure, deg, geo.cell_dots as f64);
        match raster::decode_page(&img) {
            Ok(d) => decoded.push(d),
            Err(e) => failed.push(format!("page {}: {e}", i + 1)),
        }
    }
    if decoded.is_empty() {
        return format!("no pages decoded ({})", failed.join("; "));
    }
    match doc::reassemble(decoded) {
        Err(e) => format!("{e} [{}]", failed.join("; ")),
        Ok(rec) => {
            if !rec.hash_ok {
                return "hash mismatch".into();
            }
            if rec.files.len() != files.len() {
                return format!(
                    "recovered {} files, expected {}",
                    rec.files.len(),
                    files.len()
                );
            }
            for (a, b) in rec.files.iter().zip(files) {
                if a.data != b.data || a.name != b.name {
                    return format!("file '{}' differs", b.name);
                }
            }
            String::new()
        }
    }
}

#[test]
fn estimator_equals_encoder() {
    // PLAN.md fixed decision 6: the estimator IS the layout engine. If these
    // ever disagree, users print the wrong number of sheets.
    for &cell in &[254u32, 212, 169] {
        for &ecc in &[Ecc::L, Ecc::M, Ecc::Q, Ecc::H] {
            for &parity in &[0.0f64, 0.2, 0.5] {
                for &bytes in &[1usize, 5_000, 40_000] {
                    let c = cfg(cell, ecc, parity);
                    let files = payload(bytes, bytes as u64 + cell as u64);
                    let est = doc::estimate(&c, &files).expect("estimate");
                    let enc = doc::encode(&c, &files).expect("encode");
                    assert_eq!(
                        est.plan.pages,
                        enc.pages.len(),
                        "cell={cell} ecc={ecc} parity={parity} bytes={bytes}"
                    );
                    assert_eq!(est.plan.total_blocks, enc.plan.total_blocks);
                }
            }
        }
    }
}

#[test]
fn clean_round_trip_is_exact() {
    let c = cfg(254, Ecc::Q, 0.2);
    let files = payload(25_000, 1);
    assert_eq!(round_trip(&c, &files, &Degradation::default(), &[]), "");
}

#[test]
fn round_trip_without_parity() {
    let c = cfg(254, Ecc::Q, 0.0);
    let files = payload(8_000, 2);
    assert_eq!(round_trip(&c, &files, &Degradation::default(), &[]), "");
}

#[test]
fn multiple_files_round_trip() {
    let c = cfg(254, Ecc::M, 0.2);
    let mut files = payload(6_000, 3);
    files.push(FileEntry {
        name: "notes.txt".into(),
        data: b"deckle multi-file test\n".repeat(40).to_vec(),
    });
    assert_eq!(round_trip(&c, &files, &Degradation::default(), &[]), "");
}

#[test]
fn survives_the_degradation_matrix() {
    let c = cfg(254, Ecc::Q, 0.2);
    let files = payload(12_000, 4);
    // Each entry is a degradation the decoder claims to survive (PLAN.md 15.1).
    // Blur and dot gain are in cell widths, so they mean the same thing at any
    // density; noise is in grey levels.
    let cases = [
        "blur=0.3",
        "noise=25",
        "rotate=2.5",
        "rotate=-1.0",
        "scale=0.012",
        "perspective=0.006",
        "dotgain=0.2",
        "dotgain=-0.2",
        "illum=0.4",
        "blobs=250",
        "folds=3",
        "stain=0.06",
        "quarters=1",
        "quarters=2",
        "quarters=3",
        "mirror",
        "blur=0.25,noise=12,rotate=1.0,illum=0.3,dotgain=0.1,blobs=120",
    ];
    let mut bad = Vec::new();
    for spec in cases {
        let d = Degradation::parse(spec).unwrap();
        let e = round_trip(&c, &files, &d, &[]);
        if !e.is_empty() {
            bad.push(format!("{spec}: {e}"));
        }
    }
    assert!(
        bad.is_empty(),
        "degradations failed:\n  {}",
        bad.join("\n  ")
    );
}

#[test]
fn recovers_a_lost_page_at_sufficient_parity() {
    // With parity at 0.6 the archive survives losing any one sheet outright.
    let c = cfg(254, Ecc::Q, 0.6);
    let files = payload(28_000, 5);
    let pages = doc::estimate(&c, &files).unwrap().plan.pages;
    assert!(pages >= 3, "expected a multi-page archive, got {pages}");
    for lost in 0..pages {
        assert_eq!(
            round_trip(&c, &files, &Degradation::default(), &[lost]),
            "",
            "losing page {lost} of {pages} should still recover"
        );
    }
}

#[test]
fn blocks_are_spread_evenly_so_the_loss_promise_holds() {
    // The estimator prints "any k of N sheets may be destroyed". That requires
    // sheets to carry equal shares (differing by at most 1 block) and unused
    // slack on parity archives to reinforce FEC rather than sitting idle.
    let c = cfg(254, Ecc::Q, 0.6);
    let p1 = doc::plan(&c, 1).unwrap();
    let per_sheet = p1.blocks_per_page * p1.payload_per_block;
    let files = payload(per_sheet * 2 + 400, 30);
    let plan = doc::estimate(&c, &files).unwrap().plan;
    assert!(plan.pages >= 3, "want a barely-spilled last sheet");
    assert!(
        plan.blocks_per_sheet * plan.pages >= plan.total_blocks,
        "every block must land somewhere"
    );
    assert!(
        plan.sheet_loss_tolerance() >= 1,
        "expected >= 1 sheet loss tolerance, got {}",
        plan.sheet_loss_tolerance()
    );

    let enc = doc::encode(&c, &files).unwrap();
    let counts: Vec<usize> = enc
        .pages
        .iter()
        .map(|p| p.descriptor.block_count as usize)
        .collect();
    let min_c = *counts.iter().min().unwrap();
    let max_c = *counts.iter().max().unwrap();
    assert!(
        max_c - min_c <= 1,
        "sheets must differ by at most 1 block, got {counts:?}"
    );
    let share = max_c as f64 / plan.total_blocks as f64;
    let parity_fraction = plan.group_parity as f64 / (plan.group_data + plan.group_parity) as f64;
    assert!(
        share <= parity_fraction,
        "the fullest sheet holds {:.1}% of the blocks but parity covers only {:.1}% \
         - the loss promise would be false. Counts: {counts:?}",
        share * 100.0,
        parity_fraction * 100.0
    );

    for lost in 0..plan.pages {
        assert_eq!(
            round_trip(&c, &files, &Degradation::default(), &[lost]),
            "",
            "losing sheet {lost} of {} must still recover",
            plan.pages
        );
    }

    // Without parity, a spilled archive still spreads evenly and leaves slack on every sheet.
    let c0 = cfg(254, Ecc::Q, 0.0);
    let enc0 = doc::encode(&c0, &files).unwrap();
    let counts0: Vec<usize> = enc0
        .pages
        .iter()
        .map(|p| p.descriptor.block_count as usize)
        .collect();
    assert!(
        counts0.iter().max().unwrap() - counts0.iter().min().unwrap() <= 1,
        "no-parity sheets must also spread evenly: {counts0:?}"
    );
    assert!(
        enc0.plan.blocks_per_page > enc0.plan.blocks_per_sheet,
        "a spilled no-parity archive leaves slack on every sheet"
    );
}

#[test]
fn reports_rather_than_guesses_when_parity_is_exhausted() {
    // Losing a sheet with no parity must fail loudly, never silently truncate.
    let c = cfg(254, Ecc::Q, 0.0);
    let files = payload(28_000, 6);
    let pages = doc::estimate(&c, &files).unwrap().plan.pages;
    assert!(pages >= 3);
    let e = round_trip(&c, &files, &Degradation::default(), &[1]);
    assert!(!e.is_empty(), "must not claim success");
    assert!(
        e.contains("unrecoverable") || e.contains("blocks"),
        "error should say what is missing, got: {e}"
    );
}

#[test]
fn rejects_pages_from_another_document() {
    let c = cfg(254, Ecc::Q, 0.2);
    let a = doc::encode(&c, &payload(6_000, 7)).unwrap();
    let b = doc::encode(&c, &payload(6_000, 8)).unwrap();
    let geo = &a.plan.geo;
    let mut pages = Vec::new();
    for src in [&a.pages[0], &b.pages[0]] {
        let img = src.render(geo).structure;
        pages.push(raster::decode_page(&img).expect("decode"));
    }
    let err = doc::reassemble(pages).expect_err("mixed documents must be refused");
    assert!(err.contains("different document"), "got: {err}");
}

#[test]
fn encoding_is_deterministic() {
    let c = cfg(254, Ecc::Q, 0.3);
    let files = payload(9_000, 9);
    let a = doc::encode(&c, &files).unwrap();
    let b = doc::encode(&c, &files).unwrap();
    assert_eq!(a.doc_uuid, b.doc_uuid);
    assert_eq!(a.pages.len(), b.pages.len());
    for (x, y) in a.pages.iter().zip(&b.pages) {
        assert_eq!(x.cells, y.cells);
        assert_eq!(x.strip, y.strip);
    }
}

#[test]
fn descriptor_carries_everything_the_decoder_needs() {
    // PLAN.md fixed decision 3: decoding must need no user-supplied configuration.
    // The decoder below is given only pixels.
    for &(cell, ecc) in &[(254u32, Ecc::L), (212, Ecc::Q), (169, Ecc::H)] {
        let c = cfg(cell, ecc, 0.2);
        let files = payload(4_000, cell as u64);
        let enc = doc::encode(&c, &files).unwrap();
        let img = enc.pages[0].render(&enc.plan.geo).structure;
        let d = raster::decode_page(&img).expect("decode");
        assert_eq!(d.descriptor.rs_k as usize, ecc.k());
        assert_eq!(d.descriptor.grid_cols as usize, enc.plan.geo.cols);
        assert_eq!(d.descriptor.page_count as usize, enc.plan.pages);
        assert!(!d.blocks.is_empty());
        assert_eq!(d.erased, 0, "clean page should have no erased codewords");
    }
}

#[test]
fn structure_cells_never_carry_payload() {
    use deckle_core::layout::{is_reserved_at, usable_cells_for, PageGeometry};
    let c = cfg(254, Ecc::Q, 0.2);
    let geo = PageGeometry::plan(&c).unwrap();
    let mut counted = 0usize;
    for y in 0..geo.rows {
        for x in 0..geo.cols {
            if !is_reserved_at(geo.cols, geo.rows, geo.fid_cells, x, y) {
                counted += 1;
            }
        }
    }
    assert_eq!(counted, geo.usable_cells);
    assert_eq!(
        counted,
        usable_cells_for(geo.cols, geo.rows, geo.fid_cells),
        "the decoder recomputes this from the descriptor; it must match"
    );
}

#[test]
fn pdf_cross_reference_table_is_correct() {
    // CoreGraphics rejects a PDF whose xref offsets are wrong, and a structural
    // smoke test that only greps for keywords will not notice. Walk the table.
    let dir = std::env::temp_dir().join(format!("deckle-pdf-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("a.pdf");
    let c = cfg(254, Ecc::Q, 0.0);
    let enc = doc::encode(&c, &payload(20_000, 10)).unwrap();
    let geo = &enc.plan.geo;
    let imgs: Vec<_> = enc.pages.iter().map(|p| p.render(geo).structure).collect();
    assert!(imgs.len() >= 2, "want a multi-page PDF");
    let pages: Vec<deckle_core::pdf::Page> = imgs
        .iter()
        .cloned()
        .map(deckle_core::pdf::Page::Mono)
        .collect();
    deckle_core::pdf::write_pages(&path, &pages, geo.page_w_mm, geo.page_h_mm).unwrap();
    let bytes = std::fs::read(&path).unwrap();

    assert!(bytes.starts_with(b"%PDF-1.4"));
    assert!(bytes.ends_with(b"%%EOF\n"));

    let start = bytes.windows(9).rposition(|w| w == b"startxref").unwrap();
    let tail = String::from_utf8_lossy(&bytes[start + 9..]).to_string();
    let xref_at: usize = tail.trim().lines().next().unwrap().trim().parse().unwrap();
    assert!(
        bytes[xref_at..].starts_with(b"xref\n"),
        "startxref must point at the table"
    );

    let table = String::from_utf8_lossy(&bytes[xref_at..]).to_string();
    let mut lines = table.lines();
    lines.next(); // "xref"
    let header = lines.next().unwrap();
    let count: usize = header.split_whitespace().nth(1).unwrap().parse().unwrap();
    assert_eq!(
        count,
        2 + 3 * imgs.len() + 1,
        "one free entry plus every object"
    );

    let free = lines.next().unwrap();
    assert!(free.starts_with("0000000000 65535 f"));
    for id in 1..count {
        let entry = lines
            .next()
            .unwrap_or_else(|| panic!("missing entry for object {id}"));
        let off: usize = entry.split_whitespace().next().unwrap().parse().unwrap();
        let want = format!("{id} 0 obj");
        assert!(
            bytes[off..].starts_with(want.as_bytes()),
            "xref entry {id} points at offset {off}, which is not '{want}'"
        );
    }

    // Every page must reference a real image XObject at exact physical size.
    let text = String::from_utf8_lossy(&bytes);
    assert_eq!(text.matches("/Type/Page/Parent 2 0 R").count(), imgs.len());
    assert_eq!(text.matches("/ImageMask true").count(), imgs.len());
    let w_pt = geo.page_w_mm * 72.0 / 25.4;
    assert!(text.contains(&format!("/MediaBox[0 0 {w_pt:.4}")));

    // Stream lengths must be exact, or a strict parser stops at the first one.
    // Scan the raw bytes: a PDF is not valid UTF-8, so offsets taken from a
    // lossy string land in the wrong place once binary stream data is involved.
    let find = |hay: &[u8], needle: &[u8], from: usize| -> Option<usize> {
        hay[from..]
            .windows(needle.len())
            .position(|w| w == needle)
            .map(|i| i + from)
    };
    let mut at = 0usize;
    let mut checked = 0usize;
    while let Some(i) = find(&bytes, b"/Length ", at) {
        at = i + 8;
        let digits: String = bytes[at..]
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .map(|&b| b as char)
            .collect();
        let Ok(len) = digits.parse::<usize>() else {
            continue;
        };
        let Some(s_at) = find(&bytes, b"stream\n", at) else {
            continue;
        };
        if s_at - at > 400 {
            continue; // a chance byte sequence inside compressed data
        }
        let data = s_at + 7;
        assert!(
            bytes[data + len..].starts_with(b"\nendstream"),
            "/Length {len} does not reach exactly to endstream"
        );
        checked += 1;
        at = data + len;
    }
    assert_eq!(
        checked,
        2 * imgs.len(),
        "every image and content stream checked"
    );

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn black_is_the_default_and_colour_is_opt_in() {
    // PLAN.md 18.8: colour is never the default, at any tier, on any medium.
    // It roughly triples capacity and is deliberately not rated for long-term
    // storage, so it has to be asked for explicitly and by name.
    assert_eq!(Config::default().ink_planes, InkPlanes::K);
    assert_eq!(InkPlanes::parse("k"), Some(InkPlanes::K));
    assert_eq!(InkPlanes::parse("cmy"), Some(InkPlanes::Cmy));
    // CMYK is a common way to ask for it; accept the word, since the mode it
    // names is the closest thing on offer.
    assert_eq!(InkPlanes::parse("cmyk"), Some(InkPlanes::Cmy));
    assert_eq!(InkPlanes::parse("sepia"), None);
    assert_eq!(InkPlanes::K.bits_per_cell(), 1);
    assert_eq!(InkPlanes::Cmy.bits_per_cell(), 3);

    // A default-configured archive is black, and says so on the page.
    let files = payload(2_000, 21);
    let enc = doc::encode(&cfg(254, Ecc::Q, 0.2), &files).unwrap();
    assert_eq!(enc.plan.geo.ink, InkPlanes::K);
    assert_eq!(enc.pages[0].descriptor.ink_planes, 0);
    assert!(
        enc.pages[0].descriptor.cal_period == 0,
        "no colour structure on a black page"
    );
}

#[test]
fn band_row_search_maximizes_page_capacity() {
    use deckle_core::layout::{bands_ink, bands_v2_ink, FormatVersion, PageGeometry, BAND_ROWS};
    for ver in [FormatVersion::V1, FormatVersion::V2] {
        for paper in ["a4", "letter", "105x148"] {
            for ink in [InkPlanes::K, InkPlanes::Cm, InkPlanes::Cmy] {
                let c = Config {
                    paper: Paper::parse(paper).unwrap(),
                    ink_planes: ink,
                    format_version: ver,
                    ..Config::default()
                };
                let geo = PageGeometry::plan(&c).unwrap();
                assert!(
                    (96..=160).contains(&geo.band_rows),
                    "band_rows {} outside 96..=160 on {ver:?} {paper} {ink:?}",
                    geo.band_rows
                );
                let fixed: usize = match ver {
                    FormatVersion::V1 => bands_ink(
                        geo.cols,
                        geo.rows,
                        geo.fid_cells,
                        geo.fid_unit,
                        ink,
                        BAND_ROWS,
                    ),
                    FormatVersion::V2 => bands_v2_ink(
                        geo.cols,
                        geo.rows,
                        geo.fid_cells,
                        geo.fid_unit,
                        ink,
                        BAND_ROWS,
                    ),
                }
                .iter()
                .map(|b| b.codewords)
                .sum();
                assert!(
                    geo.codewords >= fixed,
                    "chosen band_rows={} yielded {} < fixed {} on {ver:?} {paper} {ink:?}",
                    geo.band_rows,
                    geo.codewords,
                    fixed
                );
            }
        }
    }
}

#[test]
fn equalization_recovers_heavy_blur_dotgain_and_shadow() {
    let c = cfg(254, Ecc::Q, 0.2);
    let files = payload(10_000, 42);
    let cases = [
        "blur=0.55",
        "dotgain=0.35",
        "blur=0.35,dotgain=0.20",
        "illum=0.80",
    ];
    let mut bad = Vec::new();
    for spec in cases {
        let d = Degradation::parse(spec).unwrap();
        let e = round_trip(&c, &files, &d, &[]);
        if !e.is_empty() {
            bad.push(format!("{spec}: {e}"));
        }
    }
    assert!(
        bad.is_empty(),
        "heavy degradations failed equalization:\n  {}",
        bad.join("\n  ")
    );
}

#[test]
fn lzma_auto_shrinks_structured_archive_and_round_trips() {
    use deckle_core::descriptor::COMPRESSION_LZMA;
    use deckle_core::layout::CompressionMode;

    let mut text = Vec::new();
    for i in 0..450 {
        text.extend_from_slice(
            format!(
                "record_{i:04}: host=vault-{:02}.internal key=sha256:{:016x} status=active\n",
                i % 11,
                (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
            )
            .as_bytes(),
        );
    }
    let files = vec![FileEntry {
        name: "vault.log".into(),
        data: text,
    }];
    let mut c_auto = cfg(254, Ecc::Q, 0.2);
    c_auto.compression = CompressionMode::Auto;
    let mut c_def = c_auto;
    c_def.compression = CompressionMode::Deflate;

    let est_auto = doc::estimate(&c_auto, &files).unwrap();
    let est_def = doc::estimate(&c_def, &files).unwrap();
    assert_eq!(est_auto.compression, COMPRESSION_LZMA);
    assert!(est_auto.compressed_bytes < est_def.compressed_bytes);
    assert_eq!(
        round_trip(&c_auto, &files, &Degradation::default(), &[]),
        ""
    );
}

#[test]
fn v2_improves_sheet_capacity_and_decodes_v1_compat() {
    use deckle_core::layout::{FormatVersion, PageGeometry};

    for paper in ["a4", "letter", "105x148"] {
        for ink in [InkPlanes::K, InkPlanes::Cm, InkPlanes::Cmy] {
            let base = Config {
                paper: Paper::parse(paper).unwrap(),
                ink_planes: ink,
                ..Config::default()
            };
            let g1 = PageGeometry::plan(&Config {
                format_version: FormatVersion::V1,
                ..base
            })
            .unwrap();
            let g2 = PageGeometry::plan(&Config {
                format_version: FormatVersion::V2,
                ..base
            })
            .unwrap();
            assert!(
                g2.payload_bytes_per_page() > g1.payload_bytes_per_page(),
                "expected v2 ({}) > v1 ({}) on {paper} {ink:?}",
                g2.payload_bytes_per_page(),
                g1.payload_bytes_per_page()
            );
        }
    }

    // Legacy v1 pages must continue to decode automatically without flags.
    let mut c1 = cfg(254, Ecc::Q, 0.2);
    c1.format_version = FormatVersion::V1;
    let files = payload(14_000, 99);
    let enc = doc::encode(&c1, &files).unwrap();
    assert_eq!(enc.pages[0].descriptor.format_version, 0x0100);
    assert_eq!(round_trip(&c1, &files, &Degradation::default(), &[]), "");
    assert_eq!(
        round_trip(
            &c1,
            &files,
            &Degradation::parse("blur=0.3,noise=20,rotate=1.5").unwrap(),
            &[]
        ),
        ""
    );
}

#[test]
fn v2_byte_tiles_survive_heavy_localized_bursts() {
    let c = cfg(254, Ecc::Q, 0.2);
    let files = payload(12_000, 107);
    for spec in ["blobs=600", "folds=6", "stain=0.10"] {
        let d = Degradation::parse(spec).unwrap();
        assert_eq!(
            round_trip(&c, &files, &d, &[]),
            "",
            "v2 2x4 byte-tiles should survive {spec}"
        );
    }
}

#[test]
fn encrypted_archive_round_trips_and_redacts_index() {
    use deckle_core::bitmap::Scan;
    use deckle_core::doc::{EncodeSession, PageScanOutcome, RecoverySession};
    use deckle_core::index::{self, IndexOptions};

    let c = cfg(254, Ecc::Q, 0.2);
    let files = vec![
        FileEntry {
            name: "secrets/master.key".into(),
            data: b"super-secret-key-material-2026\n".repeat(40),
        },
        FileEntry {
            name: "secrets/notes.txt".into(),
            data: b"recovery instructions for vault\n".repeat(30),
        },
    ];
    let pass = "correct-horse-battery-staple-2026";
    let session = EncodeSession::new(&c, &files, Some(pass)).expect("encode encrypted");
    assert_eq!(
        session.encryption,
        deckle_core::descriptor::ENCRYPTION_AGE_SCRYPT
    );

    let idx = session.build_index(
        &files,
        2,
        &IndexOptions {
            title: Some("Vault Test".into()),
            ..IndexOptions::default()
        },
    );
    assert!(idx.redacted, "encrypted archive must redact filenames");
    assert!(
        idx.files.is_empty(),
        "redacted index must omit file entries"
    );
    assert_eq!(idx.file_count, 2);
    assert_eq!(idx.encryption, "age-scrypt");

    let rendered_idx = index::render(&session.plan.geo, &idx, "0.1.0");
    assert!(!rendered_idx.sheets.is_empty());

    let mut rec_session = RecoverySession::new();
    // Feed Index Sheet first and ensure RecoverySession recognizes it cleanly.
    let idx_outcome = rec_session
        .add_scan(&Scan::grey(rendered_idx.sheets[0].clone()))
        .expect("index sheet recognized");
    assert!(matches!(
        idx_outcome,
        PageScanOutcome::IndexLoaded { redacted: true, .. }
    ));

    // Feed all data sheets.
    for pi in 0..session.page_count() {
        let p = session.encode_page(pi);
        let scan = p.render(&session.plan.geo);
        let out = rec_session.add_scan(&scan).expect("data sheet decode");
        assert!(matches!(out, PageScanOutcome::DataPage { .. }));
    }
    assert!(rec_session.can_reconstruct());
    assert!(rec_session.status().encrypted);

    // Missing or wrong passphrase must fail cleanly.
    assert!(rec_session.finish(None).is_err());
    assert!(rec_session.finish(Some("wrong-passphrase")).is_err());

    // Correct passphrase restores exact files and nested relative paths.
    let rec = rec_session.finish(Some(pass)).expect("decrypt and recover");
    assert!(rec.hash_ok);
    assert_eq!(rec.files.len(), 2);
    assert_eq!(rec.files[0].name, "secrets/master.key");
    assert_eq!(rec.files[0].data, files[0].data);
    assert_eq!(rec.files[1].name, "secrets/notes.txt");
    assert_eq!(rec.files[1].data, files[1].data);
}

#[test]
fn recovery_session_tracks_missing_pages_and_dedupes_rescans() {
    use deckle_core::bitmap::Scan;
    use deckle_core::doc::{EncodeSession, RecoverySession};

    let c = cfg(254, Ecc::Q, 0.6);
    let files = payload(28_000, 121);
    let enc = EncodeSession::new(&c, &files, None).expect("encode");
    let n = enc.page_count();
    assert!(n >= 3, "expected multi-page archive, got {n}");

    let mut rec_session = RecoverySession::new();
    // Scan page 0 degraded first, then rescan page 0 clean; best margin must win.
    let p0 = enc.encode_page(0).render(&enc.plan.geo).structure;
    let dirty_p0 = apply(
        &p0,
        &Degradation::parse("blur=0.3,noise=20").unwrap(),
        enc.plan.geo.cell_dots as f64,
    );
    rec_session
        .add_scan(&Scan::grey(dirty_p0))
        .expect("dirty p0");
    let margin_after_dirty = rec_session.status().worst_margin;
    rec_session
        .add_scan(&Scan::grey(p0))
        .expect("clean rescan p0");
    let margin_after_clean = rec_session.status().worst_margin;
    assert!(
        margin_after_clean <= margin_after_dirty,
        "clean rescan should not worsen margin ({margin_after_clean} vs {margin_after_dirty})"
    );
    assert!(!rec_session.can_reconstruct());

    // Add remaining sheets except sheet 1 (testing sheet-loss parity via RecoverySession).
    for pi in 2..n {
        let scan = enc.encode_page(pi).render(&enc.plan.geo);
        rec_session.add_scan(&scan).expect("scan");
    }
    let st = rec_session.status();
    assert_eq!(st.pages_missing, vec![2]);
    assert!(st.can_reconstruct, "parity should allow skipping sheet 2");

    let rec = rec_session
        .finish(None)
        .expect("reconstruct with 1 missing sheet");
    assert!(rec.hash_ok);
    assert_eq!(rec.files[0].data, files[0].data);
}

#[test]
fn streaming_pdf_writer_emits_valid_xref_and_page_count() {
    use deckle_core::doc::EncodeSession;
    use deckle_core::pdf::{Page, PdfWriter};

    let c = cfg(254, Ecc::Q, 0.2);
    let files = payload(10_000, 133);
    let enc = EncodeSession::new(&c, &files, None).expect("encode");
    let geo = &enc.plan.geo;

    let tmp =
        std::env::temp_dir().join(format!("deckle_stream_pdf_test_{}.pdf", std::process::id()));
    let mut writer = PdfWriter::create(&tmp, geo.page_w_mm, geo.page_h_mm).expect("create pdf");
    for pi in 0..enc.page_count() {
        let p = enc.encode_page(pi);
        let (scan, _) = p.render_masked(geo);
        writer.push_page(&Page::Mono(scan.structure)).expect("push");
    }
    let written_pages = writer.finish().expect("finish pdf");
    assert_eq!(written_pages, enc.page_count());

    let bytes = std::fs::read(&tmp).expect("read pdf");
    let _ = std::fs::remove_file(&tmp);
    assert!(bytes.starts_with(b"%PDF-1.4\n"));
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains(&format!("/Count {}", enc.page_count())));
    assert!(text.contains("xref\n"));
    assert!(text.contains("%%EOF\n"));
    // Verify startxref actually points at "xref\n".
    let startxref_pos = text.rfind("startxref\n").expect("startxref");
    let rest = &text[startxref_pos + "startxref\n".len()..];
    let xref_off: usize = rest
        .lines()
        .next()
        .unwrap()
        .trim()
        .parse()
        .expect("numeric startxref");
    assert_eq!(&bytes[xref_off..xref_off + 5], b"xref\n");
}
