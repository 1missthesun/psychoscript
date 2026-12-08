//! fs: the files of the machine. read, list, stat, write and remove, and nothing else.
//!
//! There is no web standard for files, so this stays as small as it can. A relative path is relative to the
//! directory the embedder names. A write is atomic: the data goes to a temporary file beside the target, which
//! is then renamed over it. Which paths are in reach is the [`FsScope`] the embedder picked: every one, as the
//! trusted driver that first had this library wants, or the roots it names.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use psychoscript::{HostFunction, HostResult, HostValue, Returned};
use zeroize::Zeroizing;

use crate::convert::{bytes, field, flag, io_error, number, object, text, type_error};
use crate::scope::FsScope;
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
fn set_mode(path: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn set_mode(_: &Path, _: u32) -> std::io::Result<()> {
    Ok(())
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
    let written = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(data)?;
        drop(file);
        if let Some(mode) = mode {
            set_mode(&temp, mode)?;
        }
        std::fs::rename(&temp, path)
    })();
    if written.is_err() {
        // Nothing to clean up when the temporary file was never made.
        drop(std::fs::remove_file(&temp));
    }
    written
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
            let options = args.get(1);
            let encoding = text(options).or_else(|| text(field(options, "encoding")));
            let secret = flag(field(options, "secret"));
            let secrets = secrets.clone();
            pending(
                move || (std::fs::read(&path), path),
                move |(read, path)| {
                    let data =
                        read.map_err(|error| io_error(&error, &path.display().to_string()))?;
                    if secret {
                        return Ok(HostValue::from(secrets.seal(Zeroizing::new(data))));
                    }
                    match encoding.as_deref() {
                        None => Ok(HostValue::Bytes(data)),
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
