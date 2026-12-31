//! Minimal PDF writer for the image-mask render path (PLAN.md 4.1).
//!
//! Cell size is a whole number of device dots, so a 1:1 `/ImageMask` placed at
//! exact physical size is resampled by the RIP at an integer ratio. That keeps
//! output device-identical to the vector path while producing a file roughly
//! twenty times smaller at high density.

use crate::bitmap::Gray;
use std::io::Write;

fn flate(data: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    e.write_all(data).expect("in-memory zlib");
    e.finish().expect("in-memory zlib")
}

/// Pack a rendered page into a 1-bit mask, one sample per device dot.
fn pack_mask(img: &Gray) -> Vec<u8> {
    let stride = img.w.div_ceil(8);
    let mut out = vec![0u8; stride * img.h];
    for y in 0..img.h {
        for x in 0..img.w {
            if img.get(x, y) < 128 {
                out[y * stride + x / 8] |= 0x80 >> (x % 8);
            }
        }
    }
    out
}

/// Write `pages` (each already rendered at `dpi`) as a PDF at exact physical size.
pub fn write_pdf(
    path: &std::path::Path,
    pages: &[Gray],
    page_w_mm: f64,
    page_h_mm: f64,
) -> std::io::Result<()> {
    let refs: Vec<PageRef<'_>> = pages.iter().map(PageRef::Mono).collect();
    write_pages_ref(path, &refs, page_w_mm, page_h_mm)
}

/// One page of output.
pub enum Page {
    /// A black-only page: a 1-bit image mask.
    Mono(Gray),
    /// A colour page: one palette index per device pixel, over an explicit
    /// CMYK palette.
    ///
    /// Not three overlapping image masks in cyan, magenta and yellow. That looks
    /// like separations but is wrong: PDF paints opaquely, so where two inks
    /// coincide the second erases the first and a blue cell comes out magenta.
    /// Getting it right with masks would need overprint control that many
    /// renderers ignore. An indexed image states the ink combination for every
    /// pixel outright, with nothing left to interpret.
    IndexedCmyk { w: usize, h: usize, idx: Vec<u8> },
}

enum PageRef<'a> {
    Mono(&'a Gray),
    IndexedCmyk { w: usize, h: usize, idx: &'a [u8] },
}

/// Palette: index i carries cyan in bit 0, magenta in bit 1, yellow in bit 2.
/// Index 8 is structural black, the only place K ink is used.
const CMYK_PALETTE_MAX: usize = 8;
const CMYK_PALETTE_HEX: &str = "\
    00000000\
    FF000000\
    00FF0000\
    FFFF0000\
    0000FF00\
    FF00FF00\
    00FFFF00\
    FFFFFF00\
    000000FF";

impl Page {
    /// Build a colour page from a rendered image and the mask saying where black
    /// ink went. Under the print model an ink is absent where its channel is
    /// bright, so the index falls straight out of the three channels.
    pub fn indexed_cmyk(rgb: &crate::bitmap::Rgb, black: &Gray) -> Page {
        debug_assert_eq!(rgb.w, black.w);
        debug_assert_eq!(rgb.h, black.h);
        let mut idx = vec![0u8; rgb.w * rgb.h];
        for i in 0..rgb.w * rgb.h {
            idx[i] = if black.px[i] == 0 {
                8
            } else {
                let p = [rgb.px[i * 3], rgb.px[i * 3 + 1], rgb.px[i * 3 + 2]];
                (p[0] < 128) as u8 | ((p[1] < 128) as u8) << 1 | ((p[2] < 128) as u8) << 2
            };
        }
        Page::IndexedCmyk {
            w: rgb.w,
            h: rgb.h,
            idx,
        }
    }
}

/// Write pages at exact physical size.
///
/// Object numbering is fixed up front - page `i` owns ids `3+3i` (image),
/// `4+3i` (content) and `5+3i` (page) - so every object is emitted once, in
/// order, with its true byte offset recorded. No back-patching, which is where
/// the first version of this got the cross-reference table wrong.
///
/// Whether a commodity driver keeps the separations apart, rather than applying
/// grey component replacement and rewriting C+M+Y as K, is PLAN.md's open
/// question OQ-10 and needs a real printer to answer.
pub fn write_pages(
    path: &std::path::Path,
    pages: &[Page],
    page_w_mm: f64,
    page_h_mm: f64,
) -> std::io::Result<()> {
    let refs: Vec<PageRef<'_>> = pages
        .iter()
        .map(|p| match p {
            Page::Mono(g) => PageRef::Mono(g),
            Page::IndexedCmyk { w, h, idx } => PageRef::IndexedCmyk { w: *w, h: *h, idx },
        })
        .collect();
    write_pages_ref(path, &refs, page_w_mm, page_h_mm)
}

fn write_pages_ref(
    path: &std::path::Path,
    pages: &[PageRef<'_>],
    page_w_mm: f64,
    page_h_mm: f64,
) -> std::io::Result<()> {
    let w_pt = page_w_mm * 72.0 / 25.4;
    let h_pt = page_h_mm * 72.0 / 25.4;
    // Object ids: 1 catalog, 2 page tree, then per page an image, a content
    // stream and the page object, in that order.
    let total_objs = 2 + 3 * pages.len();
    let page_obj_id: Vec<usize> = (0..pages.len()).map(|i| 5 + 3 * i).collect();

    let mut out: Vec<u8> = Vec::new();
    let mut offsets: Vec<usize> = Vec::with_capacity(total_objs);
    out.extend_from_slice(b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n");
    let begin = |out: &mut Vec<u8>, offsets: &mut Vec<usize>, id: usize| {
        offsets.push(out.len());
        debug_assert_eq!(offsets.len(), id);
        out.extend_from_slice(format!("{id} 0 obj\n").as_bytes());
    };

    begin(&mut out, &mut offsets, 1);
    out.extend_from_slice(b"<</Type/Catalog/Pages 2 0 R>>\nendobj\n");
    let kids: Vec<String> = page_obj_id.iter().map(|id| format!("{id} 0 R")).collect();
    begin(&mut out, &mut offsets, 2);
    out.extend_from_slice(
        format!(
            "<</Type/Pages/Kids[{}]/Count {}>>\nendobj\n",
            kids.join(" "),
            pages.len()
        )
        .as_bytes(),
    );

    let mut id = 3usize;
    for (pi, page) in pages.iter().enumerate() {
        let (dict, data) = match page {
            PageRef::Mono(g) => (
                format!(
                    "<</Type/XObject/Subtype/Image/Width {}/Height {}/ImageMask true\
                     /Decode[1 0]/BitsPerComponent 1/Interpolate false/Filter/FlateDecode",
                    g.w, g.h
                ),
                flate(&pack_mask(g)),
            ),
            PageRef::IndexedCmyk { w, h, idx } => (
                format!(
                    "<</Type/XObject/Subtype/Image/Width {w}/Height {h}\
                     /ColorSpace[/Indexed/DeviceCMYK {CMYK_PALETTE_MAX} <{CMYK_PALETTE_HEX}>]\
                     /BitsPerComponent 4/Interpolate false/Filter/FlateDecode"
                ),
                flate(&pack_nibbles(*w, *h, idx)),
            ),
        };
        begin(&mut out, &mut offsets, id);
        out.extend_from_slice(format!("{dict}/Length {}>>\nstream\n", data.len()).as_bytes());
        out.extend_from_slice(&data);
        out.extend_from_slice(b"\nendstream\nendobj\n");
        let img_id = id;
        id += 1;

        // Map the unit image square onto the whole page, at exact physical size.
        let content = format!("q {w_pt:.4} 0 0 {h_pt:.4} 0 0 cm /Im0 Do Q");
        begin(&mut out, &mut offsets, id);
        out.extend_from_slice(
            format!(
                "<</Length {}>>\nstream\n{content}\nendstream\nendobj\n",
                content.len()
            )
            .as_bytes(),
        );
        let c_id = id;
        id += 1;

        begin(&mut out, &mut offsets, id);
        debug_assert_eq!(id, page_obj_id[pi]);
        out.extend_from_slice(
            format!(
                "<</Type/Page/Parent 2 0 R/MediaBox[0 0 {w_pt:.4} {h_pt:.4}]\
                 /Resources<</XObject<</Im0 {img_id} 0 R>>>>/Contents {c_id} 0 R>>\nendobj\n"
            )
            .as_bytes(),
        );
        id += 1;
    }
    debug_assert_eq!(offsets.len(), total_objs);

    let xref_at = out.len();
    out.extend_from_slice(format!("xref\n0 {}\n", total_objs + 1).as_bytes());
    out.extend_from_slice(b"0000000000 65535 f \n");
    for &o in &offsets {
        out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!(
            "trailer\n<</Size {}/Root 1 0 R>>\nstartxref\n{xref_at}\n%%EOF\n",
            total_objs + 1
        )
        .as_bytes(),
    );
    std::fs::write(path, out)
}

/// Streaming PDF writer that writes each page's compressed image stream directly
/// to disk as it is rendered, keeping memory usage O(1) pages even on 500-sheet
/// mass print jobs.
pub struct PdfWriter {
    writer: std::io::BufWriter<std::fs::File>,
    pos: usize,
    w_pt: f64,
    h_pt: f64,
    /// Offsets of objects `3, 4, 5, ...` (3 objects per page).
    page_obj_offsets: Vec<usize>,
    page_ids: Vec<usize>,
}

impl PdfWriter {
    pub fn create(path: &std::path::Path, page_w_mm: f64, page_h_mm: f64) -> std::io::Result<Self> {
        let file = std::fs::File::create(path)?;
        let mut writer = std::io::BufWriter::new(file);
        let header = b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n";
        writer.write_all(header)?;
        Ok(Self {
            writer,
            pos: header.len(),
            w_pt: page_w_mm * 72.0 / 25.4,
            h_pt: page_h_mm * 72.0 / 25.4,
            page_obj_offsets: Vec::new(),
            page_ids: Vec::new(),
        })
    }

    fn write_bytes(&mut self, data: &[u8]) -> std::io::Result<()> {
        self.writer.write_all(data)?;
        self.pos += data.len();
        Ok(())
    }

    pub fn push_page(&mut self, page: &Page) -> std::io::Result<()> {
        let (dict, data) = match page {
            Page::Mono(g) => (
                format!(
                    "<</Type/XObject/Subtype/Image/Width {}/Height {}/ImageMask true\
                     /Decode[1 0]/BitsPerComponent 1/Interpolate false/Filter/FlateDecode",
                    g.w, g.h
                ),
                flate(&pack_mask(g)),
            ),
            Page::IndexedCmyk { w, h, idx } => (
                format!(
                    "<</Type/XObject/Subtype/Image/Width {w}/Height {h}\
                     /ColorSpace[/Indexed/DeviceCMYK {CMYK_PALETTE_MAX} <{CMYK_PALETTE_HEX}>]\
                     /BitsPerComponent 4/Interpolate false/Filter/FlateDecode"
                ),
                flate(&pack_nibbles(*w, *h, idx)),
            ),
        };
        let base_id = 3 + self.page_ids.len() * 3;
        let img_id = base_id;
        let c_id = base_id + 1;
        let p_id = base_id + 2;

        self.page_obj_offsets.push(self.pos);
        self.write_bytes(
            format!("{img_id} 0 obj\n{dict}/Length {}>>\nstream\n", data.len()).as_bytes(),
        )?;
        self.write_bytes(&data)?;
        self.write_bytes(b"\nendstream\nendobj\n")?;

        let content = format!("q {:.4} 0 0 {:.4} 0 0 cm /Im0 Do Q", self.w_pt, self.h_pt);
        self.page_obj_offsets.push(self.pos);
        self.write_bytes(
            format!(
                "{c_id} 0 obj\n<</Length {}>>\nstream\n{content}\nendstream\nendobj\n",
                content.len()
            )
            .as_bytes(),
        )?;

        self.page_obj_offsets.push(self.pos);
        self.write_bytes(
            format!(
                "{p_id} 0 obj\n<</Type/Page/Parent 2 0 R/MediaBox[0 0 {:.4} {:.4}]\
                 /Resources<</XObject<</Im0 {img_id} 0 R>>>>/Contents {c_id} 0 R>>\nendobj\n",
                self.w_pt, self.h_pt
            )
            .as_bytes(),
        )?;
        self.page_ids.push(p_id);
        Ok(())
    }

    pub fn finish(mut self) -> std::io::Result<usize> {
        let off1 = self.pos;
        self.write_bytes(b"1 0 obj\n<</Type/Catalog/Pages 2 0 R>>\nendobj\n")?;

        let kids: Vec<String> = self.page_ids.iter().map(|id| format!("{id} 0 R")).collect();
        let off2 = self.pos;
        self.write_bytes(
            format!(
                "2 0 obj\n<</Type/Pages/Kids[{}]/Count {}>>\nendobj\n",
                kids.join(" "),
                self.page_ids.len()
            )
            .as_bytes(),
        )?;

        let total_objs = 2 + self.page_obj_offsets.len();
        let xref_at = self.pos;
        self.write_bytes(format!("xref\n0 {}\n", total_objs + 1).as_bytes())?;
        self.write_bytes(b"0000000000 65535 f \n")?;
        self.write_bytes(format!("{off1:010} 00000 n \n").as_bytes())?;
        self.write_bytes(format!("{off2:010} 00000 n \n").as_bytes())?;
        let offs = std::mem::take(&mut self.page_obj_offsets);
        for o in offs {
            self.write_bytes(format!("{o:010} 00000 n \n").as_bytes())?;
        }
        self.write_bytes(
            format!(
                "trailer\n<</Size {}/Root 1 0 R>>\nstartxref\n{xref_at}\n%%EOF\n",
                total_objs + 1
            )
            .as_bytes(),
        )?;
        self.writer.flush()?;
        Ok(self.page_ids.len())
    }
}

/// Two 4-bit samples per byte, rows padded to a byte boundary.
fn pack_nibbles(w: usize, h: usize, idx: &[u8]) -> Vec<u8> {
    let stride = w.div_ceil(2);
    let mut out = vec![0u8; stride * h];
    for y in 0..h {
        for x in 0..w {
            let v = idx[y * w + x] & 0x0F;
            let o = y * stride + x / 2;
            if x % 2 == 0 {
                out[o] |= v << 4;
            } else {
                out[o] |= v;
            }
        }
    }
    out
}
