//! Block framing (PLAN.md section 5.4).
//!
//! ```text
//!  byte  0..2   block_index   u24 little-endian, unique within the document
//!  byte  3      flags         bit0 = parity block, bit1 = page filler
//!  byte  4..7   crc32c        over bytes 0..3 and 8..k-1
//!  byte  8..k-1 payload
//!  byte  k..254 Reed-Solomon parity
//! ```
//!
//! The index and CRC inside every block are what make a partial read useful: a
//! recovered codeword identifies and validates itself without the page
//! descriptor and without any other block.

use crate::crc::{crc32c, crc32c_update};
use crate::gf256::{rs_decode, rs_encode_parity, RsError};
use crate::layout::{Ecc, FormatVersion, BLOCK_HEADER, BLOCK_HEADER_V2, RS_N};

pub const FLAG_PARITY: u8 = 0x01;
pub const FLAG_FILLER: u8 = 0x02;
pub const FILLER_INDEX: u32 = 0x00FF_FFFF;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    pub index: u32,
    pub flags: u8,
    pub payload: Vec<u8>,
}

impl Block {
    pub fn is_parity(&self) -> bool {
        self.flags & FLAG_PARITY != 0
    }
    pub fn is_filler(&self) -> bool {
        self.flags & FLAG_FILLER != 0 || self.index == FILLER_INDEX
    }

    /// Frame and Reed-Solomon encode into a full 255-symbol v1 codeword.
    pub fn to_codeword(&self, ecc: Ecc) -> Vec<u8> {
        let k = ecc.k();
        assert_eq!(self.payload.len(), ecc.payload(), "payload length mismatch");
        let mut msg = vec![0u8; k];
        msg[0..3].copy_from_slice(&self.index.to_le_bytes()[0..3]);
        msg[3] = self.flags;
        msg[BLOCK_HEADER..].copy_from_slice(&self.payload);
        let crc = crc32c_update(crc32c(&msg[0..4]), &self.payload);
        msg[4..8].copy_from_slice(&crc.to_le_bytes());
        let parity = rs_encode_parity(&msg, ecc.nsym());
        msg.extend(parity);
        debug_assert_eq!(msg.len(), RS_N);
        msg
    }

    /// Frame and Reed-Solomon encode into a full 255-symbol v2 codeword.
    ///
    /// `index` and `flags` are derived from the page descriptor and codeword
    /// slot rather than stored on paper, freeing 4 bytes per block (+2.2% at
    /// ECC Q) while keeping them cryptographically bound into the 32-bit CRC.
    pub fn to_codeword_v2(&self, ecc: Ecc) -> Vec<u8> {
        let k = ecc.k();
        assert_eq!(
            self.payload.len(),
            ecc.payload_for(FormatVersion::V2),
            "v2 payload length mismatch"
        );
        let mut hdr = [0u8; 4];
        hdr[0..3].copy_from_slice(&self.index.to_le_bytes()[0..3]);
        hdr[3] = self.flags;
        let crc = crc32c_update(crc32c(&hdr), &self.payload);
        let mut msg = vec![0u8; k];
        msg[0..BLOCK_HEADER_V2].copy_from_slice(&crc.to_le_bytes());
        msg[BLOCK_HEADER_V2..].copy_from_slice(&self.payload);
        let parity = rs_encode_parity(&msg, ecc.nsym());
        msg.extend(parity);
        debug_assert_eq!(msg.len(), RS_N);
        msg
    }

    pub fn to_codeword_for(&self, ecc: Ecc, ver: FormatVersion) -> Vec<u8> {
        match ver {
            FormatVersion::V1 => self.to_codeword(ecc),
            FormatVersion::V2 => self.to_codeword_v2(ecc),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockError {
    Rs,
    Crc,
}

#[derive(Debug, Clone)]
pub struct BlockDecode {
    pub block: Block,
    /// Symbols altered by Reed-Solomon, as a fraction of correction capacity.
    pub margin: f64,
    pub corrected: usize,
}

fn spent_margin(cw: &[u8], buf: &[u8], erasures: &[usize], corrected: usize, nsym: usize) -> f64 {
    // Erasures cost one parity symbol each, unknown errors outside them cost two.
    let spent = if erasures.is_empty() {
        (corrected * 2) as f64
    } else {
        let mut is_erasure = [false; RS_N];
        let mut n_erasures = 0usize;
        for &p in erasures {
            if p < RS_N && !is_erasure[p] {
                is_erasure[p] = true;
                n_erasures += 1;
            }
        }
        let non_erasure = (0..RS_N)
            .filter(|&i| buf[i] != cw[i] && !is_erasure[i])
            .count();
        (n_erasures + non_erasure * 2) as f64
    };
    (spent / nsym as f64).min(1.0)
}

/// Decode one 255-symbol v1 codeword. `erasures` are symbol positions the sampler
/// flagged as unreliable; RS spends one parity symbol per erasure instead of two.
pub fn decode_codeword(cw: &[u8], ecc: Ecc, erasures: &[usize]) -> Result<BlockDecode, BlockError> {
    if cw.len() != RS_N {
        return Err(BlockError::Rs);
    }
    let mut buf = cw.to_vec();
    let nsym = ecc.nsym();
    let corrected = rs_decode(&mut buf, nsym, erasures).map_err(|e| match e {
        RsError::TooManyErrors => BlockError::Rs,
    })?;

    let k = ecc.k();
    let index = u32::from_le_bytes([buf[0], buf[1], buf[2], 0]);
    let flags = buf[3];
    let want = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
    let payload = buf[BLOCK_HEADER..k].to_vec();
    if crc32c_update(crc32c(&buf[0..4]), &payload) != want {
        return Err(BlockError::Crc);
    }
    let margin = spent_margin(cw, &buf, erasures, corrected, nsym);
    Ok(BlockDecode {
        block: Block {
            index,
            flags,
            payload,
        },
        margin,
        corrected,
    })
}

/// Decode one 255-symbol v2 codeword with implicit `(index, flags)` verified
/// through the codeword's 32-bit CRC-32C.
pub fn decode_codeword_v2(
    cw: &[u8],
    ecc: Ecc,
    erasures: &[usize],
    index: u32,
    flags: u8,
) -> Result<BlockDecode, BlockError> {
    if cw.len() != RS_N {
        return Err(BlockError::Rs);
    }
    let mut buf = cw.to_vec();
    let nsym = ecc.nsym();
    let corrected = rs_decode(&mut buf, nsym, erasures).map_err(|e| match e {
        RsError::TooManyErrors => BlockError::Rs,
    })?;

    let k = ecc.k();
    let want = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
    let payload = buf[BLOCK_HEADER_V2..k].to_vec();
    let mut hdr = [0u8; 4];
    hdr[0..3].copy_from_slice(&index.to_le_bytes()[0..3]);
    hdr[3] = flags;
    if crc32c_update(crc32c(&hdr), &payload) != want {
        return Err(BlockError::Crc);
    }
    let margin = spent_margin(cw, &buf, erasures, corrected, nsym);
    Ok(BlockDecode {
        block: Block {
            index,
            flags,
            payload,
        },
        margin,
        corrected,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_and_recovers_a_block() {
        let ecc = Ecc::Q;
        let b = Block {
            index: 0x00AB_CDEF & 0x00FF_FFFF,
            flags: FLAG_PARITY,
            payload: (0..ecc.payload()).map(|i| (i * 31 % 251) as u8).collect(),
        };
        let mut cw = b.to_codeword(ecc);
        for i in 0..ecc.nsym() / 2 {
            cw[i * 3] ^= 0x5a;
        }
        let d = decode_codeword(&cw, ecc, &[]).unwrap();
        assert_eq!(d.block, b);
        assert!(d.margin > 0.9);
    }

    #[test]
    fn frames_and_recovers_a_v2_block_and_binds_index() {
        let ecc = Ecc::Q;
        let b = Block {
            index: 0x0012_3456,
            flags: FLAG_PARITY,
            payload: (0..ecc.payload_for(FormatVersion::V2))
                .map(|i| (i * 37 % 251) as u8)
                .collect(),
        };
        let mut cw = b.to_codeword_v2(ecc);
        for i in 0..ecc.nsym() / 2 {
            cw[i * 3] ^= 0x3c;
        }
        let d = decode_codeword_v2(&cw, ecc, &[], b.index, b.flags).unwrap();
        assert_eq!(d.block, b);
        assert!(d.margin > 0.9);
        // Wrong implicit index or flags must fail the CRC check.
        assert_eq!(
            decode_codeword_v2(&cw, ecc, &[], b.index + 1, b.flags).unwrap_err(),
            BlockError::Crc
        );
        assert_eq!(
            decode_codeword_v2(&cw, ecc, &[], b.index, 0).unwrap_err(),
            BlockError::Crc
        );
    }

    #[test]
    fn detects_corruption_beyond_capacity() {
        let ecc = Ecc::M;
        let b = Block {
            index: 42,
            flags: 0,
            payload: vec![0xAA; ecc.payload()],
        };
        let mut cw = b.to_codeword(ecc);
        for i in 0..ecc.nsym() {
            cw[i * 2] ^= 0xff;
        }
        assert!(decode_codeword(&cw, ecc, &[]).is_err());
    }
}
