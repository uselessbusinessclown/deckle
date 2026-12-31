# Deckle Desktop (macOS & Windows)

Native offline Tauri v2 desktop application wrapping [`deckle-core`](../../crates/deckle-core) and [`deckle-queue`](../../crates/deckle-queue).

## Capabilities

- **Encode & Stage**: Drag/drop files or directories, live layout estimation, `age-scrypt` passphrase encryption (with automatic Index Sheet filename redaction), `DKLI1` Index Sheets, and direct staging into the mass print queue.
- **Mass Print Queue**: Persistent crash-safe chunked spooling (default 25 sheets/chunk), multi-printer routing, OS-native CUPS (macOS/Linux) and WinSpool/GDI+ (Windows) 1:1 simplex print backends, hardware preflight verification, Master Batch Cover (`DKLB1`), and selective sheet jam reprint.
- **Scan & Recover**: Incremental multi-page `RecoverySession`, automatic `DKLI1` Index Sheet ingestion, per-sheet Reed-Solomon margin health badges, rescan deduplication, and closed-loop print queue verification.
- **Index Browser & Calibration**: Search archived files and SHA-256 digests directly from `index.json` or scanned `DKLI1` cover PNGs without decoding data sheets.

## Development & Packaging

```bash
cd apps/desktop
npm install
npm run build            # verify TypeScript + Vite bundle
npm run tauri dev        # launch native desktop app locally
npm run tauri build      # package macOS .dmg / .app or Windows .msi / .exe
```

On macOS universal builds:

```bash
rustup target add aarch64-apple-darwin x86_64-apple-darwin
npm run tauri build -- --target universal-apple-darwin
```
