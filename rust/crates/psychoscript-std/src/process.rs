//! process.exec: running a command and returning its exit code and output.
//!
//! The child gets exactly the environment the call names, and nothing of this process's. A handle in an argument,
//! in the environment or in the input goes out as its bytes, and whatever went in is taken out of the output that
//! comes back, so a command that echoes a secret doesn't bring it into the VM.

use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use psychoscript::{HostFunction, HostResult, HostValue, Returned};
use zeroize::Zeroizing;

use crate::convert::{
    bytes, entries, field, io_error, items, number, object, text, thrown, type_error,
};
use crate::scope::FsScope;
use crate::secrets::Secrets;
use crate::task::blocking;

/// The longest a command runs unless the call says otherwise.
const EXEC_TIMEOUT: Duration = Duration::from_secs(60 * 60);
/// How often a running command is checked for its exit and its deadline.
const EXEC_POLL: Duration = Duration::from_millis(5);
/// The most of each output stream that is kept. What is past it is dropped, and the result says so.
const MAX_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
/// What stands where a secret was in a command's output.
const REDACTED: &[u8] = b"[secret]";

struct Spec {
    argv: Vec<Zeroizing<Vec<u8>>>,
    env: Vec<(String, Zeroizing<Vec<u8>>)>,
    cwd: std::path::PathBuf,
    stdin: Option<Zeroizing<Vec<u8>>>,
    timeout: Duration,
    secrets: Vec<Zeroizing<Vec<u8>>>,
}

struct Ran {
    code: Option<i32>,
    signal: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    truncated: bool,
    timed_out: bool,
}

fn os(bytes: &[u8]) -> std::ffi::OsString {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        std::ffi::OsString::from_vec(bytes.to_vec())
    }
    #[cfg(not(unix))]
    {
        String::from_utf8_lossy(bytes).into_owned().into()
    }
}

#[cfg(unix)]
fn signal_of(status: std::process::ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;
    status.signal()
}

#[cfg(not(unix))]
fn signal_of(_: std::process::ExitStatus) -> Option<i32> {
    None
}

/// Reads a pipe to its end on a thread of its own, keeping at most the cap, and sends what it kept.
fn drain(mut pipe: impl Read + Send + 'static) -> std::sync::mpsc::Receiver<(Vec<u8>, bool)> {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut kept = Vec::new();
        let mut truncated = false;
        let mut chunk = [0u8; 16 * 1024];
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    let room = MAX_OUTPUT_BYTES.saturating_sub(kept.len());
                    kept.extend_from_slice(&chunk[..read.min(room)]);
                    truncated |= read > room;
                }
            }
        }
        // Nobody is listening when the command ran past its timeout.
        drop(sender.send((kept, truncated)));
    });
    receiver
}

fn redact(mut output: Vec<u8>, secrets: &[Zeroizing<Vec<u8>>]) -> Vec<u8> {
    for secret in secrets.iter().filter(|secret| !secret.is_empty()) {
        let mut out = Vec::with_capacity(output.len());
        let mut rest = output.as_slice();
        while let Some(at) = rest
            .windows(secret.len())
            .position(|window| window == secret.as_slice())
        {
            out.extend_from_slice(&rest[..at]);
            out.extend_from_slice(REDACTED);
            rest = &rest[at + secret.len()..];
        }
        out.extend_from_slice(rest);
        output = out;
    }
    output
}

fn run(spec: Spec) -> std::io::Result<Ran> {
    let Some((program, arguments)) = spec.argv.split_first() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "the command is empty",
        ));
    };
    let mut command = Command::new(os(program));
    command
        .args(arguments.iter().map(|argument| os(argument)))
        .env_clear()
        .envs(spec.env.iter().map(|(name, value)| (name, os(value))))
        .current_dir(&spec.cwd)
        .stdin(if spec.stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn()?;
    let stdout = child.stdout.take().map(drain);
    let stderr = child.stderr.take().map(drain);
    if let (Some(input), Some(mut pipe)) = (spec.stdin, child.stdin.take()) {
        // A child that exits without reading its input closes the pipe: that is its business, not a failure.
        std::thread::spawn(move || drop(pipe.write_all(&input)));
    }
    let deadline = Instant::now() + spec.timeout;
    let timed_out = || Ran {
        code: None,
        signal: None,
        stdout: Vec::new(),
        stderr: Vec::new(),
        truncated: false,
        timed_out: true,
    };
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            child.kill()?;
            child.wait()?;
            return Ok(timed_out());
        }
        std::thread::sleep(EXEC_POLL);
    };
    // A pipe stays open as long as anything the command started still holds it, which the timeout bounds too.
    let collect = |pipe: Option<std::sync::mpsc::Receiver<(Vec<u8>, bool)>>| match pipe {
        Some(pipe) => pipe
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .ok(),
        None => Some((Vec::new(), false)),
    };
    let (Some((stdout, cut_out)), Some((stderr, cut_err))) = (collect(stdout), collect(stderr))
    else {
        return Ok(timed_out());
    };
    Ok(Ran {
        code: status.code(),
        signal: signal_of(status),
        stdout: redact(stdout, &spec.secrets),
        stderr: redact(stderr, &spec.secrets),
        truncated: cut_out || cut_err,
        timed_out: false,
    })
}

pub(crate) fn namespace(cwd: &Path, secrets: &Arc<dyn Secrets>, fs_scope: &FsScope) -> HostValue {
    let (cwd, secrets, fs_scope) = (cwd.to_path_buf(), secrets.clone(), fs_scope.clone());
    let exec = HostFunction::new(move |args, _| -> Returned {
        let options = args.get(1);
        let mut spec = Spec {
            argv: Vec::new(),
            env: Vec::new(),
            cwd: match text(field(options, "cwd")) {
                Some(dir) => cwd.join(dir),
                None => cwd.clone(),
            },
            stdin: None,
            timeout: number(field(options, "timeoutMs")).map_or(EXEC_TIMEOUT, |millis| {
                Duration::from_millis(millis.max(0.0) as u64)
            }),
            secrets: Vec::new(),
        };
        let reveal = |data: &[u8], kept: &mut Vec<Zeroizing<Vec<u8>>>| {
            secrets.reveal(data).map(|revealed| {
                kept.extend(revealed.secrets);
                revealed.bytes
            })
        };
        let mut kept = Vec::new();
        let built = (|| {
            for argument in items(args.first()) {
                let argument = text(Some(argument)).ok_or_else(|| {
                    type_error("process.exec takes the command as an array of strings")
                })?;
                let revealed = reveal(argument.as_bytes(), &mut kept)
                    .map_err(|error| type_error(error.to_string()))?;
                if revealed.contains(&0) {
                    return Err(type_error("a command argument cannot contain a NUL byte"));
                }
                spec.argv.push(revealed);
            }
            if spec.argv.is_empty() {
                return Err(type_error(
                    "process.exec takes the command as an array of strings: the program, then its arguments",
                ));
            }
            for (name, value) in entries(field(options, "env")) {
                if name.is_empty() || name.contains('=') || name.as_bytes().contains(&0) {
                    return Err(type_error(
                        "an environment variable name is non-empty and has no '=' or NUL",
                    ));
                }
                let value = text(Some(value)).ok_or_else(|| {
                    type_error(format!("the environment value {name} is a string"))
                })?;
                let revealed = reveal(value.as_bytes(), &mut kept)
                    .map_err(|error| type_error(error.to_string()))?;
                if revealed.contains(&0) {
                    return Err(type_error(
                        "an environment variable value cannot contain a NUL byte",
                    ));
                }
                spec.env.push((name, revealed));
            }
            if let Some(input) = bytes(field(options, "stdin")) {
                spec.stdin =
                    Some(reveal(&input, &mut kept).map_err(|error| type_error(error.to_string()))?);
            }
            Ok(())
        })();
        if let Err(error) = built {
            return Returned::Now(Err(error));
        }
        spec.secrets = kept;
        // A command that would run outside the scope doesn't run at all.
        if fs_scope.is_restricted() {
            let dir = spec.cwd.to_string_lossy();
            if let Err(error) = fs_scope.resolve_dir(&cwd, &dir) {
                return Returned::Now(Err(io_error(&error, "process.exec")));
            }
        }
        let program = spec
            .argv
            .first()
            .map(|program| {
                let safe = redact(program.to_vec(), &spec.secrets);
                String::from_utf8_lossy(&safe).into_owned()
            })
            .unwrap_or_default();
        let done = blocking(move || run(spec));
        Returned::Pending(Box::pin(async move {
            let ran = done
                .await
                .map_err(|error| io_error(&error, &format!("process.exec {program}")))?;
            if ran.timed_out {
                return HostResult::Err(thrown(
                    "TimeoutError",
                    format!("{program} ran past its timeout and was stopped"),
                ));
            }
            let optional = |value: Option<i32>| match value {
                Some(value) => HostValue::from(f64::from(value)),
                None => HostValue::Null,
            };
            Ok(object([
                ("code", optional(ran.code)),
                ("signal", optional(ran.signal)),
                (
                    "stdout",
                    HostValue::from(String::from_utf8_lossy(&ran.stdout).into_owned()),
                ),
                (
                    "stderr",
                    HostValue::from(String::from_utf8_lossy(&ran.stderr).into_owned()),
                ),
                ("truncated", HostValue::Bool(ran.truncated)),
            ]))
        }))
    });
    object([("exec", HostValue::from(exec))])
}
