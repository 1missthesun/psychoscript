//! Secret handles, as the library sees them.
//!
//! A secret's bytes never enter a VM. What a program holds instead is a handle: a piece of text that stands for
//! the secret and means nothing by itself. What a handle looks like is the embedder's business. The library only
//! needs the two directions across the boundary: text on its way out of the process has its handles replaced by
//! their bytes (reveal), and bytes that arrive from outside become a handle (seal). Every part of the library that
//! sends something out reveals it first, and every part that can bring a secret in can seal it.
//!
//! A handle is made of letters, digits and underscores, so it passes unchanged through whatever a program encodes
//! the text around it with: JSON.stringify, a URLSearchParams, a URL. The bytes it stands for would not have. So
//! where the library knows what the text is, it writes the bytes the way that text takes them ([`Syntax`]): in a
//! URL percent-encoded, inside a string of a JSON body escaped, in a form body form-encoded, in a part of a
//! multipart body as that part's own type says. Anywhere else the bytes go in as they are.

use std::sync::Mutex;

use zeroize::Zeroizing;

/// What the embedder's handles can't do.
#[derive(Debug, thiserror::Error)]
pub enum SecretError {
    /// The text holds a handle whose bytes this run doesn't have.
    #[error("the secret handle {0} has no value in this run")]
    Unknown(String),
    /// A handle stands inside a JSON string, and its bytes are not text.
    #[error(
        "a secret that is not UTF-8 text stands inside a JSON string, which can only hold text"
    )]
    NotText,
}

/// How a secret's bytes are written into the text around them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoding {
    /// As the content of a JSON string: quotes, backslashes and control characters escaped.
    Json,
    /// As a name or a value of application/x-www-form-urlencoded.
    Form,
    /// As a component of a URL: every byte but letters, digits, "-", ".", "_" and "~" percent-encoded.
    Url,
}

/// What the text around a handle is: it says how the handle's bytes are written into it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Syntax {
    /// Nothing the library knows: a header, a file, an argument, a body of another type. The bytes go in as they
    /// are.
    Raw,
    /// A URL.
    Url,
    /// A JSON document. A handle inside a string is that string's content. One that stands where a value stands
    /// is the value itself, as JSON text.
    Json,
    /// An application/x-www-form-urlencoded body.
    Form,
    /// A multipart body with this boundary: each part's content is what the part's own Content-Type says.
    Multipart(String),
}

impl Syntax {
    /// What a body of a content type is.
    pub fn of_content_type(content_type: &str) -> Syntax {
        let mut parameters = content_type.split(';');
        let essence = parameters
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        if essence == "application/json" || essence.ends_with("+json") {
            return Syntax::Json;
        }
        if essence == "application/x-www-form-urlencoded" {
            return Syntax::Form;
        }
        if essence.starts_with("multipart/") {
            let boundary = parameters.find_map(|parameter| {
                let (name, value) = parameter.split_once('=')?;
                name.trim()
                    .eq_ignore_ascii_case("boundary")
                    .then(|| value.trim().trim_matches('"').to_owned())
            });
            if let Some(boundary) = boundary.filter(|boundary| !boundary.is_empty()) {
                return Syntax::Multipart(boundary);
            }
        }
        Syntax::Raw
    }

    /// How a handle is written that stands after "seen": the text of the data up to it, without the bytes of the
    /// handles before it. None when its bytes go in as they are.
    fn at(&self, seen: &[u8]) -> Option<Encoding> {
        match self {
            Syntax::Raw => None,
            Syntax::Url => Some(Encoding::Url),
            Syntax::Form => Some(Encoding::Form),
            Syntax::Json => inside_json_string(seen).then_some(Encoding::Json),
            Syntax::Multipart(boundary) => {
                let mark = format!("--{boundary}");
                let part = &seen[rfind(seen, mark.as_bytes())? + mark.len()..];
                // Before the blank line the handle is in the part's headers.
                let split = find(part, b"\r\n\r\n")?;
                let headers = String::from_utf8_lossy(&part[..split]);
                let content_type = headers.lines().find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.trim()
                        .eq_ignore_ascii_case("content-type")
                        .then(|| value.trim().to_owned())
                })?;
                match Syntax::of_content_type(&content_type) {
                    // A form inside a form is not looked into.
                    Syntax::Multipart(_) => None,
                    inner => inner.at(&part[split + 4..]),
                }
            }
        }
    }
}

/// Whether JSON text ends inside a string.
fn inside_json_string(text: &[u8]) -> bool {
    let (mut inside, mut escaped) = (false, false);
    for byte in text {
        if !inside {
            inside = *byte == b'"';
        } else if escaped {
            escaped = false;
        } else if *byte == b'\\' {
            escaped = true;
        } else if *byte == b'"' {
            inside = false;
        }
    }
    inside
}

fn percent(byte: u8, out: &mut Vec<u8>) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    out.extend_from_slice(&[
        b'%',
        HEX[usize::from(byte >> 4)],
        HEX[usize::from(byte & 15)],
    ]);
}

/// A secret's bytes in one encoding.
fn encode(bytes: &[u8], encoding: Encoding) -> Result<Zeroizing<Vec<u8>>, SecretError> {
    let mut out = Zeroizing::new(Vec::with_capacity(bytes.len() + 8));
    match encoding {
        Encoding::Json => {
            let text = std::str::from_utf8(bytes).map_err(|_| SecretError::NotText)?;
            for character in text.chars() {
                match character {
                    '"' => out.extend_from_slice(b"\\\""),
                    '\\' => out.extend_from_slice(b"\\\\"),
                    '\n' => out.extend_from_slice(b"\\n"),
                    '\r' => out.extend_from_slice(b"\\r"),
                    '\t' => out.extend_from_slice(b"\\t"),
                    control if u32::from(control) < 0x20 => {
                        out.extend_from_slice(format!("\\u{:04x}", u32::from(control)).as_bytes());
                    }
                    other => out.extend_from_slice(other.encode_utf8(&mut [0u8; 4]).as_bytes()),
                }
            }
        }
        Encoding::Form => {
            for byte in bytes {
                match byte {
                    b' ' => out.push(b'+'),
                    b'*' | b'-' | b'.' | b'_' => out.push(*byte),
                    byte if byte.is_ascii_alphanumeric() => out.push(*byte),
                    byte => percent(*byte, &mut out),
                }
            }
        }
        Encoding::Url => {
            for byte in bytes {
                match byte {
                    b'-' | b'.' | b'_' | b'~' => out.push(*byte),
                    byte if byte.is_ascii_alphanumeric() => out.push(*byte),
                    byte => percent(*byte, &mut out),
                }
            }
        }
    }
    Ok(out)
}

/// A secret's bytes as text takes them: each encoding applied in turn, the innermost first.
pub fn encoded(bytes: &[u8], encodings: &[Encoding]) -> Result<Zeroizing<Vec<u8>>, SecretError> {
    let mut out = Zeroizing::new(bytes.to_vec());
    for encoding in encodings {
        out = encode(&out, *encoding)?;
    }
    Ok(out)
}

/// A piece of data on its way out of the process.
pub enum Piece<'a> {
    /// What stands between handles.
    Text(&'a [u8]),
    /// A handle: its bytes, and the encodings whoever made the text around it already asked for, innermost first.
    /// An embedder whose handles carry none gives an empty list.
    Secret {
        bytes: Zeroizing<Vec<u8>>,
        encodings: Vec<Encoding>,
    },
}

fn reveal_in<S: Secrets + ?Sized>(
    secrets: &S,
    data: &[u8],
    syntax: &Syntax,
) -> Result<Revealed, SecretError> {
    let mut out = Revealed::plain(&[]);
    // The text so far, without the secrets in it: what says where the next handle stands.
    let mut seen: Vec<u8> = Vec::new();
    for piece in secrets.split(data)? {
        match piece {
            Piece::Text(text) => {
                out.bytes.extend_from_slice(text);
                seen.extend_from_slice(text);
            }
            Piece::Secret { bytes, encodings } => {
                let mut written = encoded(&bytes, &encodings)?;
                if let Some(encoding) = syntax.at(&seen) {
                    written = encode(&written, encoding)?;
                }
                out.bytes.extend_from_slice(&written);
                if *written != *bytes {
                    out.secrets.push(written);
                }
                out.secrets.push(bytes);
            }
        }
    }
    Ok(out)
}

/// Text or bytes with every handle replaced by its secret.
pub struct Revealed {
    pub bytes: Zeroizing<Vec<u8>>,
    /// The secrets that went in, so a caller can keep them out of what it hands back to the VM.
    pub secrets: Vec<Zeroizing<Vec<u8>>>,
}

impl Revealed {
    /// Data that held no handle.
    pub fn plain(data: &[u8]) -> Self {
        Self {
            bytes: Zeroizing::new(data.to_vec()),
            secrets: Vec::new(),
        }
    }
}

/// The embedder's secret handles.
pub trait Secrets: Send + Sync {
    /// Data on its way out of the process, cut where its handles stand. Data without handles is one piece of text.
    fn split<'a>(&self, data: &'a [u8]) -> Result<Vec<Piece<'a>>, SecretError>;

    /// Data on its way out of the process: every handle in it replaced by its bytes, as they are. Data without
    /// handles comes back as it is.
    fn reveal(&self, data: &[u8]) -> Result<Revealed, SecretError> {
        reveal_in(self, data, &Syntax::Raw)
    }

    /// Data on its way out of the process, which is text of a known syntax: every handle in it replaced by its
    /// bytes, written the way that text takes them where the handle stands.
    fn reveal_as(&self, data: &[u8], syntax: &Syntax) -> Result<Revealed, SecretError> {
        reveal_in(self, data, syntax)
    }

    /// Bytes that arrived from outside and are secret: the embedder keeps them, and returns the handle a VM holds
    /// in their place.
    fn seal(&self, bytes: Zeroizing<Vec<u8>>) -> String;
}

/// Handles kept in memory for one process: what an embedder without handles of its own uses, and what the
/// library's tests use.
///
/// A handle is made of letters, digits and underscores only: "__secret_", a tag that is random per instance, a
/// number, "__". Such text passes unchanged through what a program does on the way to a request (a Headers value,
/// JSON.stringify, a URL, form encoding), and the random tag keeps ordinary text from being taken for a handle.
pub struct MemorySecrets {
    /// "__secret_<tag>_": what every handle of this instance starts with.
    open: String,
    values: Mutex<Vec<Zeroizing<Vec<u8>>>>,
}

const CLOSE: &str = "__";

impl Default for MemorySecrets {
    fn default() -> Self {
        Self::new()
    }
}

impl MemorySecrets {
    pub fn new() -> Self {
        let tag: String = random_tag()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Self {
            open: format!("__secret_{tag}_"),
            values: Mutex::new(Vec::new()),
        }
    }

    fn values(&self) -> std::sync::MutexGuard<'_, Vec<Zeroizing<Vec<u8>>>> {
        self.values
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Eight bytes that keep one instance's handles apart from another's.
///
/// Without random bytes the tag stays zeros: handles still work, they are only easier to guess.
#[cfg(feature = "crypto")]
fn random_tag() -> [u8; 8] {
    let mut tag = [0u8; 8];
    if ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut tag).is_err() {
        tag = [0u8; 8];
    }
    tag
}

/// Eight bytes that keep one instance's handles apart from another's, from the standard library alone.
///
/// `RandomState`'s keys come from the OS's random source and a per-process counter, and its hasher is a keyed
/// SipHash, so two instances get unrelated tags: the counter keeps two instances of one process apart and the
/// seeds keep processes apart. Without random bytes the tag stays zeros: handles still work, they are only
/// easier to guess.
#[cfg(not(feature = "crypto"))]
fn random_tag() -> [u8; 8] {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};

    static INSTANCES: AtomicU64 = AtomicU64::new(0);

    let mut first = RandomState::new().build_hasher();
    first.write_u64(INSTANCES.fetch_add(1, Ordering::Relaxed));
    first.write_u64(u64::from(std::process::id()));
    let seed = first.finish();
    // A second, freshly seeded hasher mixes the first output again, so the tag is not one SipHash call's digits.
    let mut second = RandomState::new().build_hasher();
    second.write_u64(seed);
    second.finish().to_le_bytes()
}

impl Secrets for MemorySecrets {
    fn split<'a>(&self, data: &'a [u8]) -> Result<Vec<Piece<'a>>, SecretError> {
        let (open, close) = (self.open.as_bytes(), CLOSE.as_bytes());
        let mut out = Vec::new();
        let mut rest = data;
        while let Some(at) = find(rest, open) {
            let after = &rest[at + open.len()..];
            let Some(end) = find(after, close) else {
                break;
            };
            let id = String::from_utf8_lossy(&after[..end]).into_owned();
            let values = self.values();
            let value = id
                .parse::<usize>()
                .ok()
                .and_then(|index| values.get(index))
                .ok_or_else(|| SecretError::Unknown(id.clone()))?;
            if at > 0 {
                out.push(Piece::Text(&rest[..at]));
            }
            out.push(Piece::Secret {
                bytes: value.clone(),
                encodings: Vec::new(),
            });
            rest = &after[end + close.len()..];
        }
        if !rest.is_empty() {
            out.push(Piece::Text(rest));
        }
        Ok(out)
    }

    fn seal(&self, bytes: Zeroizing<Vec<u8>>) -> String {
        let mut values = self.values();
        values.push(bytes);
        format!("{}{}{CLOSE}", self.open, values.len() - 1)
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn rfind(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .rposition(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sealed_value_is_revealed_where_its_handle_stands() {
        let secrets = MemorySecrets::new();
        let handle = secrets.seal(Zeroizing::new(b"hunter2".to_vec()));
        assert!(!handle.contains("hunter2"));
        let text = format!("Bearer {handle}!");
        let revealed = secrets.reveal(text.as_bytes()).unwrap();
        assert_eq!(revealed.bytes.as_slice(), b"Bearer hunter2!");
        assert_eq!(revealed.secrets.len(), 1);
    }

    #[test]
    fn text_without_handles_comes_back_as_it_is() {
        let secrets = MemorySecrets::new();
        let revealed = secrets.reveal(b"plain \xff bytes").unwrap();
        assert_eq!(revealed.bytes.as_slice(), b"plain \xff bytes");
        assert!(revealed.secrets.is_empty());
    }

    #[test]
    fn a_secret_is_written_the_way_the_text_around_it_takes_it() {
        let secrets = MemorySecrets::new();
        let handle = secrets.seal(Zeroizing::new(b"pa\"ss\\ w&rd=\n/\xc3\xa9".to_vec()));
        let reveal = |text: String, syntax: Syntax| {
            String::from_utf8(
                secrets
                    .reveal_as(text.as_bytes(), &syntax)
                    .unwrap()
                    .bytes
                    .to_vec(),
            )
            .unwrap()
        };
        let raw = "pa\"ss\\ w&rd=\n/é";
        // Text of no known syntax, and a handle where a JSON value stands: the bytes as they are.
        assert_eq!(
            reveal(format!("x {handle}"), Syntax::Raw),
            format!("x {raw}")
        );
        assert_eq!(
            reveal(format!("{{\"a\":{handle}}}"), Syntax::Json),
            format!("{{\"a\":{raw}}}")
        );
        // Inside a JSON string: the string's content, which parses back to the secret.
        let document = reveal(
            format!("{{\"n\":1,\"a\\\"b\":\"Bearer {handle}\",\"c\":[\"{handle}\"]}}"),
            Syntax::Json,
        );
        let parsed: serde_json::Value = serde_json::from_str(&document).unwrap();
        assert_eq!(parsed["a\"b"], format!("Bearer {raw}"));
        assert_eq!(parsed["c"][0], raw);
        // A form body and a URL.
        assert_eq!(
            reveal(format!("user=app&password={handle}"), Syntax::Form),
            "user=app&password=pa%22ss%5C+w%26rd%3D%0A%2F%C3%A9"
        );
        assert_eq!(
            reveal(
                format!("https://api.example/v1/keys/{handle}?token={handle}"),
                Syntax::Url
            ),
            "https://api.example/v1/keys/pa%22ss%5C%20w%26rd%3D%0A%2F%C3%A9?token=pa%22ss%5C%20w%26rd%3D%0A%2F%C3%A9"
        );
        // A multipart body: a part is what its own type says, and anything else is as it is.
        let form = format!(
            "--b1\r\nContent-Disposition: form-data; name=\"metadata\"; filename=\"blob\"\r\nContent-Type: application/json\r\n\r\n{{\"text\":\"{handle}\"}}\r\n--b1\r\nContent-Disposition: form-data; name=\"plain\"\r\n\r\n{handle}\r\n--b1--\r\n"
        );
        let sent = reveal(
            form,
            Syntax::of_content_type("multipart/form-data; boundary=b1"),
        );
        assert!(
            sent.contains("{\"text\":\"pa\\\"ss\\\\ w&rd=\\n/é\"}"),
            "{sent}"
        );
        assert!(
            sent.contains(&format!("name=\"plain\"\r\n\r\n{raw}\r\n")),
            "{sent}"
        );
        // What went in comes back for whoever keeps secrets out of what it hands on: as it is, and as written.
        let revealed = secrets
            .reveal_as(format!("\"{handle}\"").as_bytes(), &Syntax::Json)
            .unwrap();
        assert_eq!(revealed.secrets.len(), 2);
        // Bytes that are not text can't be the content of a JSON string.
        let binary = secrets.seal(Zeroizing::new(vec![0xff, 0xfe]));
        assert!(matches!(
            secrets.reveal_as(format!("\"{binary}\"").as_bytes(), &Syntax::Json),
            Err(SecretError::NotText)
        ));
        assert_eq!(
            secrets
                .reveal_as(binary.as_bytes(), &Syntax::Url)
                .unwrap()
                .bytes
                .as_slice(),
            b"%FF%FE"
        );
    }

    #[test]
    fn a_content_type_says_what_a_body_is() {
        assert_eq!(
            Syntax::of_content_type("application/json; charset=utf-8"),
            Syntax::Json
        );
        assert_eq!(
            Syntax::of_content_type("application/merge-patch+json"),
            Syntax::Json
        );
        assert_eq!(
            Syntax::of_content_type("application/x-www-form-urlencoded;charset=UTF-8"),
            Syntax::Form
        );
        assert_eq!(
            Syntax::of_content_type("multipart/form-data; boundary=\"----x\""),
            Syntax::Multipart("----x".to_owned())
        );
        assert_eq!(Syntax::of_content_type("multipart/form-data"), Syntax::Raw);
        assert_eq!(Syntax::of_content_type("text/plain"), Syntax::Raw);
        assert_eq!(Syntax::of_content_type(""), Syntax::Raw);
        // Encodings a holder asked for are applied in turn: a JSON string inside a JSON string.
        assert_eq!(
            encoded(b"a\"b", &[Encoding::Json, Encoding::Json])
                .unwrap()
                .as_slice(),
            b"a\\\\\\\"b"
        );
    }

    #[test]
    fn a_handle_nobody_sealed_is_an_error() {
        let secrets = MemorySecrets::new();
        let text = format!("{}7{CLOSE}", secrets.open);
        assert!(matches!(
            secrets.reveal(text.as_bytes()),
            Err(SecretError::Unknown(id)) if id == "7"
        ));
    }
}
