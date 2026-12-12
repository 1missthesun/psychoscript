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
/// Extra bytes kept past `MAX_OUTPUT_BYTES` while draining so a secret straddling the cap is still found whole.
const MAX_LOOKAHEAD_BYTES: usize = 64 * 1024;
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum DrainCut {
    /// Stream fit within `MAX_OUTPUT_BYTES`.
    Whole,
    /// Stream exceeded `MAX_OUTPUT_BYTES`, but fit within `MAX_OUTPUT_BYTES + lookahead`.
    WithinLookahead,
    /// Stream exceeded `MAX_OUTPUT_BYTES + lookahead`.
    BeyondBuffer,
}

impl DrainCut {
    fn truncated(self) -> bool {
        !matches!(self, DrainCut::Whole)
    }
}

struct Drained {
    bytes: Zeroizing<Vec<u8>>,
    cut: DrainCut,
}

/// Reads a pipe to its end on a thread of its own, keeping up to `MAX_OUTPUT_BYTES + lookahead`, and sends what it kept.
fn drain(
    mut pipe: impl Read + Send + 'static,
    lookahead: usize,
) -> std::sync::mpsc::Receiver<Drained> {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let cap = MAX_OUTPUT_BYTES.saturating_add(lookahead);
        let mut kept = Zeroizing::new(Vec::new());
        let mut total = 0usize;
        let mut chunk = Zeroizing::new([0u8; 16 * 1024]);
        loop {
            match pipe.read(&mut chunk[..]) {
                Ok(0) => break,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
                Ok(read) => {
                    let room = cap.saturating_sub(kept.len());
                    kept.extend_from_slice(&chunk[..read.min(room)]);
                    total = total.saturating_add(read);
                }
            }
        }
        let cut = if total > cap {
            DrainCut::BeyondBuffer
        } else if total > MAX_OUTPUT_BYTES {
            DrainCut::WithinLookahead
        } else {
            DrainCut::Whole
        };
        let drained = Drained { bytes: kept, cut };
        // Nobody is listening when the command ran past its timeout.
        drop(sender.send(drained));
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

/// Returns the length of the longest proper prefix of `needle` that is a suffix of `tail`,
/// in O(tail.len()) time via the KMP prefix function.
///
/// Callers guarantee `tail.len() < needle.len()`, so any prefix of `needle` matching a suffix of
/// `tail` lies within `needle[..tail.len()]` and is strictly shorter than `needle`.
fn longest_prefix_suffix(tail: &[u8], needle: &[u8]) -> usize {
    let pattern = &needle[..tail.len()];
    if pattern.is_empty() {
        return 0;
    }
    let mut pi = vec![0usize; pattern.len()];
    let mut k = 0usize;
    for i in 1..pattern.len() {
        while k > 0 && pattern[k] != pattern[i] {
            k = pi[k - 1];
        }
        if pattern[k] == pattern[i] {
            k += 1;
        }
        pi[i] = k;
    }
    let mut matched = 0usize;
    for &byte in tail {
        while matched > 0 && pattern[matched] != byte {
            matched = pi[matched - 1];
        }
        if pattern[matched] == byte {
            matched += 1;
        }
    }
    matched
}

/// Redacts `needles` from a drained output stream capped at `cap` visible bytes. `output` may hold up to
/// `lookahead` extra bytes past `cap` so a secret straddling `cap` is matched whole and replaced before trimming
/// to `cap`. Under `DrainCut::BeyondBuffer`, any trailing prefix of a needle longer than the lookahead is also
/// redacted so even a secret larger than `MAX_LOOKAHEAD_BYTES` cannot leak across the cut.
fn redact_capped(
    output: &[u8],
    cap: usize,
    cut: DrainCut,
    needles: &[Zeroizing<Vec<u8>>],
) -> Vec<u8> {
    let visible = output.len().min(cap);
    if needles.is_empty() {
        return output[..visible].to_vec();
    }
    let mut ranges = found(output, needles);
    ranges.retain(|range| range.start < visible);
    if cut == DrainCut::BeyondBuffer {
        let lookahead = output.len().saturating_sub(visible);
        let mut partial_start: Option<usize> = None;
        for needle in needles {
            let max_tail = needle.len().saturating_sub(1);
            if max_tail <= lookahead {
                continue;
            }
            let first_possible = output.len().saturating_sub(max_tail);
            if partial_start.is_some_and(|best| first_possible >= best) {
                continue;
            }
            let matched = longest_prefix_suffix(&output[first_possible..], needle);
            if matched > lookahead {
                let start = output.len() - matched;
                partial_start = Some(partial_start.map_or(start, |best| best.min(start)));
            }
        }
        if let Some(mut start) = partial_start {
            while ranges.last().is_some_and(|last| start <= last.end) {
                if let Some(last) = ranges.pop() {
                    start = start.min(last.start);
                }
            }
            ranges.push(start..output.len());
        }
    }
    let mut out = Vec::with_capacity(visible);
    let mut at = 0;
    for range in ranges {
        out.extend_from_slice(&output[at..range.start]);
        out.extend_from_slice(REDACTED);
        at = range.end.min(visible);
    }
    out.extend_from_slice(&output[at..visible]);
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
    let needles = needles(&spec.secrets);
    let lookahead = needles
        .iter()
        .map(|needle| needle.len().saturating_sub(1))
        .max()
        .unwrap_or(0)
        .min(MAX_LOOKAHEAD_BYTES);
    let mut child = command.spawn()?;
    let stdout = child.stdout.take().map(|pipe| drain(pipe, lookahead));
    let stderr = child.stderr.take().map(|pipe| drain(pipe, lookahead));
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
    let collect = |pipe: Option<std::sync::mpsc::Receiver<Drained>>| match pipe {
        Some(pipe) => pipe
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .ok(),
        None => Some(Drained {
            bytes: Zeroizing::new(Vec::new()),
            cut: DrainCut::Whole,
        }),
    };
    let (Some(stdout_drained), Some(stderr_drained)) = (collect(stdout), collect(stderr)) else {
        return Ok(timed_out());
    };
    // The output is sealed as the command printed it, before what went in is taken out of it: a secret the command
    // was given and prints where the seal names is sealed as it is, not as "[secret]". What went in is then taken out
    // of the rest, and never out of a handle the seal made: for paths out of each value and key of the document before
    // it is written again, so the document stays JSON, and for a pattern out of the text around its handles.
    let cut_out = stdout_drained.cut.truncated();
    let cut_err = stderr_drained.cut.truncated();
    let (stdout, withheld) = match &spec.seal {
        None => (
            redact_capped(
                &stdout_drained.bytes,
                MAX_OUTPUT_BYTES,
                stdout_drained.cut,
                &needles,
            ),
            None,
        ),
        Some(seal) => {
            if cut_out {
                (Vec::new(), Some(Withheld::Cut))
            } else {
                let keep_out = |text: &[u8]| {
                    let kept = redact(text, &needles, &[]);
                    (kept != text).then_some(kept)
                };
                match seal.apply_near(
                    &stdout_drained.bytes,
                    secrets,
                    &found(&stdout_drained.bytes, &needles),
                    &keep_out,
                ) {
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
        stderr: redact_capped(
            &stderr_drained.bytes,
            MAX_OUTPUT_BYTES,
            stderr_drained.cut,
            &needles,
        ),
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

#[cfg(test)]
mod unit_tests {
    use super::*;

    fn z(s: &[u8]) -> Zeroizing<Vec<u8>> {
        Zeroizing::new(s.to_vec())
    }

    #[test]
    fn redact_capped_redacts_secret_straddling_cap_without_false_positives() {
        let needles = [z(b"sk_live_0123456789")];
        // Straddling cap = 16 with full lookahead present.
        let raw = b"0123456789sk_live_0123456789trailing";
        assert_eq!(
            redact_capped(raw, 16, DrainCut::BeyondBuffer, &needles),
            b"0123456789[secret]"
        );

        // Non-secret output ending in "sk_" followed by "nope" in lookahead must NOT be falsely redacted.
        let benign = b"0123456789012sk_nope_extra_bytes_here";
        assert_eq!(
            redact_capped(benign, 16, DrainCut::BeyondBuffer, &needles),
            b"0123456789012sk_"
        );

        // Secret starting right at cap is outside visible bytes and emits no trailing marker.
        let after = b"0123456789abcdefsk_live_0123456789";
        assert_eq!(
            redact_capped(after, 16, DrainCut::WithinLookahead, &needles),
            b"0123456789abcdef"
        );
    }

    #[test]
    fn redact_capped_backstop_handles_secret_larger_than_lookahead() {
        // cap = 16, lookahead = 4 (buffer len 20), secret len = 10 > lookahead + 1.
        let needles = [z(b"ABCDEFGHIJ"), z(b"XYZ")];
        // Secret starts at 14, truncated inside buffer at 20 -> "ABCDEF" in buffer, cut beyond buffer.
        let raw = b"01234567890123ABCDEF";
        assert_eq!(
            redact_capped(raw, 16, DrainCut::BeyondBuffer, &needles),
            b"01234567890123[secret]"
        );

        // Earlier complete match inside a giant partial match merges cleanly into one [secret].
        let raw_overlap = b"01234567890ABCDEFGHI";
        let needles_overlap = [z(b"DEFG"), z(b"ABCDEFGHIJK")];
        assert_eq!(
            redact_capped(raw_overlap, 16, DrainCut::BeyondBuffer, &needles_overlap),
            b"01234567890[secret]"
        );

        // Periodic prefix fallback: "ABABABAB" against "ABABACDEF" falls back to border "ABAB" at index 7.
        let raw_periodic = b"xxxABABABAB";
        let needles_periodic = [z(b"ABABACDEF")];
        assert_eq!(
            redact_capped(raw_periodic, 10, DrainCut::BeyondBuffer, &needles_periodic),
            b"xxxABAB[secret]"
        );
    }

    #[test]
    fn redact_capped_backstop_is_linear_and_exact_for_large_secrets() {
        // Adversarial repetitive input: 'A' * M needle against 'A' * (cap + lookahead - 1) + 'B'
        // would take O(cap * M) with naive scanning, but completes in linear time with KMP.
        let cap = 64 * 1024;
        let lookahead = MAX_LOOKAHEAD_BYTES;
        let needle_len = cap + lookahead;
        let needle = vec![b'A'; needle_len];
        let mut raw = vec![b'A'; cap + lookahead - 1];
        raw.push(b'B');
        let start = Instant::now();
        let redacted = redact_capped(&raw, cap, DrainCut::BeyondBuffer, &[z(&needle)]);
        let elapsed = start.elapsed();
        assert_eq!(redacted.len(), cap);
        assert!(redacted.iter().all(|&b| b == b'A'));
        assert!(
            elapsed < Duration::from_millis(500),
            "KMP backstop took unexpectedly long: {elapsed:?}"
        );

        // Exact redaction on a split > 64 KiB secret straddling cap + MAX_LOOKAHEAD_BYTES.
        let mut big_secret = Vec::with_capacity(MAX_LOOKAHEAD_BYTES + 16 * 1024);
        big_secret.extend_from_slice(b"SECRET_PREFIX_");
        big_secret.resize(MAX_LOOKAHEAD_BYTES + 16 * 1024 - 4, b'S');
        big_secret.extend_from_slice(b"_END");
        let secret_visible_prefix = 1024;
        let leading = vec![b'x'; cap - secret_visible_prefix];
        let mut split_raw = Vec::with_capacity(cap + lookahead);
        split_raw.extend_from_slice(&leading);
        let split_secret_bytes = secret_visible_prefix + lookahead;
        assert!(split_secret_bytes < big_secret.len());
        split_raw.extend_from_slice(&big_secret[..split_secret_bytes]);
        let expected = [leading.as_slice(), REDACTED].concat();
        assert_eq!(
            redact_capped(&split_raw, cap, DrainCut::BeyondBuffer, &[z(&big_secret)]),
            expected
        );
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::secrets::MemorySecrets;

    #[test]
    fn secret_split_across_truncation_boundary_is_not_leaked() {
        let secret = b"sk_live_0123456789abcdef";
        let prefix_len = 8;
        let pad = MAX_OUTPUT_BYTES - prefix_len;
        let secrets = MemorySecrets::new();

        for (stream_name, cmd) in [
            (
                "stdout",
                format!("head -c {pad} /dev/zero | tr '\\0' 'x'; printf %s \"$SECRET\""),
            ),
            (
                "stderr",
                format!("(head -c {pad} /dev/zero | tr '\\0' 'x'; printf %s \"$SECRET\") >&2"),
            ),
        ] {
            let spec = Spec {
                argv: vec![
                    Zeroizing::new(b"/bin/sh".to_vec()),
                    Zeroizing::new(b"-c".to_vec()),
                    Zeroizing::new(cmd.into_bytes()),
                ],
                env: vec![
                    ("PATH".into(), Zeroizing::new(b"/usr/bin:/bin".to_vec())),
                    ("SECRET".into(), Zeroizing::new(secret.to_vec())),
                ],
                cwd: std::env::temp_dir(),
                stdin: None,
                timeout: Duration::from_secs(10),
                secrets: vec![Zeroizing::new(secret.to_vec())],
                seal: None,
            };
            let ran = run(spec, &secrets).expect("command runs");
            assert!(ran.truncated, "{stream_name} must report truncated");
            let out = if stream_name == "stdout" {
                &ran.stdout
            } else {
                &ran.stderr
            };
            assert!(
                !out.ends_with(&secret[..prefix_len]),
                "{stream_name} leaked the first {prefix_len} bytes of the secret across the truncation boundary"
            );
            assert_eq!(out.len(), pad + REDACTED.len());
            assert!(
                out.ends_with(REDACTED),
                "{stream_name} should end with [secret], got tail {:?}",
                String::from_utf8_lossy(&out[out.len().saturating_sub(32)..])
            );
        }
    }
}
