//! Compression streams: what CompressionStream and DecompressionStream stand on.
//!
//! The formats are the web's: "gzip", "deflate" (zlib, RFC 1950) and "deflate-raw" (RFC 1951). A stream is opened,
//! fed chunk by chunk and finished; each step hands back what the codec has produced so far, so nothing has to fit
//! in memory as a whole.
//!
//! An open stream is state the VM can't save: it is a codec in the host, and a program that resumed elsewhere would
//! hold a handle to nothing. So each open stream carries a [`SuspendGuard`], which refuses a suspend while the handle
//! is reachable and is released the moment the stream is finished, closed or broken.

use std::io::Write;
use std::sync::{Arc, Mutex};

use flate2::Compression;
use flate2::write::{
    DeflateDecoder, DeflateEncoder, GzDecoder, GzEncoder, ZlibDecoder, ZlibEncoder,
};
use psychoscript::{HostFunction, HostResult, HostValue, SuspendGuard};

use crate::convert::{bytes, object, text, type_error};

enum Codec {
    Gzip(GzEncoder<Vec<u8>>),
    Gunzip(GzDecoder<Vec<u8>>),
    Zlib(ZlibEncoder<Vec<u8>>),
    Unzlib(ZlibDecoder<Vec<u8>>),
    Deflate(DeflateEncoder<Vec<u8>>),
    Inflate(DeflateDecoder<Vec<u8>>),
}

impl Codec {
    fn open(format: &str, compress: bool) -> Option<Codec> {
        let level = Compression::default();
        Some(match (format, compress) {
            ("gzip", true) => Codec::Gzip(GzEncoder::new(Vec::new(), level)),
            ("gzip", false) => Codec::Gunzip(GzDecoder::new(Vec::new())),
            ("deflate", true) => Codec::Zlib(ZlibEncoder::new(Vec::new(), level)),
            ("deflate", false) => Codec::Unzlib(ZlibDecoder::new(Vec::new())),
            ("deflate-raw", true) => Codec::Deflate(DeflateEncoder::new(Vec::new(), level)),
            ("deflate-raw", false) => Codec::Inflate(DeflateDecoder::new(Vec::new())),
            _ => return None,
        })
    }

    /// Feeds a chunk and takes what the codec has produced so far.
    fn write(&mut self, chunk: &[u8]) -> std::io::Result<Vec<u8>> {
        match self {
            Codec::Gzip(codec) => codec
                .write_all(chunk)
                .map(|()| std::mem::take(codec.get_mut())),
            Codec::Gunzip(codec) => codec
                .write_all(chunk)
                .map(|()| std::mem::take(codec.get_mut())),
            Codec::Zlib(codec) => codec
                .write_all(chunk)
                .map(|()| std::mem::take(codec.get_mut())),
            Codec::Unzlib(codec) => codec
                .write_all(chunk)
                .map(|()| std::mem::take(codec.get_mut())),
            Codec::Deflate(codec) => codec
                .write_all(chunk)
                .map(|()| std::mem::take(codec.get_mut())),
            Codec::Inflate(codec) => codec
                .write_all(chunk)
                .map(|()| std::mem::take(codec.get_mut())),
        }
    }

    fn finish(self) -> std::io::Result<Vec<u8>> {
        match self {
            Codec::Gzip(codec) => codec.finish(),
            Codec::Gunzip(codec) => codec.finish(),
            Codec::Zlib(codec) => codec.finish(),
            Codec::Unzlib(codec) => codec.finish(),
            Codec::Deflate(codec) => codec.finish(),
            Codec::Inflate(codec) => codec.finish(),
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
                        // A stream that saw data its format doesn't allow is done.
                        *held = None;
                        release.release();
                        Err(type_error(format!(
                            "the data is not valid for the format: {error}"
                        )))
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
                codec.finish().map(HostValue::Bytes).map_err(|error| {
                    type_error(format!("the data ends before the format does: {error}"))
                })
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
}
