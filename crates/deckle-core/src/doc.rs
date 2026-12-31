//! The document pipeline (PLAN.md section 11.1).
//!
//! compress -> chunk -> cross-block FEC -> frame -> lay out -> symbol encode,
//! and its inverse. `plan` is the capacity oracle; `estimate` is `plan` with the
//! compression measured but nothing rendered, which is what makes the estimator
//! and the encoder incapable of disagreeing.

use crate::block::{Block, FLAG_PARITY};
use crate::descriptor::*;
use crate::fec;
use crate::layout::*;
use crate::raster;
use crate::sha256::sha256;
use std::io::Write;

pub const DOC_MAGIC: &[u8; 4] = b"DKL1";

#[derive(Clone, Debug)]
pub struct FileEntry {
    pub name: String,
    pub data: Vec<u8>,
}

/// Normalize a file path for archive storage or extraction: uses `/` separators,
/// strips leading `/` or `./`, and rejects `..`, NUL bytes, empty paths, and
/// Windows drive prefixes so multi-directory archives extract safely everywhere.
pub fn sanitize_rel_path(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.contains('\0') {
        return None;
    }
    let norm = raw.replace('\\', "/");
    let mut parts = Vec::new();
    for seg in norm.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." || seg.contains(':') {
            return None;
        }
        parts.push(seg);
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

/// Serialise the manifest and file bodies into the pre-compression stream.
pub fn build_plain_stream(files: &[FileEntry]) -> (Vec<u8>, [u8; 16]) {
    let mut ident = Vec::new();
    for f in files {
        ident.extend_from_slice(f.name.as_bytes());
        ident.extend_from_slice(&sha256(&f.data));
    }
    let idh = sha256(&ident);
    let mut uuid = [0u8; 16];
    uuid.copy_from_slice(&idh[..16]);

    let mut s = Vec::new();
    s.extend_from_slice(DOC_MAGIC);
    s.extend_from_slice(&FORMAT_VERSION_V1.to_le_bytes());
    s.extend_from_slice(&uuid);
    s.extend_from_slice(&0i64.to_le_bytes()); // creation time: zero keeps encodes reproducible
    s.extend_from_slice(&(files.len() as u16).to_le_bytes());
    for f in files {
        let nb = f.name.as_bytes();
        s.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        s.extend_from_slice(nb);
        s.extend_from_slice(&(f.data.len() as u64).to_le_bytes());
        s.extend_from_slice(&sha256(&f.data));
    }
    for f in files {
        s.extend_from_slice(&f.data);
    }
    (s, uuid)
}

pub fn parse_plain_stream(s: &[u8]) -> Option<Vec<FileEntry>> {
    if s.len() < 32 || &s[0..4] != DOC_MAGIC {
        return None;
    }
    let mut o = 30usize;
    let n = u16::from_le_bytes(s.get(o..o + 2)?.try_into().ok()?) as usize;
    o += 2;
    let mut meta = Vec::with_capacity(n.min(1024));
    for _ in 0..n {
        let next = o.checked_add(2)?;
        let nl = u16::from_le_bytes(s.get(o..next)?.try_into().ok()?) as usize;
        o = next;
        let next = o.checked_add(nl)?;
        let name = String::from_utf8(s.get(o..next)?.to_vec()).ok()?;
        o = next;
        let next = o.checked_add(8)?;
        let size_u64 = u64::from_le_bytes(s.get(o..next)?.try_into().ok()?);
        let size = usize::try_from(size_u64).ok()?;
        o = next;
        let next = o.checked_add(32)?;
        let hash: [u8; 32] = s.get(o..next)?.try_into().ok()?;
        o = next;
        meta.push((name, size, hash));
    }
    let mut out = Vec::with_capacity(meta.len());
    for (name, size, hash) in meta {
        let next = o.checked_add(size)?;
        let data = s.get(o..next)?.to_vec();
        o = next;
        if sha256(&data) != hash {
            return None;
        }
        out.push(FileEntry { name, data });
    }
    if o != s.len() {
        return None;
    }
    Some(out)
}

pub fn deflate(data: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::best());
    e.write_all(data).expect("in-memory deflate");
    e.finish().expect("in-memory deflate")
}

pub fn inflate(data: &[u8]) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut d = flate2::read::DeflateDecoder::new(data);
    let mut out = Vec::new();
    d.read_to_end(&mut out).ok()?;
    Some(out)
}

/// Compress into the standard `.lzma` (`FORMAT_ALONE`) container, which Python 3's
/// standard library `lzma.decompress` reads directly with no external dependencies.
pub fn lzma_compress(data: &[u8]) -> Vec<u8> {
    let mut opts = lzma_rust2::LZMA2Options::with_preset(6);
    opts.dict_size = data.len().next_power_of_two().clamp(4096, 8 * 1024 * 1024) as u32;
    let mut out = Vec::new();
    let mut w = lzma_rust2::LZMAWriter::new(&mut out, &opts, true, false, Some(data.len() as u64))
        .expect("in-memory lzma");
    w.write_all(data).expect("in-memory lzma");
    w.finish().expect("in-memory lzma");
    out
}

pub fn lzma_decompress(data: &[u8]) -> Option<Vec<u8>> {
    use std::io::Read;
    // Cap decoder dictionary memory at 128 MiB against malformed headers.
    let mut r = lzma_rust2::LZMAReader::new_mem_limit(data, 128 * 1024, None).ok()?;
    let mut out = Vec::new();
    r.read_to_end(&mut out).ok()?;
    Some(out)
}

// ------------------------------------------------------------------ planning

#[derive(Clone, Debug)]
pub struct DocPlan {
    pub geo: PageGeometry,
    pub payload_len: usize,
    pub blocks_per_page: usize,
    pub payload_per_block: usize,
    pub data_blocks: usize,
    pub group_data: usize,
    pub group_parity: usize,
    pub groups: usize,
    pub parity_blocks: usize,
    pub total_blocks: usize,
    pub pages: usize,
    /// Blocks actually placed on the fullest sheet.
    ///
    /// Sheets carry `floor(total / pages)` or `ceil(total / pages)` blocks so
    /// no sheet is disproportionately heavy.
    pub blocks_per_sheet: usize,
}

impl DocPlan {
    /// Half-open block range in the printed sequence assigned to `page_index`.
    /// Distributes `total_blocks` across `pages` so sheets differ by at most 1 block.
    pub fn sheet_block_range(&self, page_index: usize) -> (usize, usize) {
        let start = (page_index as u64 * self.total_blocks as u64 / self.pages as u64) as usize;
        let end = ((page_index + 1) as u64 * self.total_blocks as u64 / self.pages as u64) as usize;
        (start, end)
    }

    /// Exact number of arbitrary whole sheets that may be destroyed or missing
    /// while every FEC group still retains enough blocks to reconstruct.
    pub fn sheet_loss_tolerance(&self) -> usize {
        if self.group_parity == 0 || self.pages <= 1 {
            return 0;
        }
        let mut hits = vec![vec![0usize; self.pages]; self.groups];
        let per_group: Vec<usize> = (0..self.groups)
            .map(|g| {
                let ds = g * self.group_data;
                let de = ((g + 1) * self.group_data).min(self.data_blocks);
                (de - ds) + self.group_parity
            })
            .collect();
        let longest = per_group.iter().copied().max().unwrap_or(0);
        let mut seq_idx = 0usize;
        let mut page = 0usize;
        let mut page_end = self.sheet_block_range(0).1;
        for t in 0..longest {
            for g in 0..self.groups {
                if t < per_group[g] {
                    while seq_idx >= page_end && page + 1 < self.pages {
                        page += 1;
                        page_end = self.sheet_block_range(page).1;
                    }
                    hits[g][page] += 1;
                    seq_idx += 1;
                }
            }
        }
        debug_assert_eq!(seq_idx, self.total_blocks);

        let mut max_k = self.pages - 1;
        for group_hits in &mut hits {
            group_hits.sort_unstable_by(|a, b| b.cmp(a));
            let mut acc = 0usize;
            let mut k = 0usize;
            for &h in group_hits.iter() {
                if acc + h <= self.group_parity {
                    acc += h;
                    k += 1;
                } else {
                    break;
                }
            }
            max_k = max_k.min(k);
        }
        max_k
    }
}

/// Plan the sheet layout for a payload of known length. This is the only place
/// sheet counts are computed.
pub fn plan(cfg: &Config, payload_len: usize) -> Result<DocPlan, LayoutError> {
    if !cfg.parity_ratio.is_finite() || cfg.parity_ratio < 0.0 {
        return Err(LayoutError::InvalidConfig(
            "parity ratio must be a non-negative finite number".into(),
        ));
    }
    let geo = PageGeometry::plan(cfg)?;
    let per_block = geo.payload_per_block();
    let blocks_per_page = geo.codewords;
    let data_blocks = payload_len.div_ceil(per_block).max(1);

    let ratio = cfg.parity_ratio.clamp(0.0, 2.0);
    let planes = cfg.ink_planes.count();
    let (group_data, mut group_parity, groups, mut parity_blocks) = if ratio <= 0.0 {
        (data_blocks.max(1), 0, 1, 0)
    } else {
        // GF(256) caps a group at 255 blocks including parity, so split and stripe.
        let mut max_data = ((fec::MAX_GROUP as f64) / (1.0 + ratio)).floor() as usize;
        max_data = max_data.clamp(1, fec::MAX_GROUP - 1);
        // Guard floating-point rounding (e.g. ratio = 0.275 -> 200 + ceil(55.0+eps) = 256).
        while max_data > 1
            && max_data + ((max_data as f64 * ratio).ceil() as usize).max(1) > fec::MAX_GROUP
        {
            max_data -= 1;
        }
        let mut groups = data_blocks.div_ceil(max_data);
        // Blocks stripe across the parity groups with period `groups`, and across
        // the ink planes with period `planes`. If those share a factor the two
        // interleavers alias: at nine groups and three planes, every group landed
        // wholly in one ink, so losing that ink destroyed three groups outright
        // rather than costing every group a recoverable third. Keeping the
        // periods coprime costs at most one extra group.
        while gcd(groups, planes) != 1 {
            groups += 1;
        }
        let mut gd = data_blocks.div_ceil(groups);
        // Keep `groups == data_blocks.div_ceil(gd)` so every group is non-empty and
        // `encode`, `reassemble` and `dkl_fec.py` derive the exact same group count,
        // while keeping `groups` coprime to `planes` and `gd + gp <= MAX_GROUP`.
        loop {
            groups = data_blocks.div_ceil(gd);
            let gp = ((gd as f64 * ratio).ceil() as usize).max(1);
            if gd + gp <= fec::MAX_GROUP && (gcd(groups, planes) == 1 || gd == 1) {
                break (gd, gp, groups, gp * groups);
            }
            if gd == 1 {
                let gp = gp.min(fec::MAX_GROUP - 1);
                break (1, gp, groups, gp * groups);
            }
            gd -= 1;
        }
    };

    let pages = (data_blocks + parity_blocks)
        .div_ceil(blocks_per_page)
        .max(1);

    // Convert unused slack on the planned sheets into free cross-block parity
    // rather than filling it with random noise. Same sheet count, zero decode
    // overhead when undamaged, and substantially stronger loss resilience.
    if group_parity > 0 {
        let capacity = pages * blocks_per_page;
        let spare = capacity.saturating_sub(data_blocks + parity_blocks);
        let room_per_group = fec::MAX_GROUP.saturating_sub(group_data + group_parity);
        let extra_per_group = (spare / groups).min(room_per_group);
        if extra_per_group > 0 {
            group_parity += extra_per_group;
            parity_blocks = group_parity * groups;
        }
    }

    let total_blocks = data_blocks + parity_blocks;
    let blocks_per_sheet = total_blocks.div_ceil(pages);
    Ok(DocPlan {
        geo,
        payload_len,
        blocks_per_page,
        payload_per_block: per_block,
        data_blocks,
        group_data,
        group_parity,
        groups,
        parity_blocks,
        total_blocks,
        pages,
        blocks_per_sheet,
    })
}

fn gcd(mut a: usize, mut b: usize) -> usize {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a
}

#[derive(Clone, Debug)]
pub struct Estimate {
    pub input_bytes: usize,
    pub compressed_bytes: usize,
    pub compression: u8,
    pub usable_bytes_per_sheet: usize,
    pub cells_per_sheet: usize,
    pub structural_overhead: f64,
    pub plan: DocPlan,
    pub warnings: Vec<String>,
}

impl Estimate {
    pub fn data_sheets(&self) -> usize {
        self.plan.data_blocks.div_ceil(self.plan.blocks_per_page)
    }
    pub fn parity_sheets(&self) -> usize {
        self.plan.pages - self.data_sheets()
    }
}

fn build_estimate(input_bytes: usize, compression: u8, p: DocPlan) -> Estimate {
    let total_cells = p.geo.cols * p.geo.rows;
    let mut warnings = Vec::new();
    if p.pages > 200 {
        warnings.push(format!(
            "{} sheets is impractical; a denser cell size or a lower parity ratio would \
             cut this substantially, or this file may not belong on paper",
            p.pages
        ));
    }
    if p.parity_blocks > 0 && p.pages < 2 {
        warnings.push(
            "the archive fits on one sheet, so cross-block parity protects against damage \
             but not against losing the sheet"
                .into(),
        );
    }
    Estimate {
        input_bytes,
        compressed_bytes: p.payload_len,
        compression,
        usable_bytes_per_sheet: p.geo.payload_bytes_per_page(),
        cells_per_sheet: total_cells,
        structural_overhead: 1.0 - p.geo.usable_cells as f64 / total_cells as f64,
        plan: p,
        warnings,
    }
}

/// Measure compression on the real input and plan the layout around it.
pub fn estimate(cfg: &Config, files: &[FileEntry]) -> Result<Estimate, LayoutError> {
    let (plainf, _) = build_plain_stream(files);
    let (payload, comp) = compress_stream_with(&plainf, cfg.compression);
    let p = plan(cfg, payload.len())?;
    let input_bytes = files.iter().map(|f| f.data.len()).sum();
    Ok(build_estimate(input_bytes, comp, p))
}

/// Compress with auto-selected best codec (`deflate` vs `lzma`), keeping raw if neither shrinks.
pub fn compress_stream(plain: &[u8]) -> (Vec<u8>, u8) {
    compress_stream_with(plain, CompressionMode::Auto)
}

/// Compress according to `mode`, skipping compression only when it does not
/// actually reduce the byte count.
pub fn compress_stream_with(plain: &[u8], mode: CompressionMode) -> (Vec<u8>, u8) {
    match mode {
        CompressionMode::None => (plain.to_vec(), COMPRESSION_NONE),
        CompressionMode::Deflate => {
            let z = deflate(plain);
            if z.len() < plain.len() {
                (z, COMPRESSION_DEFLATE)
            } else {
                (plain.to_vec(), COMPRESSION_NONE)
            }
        }
        CompressionMode::Lzma => {
            let z = lzma_compress(plain);
            if z.len() < plain.len() {
                (z, COMPRESSION_LZMA)
            } else {
                (plain.to_vec(), COMPRESSION_NONE)
            }
        }
        CompressionMode::Auto => {
            let defl = deflate(plain);
            let mut best = if defl.len() < plain.len() {
                (defl, COMPRESSION_DEFLATE)
            } else {
                (plain.to_vec(), COMPRESSION_NONE)
            };
            // On large already-compressed/encrypted blobs (>256 KiB where deflate
            // saved <0.5%), skip slower LZMA to keep estimation and encoding fast.
            let try_lzma = plain.len() <= 256 * 1024
                || (best.1 == COMPRESSION_DEFLATE
                    && (best.0.len() as f64) < plain.len() as f64 * 0.995);
            if try_lzma {
                let lz = lzma_compress(plain);
                if lz.len() < best.0.len() {
                    best = (lz, COMPRESSION_LZMA);
                }
            }
            best
        }
    }
}

// ------------------------------------------------------------------ encoding

pub struct EncodedPage {
    pub descriptor: Descriptor,
    /// One byte per cell: black-only pages use 0 or 1; colour pages carry the
    /// ink bits of `colour::INK_*`.
    pub cells: Vec<u8>,
    pub strip: Vec<bool>,
}

impl EncodedPage {
    /// Render at the profile's nominal dpi, in whichever ink mode it was built for.
    pub fn render(&self, geo: &PageGeometry) -> crate::bitmap::Scan {
        self.render_masked(geo).0
    }

    /// Render, and report where black ink went. The degradation harness needs
    /// that to model one ink fading without erasing the black structure too.
    pub fn render_masked(
        &self,
        geo: &PageGeometry,
    ) -> (crate::bitmap::Scan, Option<crate::bitmap::Gray>) {
        self.render_masked_titled(geo, None)
    }

    /// Render with an optional archive title stamped into the bottom-margin
    /// human-readable micro-footer (in pure K black ink, zero cell loss).
    pub fn render_masked_titled(
        &self,
        geo: &PageGeometry,
        title: Option<&str>,
    ) -> (crate::bitmap::Scan, Option<crate::bitmap::Gray>) {
        if geo.ink == InkPlanes::K {
            let mono: Vec<bool> = self.cells.iter().map(|&c| c != 0).collect();
            let mut img = raster::render(geo, &mono, &self.strip);
            raster::draw_page_footer(&mut img, geo, &self.descriptor, title);
            (crate::bitmap::Scan::grey(img), None)
        } else {
            let (mut rgb, mut k) = crate::colour::render_masked(geo, &self.cells, &self.strip);
            crate::colour::draw_page_footer(&mut rgb, &mut k, geo, &self.descriptor, title);
            (crate::bitmap::Scan::colour(rgb), Some(k))
        }
    }
}

pub struct Encoded {
    pub plan: DocPlan,
    pub pages: Vec<EncodedPage>,
    pub doc_uuid: [u8; 16],
    pub plain_sha256: [u8; 32],
}

impl Encoded {
    /// Build an `Estimate` directly from this encoded document without re-hashing
    /// or re-compressing the input files.
    pub fn estimate(&self, input_bytes: usize) -> Estimate {
        let comp = self
            .pages
            .first()
            .map(|p| p.descriptor.compression)
            .unwrap_or(COMPRESSION_NONE);
        build_estimate(input_bytes, comp, self.plan.clone())
    }
}

/// Streaming page-by-page encoder for large multi-page archives and mass print
/// queues. Holds only the framed data/parity blocks in memory and builds/renders
/// one sheet at a time on demand.
pub struct EncodeSession {
    pub plan: DocPlan,
    pub doc_uuid: [u8; 16],
    pub plain_sha256: [u8; 32],
    pub compression: u8,
    pub encryption: u8,
    pub format_version: FormatVersion,
    pub ink_planes: InkPlanes,
    pub render_dpi: u32,
    pub payload_len: usize,
    data: Vec<Block>,
    parity: Vec<Block>,
    /// Indices into `(is_parity, vec_index)` in printed sequence order.
    seq_order: Vec<(bool, usize)>,
    slot_order: Vec<usize>,
}

impl EncodeSession {
    pub fn new(
        cfg: &Config,
        files: &[FileEntry],
        passphrase: Option<&str>,
    ) -> Result<Self, LayoutError> {
        if files.len() > u16::MAX as usize {
            return Err(LayoutError::InvalidConfig(format!(
                "too many input files ({}); maximum is {}",
                files.len(),
                u16::MAX
            )));
        }
        for f in files {
            if f.name.len() > u16::MAX as usize {
                return Err(LayoutError::InvalidConfig(format!(
                    "filename '{}' exceeds 65535 bytes",
                    f.name
                )));
            }
        }
        let (plainf, uuid) = build_plain_stream(files);
        let plain_hash = sha256(&plainf);
        let (compressed, comp) = compress_stream_with(&plainf, cfg.compression);
        let (payload, enc_scheme) = match passphrase {
            Some(pass) => {
                let ct = crate::crypto::encrypt_passphrase(&compressed, pass)
                    .map_err(LayoutError::InvalidConfig)?;
                (ct, ENCRYPTION_AGE_SCRYPT)
            }
            None => (compressed, ENCRYPTION_NONE),
        };
        if payload.len() > u32::MAX as usize {
            return Err(LayoutError::InvalidConfig(
                "compressed payload exceeds 4 GiB descriptor limit".into(),
            ));
        }
        let p = plan(cfg, payload.len())?;
        if p.pages > u16::MAX as usize {
            return Err(LayoutError::InvalidConfig(format!(
                "archive requires {} pages; descriptor supports at most {}",
                p.pages,
                u16::MAX
            )));
        }
        if p.total_blocks >= crate::block::FILLER_INDEX as usize {
            return Err(LayoutError::InvalidConfig(format!(
                "archive requires {} blocks; 24-bit block index supports at most {}",
                p.total_blocks,
                crate::block::FILLER_INDEX - 1
            )));
        }
        if p.blocks_per_sheet > u16::MAX as usize {
            return Err(LayoutError::InvalidConfig(format!(
                "sheet holds {} blocks; descriptor supports at most {}",
                p.blocks_per_sheet,
                u16::MAX
            )));
        }
        let per = p.payload_per_block;

        let mut data: Vec<Block> = Vec::with_capacity(p.data_blocks);
        for i in 0..p.data_blocks {
            let mut buf = vec![0u8; per];
            let s = i * per;
            let e = ((i + 1) * per).min(payload.len());
            if s < payload.len() {
                buf[..e - s].copy_from_slice(&payload[s..e]);
            }
            data.push(Block {
                index: i as u32,
                flags: 0,
                payload: buf,
            });
        }

        let mut parity: Vec<Block> = Vec::with_capacity(p.parity_blocks);
        if p.group_parity > 0 {
            for g in 0..p.groups {
                let s = g * p.group_data;
                let e = ((g + 1) * p.group_data).min(p.data_blocks);
                let payloads: Vec<Vec<u8>> = data[s..e].iter().map(|b| b.payload.clone()).collect();
                for (j, par) in fec::encode_group(&payloads, p.group_parity)
                    .into_iter()
                    .enumerate()
                {
                    parity.push(Block {
                        index: (p.data_blocks + g * p.group_parity + j) as u32,
                        flags: FLAG_PARITY,
                        payload: par,
                    });
                }
            }
        }

        let mut seq_order: Vec<(bool, usize)> = Vec::with_capacity(p.total_blocks);
        let per_group: Vec<(usize, usize)> = (0..p.groups)
            .map(|g| {
                let ds = g * p.group_data;
                let de = ((g + 1) * p.group_data).min(p.data_blocks);
                (ds, de)
            })
            .collect();
        let longest = per_group.iter().map(|(s, e)| e - s).max().unwrap_or(0) + p.group_parity;
        for t in 0..longest {
            for g in 0..p.groups {
                let (s, e) = per_group[g];
                let dn = e - s;
                if t < dn {
                    seq_order.push((false, s + t));
                } else if t - dn < p.group_parity {
                    let pi = g * p.group_parity + (t - dn);
                    if pi < parity.len() {
                        seq_order.push((true, pi));
                    }
                }
            }
        }
        debug_assert_eq!(seq_order.len(), p.total_blocks);

        let slot_order = codeword_order(&p.geo.bands, p.geo.ink.count());
        Ok(Self {
            plan: p,
            doc_uuid: uuid,
            plain_sha256: plain_hash,
            compression: comp,
            encryption: enc_scheme,
            format_version: cfg.format_version,
            ink_planes: cfg.ink_planes,
            render_dpi: cfg.render_dpi,
            payload_len: payload.len(),
            data,
            parity,
            seq_order,
            slot_order,
        })
    }

    pub fn page_count(&self) -> usize {
        self.plan.pages
    }

    pub fn estimate(&self, input_bytes: usize) -> Estimate {
        build_estimate(input_bytes, self.compression, self.plan.clone())
    }

    /// Build the [`Descriptor`] for data page `pi` (`0..page_count()`) without
    /// allocating any cell grid or pixel buffers.
    pub fn descriptor(&self, pi: usize) -> Descriptor {
        let p = &self.plan;
        let ecc = p.geo.ecc;
        let (s, e) = p.sheet_block_range(pi);
        let real = e - s;
        let seed = (pi as u64).wrapping_mul(2_654_435_761) as u32;
        Descriptor {
            format_version: match (self.format_version, self.ink_planes) {
                (FormatVersion::V1, InkPlanes::K) => FORMAT_VERSION_V1,
                (FormatVersion::V1, _) => FORMAT_VERSION_V1_COLOUR,
                (FormatVersion::V2, InkPlanes::K) => FORMAT_VERSION,
                (FormatVersion::V2, _) => FORMAT_VERSION_COLOUR,
            },
            symbology_id: SYMBOLOGY_RASTER_K,
            doc_uuid: self.doc_uuid,
            plain_sha256_pre: self.plain_sha256[..8].try_into().unwrap(),
            page_index: pi as u16,
            page_count: p.pages as u16,
            cell_um: (p.geo.cell_mm * 1000.0).round() as u16,
            grid_cols: p.geo.cols as u16,
            grid_rows: p.geo.rows as u16,
            sync_period: SYNC_PERIOD as u8,
            fid_cells: p.geo.fid_cells as u8,
            interleave_seed: seed,
            rs_n: RS_N as u8,
            rs_k: ecc.k() as u8,
            block_payload: p.payload_per_block as u8,
            seq_start: s as u32,
            block_count: real as u16,
            compression: self.compression,
            encryption: self.encryption,
            fec_scheme: if p.group_parity > 0 {
                FEC_RS8_CAUCHY
            } else {
                FEC_NONE
            },
            fec_data_blocks: p.group_data as u32,
            fec_parity_blocks: p.group_parity as u32,
            total_data_blocks: p.data_blocks as u32,
            total_blocks: p.total_blocks as u32,
            payload_len: self.payload_len as u32,
            render_dpi: self.render_dpi as u16,
            provenance: PROVENANCE_BLIND,
            flags: 0,
            band_rows: p.geo.band_rows as u16,
            ink_planes: self.ink_planes.code(),
            cal_period: if self.ink_planes == InkPlanes::K {
                0
            } else {
                CAL_PERIOD as u8
            },
            cal_patch_cells: if self.ink_planes == InkPlanes::K {
                0
            } else {
                CAL_BLOCK as u8
            },
            plane_reg_spec: if self.ink_planes == InkPlanes::K {
                0
            } else {
                1
            },
        }
    }

    pub fn descriptors(&self) -> Vec<Descriptor> {
        (0..self.plan.pages).map(|pi| self.descriptor(pi)).collect()
    }

    /// Encode a single data sheet (`0..page_count()`) on demand.
    pub fn encode_page(&self, pi: usize) -> EncodedPage {
        let p = &self.plan;
        let ecc = p.geo.ecc;
        let ver = self.format_version;
        let (s, e) = p.sheet_block_range(pi);
        let mut cws: Vec<Vec<u8>> = (0..p.blocks_per_page)
            .map(|i| {
                raster::filler_block_for(ecc, ver, (pi as u64) << 32 | i as u64)
                    .to_codeword_for(ecc, ver)
            })
            .collect();
        for (i, &(is_par, idx)) in self.seq_order[s..e].iter().enumerate() {
            let blk = if is_par {
                &self.parity[idx]
            } else {
                &self.data[idx]
            };
            cws[self.slot_order[i]] = blk.to_codeword_for(ecc, ver);
        }
        let desc = self.descriptor(pi);
        let seed = desc.interleave_seed;
        let cells = if self.ink_planes == InkPlanes::K {
            raster::build_cells(&p.geo, &cws, pi as u16, seed)
                .into_iter()
                .map(|b| b as u8)
                .collect()
        } else {
            crate::colour::build_cells(&p.geo, &cws, pi as u16, seed)
        };
        EncodedPage {
            cells,
            strip: raster::build_descriptor_strip(&desc),
            descriptor: desc,
        }
    }

    /// Build the [`crate::index::ArchiveIndex`] for this session.
    pub fn build_index(
        &self,
        files: &[FileEntry],
        bootstrap_sheets: usize,
        opts: &crate::index::IndexOptions,
    ) -> crate::index::ArchiveIndex {
        let descs = self.descriptors();
        crate::index::build_archive_index(
            &self.plan,
            &descs,
            &self.doc_uuid,
            &self.plain_sha256,
            files,
            bootstrap_sheets,
            opts,
        )
    }
}

pub fn encode(cfg: &Config, files: &[FileEntry]) -> Result<Encoded, LayoutError> {
    encode_with_options(cfg, files, None)
}

pub fn encode_with_options(
    cfg: &Config,
    files: &[FileEntry],
    passphrase: Option<&str>,
) -> Result<Encoded, LayoutError> {
    let session = EncodeSession::new(cfg, files, passphrase)?;
    let pages: Vec<EncodedPage> = (0..session.page_count())
        .map(|pi| session.encode_page(pi))
        .collect();
    Ok(Encoded {
        plan: session.plan,
        pages,
        doc_uuid: session.doc_uuid,
        plain_sha256: session.plain_sha256,
    })
}

// ------------------------------------------------------------------ recovery

#[derive(Debug, Default)]
pub struct Recovery {
    pub pages_read: usize,
    pub pages_failed: Vec<String>,
    pub blocks_recovered: usize,
    pub blocks_from_parity: usize,
    pub blocks_missing: usize,
    pub worst_margin: f64,
    pub mean_margin: f64,
    pub files: Vec<FileEntry>,
    pub hash_ok: bool,
    pub descriptor: Option<Descriptor>,
}

impl Recovery {
    pub fn margin_band(&self) -> &'static str {
        if self.blocks_from_parity > 0 || self.worst_margin > 0.75 {
            "recovered with difficulty"
        } else if self.worst_margin > 0.40 {
            "marginal"
        } else {
            "healthy"
        }
    }
}

/// Reassemble a document from decoded pages. Pages may arrive in any order and
/// the same page may be supplied more than once; the better read of each block wins.
pub fn reassemble(pages: Vec<crate::raster::PageDecode>) -> Result<Recovery, String> {
    reassemble_with_passphrase(pages, None)
}

/// As [`reassemble`], supplying an optional `age` passphrase for encrypted archives.
pub fn reassemble_with_passphrase(
    pages: Vec<crate::raster::PageDecode>,
    passphrase: Option<&str>,
) -> Result<Recovery, String> {
    let mut sess = RecoverySession::new();
    for pd in pages {
        sess.add_page(pd)?;
    }
    sess.finish(passphrase)
}

/// Outcome of feeding one scanned image into a [`RecoverySession`].
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PageScanOutcome {
    IndexLoaded {
        doc_uuid: String,
        title: String,
        data_sheets: usize,
        file_count: usize,
        redacted: bool,
    },
    DataPage {
        page_index: u16,
        page_count: u16,
        blocks_read: usize,
        erased: usize,
        worst_margin: f64,
        improved_blocks: usize,
    },
}

/// Live per-sheet summary inside [`RecoveryStatus`].
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct SheetRecoveryInfo {
    pub page: u16,
    pub scans: usize,
    pub best_worst_margin: f64,
    pub last_erased: usize,
}

/// Structured live progress snapshot for desktop and mobile scan wizards.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct RecoveryStatus {
    pub doc_uuid: Option<String>,
    pub title: Option<String>,
    pub index_loaded: bool,
    pub encrypted: bool,
    pub pages_expected: usize,
    pub pages_seen: Vec<u16>,
    pub pages_missing: Vec<u16>,
    pub total_scans: usize,
    pub data_blocks_have: usize,
    pub data_blocks_total: usize,
    pub parity_blocks_have: usize,
    pub can_reconstruct: bool,
    pub worst_margin: f64,
    pub sheets: Vec<SheetRecoveryInfo>,
}

/// Stateful incremental recovery session: accepts Index Sheets and Data Sheets
/// in any order, deduplicates rescans by keeping the lowest correction margin
/// per block, and reports live sheet/parity progress while scanning.
#[derive(Default)]
pub struct RecoverySession {
    index: Option<crate::index::ArchiveIndex>,
    descriptor: Option<Descriptor>,
    doc_uuid: Option<[u8; 16]>,
    best_blocks: std::collections::HashMap<u32, (Vec<u8>, f64)>,
    sheet_info: std::collections::BTreeMap<u16, SheetRecoveryInfo>,
    total_scans: usize,
}

impl RecoverySession {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn index(&self) -> Option<&crate::index::ArchiveIndex> {
        self.index.as_ref()
    }

    /// Attach a decoded [`crate::index::ArchiveIndex`] (e.g. from scanning Sheet 0).
    pub fn set_index(&mut self, idx: crate::index::ArchiveIndex) -> Result<(), String> {
        let uuid = parse_uuid_hex(&idx.doc_uuid)?;
        if let Some(cur) = self.doc_uuid {
            if cur != uuid {
                return Err(format!(
                    "index sheet belongs to document {}, not {}",
                    &idx.doc_uuid[..8],
                    crate::sha256::hex(&cur[..4])
                ));
            }
        } else {
            self.doc_uuid = Some(uuid);
        }
        self.index = Some(idx);
        Ok(())
    }

    /// Decode and ingest one scanned image (automatically detects `DKLI1` Index
    /// Sheets vs data pages).
    pub fn add_scan(&mut self, scan: &crate::bitmap::Scan) -> Result<PageScanOutcome, String> {
        match crate::raster::decode_scan(scan) {
            Ok(pd) => {
                let page_index = pd.descriptor.page_index;
                let page_count = pd.descriptor.page_count;
                let blocks_read = pd.blocks.len();
                let erased = pd.erased;
                let worst_margin = pd.worst_margin;
                let improved_blocks = self.add_page(pd)?;
                Ok(PageScanOutcome::DataPage {
                    page_index,
                    page_count,
                    blocks_read,
                    erased,
                    worst_margin,
                    improved_blocks,
                })
            }
            Err(data_err) => {
                // Check if this scan is a DKLI1 Index Sheet before failing.
                if let Ok(idx) = crate::index::decode_index_images(&[&scan.structure]) {
                    let out = PageScanOutcome::IndexLoaded {
                        doc_uuid: idx.doc_uuid.clone(),
                        title: idx.title.clone(),
                        data_sheets: idx.data_sheets,
                        file_count: idx.file_count,
                        redacted: idx.redacted,
                    };
                    self.set_index(idx)?;
                    return Ok(out);
                }
                Err(data_err.to_string())
            }
        }
    }

    /// Ingest an already-decoded data page. Returns the number of newly added or
    /// margin-improved blocks.
    pub fn add_page(&mut self, pd: crate::raster::PageDecode) -> Result<usize, String> {
        if let Some(cur) = self.doc_uuid {
            if pd.descriptor.doc_uuid != cur {
                return Err(format!(
                    "page {} belongs to a different document ({}), not {}",
                    pd.descriptor.page_index,
                    crate::sha256::hex(&pd.descriptor.doc_uuid[..4]),
                    crate::sha256::hex(&cur[..4])
                ));
            }
        } else {
            self.doc_uuid = Some(pd.descriptor.doc_uuid);
        }
        if self.descriptor.is_none() {
            self.descriptor = Some(pd.descriptor.clone());
        }
        self.total_scans += 1;

        let page_num = pd.descriptor.page_index + 1;
        let entry = self
            .sheet_info
            .entry(page_num)
            .or_insert_with(|| SheetRecoveryInfo {
                page: page_num,
                scans: 0,
                best_worst_margin: f64::INFINITY,
                last_erased: pd.erased,
            });
        entry.scans += 1;
        if pd.worst_margin < entry.best_worst_margin {
            entry.best_worst_margin = pd.worst_margin;
        }
        entry.last_erased = pd.erased;

        let mut improved = 0usize;
        for b in &pd.blocks {
            if b.block.is_filler() {
                continue;
            }
            match self.best_blocks.entry(b.block.index) {
                std::collections::hash_map::Entry::Vacant(v) => {
                    v.insert((b.block.payload.clone(), b.margin));
                    improved += 1;
                }
                std::collections::hash_map::Entry::Occupied(mut o) => {
                    if b.margin < o.get().1 {
                        o.insert((b.block.payload.clone(), b.margin));
                        improved += 1;
                    }
                }
            }
        }
        Ok(improved)
    }

    /// Compute whether every FEC group currently has enough surviving blocks to
    /// reconstruct the full archive right now (even if some sheets are missing).
    pub fn can_reconstruct(&self) -> bool {
        let Some(desc) = &self.descriptor else {
            return false;
        };
        let nd = desc.total_data_blocks as usize;
        let gd = desc.fec_data_blocks.max(1) as usize;
        let gp = desc.fec_parity_blocks as usize;
        let groups = nd.div_ceil(gd);
        for g in 0..groups {
            let s = g * gd;
            let e = ((g + 1) * gd).min(nd);
            let need = e - s;
            let have_data = (s..e)
                .filter(|&i| self.best_blocks.contains_key(&(i as u32)))
                .count();
            if have_data == need {
                continue;
            }
            let have_par = (0..gp)
                .filter(|&j| self.best_blocks.contains_key(&((nd + g * gp + j) as u32)))
                .count();
            if have_data + have_par < need {
                return false;
            }
        }
        true
    }

    pub fn status(&self) -> RecoveryStatus {
        let pages_expected = self
            .descriptor
            .as_ref()
            .map(|d| d.page_count as usize)
            .or_else(|| self.index.as_ref().map(|i| i.data_sheets))
            .unwrap_or(0);
        let pages_seen: Vec<u16> = self.sheet_info.keys().copied().collect();
        let pages_missing: Vec<u16> = (1..=pages_expected as u16)
            .filter(|p| !self.sheet_info.contains_key(p))
            .collect();
        let nd = self
            .descriptor
            .as_ref()
            .map(|d| d.total_data_blocks as usize)
            .unwrap_or(0);
        let data_blocks_have = (0..nd)
            .filter(|&i| self.best_blocks.contains_key(&(i as u32)))
            .count();
        let parity_blocks_have = self
            .best_blocks
            .keys()
            .filter(|&&k| (k as usize) >= nd)
            .count();
        let worst_margin = self
            .best_blocks
            .values()
            .map(|(_, m)| *m)
            .fold(0.0, f64::max);
        let encrypted = self
            .descriptor
            .as_ref()
            .map(|d| d.encryption != ENCRYPTION_NONE)
            .or_else(|| self.index.as_ref().map(|i| i.encryption != "none"))
            .unwrap_or(false);
        RecoveryStatus {
            doc_uuid: self.doc_uuid.map(|u| crate::sha256::hex(&u)),
            title: self.index.as_ref().map(|i| i.title.clone()),
            index_loaded: self.index.is_some(),
            encrypted,
            pages_expected,
            pages_seen,
            pages_missing,
            total_scans: self.total_scans,
            data_blocks_have,
            data_blocks_total: nd,
            parity_blocks_have,
            can_reconstruct: self.can_reconstruct(),
            worst_margin,
            sheets: self.sheet_info.values().cloned().collect(),
        }
    }

    /// Reconstruct, optionally decrypt, decompress, verify SHA-256, and unpack files.
    pub fn finish(&self, passphrase: Option<&str>) -> Result<Recovery, String> {
        let mut r = Recovery {
            pages_read: self.total_scans,
            ..Recovery::default()
        };
        let Some(desc) = self.descriptor.clone() else {
            return Err("no data pages decoded".into());
        };
        r.worst_margin = self
            .best_blocks
            .values()
            .map(|(_, m)| *m)
            .fold(0.0, f64::max);
        r.mean_margin = if self.best_blocks.is_empty() {
            0.0
        } else {
            self.best_blocks.values().map(|(_, m)| *m).sum::<f64>() / self.best_blocks.len() as f64
        };

        let nd = desc.total_data_blocks as usize;
        let gd = desc.fec_data_blocks.max(1) as usize;
        let gp = desc.fec_parity_blocks as usize;
        let groups = nd.div_ceil(gd);
        let mut data: Vec<Option<Vec<u8>>> = (0..nd)
            .map(|i| self.best_blocks.get(&(i as u32)).map(|(p, _)| p.clone()))
            .collect();
        r.blocks_recovered = data.iter().filter(|d| d.is_some()).count();

        if gp > 0 {
            if desc.fec_scheme != FEC_RS8_CAUCHY {
                return Err(format!("unknown FEC scheme {}", desc.fec_scheme));
            }
            for g in 0..groups {
                let s = g * gd;
                let e = ((g + 1) * gd).min(nd);
                if data[s..e].iter().all(|d| d.is_some()) {
                    continue;
                }
                let parity: Vec<Option<Vec<u8>>> = (0..gp)
                    .map(|j| {
                        self.best_blocks
                            .get(&((nd + g * gp + j) as u32))
                            .map(|(p, _)| p.clone())
                    })
                    .collect();
                let mut slice: Vec<Option<Vec<u8>>> = data[s..e].to_vec();
                match fec::decode_group(&mut slice, &parity, desc.block_payload as usize) {
                    Ok(n) => {
                        r.blocks_from_parity += n;
                        data[s..e].clone_from_slice(&slice);
                    }
                    Err(fec::FecError::InsufficientBlocks { have, need }) => {
                        return Err(format!(
                            "group {g} has {have} of {need} blocks; not enough parity survived. \
                             Rescan any pages that failed, or the archive is short {} blocks.",
                            need - have
                        ))
                    }
                    Err(e) => return Err(format!("group {g}: {e:?}")),
                }
            }
        }

        r.blocks_missing = data.iter().filter(|d| d.is_none()).count();
        if r.blocks_missing > 0 {
            return Err(format!(
                "{} of {} data blocks are unrecoverable; {} pages read",
                r.blocks_missing, nd, r.pages_read
            ));
        }

        let mut payload = Vec::with_capacity(nd * desc.block_payload as usize);
        for d in data {
            payload.extend_from_slice(&d.unwrap());
        }
        if desc.payload_len as usize > payload.len() {
            return Err(format!(
                "descriptor payload length {} exceeds recovered block data ({} bytes)",
                desc.payload_len,
                payload.len()
            ));
        }
        payload.truncate(desc.payload_len as usize);

        let compressed = match desc.encryption {
            ENCRYPTION_NONE => payload,
            ENCRYPTION_AGE_SCRYPT => {
                let pass = passphrase.ok_or_else(|| {
                    "archive is encrypted with age-scrypt; supply a passphrase to decrypt"
                        .to_string()
                })?;
                crate::crypto::decrypt_passphrase(&payload, pass)?
            }
            other => {
                return Err(format!(
                    "archive is encrypted (scheme {other}), which this version of deckle does not decrypt"
                ))
            }
        };

        let plainf = match desc.compression {
            COMPRESSION_DEFLATE => inflate(&compressed).ok_or("decompression failed")?,
            COMPRESSION_LZMA => lzma_decompress(&compressed).ok_or("LZMA decompression failed")?,
            COMPRESSION_NONE => compressed,
            other => return Err(format!("unknown compression id {other}")),
        };
        let h = sha256(&plainf);
        r.hash_ok = h[..8] == desc.plain_sha256_pre;
        r.files =
            parse_plain_stream(&plainf).ok_or("manifest did not parse or a file hash failed")?;
        r.descriptor = Some(desc);
        Ok(r)
    }
}

fn parse_uuid_hex(s: &str) -> Result<[u8; 16], String> {
    if s.len() != 32 {
        return Err(format!("invalid doc_uuid hex length {}", s.len()));
    }
    let mut out = [0u8; 16];
    for i in 0..16 {
        out[i] = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16)
            .map_err(|_| "invalid hex in doc_uuid".to_string())?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_respects_gf256_group_and_non_empty_invariants() {
        for ink in [InkPlanes::K, InkPlanes::Cm, InkPlanes::Cmy] {
            for ratio in [0.0, 0.2, 0.275, 0.5, 1.0, 2.0] {
                let cfg = Config {
                    ink_planes: ink,
                    parity_ratio: ratio,
                    ..Config::default()
                };
                let per = cfg.ecc.payload_for(cfg.format_version);
                for data_blocks in [1usize, 199, 200, 201, 7056, 15876, 28900, 29069] {
                    let p = plan(&cfg, data_blocks * per).unwrap();
                    assert_eq!(p.data_blocks, data_blocks);
                    assert_eq!(p.groups, data_blocks.div_ceil(p.group_data));
                    assert!(
                        (p.groups - 1) * p.group_data < data_blocks,
                        "empty trailing group for ink={ink:?} ratio={ratio} nd={data_blocks}"
                    );
                    if p.group_parity > 0 {
                        assert!(
                            p.group_data + p.group_parity <= fec::MAX_GROUP,
                            "GF(256) group overflow ({}+{}) for ratio={ratio}",
                            p.group_data,
                            p.group_parity
                        );
                        if p.group_data > 1 {
                            assert_eq!(gcd(p.groups, ink.count()), 1);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn parse_plain_stream_rejects_overflow_and_truncation() {
        let mut s = Vec::new();
        s.extend_from_slice(DOC_MAGIC);
        s.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
        s.extend_from_slice(&[0u8; 24]); // uuid + timestamp
        s.extend_from_slice(&1u16.to_le_bytes()); // 1 file
        s.extend_from_slice(&1u16.to_le_bytes()); // name len 1
        s.push(b'a');
        s.extend_from_slice(&u64::MAX.to_le_bytes()); // overflowing size
        s.extend_from_slice(&[0u8; 32]); // sha256
        assert!(parse_plain_stream(&s).is_none());

        // Trailing garbage after a valid single-file stream must also be rejected.
        let (mut valid, _) = build_plain_stream(&[FileEntry {
            name: "a.txt".into(),
            data: b"hello".to_vec(),
        }]);
        assert!(parse_plain_stream(&valid).is_some());
        valid.push(0x42);
        assert!(parse_plain_stream(&valid).is_none());
    }

    #[test]
    fn sheet_loss_tolerance_matches_actual_worst_case() {
        for paper in ["a4", "105x148"] {
            for ratio in [0.2, 0.25, 0.5, 0.6] {
                let cfg = Config {
                    paper: crate::layout::Paper::parse(paper).unwrap(),
                    parity_ratio: ratio,
                    ..Config::default()
                };
                let per = cfg.ecc.payload_for(cfg.format_version);
                // Include nd=1387 on A4 (the exact 6-sheet, 7-group overpromise regression case).
                for nd in [10usize, 50, 120, 260, 500, 1387] {
                    let p = plan(&cfg, nd * per).unwrap();
                    // Sheets partition 0..total_blocks and differ by at most 1 block.
                    let mut prev = 0usize;
                    let mut counts = Vec::with_capacity(p.pages);
                    for pi in 0..p.pages {
                        let (s, e) = p.sheet_block_range(pi);
                        assert_eq!(s, prev);
                        assert!(e >= s);
                        counts.push(e - s);
                        prev = e;
                    }
                    assert_eq!(prev, p.total_blocks);
                    assert!(counts.iter().max().unwrap() - counts.iter().min().unwrap() <= 1);

                    // Compute exact worst-case per-group loss across any k sheets independently.
                    let mut group_seq = Vec::with_capacity(p.total_blocks);
                    let per_group: Vec<usize> = (0..p.groups)
                        .map(|g| {
                            let ds = g * p.group_data;
                            let de = ((g + 1) * p.group_data).min(p.data_blocks);
                            (de - ds) + p.group_parity
                        })
                        .collect();
                    let longest = per_group.iter().copied().max().unwrap_or(0);
                    for t in 0..longest {
                        for (g, &len) in per_group.iter().enumerate() {
                            if t < len {
                                group_seq.push(g);
                            }
                        }
                    }
                    assert_eq!(group_seq.len(), p.total_blocks);

                    let tol = p.sheet_loss_tolerance();
                    // Losing the tol worst sheets for every group must stay within group_parity.
                    for g in 0..p.groups {
                        let mut per_sheet: Vec<usize> = (0..p.pages)
                            .map(|pi| {
                                let (s, e) = p.sheet_block_range(pi);
                                group_seq[s..e].iter().filter(|&&x| x == g).count()
                            })
                            .collect();
                        per_sheet.sort_unstable_by(|a, b| b.cmp(a));
                        let worst_tol: usize = per_sheet.iter().take(tol).sum();
                        assert!(
                            worst_tol <= p.group_parity,
                            "overpromised tolerance {tol} on {paper} ratio={ratio} nd={nd}: \
                             group {g} loses {worst_tol} > {}",
                            p.group_parity
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn slack_to_parity_fill_adds_free_parity_without_extra_sheets() {
        let cfg = Config {
            paper: crate::layout::Paper::parse("105x148").unwrap(),
            parity_ratio: 0.2,
            ..Config::default()
        };
        let bpp = PageGeometry::plan(&cfg).unwrap().codewords;
        // Pick a size that just spills onto a 3rd sheet so ~80% of the 3rd sheet is slack.
        let nd = (bpp * 2) - 10;
        let p = plan(&cfg, nd * cfg.ecc.payload_for(cfg.format_version)).unwrap();
        let min_gp = ((p.group_data as f64 * 0.2).ceil() as usize).max(1);
        assert!(
            p.group_parity > min_gp,
            "expected slack to boost group_parity above {min_gp}, got {}",
            p.group_parity
        );
        assert!(p.total_blocks <= p.pages * p.blocks_per_page);
    }

    #[test]
    fn lzma_and_auto_compression_select_best_codec() {
        // Structured repetitive JSON-like text compresses significantly better with LZMA than deflate.
        let mut text = Vec::new();
        for i in 0..400 {
            text.extend_from_slice(
                format!(
                    "{{\"id\":{i:04},\"service\":\"archive-node-{:02}\",\"region\":\"eu-central-1\",\
\"secret\":\"token-{:08x}-recovery-backup-entry\",\"enabled\":true}}\n",
                    i % 13,
                    (i as u32).wrapping_mul(2654435761u32)
                )
                .as_bytes(),
            );
        }
        let (auto_out, auto_id) = compress_stream_with(&text, CompressionMode::Auto);
        let (def_out, def_id) = compress_stream_with(&text, CompressionMode::Deflate);
        assert_eq!(def_id, COMPRESSION_DEFLATE);
        assert_eq!(auto_id, COMPRESSION_LZMA);
        assert!(
            auto_out.len() < def_out.len(),
            "LZMA ({}) should beat deflate ({}) on structured text",
            auto_out.len(),
            def_out.len()
        );
        assert_eq!(lzma_decompress(&auto_out).unwrap(), text);

        // Random incompressible bytes must be stored raw rather than expanded.
        let mut r = crate::rng::Rng::new(99);
        let rnd: Vec<u8> = (0..4096).map(|_| r.next_u32() as u8).collect();
        let (raw_out, raw_id) = compress_stream_with(&rnd, CompressionMode::Auto);
        assert_eq!(raw_id, COMPRESSION_NONE);
        assert_eq!(raw_out, rnd);

        // Explicit None never compresses.
        let (none_out, none_id) = compress_stream_with(&text, CompressionMode::None);
        assert_eq!(none_id, COMPRESSION_NONE);
        assert_eq!(none_out, text);
    }

    #[test]
    fn reassemble_uses_best_margin_across_rescans() {
        let cfg = Config {
            paper: crate::layout::Paper::parse("105x148").unwrap(),
            parity_ratio: 0.0,
            ..Config::default()
        };
        let files = vec![FileEntry {
            name: "a.bin".into(),
            data: vec![0x5Au8; 1024],
        }];
        let enc = encode(&cfg, &files).unwrap();
        let rendered = enc.pages[0].render(&enc.plan.geo).structure;
        let clean = crate::raster::decode_page(&rendered).expect("clean decode");
        let mut degraded = crate::raster::decode_page(&rendered).expect("second decode");
        for b in &mut degraded.blocks {
            b.margin = 0.85;
        }
        let rec = reassemble(vec![degraded, clean]).expect("reassemble");
        assert!(rec.hash_ok);
        assert!(
            rec.worst_margin < 0.01,
            "rescanning cleanly should clear the poor margin, got {}",
            rec.worst_margin
        );
    }
}
