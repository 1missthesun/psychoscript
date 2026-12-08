//! zip: building and reading archives, such as a function's deployment package.
//!
//! There is no web standard for zip, so this is two functions over bytes. An archive is deterministic: entries
//! keep the order they were given in, and every timestamp is the format's zero (1980-01-01), so the same files
//! make the same bytes and the same hash. Entries are deflated, or stored when that is smaller. There is no
//! zip64: an archive holds at most 65,535 entries and 4 GiB.

use std::io::{Read, Write};

use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;
use flate2::{Compression, Crc};
use psychoscript::{HostFunction, HostResult, HostValue};

use crate::convert::{bytes, field, items, number, object, text, type_error};

const LOCAL_HEADER: u32 = 0x0403_4b50;
const CENTRAL_HEADER: u32 = 0x0201_4b50;
const END_OF_DIRECTORY: u32 = 0x0605_4b50;
/// The version of the format an entry needs: 2.0, for deflate.
const VERSION_NEEDED: u16 = 20;
/// Made on Unix (3), so the external attributes hold a file mode.
const VERSION_MADE_BY: u16 = (3 << 8) | VERSION_NEEDED;
/// Names are UTF-8.
const FLAG_UTF8: u16 = 0x0800;
const METHOD_STORED: u16 = 0;
const METHOD_DEFLATED: u16 = 8;
/// 1980-01-01, the earliest date the format has.
const DOS_DATE: u16 = 0x0021;
const DEFAULT_FILE_MODE: u32 = 0o100_644;
const DEFAULT_DIRECTORY_MODE: u32 = 0o040_755;
/// The most a single entry may inflate to: a guard against an archive that is small and expands without end.
const MAX_ENTRY_BYTES: u64 = 1 << 30;

/// One file or directory of an archive. A directory's name ends with "/".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub data: Vec<u8>,
    /// The Unix mode, file type bits included.
    pub mode: u32,
}

/// What is wrong with an archive.
#[derive(Debug, thiserror::Error)]
pub enum ZipError {
    #[error("an archive holds at most 65,535 entries and 4 GiB")]
    TooLarge,
    #[error("the data is not a zip archive: {0}")]
    Malformed(&'static str),
    #[error("the entry {0} uses a compression method other than deflate")]
    Method(String),
    #[error("the entry {0} doesn't match its checksum")]
    Checksum(String),
}

fn checksum(data: &[u8]) -> u32 {
    let mut crc = Crc::new();
    crc.update(data);
    crc.sum()
}

fn deflate(data: &[u8]) -> Vec<u8> {
    let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
    // Writing into a Vec can't fail. If it ever did, the empty result makes the entry stored instead.
    encoder
        .write_all(data)
        .and_then(|()| encoder.finish())
        .unwrap_or_default()
}

fn narrow<T: TryFrom<usize>>(value: usize) -> Result<T, ZipError> {
    T::try_from(value).map_err(|_| ZipError::TooLarge)
}

/// Builds an archive of the entries, in the order given.
pub fn create(entries: &[Entry]) -> Result<Vec<u8>, ZipError> {
    let mut out = Vec::new();
    let mut directory = Vec::new();
    for entry in entries {
        let crc = checksum(&entry.data);
        let packed = deflate(&entry.data);
        let (method, body) = if !packed.is_empty() && packed.len() < entry.data.len() {
            (METHOD_DEFLATED, packed.as_slice())
        } else {
            (METHOD_STORED, entry.data.as_slice())
        };
        let offset: u32 = narrow(out.len())?;
        let name = entry.name.as_bytes();
        let sizes = (narrow::<u32>(body.len())?, narrow::<u32>(entry.data.len())?);
        let name_length: u16 = narrow(name.len())?;
        let shared = |out: &mut Vec<u8>| {
            out.extend_from_slice(&VERSION_NEEDED.to_le_bytes());
            out.extend_from_slice(&FLAG_UTF8.to_le_bytes());
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&DOS_DATE.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&sizes.0.to_le_bytes());
            out.extend_from_slice(&sizes.1.to_le_bytes());
            out.extend_from_slice(&name_length.to_le_bytes());
            // No extra field.
            out.extend_from_slice(&0u16.to_le_bytes());
        };
        out.extend_from_slice(&LOCAL_HEADER.to_le_bytes());
        shared(&mut out);
        out.extend_from_slice(name);
        out.extend_from_slice(body);

        directory.extend_from_slice(&CENTRAL_HEADER.to_le_bytes());
        directory.extend_from_slice(&VERSION_MADE_BY.to_le_bytes());
        shared(&mut directory);
        // No comment, disk 0, no internal attributes.
        directory.extend_from_slice(&[0u8; 6]);
        directory.extend_from_slice(&(entry.mode << 16).to_le_bytes());
        directory.extend_from_slice(&offset.to_le_bytes());
        directory.extend_from_slice(name);
    }
    let count: u16 = narrow(entries.len())?;
    let directory_offset: u32 = narrow(out.len())?;
    let directory_size: u32 = narrow(directory.len())?;
    out.extend_from_slice(&directory);
    out.extend_from_slice(&END_OF_DIRECTORY.to_le_bytes());
    out.extend_from_slice(&[0u8; 4]);
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&directory_size.to_le_bytes());
    out.extend_from_slice(&directory_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    Ok(out)
}

struct Cursor<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Cursor<'a> {
    fn take(&mut self, length: usize) -> Result<&'a [u8], ZipError> {
        let end = self
            .at
            .checked_add(length)
            .ok_or(ZipError::Malformed("a length overflows"))?;
        let slice = self
            .data
            .get(self.at..end)
            .ok_or(ZipError::Malformed("it ends in the middle of a record"))?;
        self.at = end;
        Ok(slice)
    }

    fn u16(&mut self) -> Result<u16, ZipError> {
        let bytes = self.take(2)?;
        Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
    }

    fn u32(&mut self) -> Result<u32, ZipError> {
        let bytes = self.take(4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }
}

/// Reads every entry of an archive, in the order of its directory.
pub fn read(data: &[u8]) -> Result<Vec<Entry>, ZipError> {
    let signature = END_OF_DIRECTORY.to_le_bytes();
    let end = data
        .windows(4)
        .rposition(|window| window == signature)
        .ok_or(ZipError::Malformed("it has no end-of-directory record"))?;
    let mut cursor = Cursor { data, at: end + 8 };
    let _on_this_disk = cursor.u16()?;
    let count = cursor.u16()?;
    let _directory_size = cursor.u32()?;
    let mut cursor = Cursor {
        data,
        at: cursor.u32()? as usize,
    };
    let mut entries = Vec::with_capacity(usize::from(count));
    for _ in 0..count {
        if cursor.u32()? != CENTRAL_HEADER {
            return Err(ZipError::Malformed("a directory record is missing"));
        }
        cursor.take(6)?;
        let method = cursor.u16()?;
        cursor.take(4)?;
        let crc = cursor.u32()?;
        let packed_size = cursor.u32()? as usize;
        let size = cursor.u32()?;
        let name_length = usize::from(cursor.u16()?);
        let extra_length = usize::from(cursor.u16()?);
        let comment_length = usize::from(cursor.u16()?);
        cursor.take(4)?;
        let attributes = cursor.u32()?;
        let offset = cursor.u32()? as usize;
        let name = String::from_utf8_lossy(cursor.take(name_length)?).into_owned();
        cursor.take(extra_length + comment_length)?;

        // The local header repeats the lengths of the name and the extra field, and its own count.
        let mut local = Cursor { data, at: offset };
        if local.u32()? != LOCAL_HEADER {
            return Err(ZipError::Malformed("an entry is missing"));
        }
        local.take(22)?;
        let skip = usize::from(local.u16()?) + usize::from(local.u16()?);
        local.take(skip)?;
        let body = local.take(packed_size)?;
        let content = match method {
            METHOD_STORED => body.to_vec(),
            METHOD_DEFLATED => {
                let mut content = Vec::with_capacity((size as usize).min(64 * 1024));
                DeflateDecoder::new(body)
                    .take(MAX_ENTRY_BYTES)
                    .read_to_end(&mut content)
                    .map_err(|_| ZipError::Malformed("an entry doesn't inflate"))?;
                content
            }
            _ => return Err(ZipError::Method(name)),
        };
        if checksum(&content) != crc {
            return Err(ZipError::Checksum(name));
        }
        let mode = match attributes >> 16 {
            0 if name.ends_with('/') => DEFAULT_DIRECTORY_MODE,
            0 => DEFAULT_FILE_MODE,
            mode => mode,
        };
        entries.push(Entry {
            name,
            data: content,
            mode,
        });
    }
    Ok(entries)
}

pub(crate) fn namespace() -> HostValue {
    let create = HostFunction::new(|args, _| -> HostResult {
        let mut entries = Vec::new();
        for item in items(args.first()) {
            let name = text(field(Some(item), "name"))
                .filter(|name| !name.is_empty())
                .ok_or_else(|| type_error("a zip entry has a name"))?;
            let data = match field(Some(item), "data") {
                Some(data) => bytes(Some(data)).ok_or_else(|| {
                    type_error(format!("the data of zip entry {name} is a string or bytes"))
                })?,
                None => Vec::new(),
            };
            let default = if name.ends_with('/') {
                DEFAULT_DIRECTORY_MODE
            } else {
                DEFAULT_FILE_MODE
            };
            let mode = match number(field(Some(item), "mode")) {
                // A mode without its type bits gets them from the name.
                Some(mode) if (mode as u32) & 0o170_000 == 0 => {
                    (mode as u32) | (default & 0o170_000)
                }
                Some(mode) => mode as u32,
                None => default,
            };
            entries.push(Entry { name, data, mode });
        }
        self::create(&entries)
            .map(HostValue::Bytes)
            .map_err(|error| type_error(error.to_string()))
    });
    let read = HostFunction::new(|args, _| -> HostResult {
        let Some(data) = bytes(args.first()) else {
            return Err(type_error("zip.read takes the archive's bytes"));
        };
        let entries = self::read(&data).map_err(|error| type_error(error.to_string()))?;
        Ok(HostValue::array(entries.into_iter().map(|entry| {
            object([
                ("name", HostValue::from(entry.name)),
                ("data", HostValue::Bytes(entry.data)),
                ("mode", HostValue::from(f64::from(entry.mode))),
            ])
        })))
    });
    object([
        ("create", HostValue::from(create)),
        ("read", HostValue::from(read)),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Vec<Entry> {
        vec![
            Entry {
                name: "index.js".to_owned(),
                data: b"export const handler = async () => ({ statusCode: 200 })\n".repeat(40),
                mode: 0o100_644,
            },
            Entry {
                name: "bin/".to_owned(),
                data: Vec::new(),
                mode: 0o040_755,
            },
            Entry {
                name: "bin/run".to_owned(),
                data: b"#!/bin/sh\n".to_vec(),
                mode: 0o100_755,
            },
        ]
    }

    #[test]
    fn an_archive_reads_back_what_went_in() {
        let entries = sample();
        let archive = create(&entries).unwrap();
        assert_eq!(read(&archive).unwrap(), entries);
    }

    #[test]
    fn the_same_entries_make_the_same_bytes() {
        assert_eq!(create(&sample()).unwrap(), create(&sample()).unwrap());
    }

    #[test]
    fn a_large_entry_is_deflated_and_a_small_one_stored() {
        let archive = create(&sample()).unwrap();
        let big = sample()[0].data.len();
        assert!(archive.len() < big);
        // The second local header's method field: stored, since deflating ten bytes makes them longer.
        let at = archive
            .windows(7)
            .position(|window| window == b"bin/run")
            .unwrap();
        assert_eq!(&archive[at - 22..at - 20], &METHOD_STORED.to_le_bytes());
    }

    #[test]
    fn damage_is_an_error_and_not_wrong_bytes() {
        let mut archive = create(&sample()).unwrap();
        assert!(matches!(read(b"not a zip"), Err(ZipError::Malformed(_))));
        let at = archive
            .windows(10)
            .position(|window| window == b"#!/bin/sh\n")
            .unwrap();
        archive[at] ^= 0xff;
        assert!(matches!(read(&archive), Err(ZipError::Checksum(name)) if name == "bin/run"));
    }
}
