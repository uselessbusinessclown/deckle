import React, { useEffect, useMemo, useState } from 'react';
import {
  AlertTriangle,
  BookOpen,
  CheckCircle2,
  FileArchive,
  FolderOpen,
  Layers,
  Lock,
  Pause,
  Play,
  Printer,
  RefreshCw,
  RotateCcw,
  ScanLine,
  Search,
  ShieldCheck,
  XCircle,
} from 'lucide-react';
import { desktopApi, isTauriRuntime, pickPaths } from './api';
import {
  ArchiveIndex,
  DEFAULT_JOB_CONFIG,
  EstimateDto,
  ExportResultDto,
  FinishRecoveryDto,
  JobConfig,
  PreflightReport,
  PrintJob,
  PrinterInfo,
  QueueState,
  RecoveryStatus,
} from './types';

type Tab = 'encode' | 'queue' | 'recover' | 'index';

const PRESETS: { id: string; label: string; desc: string; patch: Partial<JobConfig> }[] = [
  {
    id: 'archival-std',
    label: 'Archival Standard',
    desc: '254 um · Black (K) · ECC-Q · ~65.8 kB/A4',
    patch: { cell_um: 254, ink_planes: 'k', ecc: 'Q', parity_ratio: 0.2, format_version: 2 },
  },
  {
    id: 'archival-dense',
    label: 'Archival Dense',
    desc: '169 um · Black (K) · ECC-Q · ~148.7 kB/A4',
    patch: { cell_um: 169, ink_planes: 'k', ecc: 'Q', parity_ratio: 0.2, format_version: 2 },
  },
  {
    id: 'transport-cm',
    label: 'Transport 2x (CM)',
    desc: '254 um · Cyan+Magenta · ~130.5 kB/A4',
    patch: { cell_um: 254, ink_planes: 'cm', ecc: 'Q', parity_ratio: 0.25, format_version: 2 },
  },
  {
    id: 'transport-cmy',
    label: 'Transport 3x (CMY)',
    desc: '254 um · Cyan+Magenta+Yellow · ~195.8 kB/A4',
    patch: { cell_um: 254, ink_planes: 'cmy', ecc: 'Q', parity_ratio: 0.3, format_version: 2 },
  },
];

function fmtBytes(n: number): string {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KiB`;
  return `${(n / (1024 * 1024)).toFixed(2)} MiB`;
}

function statusBadgeClass(status: string): string {
  switch (status) {
    case 'completed':
    case 'verified':
    case 'ok':
      return 'badge badge-ok';
    case 'printing':
    case 'spooling':
    case 'active':
    case 'paused':
    case 'warning':
      return 'badge badge-warn';
    case 'failed':
    case 'partially_failed':
    case 'jammed':
    case 'cancelled':
    case 'error':
      return 'badge badge-err';
    default:
      return 'badge badge-neutral';
  }
}

export const App: React.FC = () => {
  const [tab, setTab] = useState<Tab>('encode');
  const [banner, setBanner] = useState<{ kind: 'ok' | 'warn' | 'err'; text: string } | null>(null);
  const [busy, setBusy] = useState(false);
  const inTauri = isTauriRuntime();

  // Shared printer & queue state
  const [printers, setPrinters] = useState<PrinterInfo[]>([]);
  const [virtualMode, setVirtualMode] = useState<boolean>(!inTauri);
  const [queueState, setQueueState] = useState<QueueState>({
    schema: 'deckle.queue.v1',
    next_seq: 1,
    batches: [],
    jobs: [],
  });
  const [preflight, setPreflight] = useState<PreflightReport | null>(null);

  // Encode & Stage state
  const [title, setTitle] = useState('Vault Backup 2026');
  const [inputPaths, setInputPaths] = useState<string[]>([]);
  const [cfg, setCfg] = useState<JobConfig>(DEFAULT_JOB_CONFIG);
  const [selectedPreset, setSelectedPreset] = useState('archival-std');
  const [passphrase, setPassphrase] = useState('');
  const [estimate, setEstimate] = useState<EstimateDto | null>(null);
  const [lastExport, setLastExport] = useState<ExportResultDto | null>(null);

  // Mass Print Queue controls
  const [selectedJobIds, setSelectedJobIds] = useState<string[]>([]);
  const [batchTitle, setBatchTitle] = useState('Archival Binder Batch');
  const [reprintJobId, setReprintJobId] = useState<string | null>(null);
  const [reprintSheetsText, setReprintSheetsText] = useState('');
  const [reprintPassphrase, setReprintPassphrase] = useState('');

  // Scan & Recover state
  const [recovery, setRecovery] = useState<RecoveryStatus>({
    doc_uuid: null,
    title: null,
    index_loaded: false,
    encrypted: false,
    pages_expected: 0,
    pages_seen: [],
    pages_missing: [],
    total_scans: 0,
    data_blocks_have: 0,
    data_blocks_total: 0,
    parity_blocks_have: 0,
    can_reconstruct: false,
    worst_margin: 0,
    sheets: [],
  });
  const [scanLog, setScanLog] = useState<string[]>([]);
  const [recoverPassphrase, setRecoverPassphrase] = useState('');
  const [markVerified, setMarkVerified] = useState(true);
  const [lastRecovery, setLastRecovery] = useState<FinishRecoveryDto | null>(null);

  // Index Browser state
  const [loadedIndex, setLoadedIndex] = useState<ArchiveIndex | null>(null);
  const [indexQuery, setIndexQuery] = useState('');

  const notify = (kind: 'ok' | 'warn' | 'err', text: string) => setBanner({ kind, text });

  const refreshAll = async () => {
    if (!inTauri) return;
    try {
      const [pList, q, vMode, rec] = await Promise.all([
        desktopApi.listPrinters(),
        desktopApi.getQueueState(),
        desktopApi.getVirtualMode(),
        desktopApi.getRecoveryStatus(),
      ]);
      setPrinters(pList);
      setQueueState(q);
      setVirtualMode(vMode);
      setRecovery(rec);
      if (!cfg.printer_name && pList.length > 0) {
        const def = pList.find((p) => p.is_default) ?? pList[0];
        setCfg((prev) => ({ ...prev, printer_name: def.name }));
      }
    } catch (e) {
      notify('err', String(e));
    }
  };

  useEffect(() => {
    void refreshAll();
  }, []);

  useEffect(() => {
    if (!inTauri || !cfg.printer_name) return;
    desktopApi
      .preflightJob(cfg.printer_name, cfg)
      .then(setPreflight)
      .catch(() => setPreflight(null));
  }, [cfg, printers, inTauri]);

  useEffect(() => {
    if (!inTauri || inputPaths.length === 0) {
      setEstimate(null);
      return;
    }
    const timer = setTimeout(() => {
      desktopApi
        .estimatePaths(inputPaths, cfg)
        .then(setEstimate)
        .catch((e) => notify('err', `Estimate failed: ${String(e)}`));
    }, 150);
    return () => clearTimeout(timer);
  }, [inputPaths, cfg, inTauri]);

  const applyPreset = (id: string) => {
    const p = PRESETS.find((x) => x.id === id);
    if (!p) return;
    setSelectedPreset(id);
    setCfg((prev) => ({ ...prev, ...p.patch }));
  };

  const handlePickInputs = async (directory: boolean) => {
    const picked = await pickPaths({
      directory,
      multiple: true,
      title: directory ? 'Select Folder(s) to Archive' : 'Select File(s) to Archive',
    });
    if (picked.length > 0) {
      setInputPaths((prev) => Array.from(new Set([...prev, ...picked])));
    }
  };

  const handleEnqueueJob = async () => {
    if (!inTauri) {
      notify('warn', 'Run inside the Tauri desktop app (npm run tauri dev) to stage real print jobs.');
      return;
    }
    if (inputPaths.length === 0) {
      notify('warn', 'Select at least one file or folder first.');
      return;
    }
    setBusy(true);
    try {
      const job = await desktopApi.enqueuePrintJob(
        title.trim() || 'Deckle Archive',
        inputPaths,
        passphrase || null,
        cfg
      );
      notify(
        'ok',
        `Staged '${job.title}' (${job.total_sheets} sheets across ${job.chunks.length} chunk PDF(s)) into the mass print queue.`
      );
      await refreshAll();
      setTab('queue');
    } catch (e) {
      notify('err', String(e));
    } finally {
      setBusy(false);
    }
  };

  const handleExportFolder = async () => {
    if (!inTauri) {
      notify('warn', 'Run inside the Tauri desktop app to export PDF & Index sheets.');
      return;
    }
    if (inputPaths.length === 0) {
      notify('warn', 'Select at least one file or folder first.');
      return;
    }
    const dirs = await pickPaths({ directory: true, multiple: false, title: 'Choose Export Folder' });
    if (dirs.length === 0) return;
    setBusy(true);
    try {
      const res = await desktopApi.exportArchive(
        title.trim() || 'Deckle Archive',
        inputPaths,
        passphrase || null,
        cfg,
        dirs[0]
      );
      setLastExport(res);
      notify(
        'ok',
        `Exported ${res.index_sheets} index + ${res.data_sheets} data + ${res.bootstrap_sheets} bootstrap sheets to ${res.out_dir}`
      );
    } catch (e) {
      notify('err', String(e));
    } finally {
      setBusy(false);
    }
  };

  const handleToggleVirtualMode = async () => {
    if (!inTauri) return;
    setBusy(true);
    try {
      const next = !virtualMode;
      const pList = await desktopApi.setVirtualMode(next);
      setVirtualMode(next);
      setPrinters(pList);
      if (pList.length > 0) {
        setCfg((prev) => ({ ...prev, printer_name: pList[0].name }));
      }
      notify(
        'ok',
        next
          ? 'Switched to Virtual Printer Fleet (safe multi-printer dry-run mode).'
          : 'Switched to OS Native Print Spooler (CUPS / WinSpool).'
      );
    } catch (e) {
      notify('err', String(e));
    } finally {
      setBusy(false);
    }
  };

  const handleTickQueue = async () => {
    if (!inTauri) return;
    setBusy(true);
    try {
      const updated = await desktopApi.tickQueue();
      setQueueState(updated);
      notify('ok', 'Dispatched pending chunks & polled OS print spoolers.');
    } catch (e) {
      notify('err', String(e));
    } finally {
      setBusy(false);
    }
  };

  const handleCreateBatch = async () => {
    if (!inTauri || selectedJobIds.length === 0) return;
    setBusy(true);
    try {
      const batch = await desktopApi.createPrintBatch(
        batchTitle.trim() || 'Mass Print Batch',
        selectedJobIds,
        null
      );
      setSelectedJobIds([]);
      await refreshAll();
      notify(
        'ok',
        `Created Master Batch '${batch.title}' (${batch.total_sheets} sheets) with DKLB1 cover sheet.`
      );
    } catch (e) {
      notify('err', String(e));
    } finally {
      setBusy(false);
    }
  };

  const handleReprintSheets = async () => {
    if (!inTauri || !reprintJobId) return;
    const seqs = reprintSheetsText
      .split(/[,\s]+/)
      .map((s) => parseInt(s.trim(), 10))
      .filter((n) => Number.isFinite(n) && n > 0);
    if (seqs.length === 0) {
      notify('warn', 'Enter or click at least one sheet number to reprint.');
      return;
    }
    setBusy(true);
    try {
      const chunk = await desktopApi.reprintJammedSheets(
        reprintJobId,
        seqs,
        reprintPassphrase || null
      );
      setReprintJobId(null);
      setReprintSheetsText('');
      setReprintPassphrase('');
      await refreshAll();
      notify('ok', `Queued priority reprint chunk '${chunk.label}'.`);
    } catch (e) {
      notify('err', String(e));
    } finally {
      setBusy(false);
    }
  };

  const handleAddScans = async (directory: boolean) => {
    if (!inTauri) {
      notify('warn', 'Run inside the Tauri desktop app to decode PNG scans.');
      return;
    }
    const picked = await pickPaths({
      directory,
      multiple: true,
      title: directory ? 'Import ADF Scan Folder' : 'Import Scanned Sheet PNGs',
      filters: directory ? undefined : [{ name: 'PNG Scans', extensions: ['png'] }],
    });
    if (picked.length === 0) return;
    setBusy(true);
    try {
      const res = await desktopApi.addRecoveryScans(picked);
      setRecovery(res.status);
      setScanLog((prev) => [
        ...res.added,
        ...res.errors.map((e) => `ERROR: ${e}`),
        ...prev,
      ]);
      if (res.errors.length > 0) {
        notify('warn', `Processed scans with ${res.errors.length} unreadable file(s).`);
      } else {
        notify('ok', `Ingested ${res.added.length} scan(s).`);
      }
    } catch (e) {
      notify('err', String(e));
    } finally {
      setBusy(false);
    }
  };

  const handleFinishRecovery = async () => {
    if (!inTauri) return;
    const dirs = await pickPaths({
      directory: true,
      multiple: false,
      title: 'Choose Recovery Output Folder',
    });
    if (dirs.length === 0) return;
    setBusy(true);
    try {
      const res = await desktopApi.finishRecovery(
        dirs[0],
        recoverPassphrase || null,
        markVerified
      );
      setLastRecovery(res);
      await refreshAll();
      notify(
        res.hash_ok ? 'ok' : 'err',
        res.hash_ok
          ? `Recovered ${res.files.length} file(s) with verified SHA-256 (${res.margin_band}).`
          : 'Recovered payload failed SHA-256 verification!'
      );
    } catch (e) {
      notify('err', String(e));
    } finally {
      setBusy(false);
    }
  };

  const handleLoadIndex = async () => {
    if (!inTauri) {
      notify('warn', 'Run inside the Tauri desktop app to load index.json or DKLI1 PNG sheets.');
      return;
    }
    const picked = await pickPaths({
      directory: false,
      multiple: false,
      title: 'Open index.json or Index Sheet PNG',
      filters: [{ name: 'Deckle Index', extensions: ['json', 'png'] }],
    });
    if (picked.length === 0) return;
    setBusy(true);
    try {
      const idx = await desktopApi.loadIndexFile(picked[0]);
      setLoadedIndex(idx);
      notify('ok', `Loaded Index '${idx.title}' (${idx.data_sheets} data sheets, ${idx.file_count} files).`);
    } catch (e) {
      notify('err', String(e));
    } finally {
      setBusy(false);
    }
  };

  const filteredIndexFiles = useMemo(() => {
    if (!loadedIndex) return [];
    const q = indexQuery.trim().toLowerCase();
    if (!q) return loadedIndex.files;
    return loadedIndex.files.filter(
      (f) => f.path.toLowerCase().includes(q) || f.sha256.toLowerCase().includes(q)
    );
  }, [loadedIndex, indexQuery]);

  const toggleSheetForReprint = (jobId: string, seq: number) => {
    if (reprintJobId !== jobId) {
      setReprintJobId(jobId);
      setReprintSheetsText(String(seq));
      return;
    }
    const set = new Set(
      reprintSheetsText
        .split(/[,\s]+/)
        .map((s) => parseInt(s.trim(), 10))
        .filter((n) => Number.isFinite(n) && n > 0)
    );
    if (set.has(seq)) set.delete(seq);
    else set.add(seq);
    setReprintSheetsText(
      Array.from(set)
        .sort((a, b) => a - b)
        .join(', ')
    );
  };

  const renderJobCard = (job: PrintJob) => {
    const printed = job.sheets.filter(
      (s) => s.status === 'printed' || s.status === 'verified'
    ).length;
    const verified = job.sheets.filter((s) => s.status === 'verified').length;
    const pct = job.total_sheets > 0 ? Math.round((printed / job.total_sheets) * 100) : 0;
    const checked = selectedJobIds.includes(job.job_id);

    return (
      <div key={job.job_id} className="card">
        <div className="row" style={{ justifyContent: 'space-between', marginBottom: 10 }}>
          <div className="row">
            <input
              type="checkbox"
              checked={checked}
              onChange={(e) => {
                if (e.target.checked) {
                  setSelectedJobIds((prev) => [...prev, job.job_id]);
                } else {
                  setSelectedJobIds((prev) => prev.filter((id) => id !== job.job_id));
                }
              }}
            />
            <strong>{job.title}</strong>
            <span className="mono" style={{ color: 'var(--muted)' }}>
              {job.job_id} · DOC {job.doc_uuid.slice(0, 8)}
            </span>
            <span className={statusBadgeClass(job.status)}>{job.status}</span>
            {job.encrypted && (
              <span className="badge badge-warn">
                <Lock size={11} /> age-scrypt
              </span>
            )}
            {job.batch_id && <span className="badge badge-neutral">{job.batch_id}</span>}
          </div>

          <div className="row">
            <select
              value={job.config.printer_name}
              onChange={async (e) => {
                await desktopApi.routeJob(job.job_id, e.target.value);
                await refreshAll();
              }}
              title="Route pending chunks to another printer"
            >
              {printers.map((p) => (
                <option key={p.name} value={p.name}>
                  {p.display_name}
                </option>
              ))}
              {!printers.some((p) => p.name === job.config.printer_name) && (
                <option value={job.config.printer_name}>{job.config.printer_name}</option>
              )}
            </select>
            {job.status === 'paused' ? (
              <button
                className="btn btn-sm"
                onClick={async () => {
                  await desktopApi.resumeJob(job.job_id);
                  await refreshAll();
                }}
              >
                <Play size={13} /> Resume
              </button>
            ) : (
              <button
                className="btn btn-sm"
                disabled={job.status === 'completed' || job.status === 'cancelled'}
                onClick={async () => {
                  await desktopApi.pauseJob(job.job_id);
                  await refreshAll();
                }}
              >
                <Pause size={13} /> Pause
              </button>
            )}
            <button
              className="btn btn-sm"
              onClick={() => {
                setReprintJobId(reprintJobId === job.job_id ? null : job.job_id);
                setReprintSheetsText('');
              }}
            >
              <RotateCcw size={13} /> Jam Reprint
            </button>
            <button
              className="btn btn-sm btn-danger"
              disabled={job.status === 'cancelled'}
              onClick={async () => {
                await desktopApi.cancelJob(job.job_id);
                await refreshAll();
              }}
            >
              <XCircle size={13} /> Cancel
            </button>
          </div>
        </div>

        <div className="row" style={{ justifyContent: 'space-between', marginBottom: 6, fontSize: 12 }}>
          <span>
            {job.index_sheets} index · {job.data_sheets} data · {job.bootstrap_sheets} bootstrap (
            {job.total_sheets} sheets total, {job.config.ink_planes.toUpperCase()} {job.config.cell_um} um)
          </span>
          <span className="mono">
            {printed}/{job.total_sheets} printed · {verified} scan-verified ({pct}%)
          </span>
        </div>
        <div className="progress-track">
          <div className="progress-fill" style={{ width: `${pct}%` }} />
        </div>

        <div className="sheet-grid" title="Click any sheet pill to select it for selective jam reprint">
          {job.sheets.map((s) => {
            const prefix = s.kind.type === 'index' ? 'I' : s.kind.type === 'data' ? 'D' : 'B';
            return (
              <button
                key={s.sheet_seq}
                className={`sheet-pill ${s.status}`}
                onClick={() => toggleSheetForReprint(job.job_id, s.sheet_seq)}
                title={`Sheet #${s.sheet_seq} (${prefix}${s.kind.page}) — ${s.status}${
                  s.reprint_count > 0 ? ` · reprinted x${s.reprint_count}` : ''
                }${s.verified_margin !== null ? ` · margin ${(s.verified_margin * 100).toFixed(0)}%` : ''}`}
              >
                #{s.sheet_seq} {prefix}
                {s.kind.page}
                {s.reprint_count > 0 ? `*` : ''}
              </button>
            );
          })}
        </div>

        {reprintJobId === job.job_id && (
          <div
            style={{
              marginTop: 12,
              padding: 12,
              borderRadius: 8,
              background: 'var(--surface-alt)',
              border: '1px solid var(--border)',
            }}
          >
            <div className="row" style={{ marginBottom: 8 }}>
              <strong style={{ fontSize: 12.5 }}>
                Selective Jam Recovery — Reprint Only Affected Physical Sheets
              </strong>
            </div>
            <div className="row">
              <input
                type="text"
                placeholder="Sheet #s e.g. 2, 14, 15 (or click pills above)"
                value={reprintSheetsText}
                onChange={(e) => setReprintSheetsText(e.target.value)}
                style={{ minWidth: 260 }}
              />
              {job.encrypted && (
                <input
                  type="password"
                  placeholder="Archive passphrase (for encrypted reprint)"
                  value={reprintPassphrase}
                  onChange={(e) => setReprintPassphrase(e.target.value)}
                />
              )}
              <button className="btn btn-primary btn-sm" disabled={busy} onClick={handleReprintSheets}>
                Queue Priority Reprint Chunk
              </button>
              <button className="btn btn-sm" onClick={() => setReprintJobId(null)}>
                Close
              </button>
            </div>
          </div>
        )}

        <table className="table" style={{ marginTop: 12 }}>
          <thead>
            <tr>
              <th>Chunk</th>
              <th>Sheets</th>
              <th>Printer</th>
              <th>OS Spool ID</th>
              <th>Status</th>
            </tr>
          </thead>
          <tbody>
            {job.chunks.map((c) => (
              <tr key={c.chunk_index}>
                <td>
                  {c.is_reprint && (
                    <span className="badge badge-warn" style={{ marginRight: 6 }}>
                      REPRINT
                    </span>
                  )}
                  {c.label}
                </td>
                <td className="mono">
                  {c.sheet_seqs[0]}–{c.sheet_seqs[c.sheet_seqs.length - 1]} ({c.sheet_seqs.length})
                </td>
                <td className="mono">{c.printer_name}</td>
                <td className="mono">{c.os_job_id ?? '—'}</td>
                <td>
                  <span className={statusBadgeClass(c.status)}>{c.status}</span>
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    );
  };

  return (
    <div className="app-shell">
      <aside className="sidebar">
        <div className="brand">
          <h1>
            <Layers size={20} /> Deckle
          </h1>
          <p>Paper Archival &amp; Mass Print Studio</p>
        </div>

        <nav className="nav-list">
          <button
            className={`nav-btn ${tab === 'encode' ? 'active' : ''}`}
            onClick={() => setTab('encode')}
          >
            <FileArchive size={16} /> Encode &amp; Stage
          </button>
          <button
            className={`nav-btn ${tab === 'queue' ? 'active' : ''}`}
            onClick={() => setTab('queue')}
          >
            <Printer size={16} /> Mass Print Queue
            {queueState.jobs.length > 0 && (
              <span className="badge badge-neutral" style={{ marginLeft: 'auto' }}>
                {queueState.jobs.length}
              </span>
            )}
          </button>
          <button
            className={`nav-btn ${tab === 'recover' ? 'active' : ''}`}
            onClick={() => setTab('recover')}
          >
            <ScanLine size={16} /> Scan &amp; Recover
          </button>
          <button
            className={`nav-btn ${tab === 'index' ? 'active' : ''}`}
            onClick={() => setTab('index')}
          >
            <BookOpen size={16} /> Index &amp; Calibration
          </button>
        </nav>

        <div className="offline-pill">
          <strong>
            <ShieldCheck size={13} style={{ verticalAlign: 'middle' }} /> 100% Offline Engine
          </strong>
          Zero telemetry or network access. Format v2 (`0x0200`/`0x0210`) + `DKLI1` Index.
        </div>
      </aside>

      <main className="main-pane">
        {!inTauri && (
          <div className="banner banner-warn">
            <span>
              Browser preview mode — native CUPS/WinSpool printing and filesystem dialogs activate
              inside the packaged Tauri macOS/Windows desktop app.
            </span>
          </div>
        )}

        {banner && (
          <div className={`banner banner-${banner.kind}`}>
            <span>{banner.text}</span>
            <button className="btn btn-sm" onClick={() => setBanner(null)}>
              Dismiss
            </button>
          </div>
        )}

        {tab === 'encode' && (
          <>
            <div className="header-bar">
              <div>
                <h2>Encode &amp; Stage Archive</h2>
                <p>
                  Select files or folders, verify exact sheet capacity, and stage into chunked
                  print jobs with a human + QR Index Sheet (`DKLI1`).
                </p>
              </div>
              <div className="row">
                <button className="btn" disabled={busy} onClick={handleExportFolder}>
                  <FolderOpen size={15} /> Export PDF / PNG / Index
                </button>
                <button className="btn btn-primary" disabled={busy} onClick={handleEnqueueJob}>
                  <Printer size={15} /> Add to Mass Print Queue
                </button>
              </div>
            </div>

            <div className="card">
              <h3>1. Input Files &amp; Archive Identity</h3>
              <div className="grid-2" style={{ marginBottom: 12 }}>
                <div className="field">
                  <label>Archive Title (printed on Index Sheet &amp; page footers)</label>
                  <input
                    type="text"
                    value={title}
                    onChange={(e) => setTitle(e.target.value)}
                    placeholder="e.g. Estate Keys & Deeds 2026"
                  />
                </div>
                <div className="field">
                  <label>Optional age-scrypt Passphrase (auto-redacts Index filenames)</label>
                  <input
                    type="password"
                    value={passphrase}
                    onChange={(e) => setPassphrase(e.target.value)}
                    placeholder="Leave empty for unencrypted archival storage"
                  />
                </div>
              </div>
              <div className="row">
                <button className="btn" onClick={() => handlePickInputs(false)}>
                  Add Files...
                </button>
                <button className="btn" onClick={() => handlePickInputs(true)}>
                  Add Folder...
                </button>
                {inputPaths.length > 0 && (
                  <button className="btn btn-sm" onClick={() => setInputPaths([])}>
                    Clear ({inputPaths.length})
                  </button>
                )}
              </div>
              {inputPaths.length > 0 && (
                <div style={{ marginTop: 10 }}>
                  {inputPaths.map((p) => (
                    <div key={p} className="mono" style={{ padding: '2px 0', color: 'var(--muted)' }}>
                      • {p}
                    </div>
                  ))}
                </div>
              )}
            </div>

            <div className="card">
              <h3>2. Density, Ink, Index Sheet &amp; Mass Print Settings</h3>
              <div className="preset-strip">
                {PRESETS.map((p) => (
                  <button
                    key={p.id}
                    className={`preset-card ${selectedPreset === p.id ? 'selected' : ''}`}
                    onClick={() => applyPreset(p.id)}
                  >
                    <strong>{p.label}</strong>
                    <span>{p.desc}</span>
                  </button>
                ))}
              </div>

              <div className="grid-4">
                <div className="field">
                  <label>Paper Size</label>
                  <select
                    value={cfg.paper}
                    onChange={(e) => setCfg({ ...cfg, paper: e.target.value })}
                  >
                    <option value="A4">A4 (210 × 297 mm)</option>
                    <option value="Letter">US Letter (8.5 × 11 in)</option>
                    <option value="Legal">US Legal (8.5 × 14 in)</option>
                    <option value="A3">A3 (297 × 420 mm)</option>
                  </select>
                </div>
                <div className="field">
                  <label>Cell Size (um @ 600 DPI)</label>
                  <select
                    value={cfg.cell_um}
                    onChange={(e) => setCfg({ ...cfg, cell_um: Number(e.target.value) })}
                  >
                    <option value={254}>254 um (6 dots · Standard)</option>
                    <option value={212}>212 um (5 dots · Medium)</option>
                    <option value={169}>169 um (4 dots · Dense)</option>
                    <option value={127}>127 um (3 dots · Ultra)</option>
                  </select>
                </div>
                <div className="field">
                  <label>Ink Planes</label>
                  <select
                    value={cfg.ink_planes}
                    onChange={(e) => setCfg({ ...cfg, ink_planes: e.target.value })}
                  >
                    <option value="k">Black only (K · Archival)</option>
                    <option value="cm">Cyan + Magenta (2x Transport)</option>
                    <option value="cmy">Cyan + Magenta + Yellow (3x Transport)</option>
                  </select>
                </div>
                <div className="field">
                  <label>ECC / Cross-Sheet Parity</label>
                  <div className="row" style={{ gap: 6 }}>
                    <select
                      value={cfg.ecc}
                      onChange={(e) => setCfg({ ...cfg, ecc: e.target.value })}
                      style={{ flex: 1 }}
                    >
                      <option value="L">L</option>
                      <option value="M">M</option>
                      <option value="Q">Q</option>
                      <option value="H">H</option>
                    </select>
                    <input
                      type="number"
                      min={0}
                      max={1.5}
                      step={0.05}
                      value={cfg.parity_ratio}
                      onChange={(e) => setCfg({ ...cfg, parity_ratio: Number(e.target.value) })}
                      style={{ width: 84 }}
                    />
                  </div>
                </div>
                <div className="field">
                  <label>Index Sheet (DKLI1)</label>
                  <select
                    value={cfg.index_mode}
                    onChange={(e) =>
                      setCfg({ ...cfg, index_mode: e.target.value as JobConfig['index_mode'] })
                    }
                  >
                    <option value="auto">Auto (≥2 sheets or &gt;1 file)</option>
                    <option value="always">Always emit Index Sheet</option>
                    <option value="never">Never</option>
                  </select>
                </div>
                <div className="field">
                  <label>Spool Chunk Size (sheets/chunk)</label>
                  <input
                    type="number"
                    min={1}
                    max={100}
                    value={cfg.chunk_size}
                    onChange={(e) =>
                      setCfg({
                        ...cfg,
                        chunk_size: Number(e.target.value),
                        batch_size: Number(e.target.value),
                      })
                    }
                  />
                </div>
                <div className="field">
                  <label>Target Printer</label>
                  <select
                    value={cfg.printer_name}
                    onChange={(e) => setCfg({ ...cfg, printer_name: e.target.value })}
                  >
                    {printers.map((p) => (
                      <option key={p.name} value={p.name}>
                        {p.display_name} ({p.backend})
                      </option>
                    ))}
                    {printers.length === 0 && <option value="">Default Printer</option>}
                  </select>
                </div>
                <div className="field">
                  <label>Options</label>
                  <div className="row" style={{ paddingTop: 4 }}>
                    <label style={{ display: 'flex', alignItems: 'center', gap: 5 }}>
                      <input
                        type="checkbox"
                        checked={cfg.include_bootstrap}
                        onChange={(e) => setCfg({ ...cfg, include_bootstrap: e.target.checked })}
                      />
                      Bootstrap
                    </label>
                    <label style={{ display: 'flex', alignItems: 'center', gap: 5 }}>
                      <input
                        type="checkbox"
                        checked={cfg.redact_index || passphrase.length > 0}
                        disabled={passphrase.length > 0}
                        onChange={(e) => setCfg({ ...cfg, redact_index: e.target.checked })}
                      />
                      Redact Index
                    </label>
                  </div>
                </div>
              </div>
            </div>

            {estimate && (
              <div className="card">
                <h3>3. Live Layout Estimate (Exact Encoder Plan)</h3>
                <div className="grid-4">
                  <div className="stat-box">
                    <div className="label">Input → Compressed</div>
                    <div className="value">
                      {fmtBytes(estimate.input_bytes)} → {fmtBytes(estimate.compressed_bytes)}
                    </div>
                    <div className="mono" style={{ color: 'var(--muted)' }}>
                      codec: {estimate.compression}
                    </div>
                  </div>
                  <div className="stat-box">
                    <div className="label">Data Sheets</div>
                    <div className="value">{estimate.total_sheets} sheets</div>
                    <div className="mono" style={{ color: 'var(--muted)' }}>
                      {estimate.data_sheets} data + {estimate.parity_sheets} parity
                    </div>
                  </div>
                  <div className="stat-box">
                    <div className="label">Usable Per Sheet</div>
                    <div className="value">{fmtBytes(estimate.usable_bytes_per_sheet)}</div>
                    <div className="mono" style={{ color: 'var(--muted)' }}>
                      grid {estimate.grid_cols}×{estimate.grid_rows}
                    </div>
                  </div>
                  <div className="stat-box">
                    <div className="label">Sheet Loss Tolerance</div>
                    <div className="value">Any {estimate.sheet_loss_tolerance} lost</div>
                    <div className="mono" style={{ color: 'var(--muted)' }}>
                      out of {estimate.total_sheets} sheets
                    </div>
                  </div>
                </div>
                {estimate.warnings.map((w, i) => (
                  <div key={i} className="banner banner-warn" style={{ marginTop: 10, marginBottom: 0 }}>
                    <span>
                      <AlertTriangle size={14} style={{ verticalAlign: 'middle' }} /> {w}
                    </span>
                  </div>
                ))}
              </div>
            )}

            {preflight && (
              <div className="card">
                <h3>Hardware Preflight — {preflight.printer_name}</h3>
                {preflight.checks.map((c) => (
                  <div key={c.code} className="row" style={{ padding: '4px 0' }}>
                    <span className={statusBadgeClass(c.severity)}>{c.severity}</span>
                    <span>{c.message}</span>
                  </div>
                ))}
              </div>
            )}

            {lastExport && (
              <div className="card">
                <h3>Last Export</h3>
                <div className="mono">
                  PDF: {lastExport.pdf_path}
                  <br />
                  DOC UUID: {lastExport.doc_uuid}
                  <br />
                  SHA-256: {lastExport.plain_sha256}
                </div>
              </div>
            )}
          </>
        )}

        {tab === 'queue' && (
          <>
            <div className="header-bar">
              <div>
                <h2>Mass Print Queue</h2>
                <p>
                  Crash-safe chunked spooling, multi-printer routing, Master Batch Cover (`DKLB1`),
                  and selective jam recovery without reprinting intact sheets.
                </p>
              </div>
              <div className="row">
                <button className="btn" onClick={handleToggleVirtualMode} disabled={busy}>
                  {virtualMode ? 'Mode: Virtual Printer Fleet' : 'Mode: OS Native Spooler'}
                </button>
                <button className="btn" onClick={refreshAll} disabled={busy}>
                  <RefreshCw size={14} /> Refresh
                </button>
                <button className="btn btn-primary" onClick={handleTickQueue} disabled={busy}>
                  <Play size={14} /> Dispatch / Poll Queue
                </button>
              </div>
            </div>

            <div className="card">
              <h3>Printer Fleet ({printers.length})</h3>
              <div className="grid-3">
                {printers.map((p) => (
                  <div key={p.name} className="stat-box">
                    <div className="row" style={{ justifyContent: 'space-between' }}>
                      <strong>{p.display_name}</strong>
                      <span className={statusBadgeClass(p.is_online ? 'ok' : 'error')}>
                        {p.is_online ? 'Online' : 'Offline'}
                      </span>
                    </div>
                    <div className="mono" style={{ color: 'var(--muted)', marginTop: 4 }}>
                      {p.backend.toUpperCase()} · {p.supports_colour ? 'Colour+Mono' : 'Mono K'} ·{' '}
                      {p.supports_600_dpi ? '600 DPI' : 'Check DPI'}
                    </div>
                  </div>
                ))}
                {printers.length === 0 && (
                  <div style={{ color: 'var(--muted)' }}>
                    No OS printers detected. Enable Virtual Printer Fleet to test mass queues.
                  </div>
                )}
              </div>
            </div>

            {selectedJobIds.length > 0 && (
              <div className="card">
                <h3>Master Batch Cover Sheet (`DKLB1`)</h3>
                <div className="row">
                  <input
                    type="text"
                    value={batchTitle}
                    onChange={(e) => setBatchTitle(e.target.value)}
                    placeholder="Batch title"
                    style={{ minWidth: 260 }}
                  />
                  <button className="btn btn-primary" disabled={busy} onClick={handleCreateBatch}>
                    Group {selectedJobIds.length} Job(s) &amp; Generate Master Cover PDF
                  </button>
                </div>
              </div>
            )}

            {queueState.batches.length > 0 && (
              <div className="card">
                <h3>Master Print Batches ({queueState.batches.length})</h3>
                <table className="table">
                  <thead>
                    <tr>
                      <th>Batch</th>
                      <th>Title</th>
                      <th>Jobs</th>
                      <th>Total Sheets</th>
                      <th>Cover PDF</th>
                      <th>Status</th>
                    </tr>
                  </thead>
                  <tbody>
                    {queueState.batches.map((b) => (
                      <tr key={b.batch_id}>
                        <td className="mono">{b.batch_id}</td>
                        <td>{b.title}</td>
                        <td className="mono">{b.job_ids.join(', ')}</td>
                        <td className="mono">{b.total_sheets}</td>
                        <td className="mono">{b.master_cover_pdf ?? '—'}</td>
                        <td>
                          <span className={statusBadgeClass(b.status)}>{b.status}</span>
                        </td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            )}

            {queueState.jobs.length === 0 ? (
              <div className="card" style={{ textAlign: 'center', padding: 36, color: 'var(--muted)' }}>
                No print jobs queued yet. Stage an archive in <strong>Encode &amp; Stage</strong> to
                start a mass print batch.
              </div>
            ) : (
              queueState.jobs.map(renderJobCard)
            )}
          </>
        )}

        {tab === 'recover' && (
          <>
            <div className="header-bar">
              <div>
                <h2>Scan &amp; Recover</h2>
                <p>
                  Drop flatbed, ADF, or phone scans in any order. `DKLI1` Index Sheets load the
                  checklist automatically, and rescans merge by best Reed-Solomon margin.
                </p>
              </div>
              <div className="row">
                <button
                  className="btn"
                  onClick={async () => {
                    if (!inTauri) return;
                    const st = await desktopApi.resetRecovery();
                    setRecovery(st);
                    setScanLog([]);
                    setLastRecovery(null);
                  }}
                >
                  New Session
                </button>
                <button className="btn" disabled={busy} onClick={() => handleAddScans(true)}>
                  Import Scan Folder (ADF)
                </button>
                <button className="btn btn-primary" disabled={busy} onClick={() => handleAddScans(false)}>
                  Import Sheet PNGs
                </button>
              </div>
            </div>

            <div className="card">
              <h3>Recovery Progress</h3>
              <div className="grid-4" style={{ marginBottom: 14 }}>
                <div className="stat-box">
                  <div className="label">Document</div>
                  <div className="value">{recovery.doc_uuid ? recovery.doc_uuid.slice(0, 8) : '—'}</div>
                  <div className="mono" style={{ color: 'var(--muted)' }}>
                    {recovery.title ?? (recovery.index_loaded ? 'Index Loaded' : 'Waiting for scans')}
                  </div>
                </div>
                <div className="stat-box">
                  <div className="label">Sheets Captured</div>
                  <div className="value">
                    {recovery.pages_seen.length} / {recovery.pages_expected || '?'}
                  </div>
                  <div className="mono" style={{ color: 'var(--muted)' }}>
                    {recovery.pages_missing.length} missing
                  </div>
                </div>
                <div className="stat-box">
                  <div className="label">Data + Parity Blocks</div>
                  <div className="value">
                    {recovery.data_blocks_have}/{recovery.data_blocks_total || '?'}
                  </div>
                  <div className="mono" style={{ color: 'var(--muted)' }}>
                    +{recovery.parity_blocks_have} parity
                  </div>
                </div>
                <div className="stat-box">
                  <div className="label">Reconstruction Status</div>
                  <div className="value">
                    {recovery.can_reconstruct ? 'READY' : 'NEED MORE'}
                  </div>
                  <div className="mono" style={{ color: 'var(--muted)' }}>
                    worst margin {(recovery.worst_margin * 100).toFixed(0)}%
                  </div>
                </div>
              </div>

              {recovery.pages_expected > 0 && (
                <div className="sheet-grid" style={{ marginBottom: 14 }}>
                  {Array.from({ length: recovery.pages_expected }, (_, i) => i + 1).map((page) => {
                    const info = recovery.sheets.find((s) => s.page === page);
                    let cls = 'sheet-pill';
                    if (info) {
                      cls +=
                        info.best_worst_margin <= 0.4
                          ? ' verified'
                          : info.best_worst_margin <= 0.75
                            ? ' spooling'
                            : ' jammed';
                    }
                    return (
                      <span key={page} className={cls}>
                        Sheet {page}
                        {info ? ` (${(info.best_worst_margin * 100).toFixed(0)}%)` : ' · missing'}
                      </span>
                    );
                  })}
                </div>
              )}

              <div className="row">
                {recovery.encrypted && (
                  <input
                    type="password"
                    placeholder="Enter age-scrypt passphrase"
                    value={recoverPassphrase}
                    onChange={(e) => setRecoverPassphrase(e.target.value)}
                    style={{ minWidth: 260 }}
                  />
                )}
                <label style={{ display: 'flex', alignItems: 'center', gap: 6 }}>
                  <input
                    type="checkbox"
                    checked={markVerified}
                    onChange={(e) => setMarkVerified(e.target.checked)}
                  />
                  Mark sheets Verified in Print Queue
                </label>
                <button
                  className="btn btn-primary"
                  disabled={busy || !recovery.can_reconstruct}
                  onClick={handleFinishRecovery}
                >
                  <CheckCircle2 size={15} /> Extract &amp; Verify SHA-256
                </button>
              </div>
            </div>

            {lastRecovery && (
              <div className="card">
                <h3>Recovered Files ({lastRecovery.files.length})</h3>
                <div className="mono" style={{ marginBottom: 8 }}>
                  Output: {lastRecovery.out_dir} · Margin: {lastRecovery.margin_band} · Queue sheets
                  verified: {lastRecovery.verified_in_queue}
                </div>
                <table className="table">
                  <thead>
                    <tr>
                      <th>Relative Path</th>
                      <th>Size</th>
                    </tr>
                  </thead>
                  <tbody>
                    {lastRecovery.files.map((f) => (
                      <tr key={f.name}>
                        <td className="mono">{f.name}</td>
                        <td className="mono">{fmtBytes(f.bytes)}</td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            )}

            {scanLog.length > 0 && (
              <div className="card">
                <h3>Scan Activity Log</h3>
                {scanLog.map((line, idx) => (
                  <div key={idx} className="mono" style={{ padding: '2px 0' }}>
                    {line}
                  </div>
                ))}
              </div>
            )}
          </>
        )}

        {tab === 'index' && (
          <>
            <div className="header-bar">
              <div>
                <h2>Index Sheet Browser &amp; Hardware Calibration</h2>
                <p>
                  Search any archive binder by loading its `index.json` or scanning its `DKLI1`
                  Index Sheet PNG — zero data sheets needed.
                </p>
              </div>
              <button className="btn btn-primary" disabled={busy} onClick={handleLoadIndex}>
                <Search size={15} /> Open index.json or Index PNG
              </button>
            </div>

            {loadedIndex ? (
              <div className="card">
                <div className="row" style={{ justifyContent: 'space-between', marginBottom: 12 }}>
                  <div>
                    <h3 style={{ marginBottom: 4 }}>{loadedIndex.title}</h3>
                    <div className="mono" style={{ color: 'var(--muted)' }}>
                      JOB {loadedIndex.job_id} · DOC {loadedIndex.doc_uuid} ·{' '}
                      {loadedIndex.format_version} · {loadedIndex.ink.toUpperCase()} (
                      {loadedIndex.archival_class}) · {loadedIndex.data_sheets} data sheets · loss
                      tolerance: any {loadedIndex.sheet_loss_tolerance} sheets
                    </div>
                  </div>
                  <input
                    type="text"
                    placeholder="Filter path or SHA-256..."
                    value={indexQuery}
                    onChange={(e) => setIndexQuery(e.target.value)}
                    style={{ minWidth: 240 }}
                  />
                </div>
                {loadedIndex.redacted ? (
                  <div className="banner banner-warn">
                    <span>
                      <Lock size={14} style={{ verticalAlign: 'middle' }} /> Filenames and per-file
                      hashes are redacted on this encrypted archive index ({loadedIndex.file_count}{' '}
                      files, {fmtBytes(loadedIndex.total_input_bytes)}).
                    </span>
                  </div>
                ) : (
                  <table className="table">
                    <thead>
                      <tr>
                        <th>Path</th>
                        <th>Size</th>
                        <th>Sheet Span</th>
                        <th>SHA-256</th>
                      </tr>
                    </thead>
                    <tbody>
                      {filteredIndexFiles.map((f) => (
                        <tr key={f.path}>
                          <td className="mono">{f.path}</td>
                          <td className="mono">{fmtBytes(f.bytes)}</td>
                          <td className="mono">
                            {f.sheet_range
                              ? `Sheets ${f.sheet_range[0]}–${f.sheet_range[1]}`
                              : `Whole stream (${loadedIndex.compression})`}
                          </td>
                          <td className="mono">{f.sha256.slice(0, 16)}…</td>
                        </tr>
                      ))}
                    </tbody>
                  </table>
                )}
              </div>
            ) : (
              <div className="card" style={{ color: 'var(--muted)' }}>
                Load an <code>index.json</code> sidecar or an <code>index-001.png</code> cover sheet
                to search archived filenames, verify per-file SHA-256 digests, and inspect print
                batch assignments.
              </div>
            )}

            <div className="card">
              <h3>Hardware Print &amp; Archival Checklist</h3>
              <ul style={{ margin: 0, paddingLeft: 18 }}>
                <li>
                  <strong>1:1 Physical Scale:</strong> CUPS enforces{' '}
                  <code>print-scaling=none</code>; Windows WinSpool uses native GDI+ nearest
                  neighbour at exact paper dimensions. Never print via a browser PDF viewer set to
                  &ldquo;Fit to printable area&rdquo;.
                </li>
                <li>
                  <strong>Simplex Only:</strong> One-sided printing is enforced automatically so
                  toner or ink from the back never bleeds into cell luminance thresholds.
                </li>
                <li>
                  <strong>Archival Ink Policy:</strong> Black laser toner (<code>K</code>) is the
                  only mode rated for multi-decade cold storage. Colour modes (<code>CM</code> /{' '}
                  <code>CMY</code>) are strictly for high-density transport.
                </li>
                <li>
                  <strong>Closed-Loop Proofing:</strong> After a mass print run, sample-scan sheet 1
                  and the final sheet in <strong>Scan &amp; Recover</strong> to confirm margin stays
                  under 40% (Healthy).
                </li>
              </ul>
            </div>
          </>
        )}
      </main>
    </div>
  );
};
