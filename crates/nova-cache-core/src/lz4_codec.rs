//! Selective LZ4 block compression for L2 SSD slots.
//!
//! Uses a fast 4 KB probe to reject incompressible media/archives in microseconds,
//! and only accepts compressed output when it saves at least 25% (>= 16 KB on 64 KB
//! blocks) so SSD I/O actually transfers fewer 4 KB sectors.

use anyhow::{bail, Result};

/// Maximum accepted compressed payload length for a 64 KB L2 block (75% of 64 KB).
pub const L2_COMPRESS_MAX_ACCEPTED: usize = 49_152;

const PROBE_LEN: usize = 4096;
const PROBE_MAX_OUT: usize = 3400;

/// Attempt to compress a raw L2 block (4 KB ..= 64 KB).
/// Returns `Some(compressed)` only when compression saves at least 25% of the block.
pub fn try_compress_l2_block(raw: &[u8]) -> Option<Vec<u8>> {
    if raw.len() < PROBE_LEN || raw.len() > 65_536 {
        return None;
    }

    // Fast incompressible probe on the first 4 KB
    let probe = lz4_flex::block::compress(&raw[..PROBE_LEN]);
    if probe.len() > PROBE_MAX_OUT {
        return None;
    }

    let comp = lz4_flex::block::compress(raw);
    if comp.is_empty() || comp.len() > L2_COMPRESS_MAX_ACCEPTED || comp.len() >= raw.len() {
        return None;
    }

    Some(comp)
}

/// Decompress an LZ4 block payload previously produced by `try_compress_l2_block`.
pub fn decompress_l2_block(compressed: &[u8], expected_len: usize) -> Result<Vec<u8>> {
    let out = lz4_flex::block::decompress(compressed, expected_len)
        .map_err(|e| anyhow::anyhow!("LZ4 decompress failed: {}", e))?;
    if out.len() != expected_len {
        bail!(
            "LZ4 decompress length mismatch: expected {}, got {}",
            expected_len,
            out.len()
        );
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_compressible_shader_text_roundtrip() {
        let mut raw = Vec::with_capacity(65_536);
        let snippet = b"float4 main(float2 uv : TEXCOORD0) : SV_Target { return tex.Sample(samp, uv) * color; }\n";
        while raw.len() + snippet.len() <= 65_536 {
            raw.extend_from_slice(snippet);
        }
        raw.resize(65_536, b' ');

        let comp = try_compress_l2_block(&raw).expect("Shader text should compress");
        assert!(comp.len() <= L2_COMPRESS_MAX_ACCEPTED);
        assert!(comp.len() < raw.len() / 4, "Expected >4x compression, got {}", comp.len());

        let restored = decompress_l2_block(&comp, raw.len()).expect("Decompress should succeed");
        assert_eq!(restored, raw);
    }

    #[test]
    fn test_incompressible_random_rejected() {
        let mut s: u64 = 0xDEAD_BEEF_CAFE_BABE;
        let mut raw = vec![0u8; 65_536];
        for b in &mut raw {
            s ^= s >> 12;
            s ^= s << 25;
            s ^= s >> 27;
            *b = (s.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 56) as u8;
        }
        assert!(try_compress_l2_block(&raw).is_none());
    }

    #[test]
    fn test_zero_block_roundtrip() {
        let raw = vec![0u8; 65_536];
        let comp = try_compress_l2_block(&raw).expect("Zero block should compress");
        assert!(comp.len() < 512);
        let restored = decompress_l2_block(&comp, raw.len()).unwrap();
        assert_eq!(restored, raw);
    }

    #[test]
    fn test_corrupt_stream_errors() {
        let bad = [0xFFu8; 16];
        assert!(decompress_l2_block(&bad, 65_536).is_err());
    }
}
