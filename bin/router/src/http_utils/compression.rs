use std::io::{self, Read, Write};

use tokio::time::Instant;

use crate::config::traffic_shaping::{
    BrotliCompressionConfig, CompressionAlgorithm, CompressionAlgorithmConfig,
    ZstdCompressionConfig,
};

pub fn compress(data: &[u8], algorithm: CompressionAlgorithmConfig) -> Option<Vec<u8>> {
    match algorithm {
        CompressionAlgorithmConfig::Gzip => gzip_compress(data),
        CompressionAlgorithmConfig::Deflate => deflate_compress(data),
        CompressionAlgorithmConfig::Br(config) => brotli_compress(data, config),
        CompressionAlgorithmConfig::Zstd(config) => zstd_compress(data, config),
    }
}

pub fn decompress(data: &[u8], algorithm: CompressionAlgorithm) -> Option<Vec<u8>> {
    with_decoder(data, algorithm, |decoder| {
        let mut out = Vec::new();
        decoder.read_to_end(&mut out)?;
        Ok(out)
    })
    .ok()
}

pub(crate) enum LimitedDecodeError {
    Invalid,
    SizeLimit,
    Timeout,
}

pub(crate) fn decompress_limited(
    data: &[u8],
    algorithm: CompressionAlgorithm,
    limit: usize,
    deadline: Option<Instant>,
) -> Result<Vec<u8>, LimitedDecodeError> {
    struct DeadlineReader<'a> {
        data: &'a [u8],
        deadline: Option<Instant>,
    }

    impl Read for DeadlineReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self
                .deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
            {
                return Err(io::ErrorKind::TimedOut.into());
            }
            self.data.read(buf)
        }
    }

    with_decoder(DeadlineReader { data, deadline }, algorithm, |decoder| {
        let mut out = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let left = limit - out.len();
            let to_read = buf.len().min(left.saturating_add(1));
            let n = decoder.read(&mut buf[..to_read])?;
            if n > left {
                return Ok(Err(LimitedDecodeError::SizeLimit));
            }
            if n == 0 {
                return Ok(Ok(out));
            }
            out.extend_from_slice(&buf[..n]);
        }
    })
    .map_err(|err| match err.kind() {
        io::ErrorKind::TimedOut => LimitedDecodeError::Timeout,
        _ => LimitedDecodeError::Invalid,
    })?
}

fn with_decoder<T>(
    data: impl Read,
    algorithm: CompressionAlgorithm,
    decode: impl FnOnce(&mut dyn Read) -> io::Result<T>,
) -> io::Result<T> {
    match algorithm {
        CompressionAlgorithm::Gzip => decode(&mut flate2::read::GzDecoder::new(data)),
        CompressionAlgorithm::Deflate => decode(&mut flate2::read::ZlibDecoder::new(data)),
        CompressionAlgorithm::Br => decode(&mut brotli::Decompressor::new(data, 4096)),
        CompressionAlgorithm::Zstd => decode(&mut zstd::stream::read::Decoder::new(data)?),
    }
}

fn gzip_compress(data: &[u8]) -> Option<Vec<u8>> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(data).ok()?;
    encoder.finish().ok()
}

fn deflate_compress(data: &[u8]) -> Option<Vec<u8>> {
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(data).ok()?;
    encoder.finish().ok()
}

fn brotli_compress(data: &[u8], config: BrotliCompressionConfig) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut writer = brotli::CompressorWriter::new(&mut out, 4096, config.quality as u32, 22);
    writer.write_all(data).ok()?;
    drop(writer);
    Some(out)
}

fn zstd_compress(data: &[u8], config: ZstdCompressionConfig) -> Option<Vec<u8>> {
    zstd::stream::encode_all(data, config.level).ok()
}
