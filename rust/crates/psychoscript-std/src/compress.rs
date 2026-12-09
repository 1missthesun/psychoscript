//! Compression streams: what CompressionStream and DecompressionStream stand on.
//!
//! The formats are the web's: "gzip", "deflate" (zlib, RFC 1950) and "deflate-raw" (RFC 1951). A stream is opened,
//! fed chunk by chunk and finished; each step hands back what the codec has produced so far, so nothing has to fit
//! in memory as a whole. Decompression is capped at 1 GiB in total per stream as a guard against compression bombs.
//!
//! An open stream is state the VM can't save: it is a codec in the host, and a program that resumed elsewhere would
//! hold a handle to nothing. So each open stream carries a [`SuspendGuard`], which refuses a suspend while the handle
//! is reachable and is released the moment the stream is finished, closed or broken.

use std::fmt;
use std::io::Write;
use std::sync::{Arc, Mutex};

use flate2::Compression;
use flate2::write::{
    DeflateDecoder, DeflateEncoder, GzDecoder, GzEncoder, ZlibDecoder, ZlibEncoder,
};
use psychoscript::{HostFunction, HostResult, HostValue, SuspendGuard};

use crate::convert::{bytes, object, text, type_error};

/// The most a decompression stream may produce in total: a guard against compression bombs.
const MAX_DECOMPRESSED_BYTES: u64 = 1 << 30;
const TOO_LARGE: &str = "the decompressed stream exceeds the 1 GiB limit";

#[derive(Debug)]
struct TooLarge;

impl fmt::Display for TooLarge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(TOO_LARGE)
    }
}

impl std::error::Error for TooLarge {}

fn is_too_large(error: &std::io::Error) -> bool {
    error.get_ref().is_some_and(|inner| inner.is::<TooLarge>())
}

fn stream_error(error: &std::io::Error, context: &str) -> HostValue {
    if is_too_large(error) {
        type_error(TOO_LARGE)
    } else {
        type_error(format!("{context}: {error}"))
    }
}

/// A buffer for one decompression stream whose total emitted bytes stay within a fixed budget across chunks.
struct Bounded {
    buf: Vec<u8>,
    remaining: u64,
}

impl Bounded {
    fn new(limit: u64) -> Self {
        Self {
            buf: Vec::new(),
            remaining: limit,
        }
    }

    fn take(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.buf)
    }
}

impl Write for Bounded {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if data.len() as u64 > self.remaining {
            return Err(std::io::Error::other(TooLarge));
        }
        self.buf.extend_from_slice(data);
        self.remaining -= data.len() as u64;
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

enum Codec {
    Gzip(GzEncoder<Vec<u8>>),
    Gunzip(GzDecoder<Bounded>),
    Zlib(ZlibEncoder<Vec<u8>>),
    Unzlib(ZlibDecoder<Bounded>),
    Deflate(DeflateEncoder<Vec<u8>>),
    Inflate(DeflateDecoder<Bounded>),
}

impl Codec {
    fn open(format: &str, compress: bool) -> Option<Codec> {
        Self::open_with_limit(format, compress, MAX_DECOMPRESSED_BYTES)
    }

    fn open_with_limit(format: &str, compress: bool, limit: u64) -> Option<Codec> {
        let level = Compression::default();
        Some(match (format, compress) {
            ("gzip", true) => Codec::Gzip(GzEncoder::new(Vec::new(), level)),
            ("gzip", false) => Codec::Gunzip(GzDecoder::new(Bounded::new(limit))),
            ("deflate", true) => Codec::Zlib(ZlibEncoder::new(Vec::new(), level)),
            ("deflate", false) => Codec::Unzlib(ZlibDecoder::new(Bounded::new(limit))),
            ("deflate-raw", true) => Codec::Deflate(DeflateEncoder::new(Vec::new(), level)),
            ("deflate-raw", false) => Codec::Inflate(DeflateDecoder::new(Bounded::new(limit))),
            _ => return None,
        })
    }

    /// Feeds a chunk and takes what the codec has produced so far.
    fn write(&mut self, chunk: &[u8]) -> std::io::Result<Vec<u8>> {
        match self {
            Codec::Gzip(codec) => codec
                .write_all(chunk)
                .map(|()| std::mem::take(codec.get_mut())),
            Codec::Gunzip(codec) => codec.write_all(chunk).map(|()| codec.get_mut().take()),
            Codec::Zlib(codec) => codec
                .write_all(chunk)
                .map(|()| std::mem::take(codec.get_mut())),
            Codec::Unzlib(codec) => codec.write_all(chunk).map(|()| codec.get_mut().take()),
            Codec::Deflate(codec) => codec
                .write_all(chunk)
                .map(|()| std::mem::take(codec.get_mut())),
            Codec::Inflate(codec) => codec.write_all(chunk).map(|()| codec.get_mut().take()),
        }
    }

    fn finish(self) -> std::io::Result<Vec<u8>> {
        match self {
            Codec::Gzip(codec) => codec.finish(),
            Codec::Gunzip(codec) => codec.finish().map(|bounded| bounded.buf),
            Codec::Zlib(codec) => codec.finish(),
            Codec::Unzlib(codec) => codec.finish().map(|bounded| bounded.buf),
            Codec::Deflate(codec) => codec.finish(),
            Codec::Inflate(codec) => codec.finish().map(|bounded| bounded.buf),
        }
    }
}

/// One open stream: the codec while it is open, and nothing once it is finished, closed or broken.
type Slot = Arc<Mutex<Option<Codec>>>;

fn lock(slot: &Mutex<Option<Codec>>) -> std::sync::MutexGuard<'_, Option<Codec>> {
    slot.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(crate) fn namespace() -> HostValue {
    let open = HostFunction::new(|args, _| -> HostResult {
        let format = text(args.first()).unwrap_or_default();
        // Everything but "compress" reads: the web's constructor is the only caller, and it names both.
        let direction = text(args.get(1)).unwrap_or_else(|| "decompress".to_owned());
        let Some(codec) = Codec::open(&format, direction == "compress") else {
            return Err(type_error(format!(
                "the compression formats are gzip, deflate and deflate-raw, not {format:?}"
            )));
        };
        let guard = SuspendGuard::new(format!("open {format} {direction} stream"));
        let slot: Slot = Arc::new(Mutex::new(Some(codec)));
        let write = {
            let slot = slot.clone();
            let release = guard.clone();
            let bound = guard.clone();
            HostFunction::new(move |args, _| -> HostResult {
                let Some(chunk) = bytes(args.first()) else {
                    return Err(type_error("a compression stream takes bytes"));
                };
                let mut held = lock(&slot);
                let produced = {
                    let Some(codec) = held.as_mut() else {
                        return Err(type_error("the compression stream is closed"));
                    };
                    codec.write(&chunk)
                };
                match produced {
                    Ok(out) => Ok(HostValue::Bytes(out)),
                    Err(error) => {
                        // A stream that saw invalid or oversized data is done.
                        *held = None;
                        release.release();
                        Err(stream_error(&error, "the data is not valid for the format"))
                    }
                }
            })
            .blocks_suspend(&bound)
        };
        let finish = {
            let slot = slot.clone();
            let release = guard.clone();
            let bound = guard.clone();
            HostFunction::new(move |_, _| -> HostResult {
                let taken = lock(&slot).take();
                release.release();
                let Some(codec) = taken else {
                    return Err(type_error("the compression stream is closed"));
                };
                codec
                    .finish()
                    .map(HostValue::Bytes)
                    .map_err(|error| stream_error(&error, "the data ends before the format does"))
            })
            .blocks_suspend(&bound)
        };
        let close = {
            let slot = slot.clone();
            let release = guard.clone();
            let bound = guard.clone();
            HostFunction::new(move |_, _| -> HostResult {
                drop(lock(&slot).take());
                release.release();
                Ok(HostValue::Undefined)
            })
            .blocks_suspend(&bound)
        };
        Ok(object([
            ("write", HostValue::from(write)),
            ("finish", HostValue::from(finish)),
            ("close", HostValue::from(close)),
        ]))
    });
    object([("open", HostValue::from(open))])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compress_all(format: &str, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut codec = Codec::open(format, true).unwrap();
        out.extend(codec.write(data).unwrap());
        out.extend(codec.finish().unwrap());
        out
    }

    fn round_trip(format: &str) {
        let data: Vec<u8> = (0..20_000u32)
            .flat_map(|n| (n % 251).to_le_bytes())
            .collect();
        let mut packed = Vec::new();
        let mut codec = Codec::open(format, true).unwrap();
        for chunk in data.chunks(777) {
            packed.extend(codec.write(chunk).unwrap());
        }
        packed.extend(codec.finish().unwrap());
        assert!(packed.len() < data.len());
        let mut unpacked = Vec::new();
        let mut codec = Codec::open(format, false).unwrap();
        for chunk in packed.chunks(100) {
            unpacked.extend(codec.write(chunk).unwrap());
        }
        unpacked.extend(codec.finish().unwrap());
        assert_eq!(unpacked, data);
    }

    #[test]
    fn every_format_round_trips_in_chunks() {
        for format in ["gzip", "deflate", "deflate-raw"] {
            round_trip(format);
        }
    }

    #[test]
    fn an_unknown_format_is_refused() {
        assert!(Codec::open("brotli", true).is_none());
    }

    #[test]
    fn a_large_bomb_fails_inside_write_and_tracks_budget_across_flushes() {
        // Larger than flate2's 32 KiB internal output buffer so writes flush repeatedly before finish.
        let data = vec![b'a'; 128 * 1024];
        for format in ["gzip", "deflate", "deflate-raw"] {
            let packed = compress_all(format, &data);

            // Exact limit passes across multiple flushed writes.
            let mut exact = Codec::open_with_limit(format, false, data.len() as u64).unwrap();
            let mut unpacked = Vec::new();
            let mut flushes = 0usize;
            for chunk in packed.chunks(32) {
                let produced = exact.write(chunk).unwrap();
                if !produced.is_empty() {
                    flushes += 1;
                    unpacked.extend(produced);
                }
            }
            unpacked.extend(exact.finish().unwrap());
            assert!(flushes >= 2, "{format}: expected multiple write flushes");
            assert_eq!(unpacked, data);

            // Single-chunk bomb fails directly inside write (never reaches finish).
            let mut single = Codec::open_with_limit(format, false, 40_000).unwrap();
            let error = single.write(&packed).unwrap_err();
            assert!(is_too_large(&error), "{format}: expected TooLarge in write");

            // Cumulative cap across multiple flushed writes fails once total output passes the cap.
            let mut chunked = Codec::open_with_limit(format, false, data.len() as u64 - 1).unwrap();
            let mut produced_before_error = 0usize;
            let mut write_error = None;
            for chunk in packed.chunks(32) {
                match chunked.write(chunk) {
                    Ok(produced) => produced_before_error += produced.len(),
                    Err(error) => {
                        write_error = Some(error);
                        break;
                    }
                }
            }
            assert!(
                produced_before_error > 0,
                "{format}: expected earlier writes to flush before hitting cap"
            );
            let error = write_error.unwrap_or_else(|| chunked.finish().unwrap_err());
            assert!(
                is_too_large(&error),
                "{format}: expected cumulative TooLarge"
            );
        }
    }

    #[test]
    fn an_overflow_flushed_at_finish_reports_too_large() {
        // Smaller than flate2's 32 KiB buffer so write buffers everything and finish flushes it.
        let data = vec![b'a'; 4096];
        for format in ["gzip", "deflate", "deflate-raw"] {
            let packed = compress_all(format, &data);
            let mut codec = Codec::open_with_limit(format, false, 4095).unwrap();
            assert!(codec.write(&packed).unwrap().is_empty());
            let error = codec.finish().unwrap_err();
            assert!(
                is_too_large(&error),
                "{format}: expected TooLarge in finish"
            );
        }
    }

    #[test]
    fn corrupt_and_truncated_streams_fail_as_format_errors() {
        let data = b"psychoscript compression test";
        for format in ["gzip", "deflate", "deflate-raw"] {
            let packed = compress_all(format, data);

            let mut truncated = Codec::open_with_limit(format, false, 4096).unwrap();
            let error = truncated
                .write(&packed[..packed.len() / 2])
                .and_then(|_| truncated.finish())
                .unwrap_err();
            assert!(!is_too_large(&error), "{format}: truncated stream");

            let mut trailing = packed.clone();
            trailing.push(b'x');
            let mut codec = Codec::open_with_limit(format, false, 4096).unwrap();
            let error = codec
                .write(&trailing)
                .and_then(|_| codec.finish())
                .unwrap_err();
            assert!(!is_too_large(&error), "{format}: trailing bytes");

            if format != "deflate-raw" {
                // Flip the last trailer byte (gzip ISIZE / zlib Adler-32).
                let mut bad_trailer = packed.clone();
                *bad_trailer.last_mut().unwrap() ^= 0xff;
                let mut codec = Codec::open_with_limit(format, false, 4096).unwrap();
                let error = codec
                    .write(&bad_trailer)
                    .and_then(|_| codec.finish())
                    .unwrap_err();
                assert!(!is_too_large(&error), "{format}: bad trailer");
            }
            if format == "gzip" {
                // Flip a gzip CRC-32 byte (bytes -8..-4).
                let mut bad_crc = packed;
                let at = bad_crc.len() - 5;
                bad_crc[at] ^= 0xff;
                let mut codec = Codec::open_with_limit(format, false, 4096).unwrap();
                let error = codec
                    .write(&bad_crc)
                    .and_then(|_| codec.finish())
                    .unwrap_err();
                assert!(!is_too_large(&error), "gzip: bad crc");
            }
        }
    }
}
