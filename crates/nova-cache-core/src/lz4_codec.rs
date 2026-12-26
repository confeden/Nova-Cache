use std::cell::RefCell;

use anyhow::{bail, Result};

pub const L2_COMPRESS_MAX_ACCEPTED: usize = 49_152;

const PROBE_LEN: usize = 4096;
const PROBE_MAX_OUT: usize = 3400;

thread_local! {
    static PROBE_BUF: RefCell<[u8; 4608]> = const { RefCell::new([0u8; 4608]) };
}

pub fn try_compress_l2_into(raw: &[u8], out: &mut Vec<u8>) -> Option<usize> {
    if raw.len() < PROBE_LEN || raw.len() > 65_536 {
        return None;
    }

    let probe_ok = PROBE_BUF.with(|cell| {
        let mut buf = cell.borrow_mut();
        match lz4_flex::block::compress_into(&raw[..PROBE_LEN], &mut buf[..]) {
            Ok(len) => len <= PROBE_MAX_OUT,
            Err(_) => false,
        }
    });
    if !probe_ok {
        return None;
    }

    let max_out = lz4_flex::block::get_maximum_output_size(raw.len());
    if out.len() < max_out {
        out.resize(max_out, 0);
    }
    let comp_len = lz4_flex::block::compress_into(raw, &mut out[..]).ok()?;
    if comp_len == 0 || comp_len > L2_COMPRESS_MAX_ACCEPTED || comp_len >= raw.len() {
        return None;
    }
    Some(comp_len)
}

pub fn try_compress_l2_block(raw: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let len = try_compress_l2_into(raw, &mut out)?;
    out.truncate(len);
    Some(out)
}

pub fn decompress_l2_into(compressed: &[u8], dst: &mut [u8]) -> Result<usize> {
    let written = lz4_flex::block::decompress_into(compressed, dst)
        .map_err(|e| anyhow::anyhow!("LZ4 decompress failed: {}", e))?;
    if written != dst.len() {
        bail!(
            "LZ4 decompress length mismatch: expected {}, got {}",
            dst.len(),
            written
        );
    }
    Ok(written)
}

pub fn decompress_l2_block(compressed: &[u8], expected_len: usize) -> Result<Vec<u8>> {
    let mut out = vec![0u8; expected_len];
    decompress_l2_into(compressed, &mut out)?;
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
