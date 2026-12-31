# Deckle

**Back up 66 kB to 265 kB net per sheet of A4 or Letter — two or three times that with
colour ink. Highly configurable, very robust backup to paper.**

Deckle encodes files into print-ready pages of dense black cells and reads them back from
a flatbed scan or phone camera. Large multi-page jobs include a human- and machine-readable
**Index Sheet**, and every archive ends with a **bootstrap page** carrying the format, the
procedure and a reference decoder as ordinary QR codes, so the paper can be read back
**without Deckle** — with a QR reader and a Python interpreter, and nothing else installed.

## How much fits on a sheet

**These are net figures** (format v2 `0x0200`/`0x0210`, ECC Q) — what your file actually gets.
Reed–Solomon error correction, the per-block CRC, the corner markers, the sync lattice and
(in colour) the calibration patches have all already been paid for. Nothing further is deducted.

| Cell size | A4 black | A4 `cm` | A4 `cmy` | Letter black | Letter `cm` | Letter `cmy` |
|---|---|---|---|---|---|---|
| 254 µm — conservative | **66 kB** | 131 kB | 196 kB | 63 kB | 125 kB | 188 kB |
| 212 µm | 95 kB | 189 kB | 283 kB | 91 kB | 181 kB | 272 kB |
| 169 µm — balanced | **149 kB** | 296 kB | 444 kB | 142 kB | 283 kB | 424 kB |
| 127 µm — aggressive | **265 kB** | 525 kB | 788 kB | 253 kB | 504 kB | 756 kB |

Two things move the real number, both in your favour or your control:

- **Compression comes first (`--compression auto`)**, selecting the smallest of LZMA,
  Deflate, or stored — text and configuration files typically need far fewer sheets than
  the table implies. `deckle estimate` measures it on your actual input.
- **Cross-block parity adds sheets**, it does not shrink these figures. At the default
  20% that is one extra sheet in six, and unused slack on the final sheet is automatically
  converted into extra parity protection.

Start at 254 µm. It works on ordinary hardware and it is the default. The denser tiers
need a round trip on your own printer and scanner first — only 254 µm phone-photo hardware
tests have been run so far ([PROTOTYPE.md](docs/PROTOTYPE.md) §4.16–4.17), and
`deckle simulate` cannot tell you what your printer's dot gain is.

### Three ink modes

| | bits/cell | capacity | durability |
|---|---|---|---|
| `--ink k` (default) | 1 | 1× | **archival.** Fused carbon black; no known fading mechanism on a hundred-year scale |
| `--ink cm` | 2 | 2× | **middle.** Cyan and magenta only |
| `--ink cmy` | 3 | 3× | **least.** Adds yellow |

`--ink cm` exists because **yellow is the weak link twice over**: it is the least
lightfast ink in almost every set, and it is read in the blue channel, which is the
noisiest a scanner has. Leaving it out costs a third of the colour gain and removes the
plane most likely to fail first — measured, it is untouched by any amount of
blue-channel noise or yellow fade, and tolerates half again as much ink crosstalk as
`cmy`.

Three bits is the ceiling, not four. An RGB scanner takes three measurements and cannot
separate a fourth ink plane, so black stays reserved for the corner markers, the sync
lattice and the descriptor — which is also what lets a colour page be located and
identified before any colour calibration exists.

Colour of any kind is **not rated for long-term storage**, is never the default, and has
to be asked for by name. If you cannot say when you will next re-print the archive, use
black.

## Configurable

Every knob has a safe default, and changing nothing gives a safe result.

```
--paper A4 | Letter | Legal | A3 | WxH    --cell 254               cell size in µm
--margin 12.7                             --dpi 600                render resolution
--ecc L | M | Q | H                       --parity 0.20            cross-block parity
--compression auto | deflate | lzma | none                         (default auto)
--ink k | cm | cmy                        --format-version 1 | 2   (default 2)
--index auto | always | never             --title NAME             index sheet metadata
--passphrase-env VAR / --encrypt          --redact-index           age encryption
--no-bootstrap                            --format png | pdf | both
--landscape
```

Both `deckle decode` and `reference/dkl_ref.py` automatically decode both format v2
(`0x0200`/`0x0210`) and legacy format v1 (`0x0100`/`0x0110`) pages with no flags.

## Robust

Every figure below is verified by the software degradation harness (ECC Q, 254 µm; blur
and dot gain are in cell widths, so they mean the same thing at any density). 2D
cell-grid equalization, GMD + Chase-II soft decoding, and v2 `2×4` byte-tile interleaving
push optical and localized-burst resilience well past raw Sauvola decoding:

| | black | `cm` | `cmy` |
|---|---|---|---|
| Gaussian blur | 0.55 cells | 0.40 cells | 0.40 cells |
| Additive noise | 40 grey levels | 40 | 40 |
| Dot gain / erosion | 0.35 / 0.40 cells | — | — |
| Illumination gradient | 80% | 60% | 60% |
| Fold lines | 24+ | 8 | 8 |
| Speckle | 2000 blobs | 2000 | 2000 |
| Stain | 40% of page width | — | — |
| Missing full-width strip | 10% of page height | — | — |
| Rotation, mirroring | any angle, either handedness | same | same |
| Page warp (curl, lens distortion) | 7.5 cells, measured on a real photo | per-channel RGB warp | per-channel RGB warp |
| A whole sheet destroyed | yes, at sufficient parity | same | same |
| Ink crosstalk (non-ideal inks) | — | 0.6 | 0.4 |
| Per-plane misregistration | — | 0.6 cells | 0.6 cells |
| Blue-channel noise | — | **immune** | degrades |
| Yellow faded away | — | **not used** | rebuilt from parity |
| An ink faded away | — | rebuilt at 100% parity | rebuilt at 50% parity |
| Scanned in greyscale | — | refused by name | refused by name |

## What it's for

Which of your files still exist after the electronics are gone? Not a failed disk — that
is what backups are for — but a house fire that takes the NAS and the laptop, a flood, a
lightning strike, a severe geomagnetic storm, or twenty years passing with nothing left
that can read the medium.

Paper is not clever, but it is passive: no semiconductors to damage, no charge to lose,
no controller firmware to become unobtainable. Microfiche is denser and proven, but
creating and reading it needs specialised equipment. Deckle's bet is that the whole
recovery stack should be things anyone can buy, switch off and put in a drawer — **a
flatbed scanner, a phone with a QR app, and Python** — and that the decoder should travel
with the data, printed on the last two sheets.

The trade is capacity. Tens to low hundreds of kilobytes per sheet: not a file server,
but enough for the password vault, the keys, the radio plan, the pump setpoints and the
deeds. Photos and disk images belong on offline drives; paper holds the root of trust.

Two situations, and they want different settings:

- **[Long-term archival](docs/USE-CASE-ARCHIVAL.md)** — the machines are gone, unpowered
  or unreadable. Black toner, enough parity to lose a whole sheet, an index sheet, and a
  2-sheet bootstrap page so the paper outlives the software.
- **[Carrying data through a device inspection](docs/USE-CASE-TRANSPORT.md)** — the
  machine can be examined, imaged or kept, and the material still has to arrive. Colour
  for the capacity, because inks fading over decades does not matter to something that
  lives a week. Opaque, not hidden — and the encryption is doing all the work.

**[docs/USE-CASES.md](docs/USE-CASES.md)** is the shared reference: what to put on paper,
sizing, settings, storage, and limits.

## Using it

```bash
cargo build --release
./target/release/deckle estimate ./vault --cell 169 --parity 0.3
./target/release/deckle encode   ./vault --out pages --parity 0.6 --title "Vault 2026"
./target/release/deckle inspect  pages/index-001.png
./target/release/deckle decode   pages/index-*.png pages/page-*.png --out recovered

# Optional standard age passphrase encryption (auto-redacts Index Sheet filenames):
DECKLE_PASS="your-passphrase" ./target/release/deckle encode ./vault \
  --out encrypted-pages --passphrase-env DECKLE_PASS
```

Or, from the paper alone, with nothing installed:

```bash
python3 dkl_ref.py scan-*.png -o recovered
```

`deckle simulate FILE --degrade blur=0.3,folds=2,stain=0.1` runs the whole loop in memory
against a damage model, which is how the numbers above were measured.

Pure Rust, no `unsafe`, no C-sys dependencies in `deckle-core`. Builds and tested on
Linux, macOS, and Windows.

**An archive can be read back without Deckle**, and that has been demonstrated rather
than asserted: the QR symbols on the bootstrap page were read with Apple Vision, which
knows nothing about this project; the recovered programs matched the SHA-256 printed
beside them, were byte-identical to the files in `reference/`, and then rebuilt a
three-sheet archive with one sheet destroyed. CI repeats the check on every commit with
an independent QR decoder.

## Documentation

- **[docs/FORMAT.md](docs/FORMAT.md)** — normative bit-level specification for v1/v2
  pages, `DKL1` stream, `DKLP` descriptor, `DKLI1` Index Sheet, and `DKLB` partial recovery.
- **[docs/PLAN.md](docs/PLAN.md)** — original planning and architecture: decisions with
  rationale, interfaces, capacity estimates, test matrix, risks, and §18 ("Chroma").
- **[docs/PROTOTYPE.md](docs/PROTOTYPE.md)** — engineering findings, hardware tests,
  and measured survival limits.

## Layout

```
crates/deckle-core/   layout engine, v1/v2 encoder & decoder, FEC, index, bootstrap, crypto
crates/deckle-cli/    the deckle binary
crates/deckle-queue/  persistent mass print queue & native macOS/Windows print spooler backends
crates/deckle-ffi/    UniFFI bindings for Android Kotlin/JNI & native apps
apps/desktop/         macOS & Windows Tauri v2 desktop app (mass print queue, scan & recover)
apps/android/         Android Kotlin + Jetpack Compose + CameraX offline app (APK)
reference/            dkl_ref.py and dkl_fec.py - printed on every bootstrap page
docs/                 format specification, architecture plan, use cases, prototype notes
```

## Roadmap

- **Phase 0 on real hardware** — full printer/scanner density ladder measurements across
  B&W laser, colour laser, pigment inkjet, and commodity flatbeds/phones.
- **QR as a first-class bulk symbology** for tiny payloads and low-light camera capture.
- **Store & F-Droid distribution** for signed macOS `.dmg`, Windows `.msi`, and Android `.apk`.

**Contributions are very welcome** — especially Phase 0 measurements from real printers
and scanners. Open an issue or a pull request. The format, the plan and every measured
number are in `docs/`, and `cargo test` runs the whole software loop cleanly.

## Licence

MIT — see [LICENSE](LICENSE). The reference programs printed on every bootstrap page
carry the same licence in their own headers, so whoever recovers them decades from now
can see they are free to use.
