//! Persistent mass print queue engine and OS print backends for `deckle`.

pub mod backend;
pub mod cups;
pub mod manager;
pub mod model;
pub mod virtual_printer;
pub mod windows_spool;

pub use backend::{build_preflight_report, default_os_backend, PrintBackend};
pub use manager::QueueManager;
pub use model::*;
pub use virtual_printer::VirtualPrintBackend;

#[cfg(test)]
mod tests {
    use super::*;
    use deckle_core::doc::FileEntry;
    use deckle_core::index::IndexMode;
    use deckle_core::rng::Rng;
    use std::path::PathBuf;

    fn temp_queue_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "deckle_queue_{tag}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn make_files(size: usize, seed: u64) -> Vec<FileEntry> {
        let mut r = Rng::new(seed);
        vec![
            FileEntry {
                name: "vault/keys.bin".into(),
                data: (0..size).map(|_| r.next_u32() as u8).collect(),
            },
            FileEntry {
                name: "vault/readme.txt".into(),
                data: b"Deckle mass print queue verification payload\n".repeat(20),
            },
        ]
    }

    #[test]
    fn mass_queue_chunks_persists_routes_jams_reprints_and_verifies() {
        let dir = temp_queue_dir("full");
        let vprint = VirtualPrintBackend::new_default_fleet();
        vprint.set_polls_to_complete(1);

        let mut cfg = JobConfig {
            paper: "105x148".into(),
            cell_um: 254,
            ecc: "Q".into(),
            parity_ratio: 0.20,
            chunk_size: 2,
            batch_size: 2,
            index_mode: IndexMode::Always,
            include_bootstrap: false,
            emit_sheet_pngs: true,
            printer_name: "Virtual_Mono_Laser_600".into(),
            ..JobConfig::default()
        };

        let files1 = make_files(18_000, 11);
        let files2 = make_files(9_000, 22);

        let (job1_id, job2_id, doc1_uuid) = {
            let mut qm = QueueManager::open(&dir, Box::new(vprint.clone())).expect("open queue");
            // Preflight: mono job on mono laser passes; colour job on mono laser errors.
            let pf_ok = qm.preflight("Virtual_Mono_Laser_600", &cfg).unwrap();
            assert!(pf_ok.ok);
            let mut col_cfg = cfg.clone();
            col_cfg.ink_planes = "cm".into();
            let pf_bad = qm.preflight("Virtual_Mono_Laser_600", &col_cfg).unwrap();
            assert!(!pf_bad.ok, "colour job on mono printer must fail preflight");
            let pf_col_ok = qm.preflight("Virtual_Colour_Pro_600", &col_cfg).unwrap();
            assert!(pf_col_ok.ok);

            let j1 = qm
                .enqueue_job("Archive Alpha", &files1, None, cfg.clone())
                .expect("enqueue j1");
            assert!(j1.index_sheets >= 1);
            assert!(j1.data_sheets >= 2);
            assert!(j1.chunks.len() >= 2, "expected multiple 2-sheet chunks");
            assert!(PathBuf::from(j1.index_json_path.as_deref().unwrap()).exists());

            // Route job 2 to the second printer in the fleet.
            cfg.printer_name = "Virtual_Colour_Pro_600".into();
            let j2 = qm
                .enqueue_job("Archive Beta", &files2, None, cfg.clone())
                .expect("enqueue j2");

            // Group both jobs into a Master Batch with DKLB1 cover PDF + batch.json.
            let batch = qm
                .create_batch(
                    "Q4 Vault Print Run",
                    &[j1.job_id.clone(), j2.job_id.clone()],
                    None,
                )
                .expect("create batch");
            assert_eq!(batch.total_sheets, j1.total_sheets + j2.total_sheets);
            assert!(PathBuf::from(batch.master_cover_pdf.as_deref().unwrap()).exists());
            assert!(PathBuf::from(batch.master_cover_json.as_deref().unwrap()).exists());

            // Simulate crash & reload from disk!
            (j1.job_id, j2.job_id, j1.doc_uuid)
        };

        // Reopen persistent queue from disk.
        let mut qm = QueueManager::open(&dir, Box::new(vprint.clone())).expect("reopen queue");
        assert_eq!(qm.list_jobs().len(), 2);
        assert_eq!(qm.list_batches().len(), 1);

        // Pause job2, run ticks until job1 finishes all chunks, confirm job2 stayed paused.
        qm.pause_job(&job2_id).unwrap();
        for _ in 0..20 {
            if qm.tick().unwrap() == 0 {
                break;
            }
        }
        assert_eq!(qm.get_job(&job1_id).unwrap().status, JobStatus::Completed);
        assert_eq!(qm.get_job(&job2_id).unwrap().status, JobStatus::Paused);

        // Simulate a paper jam on sheet 2 of job1 -> selective single-sheet reprint!
        let reprint = qm
            .report_jam_and_reprint(&job1_id, &[2], &files1, None)
            .expect("reprint sheet 2");
        assert!(reprint.is_reprint);
        assert_eq!(reprint.sheet_seqs, vec![2]);
        assert!(PathBuf::from(&reprint.pdf_path).exists());
        assert_eq!(qm.get_job(&job1_id).unwrap().sheets[1].reprint_count, 1);

        // Resume job2 and drain both the reprint chunk and job2 completely.
        qm.resume_job(&job2_id).unwrap();
        for _ in 0..30 {
            if qm.tick().unwrap() == 0 {
                break;
            }
        }
        assert_eq!(qm.get_job(&job1_id).unwrap().status, JobStatus::Completed);
        assert_eq!(qm.get_job(&job2_id).unwrap().status, JobStatus::Completed);
        assert_eq!(qm.list_batches()[0].status, BatchStatus::Completed);

        // Closed-loop post-print verification via doc_uuid + data sheet number.
        assert!(qm.mark_sheet_verified(&doc1_uuid, 1, 0.12).unwrap());
        assert_eq!(qm.get_job(&job1_id).unwrap().verified_sheets(), 1);

        // Confirm virtual spooler actually received chunk PDFs on both printers.
        let submitted = vprint.submitted_jobs();
        assert!(submitted
            .iter()
            .any(|s| s.printer == "Virtual_Mono_Laser_600"));
        assert!(submitted
            .iter()
            .any(|s| s.printer == "Virtual_Colour_Pro_600"));
        assert!(submitted.iter().any(|s| s.title.contains("REPRINT #1")));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
