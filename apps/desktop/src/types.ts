export type IndexMode = 'auto' | 'always' | 'never';

export interface JobConfig {
  paper: string;
  landscape: boolean;
  margin_mm: number;
  cell_um: number;
  render_dpi: number;
  ecc: string;
  parity_ratio: number;
  compression: string;
  ink_planes: string;
  format_version: number;
  include_bootstrap: boolean;
  index_mode: IndexMode;
  batch_size: number;
  redact_index: boolean;
  chunk_size: number;
  printer_name: string;
  copies: number;
  emit_sheet_pngs: boolean;
}

export const DEFAULT_JOB_CONFIG: JobConfig = {
  paper: 'A4',
  landscape: false,
  margin_mm: 12.7,
  cell_um: 254,
  render_dpi: 600,
  ecc: 'Q',
  parity_ratio: 0.2,
  compression: 'auto',
  ink_planes: 'k',
  format_version: 2,
  include_bootstrap: true,
  index_mode: 'auto',
  batch_size: 25,
  redact_index: false,
  chunk_size: 25,
  printer_name: '',
  copies: 1,
  emit_sheet_pngs: false,
};

export interface EstimateDto {
  input_bytes: number;
  compressed_bytes: number;
  compression: string;
  usable_bytes_per_sheet: number;
  cells_per_sheet: number;
  structural_overhead: number;
  data_sheets: number;
  parity_sheets: number;
  total_sheets: number;
  sheet_loss_tolerance: number;
  grid_cols: number;
  grid_rows: number;
  warnings: string[];
}

export interface PrinterInfo {
  name: string;
  display_name: string;
  backend: string;
  is_default: boolean;
  is_online: boolean;
  status_text: string;
  supports_colour: boolean;
  supports_600_dpi: boolean;
  media_sizes: string[];
  warnings: string[];
}

export interface PreflightCheck {
  code: string;
  severity: 'ok' | 'warning' | 'error';
  message: string;
}

export interface PreflightReport {
  ok: boolean;
  printer_name: string;
  checks: PreflightCheck[];
}

export type SheetKind =
  | { type: 'index'; page: number }
  | { type: 'data'; page: number }
  | { type: 'bootstrap'; page: number };

export type SheetStatus = 'queued' | 'spooling' | 'printed' | 'jammed' | 'verified';

export interface SheetRecord {
  sheet_seq: number;
  kind: SheetKind;
  chunk_index: number;
  status: SheetStatus;
  reprint_count: number;
  verified_margin: number | null;
}

export type ChunkStatus =
  | 'pending'
  | 'submitted'
  | 'printing'
  | 'completed'
  | 'paused'
  | 'failed'
  | 'cancelled';

export interface PrintChunk {
  chunk_index: number;
  label: string;
  is_reprint: boolean;
  sheet_seqs: number[];
  pdf_path: string;
  sheet_pngs: string[];
  printer_name: string;
  os_job_id: string | null;
  status: ChunkStatus;
  error: string | null;
}

export type JobStatus =
  | 'pending'
  | 'spooling'
  | 'printing'
  | 'paused'
  | 'completed'
  | 'partially_failed'
  | 'cancelled'
  | 'failed';

export interface PrintJob {
  job_id: string;
  batch_id: string | null;
  title: string;
  doc_uuid: string;
  plain_sha256: string;
  created_unix: number;
  encrypted: boolean;
  staging_dir: string;
  index_json_path: string | null;
  config: JobConfig;
  paper_w_mm: number;
  paper_h_mm: number;
  index_sheets: number;
  data_sheets: number;
  bootstrap_sheets: number;
  total_sheets: number;
  status: JobStatus;
  chunks: PrintChunk[];
  sheets: SheetRecord[];
  error: string | null;
}

export interface PrintBatch {
  batch_id: string;
  title: string;
  created_unix: number;
  printer_name: string;
  job_ids: string[];
  total_sheets: number;
  master_cover_pdf: string | null;
  master_cover_json: string | null;
  status: 'pending' | 'active' | 'completed' | 'partially_failed' | 'cancelled';
}

export interface QueueState {
  schema: string;
  next_seq: number;
  batches: PrintBatch[];
  jobs: PrintJob[];
}

export interface SheetRecoveryInfo {
  page: number;
  scans: number;
  best_worst_margin: number;
  last_erased: number;
}

export interface RecoveryStatus {
  doc_uuid: string | null;
  title: string | null;
  index_loaded: boolean;
  encrypted: boolean;
  pages_expected: number;
  pages_seen: number[];
  pages_missing: number[];
  total_scans: number;
  data_blocks_have: number;
  data_blocks_total: number;
  parity_blocks_have: number;
  can_reconstruct: boolean;
  worst_margin: number;
  sheets: SheetRecoveryInfo[];
}

export interface ScanBatchResultDto {
  added: string[];
  index_loaded: boolean;
  errors: string[];
  status: RecoveryStatus;
}

export interface FinishRecoveryDto {
  out_dir: string;
  pages_read: number;
  blocks_recovered: number;
  blocks_from_parity: number;
  worst_margin: number;
  mean_margin: number;
  margin_band: string;
  hash_ok: boolean;
  files: { name: string; bytes: number }[];
  verified_in_queue: number;
}

export interface IndexFileEntry {
  path: string;
  bytes: number;
  sha256: string;
  stream_offset: number;
  sheet_range: [number, number] | null;
}

export interface IndexSheetEntry {
  page: number;
  seq_start: number;
  block_count: number;
  desc_crc32c: string;
  batch: number;
}

export interface ArchiveIndex {
  schema: string;
  doc_uuid: string;
  job_id: string;
  title: string;
  volume_index: number;
  volume_total: number;
  format_version: string;
  ink: string;
  archival_class: string;
  compression: string;
  encryption: string;
  plain_sha256: string;
  compressed_bytes: number;
  paper_w_mm: number;
  paper_h_mm: number;
  cell_um: number;
  render_dpi: number;
  ecc: string;
  grid_cols: number;
  grid_rows: number;
  fec_groups: number;
  group_data: number;
  group_parity: number;
  sheet_loss_tolerance: number;
  index_sheets: number;
  data_sheets: number;
  bootstrap_sheets: number;
  batch_size: number;
  redacted: boolean;
  file_count: number;
  total_input_bytes: number;
  sheets: IndexSheetEntry[];
  files: IndexFileEntry[];
}

export interface ExportResultDto {
  out_dir: string;
  doc_uuid: string;
  plain_sha256: string;
  index_sheets: number;
  data_sheets: number;
  bootstrap_sheets: number;
  pdf_path: string;
  index_json_path: string | null;
}
