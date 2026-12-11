//! fs: the files of the machine. read, list, stat, write and remove, and nothing else.
//!
//! There is no web standard for files, so this stays as small as it can. A relative path is relative to the
//! directory the embedder names. A read can bring a secret in as a handle: the whole file, or with a seal
//! (crate::seal) the values at the paths of a JSON file, or what a pattern finds in a text one. A write is atomic:
//! the data goes to a temporary file beside the target, which is then renamed over it. Which paths are in reach is
//! the [`FsScope`] the embedder picked: every one, as the trusted driver that first had this library wants, or the
//! roots it names.

use std::io::{Read as _, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use psychoscript::{HostFunction, HostResult, HostValue, Returned};
use zeroize::Zeroizing;

use crate::convert::{
    bytes, choice, field, flag, io_error, labeled, number, object, text, thrown, type_error,
};
use crate::scope::FsScope;
use crate::seal::{MAX_SEALED, Seal, Unsealable};
use crate::secrets::Secrets;
use crate::task::blocking;

/// Names each temporary file of a write apart, so two writes of one path never pick the same one.
static TEMPORARY: AtomicU64 = AtomicU64::new(0);

fn pending<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
    finish: impl FnOnce(T) -> HostResult + Send + 'static,
) -> Returned {
    let done = blocking(work);
    Returned::Pending(Box::pin(async move { finish(done.await) }))
}

/// The path a call names, resolved through the scope, or the error the program gets.
///
/// The type is checked before the scope sees anything, so a missing or empty path is the same TypeError
/// whether or not the scope would have refused it.
fn resolve(
    scope: &FsScope,
    cwd: &Path,
    args: &[HostValue],
    through: impl FnOnce(&FsScope, &Path, &str) -> std::io::Result<PathBuf>,
) -> Result<PathBuf, HostValue> {
    let raw = text(args.first())
        .filter(|path| !path.is_empty())
        .ok_or_else(|| type_error("a path is a non-empty string"))?;
    // A path outside the scope is a permission error with a code, as a refused file is.
    through(scope, cwd, &raw).map_err(|error| io_error(&error, &raw))
}

fn kind(file_type: std::fs::FileType) -> &'static str {
    if file_type.is_symlink() {
        "symlink"
    } else if file_type.is_dir() {
        "directory"
    } else if file_type.is_file() {
        "file"
    } else {
        "other"
    }
}

#[cfg(unix)]
fn mode_of(metadata: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o7777
}

#[cfg(not(unix))]
fn mode_of(metadata: &std::fs::Metadata) -> u32 {
    if metadata.permissions().readonly() {
        0o444
    } else {
        0o644
    }
}

#[cfg(unix)]
fn open_temp(path: &Path, mode: Option<u32>) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    if let Some(mode) = mode {
        // Defer setuid/setgid/sticky bits until fchmod after the full write finishes.
        options.mode(mode & 0o777);
    }
    options.open(path)
}

#[cfg(not(unix))]
fn open_temp(path: &Path, _: Option<u32>) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
}

#[cfg(unix)]
fn set_mode(file: &std::fs::File, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(std::fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn set_mode(_: &std::fs::File, _: u32) -> std::io::Result<()> {
    Ok(())
}

fn write_via_temp(path: &Path, temp: &Path, data: &[u8], mode: Option<u32>) -> std::io::Result<()> {
    let mut file = open_temp(temp, mode)?;
    let written = (|| {
        file.write_all(data)?;
        if let Some(mode) = mode {
            set_mode(&file, mode)?;
        }
        drop(file);
        std::fs::rename(temp, path)
    })();
    if written.is_err() {
        drop(std::fs::remove_file(temp));
    }
    written
}

/// Writes a file through a temporary one beside it, so a reader never sees half of it.
fn write_atomic(path: &Path, data: &[u8], mode: Option<u32>) -> std::io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let sequence = TEMPORARY.fetch_add(1, Ordering::Relaxed);
    let mut name = path
        .file_name()
        .map(|name| name.to_os_string())
        .unwrap_or_default();
    name.push(format!(".tmp{}-{sequence}", std::process::id()));
    let temp = path.with_file_name(name);
    write_via_temp(path, &temp, data, mode)
}

/// What fs.read's options ask for: an encoding, the whole file as a handle, or a seal of some of it. An option that
/// keeps a secret and can't be read is an error, never a read of the file as it is.
fn read_options(
    options: Option<&HostValue>,
) -> Result<(Option<String>, bool, Option<Seal>), HostValue> {
    if options.is_some_and(labeled) {
        return Err(type_error(
            "the options of fs.read are a labeled value, which it can't read",
        ));
    }
    // An encoding's name or an object of options. Anything else, a list of paths or a RegExp given as the options
    // and not as their seal too, would read as no options at all.
    let encoding = match options {
        None | Some(HostValue::Undefined | HostValue::Null) => None,
        Some(HostValue::String(_)) => text(options),
        Some(HostValue::Object(_)) => match field(options, "encoding") {
            None => None,
            Some(HostValue::String(name)) => Some(name.to_string_lossy().into_owned()),
            Some(_) => {
                return Err(type_error(
                    "fs.read's encoding is a string, such as \"utf8\"",
                ));
            }
        },
        Some(_) => {
            return Err(type_error(
                "the options of fs.read are an encoding, such as \"utf8\", or an object, such as { seal: [\"$.token\"] }",
            ));
        }
    };
    let secret = choice(field(options, "secret"), "fs.read's secret")?.unwrap_or(false);
    let seal = Seal::of(field(options, "seal"))?;
    if secret && seal.is_some() {
        return Err(type_error(
            "fs.read seals the whole file ({ secret: true }) or some of it ({ seal }), not both",
        ));
    }
    if seal.is_some() && !matches!(encoding.as_deref(), None | Some("utf8" | "utf-8")) {
        return Err(type_error("a file read with a seal is text, in utf8"));
    }
    Ok((encoding, secret, seal))
}

/// What fs.read's worker read: the whole file, or what a seal made of it.
enum Read {
    Whole(std::io::Result<Zeroizing<Vec<u8>>>),
    Sealed(std::io::Result<Result<String, Unsealable>>),
}

/// A file to seal, read no further than one byte past what a seal takes, so a larger one is never read whole.
fn read_to_seal(path: &Path) -> std::io::Result<Result<Zeroizing<Vec<u8>>, Unsealable>> {
    read_to_seal_file(std::fs::File::open(path)?)
}

fn read_to_seal_file(
    file: std::fs::File,
) -> std::io::Result<Result<Zeroizing<Vec<u8>>, Unsealable>> {
    let limit = MAX_SEALED as u64 + 1;
    let size = match file.metadata() {
        Ok(meta) if meta.is_file() && meta.len() > MAX_SEALED as u64 => {
            return Ok(Err(Unsealable::TooLarge));
        }
        Ok(meta) if meta.is_file() => meta.len() as usize,
        // Only trust `st_size` on regular files; pipes, FIFOs and devices stream up to `limit`.
        _ => 0,
    };
    // Room for all of it up front, as far as its size says, so the bytes aren't left behind in a smaller buffer.
    let mut data = Zeroizing::new(Vec::with_capacity(size + 1));
    file.take(limit).read_to_end(&mut data)?;
    if data.len() > MAX_SEALED {
        return Ok(Err(Unsealable::TooLarge));
    }
    Ok(Ok(data))
}

pub(crate) fn namespace(cwd: &Path, secrets: &Arc<dyn Secrets>, scope: &FsScope) -> HostValue {
    let read = {
        let (cwd, secrets, scope) = (cwd.to_path_buf(), secrets.clone(), scope.clone());
        HostFunction::new(move |args, _| -> Returned {
            let path = match resolve(&scope, &cwd, &args, |scope, cwd, raw| {
                scope.resolve_read(cwd, raw)
            }) {
                Ok(path) => path,
                Err(error) => return Returned::Now(Err(error)),
            };
            let (encoding, secret, seal) = match read_options(args.get(1)) {
                Ok(options) => options,
                Err(error) => return Returned::Now(Err(error)),
            };
            let (sealer, secrets) = (secrets.clone(), secrets.clone());
            pending(
                move || {
                    // A seal is applied here, off the run's thread, to no more than it can seal: the file's bytes
                    // are zeroed and gone before the answer goes back.
                    let read = match &seal {
                        None => Read::Whole(std::fs::read(&path).map(Zeroizing::new)),
                        Some(seal) => Read::Sealed(read_to_seal(&path).map(|result| {
                            result.and_then(|data| seal.apply(&data, sealer.as_ref()))
                        })),
                    };
                    (read, path)
                },
                move |(read, path)| {
                    let what = path.display().to_string();
                    let read = match read {
                        Read::Whole(read) => read,
                        Read::Sealed(sealed) => {
                            return sealed
                                .map_err(|error| io_error(&error, &what))?
                                .map(HostValue::from)
                                .map_err(|why| thrown("Error", why.message(&what)));
                        }
                    };
                    let mut data = read.map_err(|error| io_error(&error, &what))?;
                    if secret {
                        return Ok(HostValue::from(secrets.seal(data)));
                    }
                    match encoding.as_deref() {
                        None => Ok(HostValue::Bytes(std::mem::take(&mut *data))),
                        Some("utf8" | "utf-8") => {
                            Ok(HostValue::from(String::from_utf8_lossy(&data).into_owned()))
                        }
                        Some(other) => Err(type_error(format!(
                            "fs.read knows the encoding utf8, not {other}"
                        ))),
                    }
                },
            )
        })
    };
    let write = {
        let (cwd, secrets, scope) = (cwd.to_path_buf(), secrets.clone(), scope.clone());
        HostFunction::new(move |args, _| -> Returned {
            let path = match resolve(&scope, &cwd, &args, |scope, cwd, raw| {
                scope.resolve_write(cwd, raw)
            }) {
                Ok(path) => path,
                Err(error) => return Returned::Now(Err(error)),
            };
            let Some(data) = bytes(args.get(1)) else {
                return Returned::Now(Err(type_error(
                    "fs.write takes a string, an ArrayBuffer or a view of one",
                )));
            };
            // A handle in the data goes out as its bytes, here in the host.
            let data = match secrets.reveal(&data) {
                Ok(revealed) => revealed.bytes,
                Err(error) => return Returned::Now(Err(type_error(error.to_string()))),
            };
            // A mode the scope allows: roots keep the permission bits and drop setuid, setgid and sticky.
            let mode = number(field(args.get(2), "mode")).map(|mode| scope.mask_mode(mode as u32));
            pending(
                move || (write_atomic(&path, &data, mode), path),
                |(written, path)| {
                    written.map_err(|error| io_error(&error, &path.display().to_string()))?;
                    Ok(HostValue::Undefined)
                },
            )
        })
    };
    let list = {
        let (cwd, scope) = (cwd.to_path_buf(), scope.clone());
        HostFunction::new(move |args, _| -> Returned {
            let path = match resolve(&scope, &cwd, &args, |scope, cwd, raw| {
                scope.resolve_dir(cwd, raw)
            }) {
                Ok(path) => path,
                Err(error) => return Returned::Now(Err(error)),
            };
            pending(
                move || {
                    let mut found = Vec::new();
                    for entry in std::fs::read_dir(&path)? {
                        let entry = entry?;
                        found.push((
                            entry.file_name().to_string_lossy().into_owned(),
                            kind(entry.file_type()?),
                        ));
                    }
                    found.sort();
                    Ok::<_, std::io::Error>(found)
                },
                |found| {
                    let found = found.map_err(|error| io_error(&error, "fs.list"))?;
                    Ok(HostValue::array(found.into_iter().map(|(name, kind)| {
                        object([
                            ("name", HostValue::from(name)),
                            ("type", HostValue::from(kind)),
                        ])
                    })))
                },
            )
        })
    };
    let stat = {
        let (cwd, scope) = (cwd.to_path_buf(), scope.clone());
        HostFunction::new(move |args, _| -> Returned {
            let path = match resolve(&scope, &cwd, &args, |scope, cwd, raw| {
                scope.resolve_stat(cwd, raw)
            }) {
                Ok(path) => path,
                Err(error) => return Returned::Now(Err(error)),
            };
            pending(
                move || std::fs::symlink_metadata(&path),
                |metadata| match metadata {
                    Ok(metadata) => {
                        let modified = metadata
                            .modified()
                            .ok()
                            .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
                            .map_or(0.0, |since| since.as_millis() as f64);
                        Ok(object([
                            ("type", HostValue::from(kind(metadata.file_type()))),
                            ("size", HostValue::from(metadata.len() as f64)),
                            ("mtimeMs", HostValue::from(modified)),
                            ("mode", HostValue::from(f64::from(mode_of(&metadata)))),
                        ]))
                    }
                    // A path that isn't there is an answer, not a failure.
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        Ok(HostValue::Null)
                    }
                    Err(error) => Err(io_error(&error, "fs.stat")),
                },
            )
        })
    };
    let remove = {
        let (cwd, scope) = (cwd.to_path_buf(), scope.clone());
        HostFunction::new(move |args, _| -> Returned {
            let path = match resolve(&scope, &cwd, &args, |scope, cwd, raw| {
                scope.resolve_remove(cwd, raw)
            }) {
                Ok(path) => path,
                Err(error) => return Returned::Now(Err(error)),
            };
            let recursive = flag(field(args.get(1), "recursive"));
            pending(
                move || {
                    let metadata = match std::fs::symlink_metadata(&path) {
                        Ok(metadata) => metadata,
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                            return Ok(false);
                        }
                        Err(error) => return Err(error),
                    };
                    if !metadata.is_dir() {
                        std::fs::remove_file(&path)?;
                    } else if recursive {
                        std::fs::remove_dir_all(&path)?;
                    } else {
                        std::fs::remove_dir(&path)?;
                    }
                    Ok(true)
                },
                |removed| match removed {
                    Ok(removed) => Ok(HostValue::Bool(removed)),
                    Err(error) => Err(io_error(&error, "fs.remove")),
                },
            )
        })
    };
    object([
        ("read", HostValue::from(read)),
        ("write", HostValue::from(write)),
        ("list", HostValue::from(list)),
        ("stat", HostValue::from(stat)),
        ("remove", HostValue::from(remove)),
    ])
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(label: &str) -> Self {
            let sequence = TEMPORARY.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "psychoscript-fs-{label}-{}-{sequence}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn temp_file_starts_with_requested_mode_before_any_bytes_are_written() {
        let dir = Scratch::new("open");

        let restricted = dir.path("secret.tmp");
        let file = open_temp(&restricted, Some(0o600)).unwrap();
        let created = mode_of(&file.metadata().unwrap());
        assert_eq!(created & 0o077, 0, "group/other bits leaked: {created:#o}");
        assert_eq!(created, 0o600);
        drop(file);

        let special = dir.path("special.tmp");
        let file = open_temp(&special, Some(0o4755)).unwrap();
        assert_eq!(mode_of(&file.metadata().unwrap()) & 0o7000, 0);
        drop(file);

        let readonly = dir.path("readonly.tmp");
        let mut file = open_temp(&readonly, Some(0o400)).unwrap();
        assert_eq!(mode_of(&file.metadata().unwrap()), 0o400);
        file.write_all(b"secret").unwrap();
        drop(file);
        assert_eq!(std::fs::read(&readonly).unwrap(), b"secret");
    }

    #[test]
    fn write_atomic_applies_exact_mode_including_readonly_and_umask_masked_bits() {
        let dir = Scratch::new("atomic");

        let secret = dir.path("secret.key");
        write_atomic(&secret, b"top-secret", Some(0o600)).unwrap();
        assert_eq!(std::fs::read(&secret).unwrap(), b"top-secret");
        assert_eq!(mode_of(&std::fs::metadata(&secret).unwrap()), 0o600);

        let readonly = dir.path("readonly.txt");
        write_atomic(&readonly, b"immutable", Some(0o400)).unwrap();
        assert_eq!(std::fs::read(&readonly).unwrap(), b"immutable");
        assert_eq!(mode_of(&std::fs::metadata(&readonly).unwrap()), 0o400);
        write_atomic(&readonly, b"replaced", Some(0o400)).unwrap();
        assert_eq!(std::fs::read(&readonly).unwrap(), b"replaced");
        assert_eq!(mode_of(&std::fs::metadata(&readonly).unwrap()), 0o400);

        let wide = dir.path("wide.txt");
        write_atomic(&wide, b"everyone", Some(0o666)).unwrap();
        assert_eq!(std::fs::read(&wide).unwrap(), b"everyone");
        assert_eq!(mode_of(&std::fs::metadata(&wide).unwrap()), 0o666);

        let default = dir.path("default.txt");
        write_atomic(&default, b"plain", None).unwrap();
        assert_eq!(std::fs::read(&default).unwrap(), b"plain");
    }

    #[test]
    fn write_atomic_preserves_colliding_temp_and_cleans_up_after_rename_failure() {
        let dir = Scratch::new("cleanup");

        let target = dir.path("data.txt");
        let existing_temp = dir.path("data.txt.tmp-existing");
        std::fs::write(&existing_temp, b"keep").unwrap();
        let error = write_via_temp(&target, &existing_temp, b"new", Some(0o600)).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&existing_temp).unwrap(), b"keep");
        assert!(!target.exists());

        let blocking_dir = dir.path("occupied");
        std::fs::create_dir(&blocking_dir).unwrap();
        let error = write_atomic(&blocking_dir, b"new", Some(0o600)).unwrap_err();
        assert_ne!(error.kind(), std::io::ErrorKind::AlreadyExists);
        let leftovers: Vec<_> = std::fs::read_dir(&dir.0)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with("occupied.tmp"))
            .collect();
        assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");
    }

    #[test]
    fn read_to_seal_rejects_oversized_regular_file_without_reading() {
        use std::io::Seek as _;

        let dir = Scratch::new("seal-oversized");
        let path = dir.path("sparse.bin");
        let sparse = std::fs::File::create(&path).unwrap();
        sparse.set_len(MAX_SEALED as u64 + 1).unwrap();
        drop(sparse);

        let file = std::fs::File::open(&path).unwrap();
        let mut cursor = file.try_clone().unwrap();
        let result = read_to_seal_file(file).unwrap();
        assert_eq!(result.err(), Some(Unsealable::TooLarge));
        assert_eq!(
            cursor.stream_position().unwrap(),
            0,
            "oversized regular file must be rejected from metadata before reading any bytes"
        );

        // Regular files within MAX_SEALED still read cleanly.
        let small = dir.path("small.json");
        std::fs::write(&small, br#"{"k":"v"}"#).unwrap();
        let data = read_to_seal(&small).unwrap().unwrap();
        assert_eq!(&*data, br#"{"k":"v"}"#);
    }
}
