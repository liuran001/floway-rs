//! Port of `libs/platform/src/gzip.ts`. The Node target uses the web
//! `CompressionStream('gzip')`; both sides produce and accept standard gzip
//! members (RFC 1952), so either binary reads the other's dumps.

use std::io::{self, Read, Write};

use flate2::Compression;
use flate2::read::{MultiGzDecoder, ZlibDecoder};
use flate2::write::{GzEncoder, ZlibEncoder};

/// `gzipBytes`.
pub fn gzip_bytes(bytes: &[u8]) -> io::Result<Vec<u8>> {
    let mut encoder = GzEncoder::new(Vec::with_capacity(bytes.len() / 2 + 64), Compression::default());
    encoder.write_all(bytes)?;
    encoder.finish()
}

/// `gunzipBytes`: every concatenated member, like `DecompressionStream('gzip')`.
pub fn gunzip_bytes(bytes: &[u8]) -> io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(bytes.len() * 4);
    MultiGzDecoder::new(bytes).read_to_end(&mut out)?;
    Ok(out)
}

/// `CompressionStream('deflate')`: the zlib format (RFC 1950) HTTP names
/// `deflate`.
pub fn deflate_bytes(bytes: &[u8]) -> io::Result<Vec<u8>> {
    let mut encoder = ZlibEncoder::new(Vec::with_capacity(bytes.len() / 2 + 64), Compression::default());
    encoder.write_all(bytes)?;
    encoder.finish()
}

/// `DecompressionStream('deflate')`.
pub fn inflate_bytes(bytes: &[u8]) -> io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(bytes.len() * 4);
    ZlibDecoder::new(bytes).read_to_end(&mut out)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_rejects_garbage() {
        let body = b"{\"model\":\"x\"}".repeat(100);
        assert_eq!(gunzip_bytes(&gzip_bytes(&body).unwrap()).unwrap(), body);
        assert!(gunzip_bytes(b"not gzip").is_err());
        assert_eq!(inflate_bytes(&deflate_bytes(&body).unwrap()).unwrap(), body);
        assert!(inflate_bytes(b"not zlib").is_err());
    }
}
