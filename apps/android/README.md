# Deckle Android (APK)

Offline-only native Kotlin + Jetpack Compose + CameraX Android application powered by [`deckle-ffi`](../../crates/deckle-ffi) (UniFFI).

## Security & Architecture

- **Zero `INTERNET` permission**: [`AndroidManifest.xml`](app/src/main/AndroidManifest.xml) declares only optional `CAMERA` permission; the Android sandbox blocks all outbound network access.
- **Full-Resolution CameraX Capture**: Live `ImageAnalysis` guides 4-corner fiducial framing via Rust `detectFrameHint`, while `CAPTURE_MODE_MAXIMIZE_QUALITY` captures crisp full-resolution frames directly into `FfiRecoverySession` (zero cloud processing).
- **Offline Binder Index (`DKLI1`)**: Scan or import an Index Sheet cover PNG to browse and search archived filenames, sizes, SHA-256 digests, and sheet ranges without scanning data pages.
- **Encode & Mobile Print**: Select files via Storage Access Framework (SAF), optionally encrypt with `age-scrypt`, generate `archive.pdf` + Index Sheet, and print directly via Android `PrintManager` / Mopria.

## Build Requirements

1. Android SDK (API 35) + Android NDK (`r27+`)
2. Rust targets:
   ```bash
   rustup target add aarch64-linux-android armv7-linux-androideabi
   cargo install cargo-ndk
   ```
3. Compile Rust libraries + Kotlin bindings and assemble APK:
   ```bash
   ./apps/android/build-rust-android.sh
   cd apps/android && gradle assembleRelease
   ```
