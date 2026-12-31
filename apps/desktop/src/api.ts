import { invoke } from '@tauri-apps/api/core';
import { open } from '@tauri-apps/plugin-dialog';
import type {
  ArchiveIndex,
  EstimateDto,
  ExportResultDto,
  FinishRecoveryDto,
  JobConfig,
  PreflightReport,
  PrintBatch,
  PrintChunk,
  PrintJob,
  PrinterInfo,
  QueueState,
  RecoveryStatus,
  ScanBatchResultDto,
} from './types';

export function isTauriRuntime(): boolean {
  return typeof window !== 'undefined' && '__TAURI_INTERNALS__' in window;
}

export async function pickPaths(options: {
  directory?: boolean;
  multiple?: boolean;
  title?: string;
  filters?: { name: string; extensions: string[] }[];
}): Promise<string[]> {
  if (!isTauriRuntime()) {
    return [];
  }
  const selected = await open({
    directory: options.directory ?? false,
    multiple: options.multiple ?? true,
    title: options.title,
    filters: options.filters,
  });
  if (!selected) return [];
  return Array.isArray(selected) ? selected : [selected];
}

export const desktopApi = {
  listPrinters: (): Promise<PrinterInfo[]> => invoke('list_printers'),
  getVirtualMode: (): Promise<boolean> => invoke('get_virtual_printer_mode'),
  setVirtualMode: (enabled: boolean): Promise<PrinterInfo[]> =>
    invoke('set_virtual_printer_mode', { enabled }),
  preflightJob: (printer: string, cfg: JobConfig): Promise<PreflightReport> =>
    invoke('preflight_job', { printer, cfg }),
  estimatePaths: (paths: string[], cfg: JobConfig): Promise<EstimateDto> =>
    invoke('estimate_paths', { paths, cfg }),
  exportArchive: (
    title: string,
    paths: string[],
    passphrase: string | null,
    cfg: JobConfig,
    outDir: string
  ): Promise<ExportResultDto> =>
    invoke('export_archive', { title, paths, passphrase, cfg, outDir }),
  enqueuePrintJob: (
    title: string,
    paths: string[],
    passphrase: string | null,
    cfg: JobConfig
  ): Promise<PrintJob> =>
    invoke('enqueue_print_job', { title, paths, passphrase, cfg }),
  createPrintBatch: (
    title: string,
    jobIds: string[],
    printerOverride: string | null
  ): Promise<PrintBatch> =>
    invoke('create_print_batch', { title, jobIds, printerOverride }),
  getQueueState: (): Promise<QueueState> => invoke('get_queue_state'),
  routeJob: (jobId: string, printerName: string): Promise<void> =>
    invoke('route_job', { jobId, printerName }),
  pauseJob: (jobId: string): Promise<void> => invoke('pause_job', { jobId }),
  resumeJob: (jobId: string): Promise<void> => invoke('resume_job', { jobId }),
  cancelJob: (jobId: string): Promise<void> => invoke('cancel_job', { jobId }),
  tickQueue: (): Promise<QueueState> => invoke('tick_queue'),
  reprintJammedSheets: (
    jobId: string,
    sheetSeqs: number[],
    passphrase: string | null
  ): Promise<PrintChunk> =>
    invoke('reprint_jammed_sheets', { jobId, sheetSeqs, passphrase }),
  resetRecovery: (): Promise<RecoveryStatus> => invoke('reset_recovery_session'),
  getRecoveryStatus: (): Promise<RecoveryStatus> => invoke('get_recovery_status'),
  addRecoveryScans: (paths: string[]): Promise<ScanBatchResultDto> =>
    invoke('add_recovery_scans', { paths }),
  finishRecovery: (
    outDir: string,
    passphrase: string | null,
    markVerified: boolean
  ): Promise<FinishRecoveryDto> =>
    invoke('finish_recovery', { outDir, passphrase, markVerified }),
  loadIndexFile: (path: string): Promise<ArchiveIndex> =>
    invoke('load_index_file', { path }),
};
