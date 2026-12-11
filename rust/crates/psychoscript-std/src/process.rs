//! process.exec: running a command and returning its exit code and output.
//!
//! The child gets exactly the environment the call names, and nothing of this process's. A handle in an argument,
//! in the environment or in the input goes out as its bytes, and whatever went in is taken out of the output that
//! comes back, so a command that echoes a secret doesn't bring it into the VM. A command that prints a secret of its
//! own has it sealed with the "seal" option (crate::seal): the values at JSON paths of its output, or what a pattern
//! finds in it, come back as handles.

use std::io::{Read, Write};
use std::ops::Range;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use psychoscript::{HostFunction, HostResult, HostValue, Returned};
use zeroize::Zeroizing;

use crate::convert::{
    bytes, entries, field, io_error, items, labeled, object, text, thrown, type_error,
};
use crate::scope::FsScope;
use crate::seal::{Seal, Unsealable};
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
    /// Where the secrets of the output are, sealed before it comes back.
    seal: Option<Seal>,
}

struct Ran {
    code: Option<i32>,
    signal: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    truncated: bool,
    timed_out: bool,
    /// Why the output that was to be sealed can't come back.
    withheld: Option<Withheld>,
}

/// Why a command's output that was to be sealed is withheld.
enum Withheld {
    /// It was cut at MAX_OUTPUT_BYTES, and a cut can split a secret.
    Cut,
    Unsealable(Unsealable),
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

/// What is taken out of a command's output: each secret that went in as it is, and as a JSON string writes it, for
/// output that is JSON (a seal of paths writes it again that way).
fn needles(secrets: &[Zeroizing<Vec<u8>>]) -> Vec<Zeroizing<Vec<u8>>> {
    let mut out = Vec::with_capacity(secrets.len());
    for secret in secrets.iter().filter(|secret| !secret.is_empty()) {
        out.push(secret.clone());
        if let Ok(text) = std::str::from_utf8(secret) {
            let written = Zeroizing::new(serde_json::Value::from(text).to_string());
            let escaped = &written.as_bytes()[1..written.len() - 1];
            if escaped != secret.as_slice() {
                out.push(Zeroizing::new(escaped.to_vec()));
            }
        }
    }
    out
}

/// Where in the output any of the needles stands, those that overlap or touch made one.
fn found(output: &[u8], needles: &[Zeroizing<Vec<u8>>]) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    for needle in needles {
        let mut from = 0;
        while let Some(at) = output[from..]
            .windows(needle.len())
            .position(|window| window == needle.as_slice())
        {
            ranges.push(from + at..from + at + needle.len());
            from += at + 1;
        }
    }
    ranges.sort_by_key(|range| range.start);
    let mut out: Vec<Range<usize>> = Vec::with_capacity(ranges.len());
    for range in ranges {
        match out.last_mut() {
            Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
            _ => out.push(range),
        }
    }
    out
}

/// The output with what went in taken out, except in `kept`: the handles a seal made, which stand for what the
/// command printed and are no secret's bytes. What of a secret overlaps a handle is taken out around it.
fn redact(output: &[u8], needles: &[Zeroizing<Vec<u8>>], kept: &[Range<usize>]) -> Vec<u8> {
    let mut out = Vec::with_capacity(output.len());
    let mut at = 0;
    for range in found(output, needles) {
        // The parts of the range outside every kept one.
        let mut start = range.start;
        for keep in kept
            .iter()
            .filter(|keep| keep.start < range.end && range.start < keep.end)
        {
            if start < keep.start {
                out.extend_from_slice(&output[at..start]);
                out.extend_from_slice(REDACTED);
                at = keep.start;
            }
            start = start.max(keep.end);
        }
        if start < range.end {
            out.extend_from_slice(&output[at..start]);
            out.extend_from_slice(REDACTED);
            at = range.end;
        }
    }
    out.extend_from_slice(&output[at..]);
    out
}

fn run(spec: Spec, secrets: &dyn Secrets) -> std::io::Result<Ran> {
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
        withheld: None,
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
    // The output is sealed as the command printed it, before what went in is taken out of it: a secret the command
    // was given and prints where the seal names is sealed as it is, not as "[secret]". What went in is then taken out
    // of the rest, and never out of a handle the seal made: for paths out of each value and key of the document before
    // it is written again, so the document stays JSON, and for a pattern out of the text around its handles.
    let needles = needles(&spec.secrets);
    let (stdout, withheld) = match &spec.seal {
        None => (redact(&stdout, &needles, &[]), None),
        Some(seal) => {
            let printed = Zeroizing::new(stdout);
            if cut_out {
                (Vec::new(), Some(Withheld::Cut))
            } else {
                let keep_out = |text: &[u8]| {
                    let kept = redact(text, &needles, &[]);
                    (kept != text).then_some(kept)
                };
                match seal.apply_near(&printed, secrets, &found(&printed, &needles), &keep_out) {
                    Ok(sealed) if matches!(seal, Seal::Paths(_)) => {
                        (sealed.text.into_bytes(), None)
                    }
                    Ok(sealed) => (
                        redact(sealed.text.as_bytes(), &needles, &sealed.handles),
                        None,
                    ),
                    Err(why) => (Vec::new(), Some(Withheld::Unsealable(why))),
                }
            }
        }
    };
    Ok(Ran {
        code: status.code(),
        signal: signal_of(status),
        stdout,
        stderr: redact(&stderr, &needles, &[]),
        truncated: cut_out || cut_err,
        timed_out: false,
        withheld,
    })
}

/// What process.exec's options ask for, each checked before the command runs: a seal, a working directory and a
/// timeout, and that the environment and the input are what the command can be given. An option the library can't
/// read, a labeled one or one of the wrong type, is an error, never a command run without it.
fn exec_options(
    options: Option<&HostValue>,
    stdin: Option<&HostValue>,
) -> Result<(Option<Seal>, Option<String>, Duration), HostValue> {
    if options.is_some_and(labeled) {
        return Err(type_error(
            "the options of process.exec are a labeled value, which it can't read",
        ));
    }
    if !matches!(
        options,
        None | Some(HostValue::Undefined | HostValue::Null | HostValue::Object(_))
    ) {
        return Err(type_error(
            "the options of process.exec are an object, such as { env, seal: [\"$.token\"] }",
        ));
    }
    let seal = Seal::of(field(options, "seal"))?;
    let dir = match field(options, "cwd") {
        None => None,
        Some(HostValue::String(dir)) => Some(dir.to_string_lossy().into_owned()),
        Some(_) => return Err(type_error("process.exec's cwd is a string")),
    };
    let timeout = match field(options, "timeoutMs") {
        None => EXEC_TIMEOUT,
        Some(HostValue::Number(millis)) if millis.is_finite() => {
            Duration::from_millis(millis.max(0.0) as u64)
        }
        Some(_) => {
            return Err(type_error(
                "process.exec's timeoutMs is a finite number of milliseconds",
            ));
        }
    };
    match field(options, "env") {
        None | Some(HostValue::Object(_)) => {}
        Some(_) => {
            return Err(type_error(
                "process.exec's env is an object of names and string values",
            ));
        }
    }
    match stdin {
        None
        | Some(
            HostValue::String(_)
            | HostValue::Bytes(_)
            | HostValue::Buffer(_)
            | HostValue::TypedArray(_),
        ) => {}
        Some(_) => {
            return Err(type_error(
                "process.exec's stdin is a string, an ArrayBuffer or a view of one",
            ));
        }
    }
    Ok((seal, dir, timeout))
}

pub(crate) fn namespace(cwd: &Path, secrets: &Arc<dyn Secrets>, fs_scope: &FsScope) -> HostValue {
    let (cwd, secrets, fs_scope) = (cwd.to_path_buf(), secrets.clone(), fs_scope.clone());
    let exec = HostFunction::new(move |args, _| -> Returned {
        let options = args.get(1);
        // The input as the JavaScript half made it bytes, when it was an ArrayBuffer or a view, or as it was given.
        let stdin = match args.get(2) {
            None | Some(HostValue::Undefined) => field(options, "stdin"),
            converted => converted,
        };
        let (seal, dir, timeout) = match exec_options(options, stdin) {
            Ok(read) => read,
            Err(error) => return Returned::Now(Err(error)),
        };
        let mut spec = Spec {
            argv: Vec::new(),
            env: Vec::new(),
            cwd: match dir {
                Some(dir) => cwd.join(dir),
                None => cwd.clone(),
            },
            stdin: None,
            timeout,
            secrets: Vec::new(),
            seal,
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
            if let Some(input) = bytes(stdin) {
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
                let safe = redact(program, &needles(&spec.secrets), &[]);
                String::from_utf8_lossy(&safe).into_owned()
            })
            .unwrap_or_default();
        let sealer = secrets.clone();
        let done = blocking(move || run(spec, sealer.as_ref()));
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
            if let Some(withheld) = ran.withheld {
                let why = match withheld {
                    Withheld::Cut => format!(
                        "{program} printed more than {} MiB, so what it printed can't be sealed",
                        MAX_OUTPUT_BYTES / 1024 / 1024
                    ),
                    Withheld::Unsealable(why) => why.message(&format!("what {program} printed")),
                };
                let ended = match (ran.code, ran.signal) {
                    (Some(code), _) => format!("exit code {code}"),
                    (None, Some(signal)) => format!("signal {signal}"),
                    (None, None) => "no exit code".to_owned(),
                };
                return HostResult::Err(thrown("Error", format!("{why} (it ended with {ended})")));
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
