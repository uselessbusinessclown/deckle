# Deckle Bit-Level Format Specification (`v1` / `v2`)

This document is the normative bit-level specification for Deckle paper archives.
A conforming decoder can be implemented from this document alone without consulting
the Rust source.

All multi-byte integers are **little-endian** unless stated otherwise. All bit indices
within a byte are **MSB-first** (`bit 0 = 0x80`, `bit 7 = 0x01`).

---

## 1. Format Versions

| `format_version` (`u16`) | Name | Descriptor Strip | Block Frame | Cell Interleave | Ink Planes |
|---|---|---|---|---|---|
| `0x0100` | v1 mono | `85 × 24` data (`91 × 30` block, 4 corner markers) | 8-byte header (`index[3]`, `flags[1]`, `crc32c[4]`) | Per-band bit affine | Black (`K`) |
| `0x0110` | v1 colour | `85 × 24` data (`91 × 30` block, 4 corner markers) | 8-byte header | Per-band, per-plane bit affine | `CM` (`0b011`) or `CMY` (`0b111`) |
| `0x0200` | **v2 mono** (default) | `255 × 8` data (`263 × 16` block, 1-cell quiet ring, 6 markers) | 4-byte header (`crc32c[4]`; implicit `index`/`flags`) | Per-band `2 × 4` byte-tile affine | Black (`K`) |
| `0x0210` | **v2 colour** | `255 × 8` data (`263 × 16` block, 1-cell quiet ring, 6 markers) | 4-byte header (`crc32c[4]`; implicit `index`/`flags`) | Per-band, per-plane `2 × 4` byte-tile affine | `CM` (`0b011`) or `CMY` (`0b111`) |

A conforming v2 decoder MUST automatically recognize and decode `0x0100`, `0x0110`,
`0x0200`, and `0x0210` without user-supplied flags. A mono-only archival reference
decoder (`dkl_ref.py`) MUST decode `0x0100` and `0x0200` and refuse `ink_planes != 0`
with an explicit error message rather than misreading the page.

---

## 2. Primitives

### 2.1 GF(2^8) Arithmetic & Reed–Solomon

- Finite field: $\mathrm{GF}(2^8)$ defined by primitive polynomial $x^8 + x^4 + x^3 + x^2 + 1$ (`0x11D`), generator $\alpha = 2$.
- Codeword length: $N = 255$ bytes.
- Generator polynomial for `nsym = N - k` parity bytes:
  $$g(x) = \prod_{i=0}^{\text{nsym}-1} (x - \alpha^i)$$
- Systematic encoding: message polynomial $m(x)$ occupies bytes `0..k`, followed by `nsym` parity bytes `k..255` equal to the remainder of $m(x) \cdot x^{\text{nsym}} \bmod g(x)$.
- ECC levels:
  - `L`: `k = 239`, `nsym = 16` (corrects 8 byte errors or 16 erasures)
  - `M`: `k = 223`, `nsym = 32` (corrects 16 byte errors or 32 erasures)
  - `Q` (default): `k = 191`, `nsym = 64` (corrects 32 byte errors or 64 erasures)
  - `H`: `k = 159`, `nsym = 96` (corrects 48 byte errors or 96 erasures)
  - Descriptor strip: `k = 127`, `nsym = 128` (corrects 64 byte errors or 128 erasures)

### 2.2 CRC-32C (Castagnoli)

- Reflected polynomial `0x82F63B78`, initial value `0xFFFFFFFF`, final XOR `0xFFFFFFFF`.
- Standard check value: `crc32c(b"123456789") == 0xE3069283`.

### 2.3 Whitener (`xorshift64*`)

Used to ensure ~50% ink density across both the descriptor strip and payload grid:

```text
state = (seed ^ 0x9E3779B97F4A7C15) & 0xFFFFFFFFFFFFFFFF
next_u64():
  x = state
  x ^= (x << 13) & 0xFFFFFFFFFFFFFFFF
  x ^= (x >> 7)
  x ^= (x << 17) & 0xFFFFFFFFFFFFFFFF
  state = x
  return (x * 0x2545F4914F6CDD1D) & 0xFFFFFFFFFFFFFFFF
```

Each 64-bit word yields 64 bits LSB-first (`(word >> bit_idx) & 1`).

- Descriptor strip seed: `WHITEN_SEED_DESC = 0x0DEC1E5C0DE5C001`.
- Data grid seed for page `page_index`: `WHITEN_SEED_DATA ^ page_index` where `WHITEN_SEED_DATA = 0x0DEC1E5DA7A00001`.

---

## 3. Document Stream (`DKL1`), Compression & Encryption

### 3.1 Plaintext Stream (`DKL1`)

```text
off  size  field
  0     4  magic           "DKL1"
  4     2  stream_version  0x0100 (u16 LE)
  6    16  doc_uuid        first 16 bytes of SHA-256 over concat(name_utf8 || sha256(file_bytes))
 22     8  created_unix    i64 LE (0 for deterministic encodes)
 30     2  file_count      u16 LE (N)
 --- repeated N times ---
        2  name_len        u16 LE (L)
        L  name_utf8       UTF-8 relative path using '/' separators (no leading '/', no '..')
        8  file_size       u64 LE (S)
       32  file_sha256     SHA-256 of raw file bytes
 --- repeated N times ---
        S  file_bytes      raw bytes of each file in manifest order
```

No trailing bytes are permitted after the last file's payload. `plain_sha256` is the
SHA-256 of the entire `DKL1` stream; its first 8 bytes travel as `plain_sha256_pre`
in every page descriptor.

### 3.2 Compression

Applied to the entire `DKL1` stream before encryption (if any) and chunking:

| `compression` (`u8`) | Codec | Notes |
|---|---|---|
| `0` | `none` | Stored verbatim (auto-selected when compression does not reduce size) |
| `1` | `deflate` | Raw RFC 1951 deflate stream (no zlib/gzip wrapper; `zlib.decompressobj(-15)`) |
| `2` | reserved (`zstd`) | Reserved per PLAN.md §12.1 |
| `3` | `lzma` | Legacy `.lzma` (`FORMAT_ALONE`, 13-byte header + LZMA stream; Python stdlib `lzma.decompress`) |

### 3.3 Encryption (`encryption` byte)

| `encryption` (`u8`) | Scheme | Notes |
|---|---|---|
| `0` | `none` | Unencrypted compressed stream |
| `1` | `age-scrypt` | Standard `age` scrypt-passphrase ciphertext wrapping the compressed stream (`age -d` compatible). Encrypted before chunking and FEC so parity protects ciphertext. |

---

## 4. Cross-Block Erasure FEC & Block Sequence

The compressed (and optionally encrypted) byte stream of length `payload_len` is split
into `total_data_blocks = max(ceil(payload_len / block_payload), 1)` zero-padded blocks
of `block_payload` bytes (`rs_k - 8` in v1; `rs_k - 4` in v2).

### 4.1 Cauchy Systematic RS over GF(2^8)

- Blocks are partitioned into `groups = ceil(total_data_blocks / group_data)` groups,
  with `group_data + group_parity <= 255`.
- When colour planes `P in {2, 3}` are active and `group_parity > 0`, `groups` is
  chosen coprime to `P` so no FEC group aliases onto a single ink plane.
- For group `g` with `dn` data blocks `D[0..dn]` and `gp = group_parity` parity blocks:
  - Parity block `i` (`0 <= i < gp`), byte offset `k`:
    $$P_i[k] = \bigoplus_{j=0}^{dn-1} C(i, j, gp) \cdot D_j[k]$$
    where $C(i, j, gp) = ((i \bmod 256) \oplus ((gp + j) \bmod 256))^{-1}$ in $\mathrm{GF}(2^8)$.
- Data blocks carry indices `0 .. total_data_blocks - 1` (`flags = 0x00`).
- Parity block `j` of group `g` carries index `total_data_blocks + g * gp + j` (`flags = 0x01`).

### 4.2 Deterministic Printed Block Sequence (`sequence_block_map`)

Blocks are interleaved across FEC groups in round-robin time steps `t = 0 .. longest - 1`
(where `longest = max_g(dn_g) + gp`):

```text
for t in 0..longest:
  for g in 0..groups:
    if t < dn_g:
      emit (g * group_data + t, flags=0x00)
    else if t - dn_g < gp:
      emit (total_data_blocks + g * gp + (t - dn_g), flags=0x01)
```

Total printed blocks `total_blocks = total_data_blocks + groups * gp`.
Sheet `pi` (`0 <= pi < page_count`) carries the half-open slice:
- `seq_start = floor(pi * total_blocks / page_count)`
- `seq_end   = floor((pi + 1) * total_blocks / page_count)`
- `block_count = seq_end - seq_start`

Unused codeword slots on a page carry deterministic filler (`flags = 0x02`, `index = 0x00FFFFFF` in v1; ignored via `block_count` in v2).

---

## 5. Block Framing

- **v1 (`0x0100`, `0x0110`), `BLOCK_HEADER = 8`:**
  - `bytes 0..3`: `block_index` (`u24` LE)
  - `byte 3`: `flags` (`0x00` data, `0x01` parity, `0x02` filler)
  - `bytes 4..8`: `crc32c(bytes[0..4] || payload)` (`u32` LE)
  - `bytes 8..k`: `payload` (`k - 8` bytes)
  - `bytes k..255`: RS parity (`255 - k` bytes)

- **v2 (`0x0200`, `0x0210`), `BLOCK_HEADER_V2 = 4`:**
  - `bytes 0..4`: `crc32c(index_le[0..3] || flags || payload)` (`u32` LE)
  - `bytes 4..k`: `payload` (`k - 4` bytes)
  - `bytes k..255`: RS parity (`255 - k` bytes)
  - `(index, flags)` are derived deterministically from the page descriptor (`seq_start`, `block_count`, `total_data_blocks`, `fec_data_blocks`, `fec_parity_blocks`) and `codeword_order(bands, planes)`. Because CRC-32C binds `(index, flags)`, any slot mismatch or RS mis-correction is rejected with $2^{-32}$ false-accept probability.

---

## 6. Page Descriptor (`DKLP`, 96 Bytes) & Strip Geometry

### 6.1 Descriptor Record (`96 bytes + 4-byte CRC-32C`, zero-padded to 127 bytes, RS(255,127))

```text
off  size  field
  0     4  magic             "DKLP"
  4     2  format_version    0x0100 | 0x0110 | 0x0200 | 0x0210
  6     2  symbology_id      1 (native raster)
  8    16  doc_uuid
 24     8  plain_sha256_pre  first 8 bytes of SHA-256(DKL1)
 32     2  page_index        0-based data page index
 34     2  page_count        total data pages
 36     2  cell_um           printed cell pitch in micrometres
 38     2  grid_cols         total cell columns
 40     2  grid_rows         total cell rows
 42     1  sync_period       32 cells
 43     1  fid_cells         corner finder square side in cells (9 * fid_unit)
 44     4  interleave_seed   u32 page interleave seed
 48     4  reserved          0
 52     1  rs_n              255
 53     1  rs_k              239 | 223 | 191 | 159
 54     1  block_payload     rs_k - 8 (v1) or rs_k - 4 (v2)
 55     4  seq_start         offset into sequence_block_map for this sheet
 59     2  block_count       number of real blocks on this sheet
 61     1  compression       0=none, 1=deflate, 3=lzma
 62     1  encryption        0=none, 1=age-scrypt
 63     1  fec_scheme        0=none, 1=rs8_cauchy
 64     4  fec_data_blocks   group_data
 68     4  fec_parity_blocks group_parity
 72     4  total_data_blocks total data blocks in document
 76     4  total_blocks      total data + parity blocks in document
 80     4  payload_len       compressed/encrypted byte length
 84     1  ink_planes        0=K, 0b011=CM, 0b111=CMY
 85     1  cal_period        0 (mono) or 64 (colour)
 86     1  cal_patch_cells   0 (mono) or 4 (colour)
 87     1  plane_reg_spec    0 (mono) or 1 (colour corner strips)
 88     2  render_dpi        nominal device dpi (e.g. 600)
 90     1  provenance        0=blind, 1=ladder, 2=roundtrip
 91     1  flags             reserved (0)
 92     2  band_rows         interleave band height in cell rows
 94     2  reserved          0
```

Bytes `96..100` carry `crc32c(bytes[0..96])` (`u32` LE); bytes `100..127` are `0x00`;
bytes `127..255` are RS(255,127) parity.

### 6.2 Descriptor Strip Placement

Let $W_f = (\text{cols} - \text{fid\_cells}) \cdot \text{cell\_mm}$ be the horizontal distance
between the TL and TR fiducial centres (`u = 0` to `u = 1`).

- Strip cell pitch: $d_s = W_f / \text{units\_across}$ (`263.0` in v2, `272.0` in v1).
- Clearance above fiducial centre row: $\text{gap} = 4.5 \cdot (\text{fid\_unit\_mm} / d_s) + 2.0$ strip cells.
- Strip left edge aligns with the TL fiducial centre (`u = 0`); top edge sits at
  $\text{fid\_centre\_y} - (\text{block\_rows} + \text{gap}) \cdot d_s$.
- **v2 (`263 × 16` block):** six `3 × 3` solid black markers at `(0,0)`, `(130,0)`, `(260,0)`,
  `(0,13)`, `(130,13)`, `(260,13)`; 1-cell white quiet ring; `255 × 8` whitened data bits at
  offset `(4, 4)` (`2040 bits = 255 bytes`, row-major, MSB-first).
- **v1 (`91 × 30` block):** four `3 × 3` solid black corner markers at `(0,0)`, `(88,0)`,
  `(0,27)`, `(88,27)`; `85 × 24` whitened data bits at offset `(3, 3)`.

---

## 7. Data Grid Geometry, Structure & Interleaving

### 7.1 Physical Geometry

- Cell pitch is an exact integer multiple $n$ of device dots at `render_dpi`:
  $\text{cell\_mm} = n \cdot 25.4 / \text{render\_dpi}$.
- Header band height: `0.070 * data_w + 1.0` mm (v2); `max(0.095 * data_w + 6.0, 25.0)` mm (v1).
- Corner finder unit: `fid_unit = max(round(data_w / (280 * cell_mm)), 3)` cells;
  `fid_cells = 9 * fid_unit`.
- Three `7 × 7`-unit QR-style `1:1:3:1:1` finders inside a 1-unit white ring at TL, TR, BL;
  one solid `5 × 5`-unit black square inside a 2-unit white ring at BR.
- Sync marks: `4 × 4` reserved squares (`2 × 2` black core inside 1-cell white ring) at
  `(sx, sy)` where `sx % 32 == 0`, `sy % 32 == 0`, not overlapping corner squares or colour registration strips.
- Colour mode additions (`ink_planes != 0`):
  - Per-plane registration strips (`4 * fid_unit` wide) beside each corner square holding `2 × 2`-unit marks for each active plane.
  - Calibration patches: `4 × 4` squares at `(16 + 64i, 16 + 64j)` cycling through states `0..2^planes - 1`.
- Optional human-readable micro-footer printed in K-only ink inside the bottom margin
  (`grid_bottom_mm + 2.5 mm`), strictly outside the cell grid and quiet zone.

### 7.2 Banded Interleaving & Slot Ordering

- **v1 bit interleaving:** Horizontal bands of `band_rows` cell rows. Within band `bi`
  having `C` unreserved cells, `a = choose_a(C)` (coprime to `C` near $C / \varphi$),
  `b = (seed + bi * 7919) % C`. Raster cell index `p` maps to `pp = (a * p + b) % C`.
  If `pp < per_plane * 255 * 8`, bit goes to codeword `first_cw + plane * per_plane + (pp % per_plane)`,
  bit index `pp / per_plane`.
- **v2 `2 × 4` byte-tile interleaving:** Band height is a multiple of 4 (`band_rows` in `96..=160`).
  Each aligned `2 × 4` cell tile `(tx, ty)` with all 8 cells unreserved carries **1 GF(2^8) symbol**
  (bits `0..7` in row-major `(dy in 0..4, dx in 0..2)` order, MSB-first, XORed with the whitener).
  Within band `bi` having `T` free tiles, `a = choose_a(T)` and `b = (seed + bi * 7919) % T`
  (or `plane_offset(seed, bi, plane, T)` in colour mode). Tile index `ti` maps to
  `pp = (a * ti + b) % T`; if `pp < per_plane * 255`, symbol goes to codeword
  `first_cw + plane * per_plane + (pp % per_plane)`, symbol index `pp / per_plane`.
- **Codeword slot order (`codeword_order`):** Round-robin across `(slot_within_band, band, plane)`
  so consecutive blocks in `sequence_block_map` spread across all bands and all active ink planes.

---

## 8. Human- & Machine-Readable Index Sheet (`DKLI1`)

Multi-page or multi-file jobs emit black-only cover sheet(s) `index-001.png .. index-K.png`
(and PDF leading pages) plus on-disk sidecars `index.json` / `index.txt`.

- **Human section:** Job title, `doc_uuid`, volume `V/M`, full `plain_sha256`, format/ECC/ink/archival class,
  sheet accounting (`Index + Data + Bootstrap`), loss tolerance, paginated file table (redacted when
  encrypted or `--redact-index`), and a per-sheet print/scan checklist grouped by print batch.
- **Machine section (`DKLI1` QR):**
  - Canonical UTF-8 JSON (`schema: "deckle.index.v1"`) compressed with raw RFC 1951 Deflate,
    encoded with Base45 alphanumeric alphabet, prefixed with `DKLI1:`, split into `0.4 mm` QR
    tiles (with printed SHA-256 of the JSON payload).
  - Decodable by Deckle CLI/desktop/Android apps or any commodity QR reader + `unpack.py`.
  - Contains `doc_uuid`, `job_id`, `title`, `volume`, `format_version`, `ink`, `compression`,
    `encryption`, `plain_sha256`, `geometry`, `fec`, per-sheet descriptor CRCs (`sheets[]`),
    and `files[]` (empty with `"redacted": true` when encrypted/redacted).
- **Decoder isolation:** Index sheets contain no `DKLP` data grid and are cleanly skipped by
  data-page decoders (`deckle decode` / `dkl_ref.py`); losing the Index Sheet never affects
  recoverability of data sheets.

---

## 9. Partial Recovery Block File (`DKLB`)

Emitted by `dkl_ref.py --blocks blocks.bin` and consumed by `dkl_fec.py`:

```text
off  size  field
  0     4  magic              "DKLB"
  4     4  total_data_blocks  u32 LE
  8     4  total_blocks       u32 LE
 12     4  fec_data_blocks    u32 LE
 16     4  fec_parity_blocks  u32 LE
 20     8  payload_len        u64 LE
 28     1  block_payload      u8
 29     1  compression        u8 (0=none, 1=deflate, 3=lzma)
 30     8  plain_sha256_pre
 38     4  present_count      u32 LE (M)
 --- repeated M times ---
        4  block_index        u32 LE
        1  flags              u8
        B  payload            block_payload bytes
```
