//! crypto: a subset of Web Crypto that works on secret handles.
//!
//! digest, HMAC, RSA and ECDSA signing, and random bytes. A key never leaves the host: importKey takes its material
//! as bytes or as a handle, and the key it returns is an opaque per-run handle the program can only sign with. What
//! is made from a secret is a secret too, so it stays in the host as a handle unless the program says it may see it:
//! a digest of data that holds a handle, and a signature of such data or with an HMAC key made from one (the next key
//! of a chain
//! of HMACs). So a driver signs a request with a secret access key, or a token with a private key, and never holds
//! either, nor the keys between.
//!
//! Private keys arrive as DER, or as the PEM text a key file holds. PEM is unwrapped here, by a decoder of its own,
//! so that this part needs no TLS stack: the crypto feature alone builds without rustls.
//!
//! A secret can leave sealed to a public key, as libsodium's sealed boxes do (sealed_box): it is revealed only to be
//! encrypted, and what the program gets is the box.

use std::sync::{Arc, Mutex};

use psychoscript::{HostFunction, HostResult, HostValue};
use ring::rand::{SecureRandom, SystemRandom};
use ring::{digest, hmac, signature};
use zeroize::Zeroizing;

use crate::convert::{bytes, field, number, object, text, thrown, type_error};
use crate::secrets::{Secrets, Syntax};

/// The most random bytes one call hands out, as in Web Crypto's getRandomValues.
const MAX_RANDOM_BYTES: usize = 65_536;
/// The longest secret randomSecret makes.
const MAX_SECRET_LENGTH: usize = 4_096;
/// The longest message a sealed box holds, before and after its handles are revealed. GitHub's secrets are at most
/// 48 KiB.
const MAX_SEALED_BOX_BYTES: usize = 1024 * 1024;
/// The most keys one run may import through `crypto.subtle.importKey` (keys stay in host memory for the run).
const MAX_KEYS: usize = 4_096;

mod sealed_box;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Hash {
    Sha1,
    Sha256,
    Sha384,
    Sha512,
}

impl Hash {
    fn named(name: &str) -> Option<Hash> {
        Some(match name.to_ascii_uppercase().as_str() {
            "SHA-1" => Hash::Sha1,
            "SHA-256" => Hash::Sha256,
            "SHA-384" => Hash::Sha384,
            "SHA-512" => Hash::Sha512,
            _ => return None,
        })
    }

    fn digest(self) -> &'static digest::Algorithm {
        match self {
            Hash::Sha1 => &digest::SHA1_FOR_LEGACY_USE_ONLY,
            Hash::Sha256 => &digest::SHA256,
            Hash::Sha384 => &digest::SHA384,
            Hash::Sha512 => &digest::SHA512,
        }
    }

    fn hmac(self) -> hmac::Algorithm {
        match self {
            Hash::Sha1 => hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY,
            Hash::Sha256 => hmac::HMAC_SHA256,
            Hash::Sha384 => hmac::HMAC_SHA384,
            Hash::Sha512 => hmac::HMAC_SHA512,
        }
    }
}

/// A key the host holds for a run. The program holds an opaque per-run handle to it.
enum Key {
    Hmac(hmac::Key),
    Rsa {
        pair: ring::rsa::KeyPair,
        pss: bool,
        hash: Hash,
    },
    Ecdsa {
        pair: signature::EcdsaKeyPair,
        curve: Curve,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Curve {
    P256,
    P384,
}

fn not_supported(message: impl Into<String>) -> HostValue {
    thrown("NotSupportedError", message)
}

fn data_error(message: impl Into<String>) -> HostValue {
    thrown("DataError", message)
}

/// The hash an algorithm names: "SHA-256" or { name: "SHA-256" }.
fn hash_of(algorithm: Option<&HostValue>) -> Result<Hash, HostValue> {
    let name = text(algorithm).or_else(|| text(field(algorithm, "name")));
    name.as_deref()
        .and_then(Hash::named)
        .ok_or_else(|| not_supported("the hashes are SHA-1, SHA-256, SHA-384 and SHA-512"))
}

fn name_of(algorithm: Option<&HostValue>) -> String {
    text(algorithm)
        .or_else(|| text(field(algorithm, "name")))
        .unwrap_or_default()
        .to_ascii_uppercase()
}

/// The algorithm a program passed: a name, or an object the JavaScript half made of one. Anything else, a labeled
/// algorithm or a labeled name too, is an error: what it holds, a seal among it, would read as not there.
fn algorithm_of(algorithm: Option<&HostValue>) -> Result<Option<&HostValue>, HostValue> {
    let refused = || type_error("the algorithm is a name, or an object such as { name: \"HMAC\" }");
    match algorithm {
        Some(value) if !std::ptr::eq(value.unlabeled(), value) => Err(type_error(
            "the algorithm is a labeled value, which crypto can't read",
        )),
        Some(HostValue::String(_)) => Ok(algorithm),
        Some(HostValue::Object(_)) => match algorithm.and_then(|value| value.get("name")) {
            None | Some(HostValue::String(_)) => Ok(algorithm),
            Some(_) => Err(type_error("the algorithm's name is a string")),
        },
        _ => Err(refused()),
    }
}

/// Whether the algorithm a key signs with is the one it was imported for, as Web Crypto requires.
fn fits(key: &Key, algorithm: Option<&HostValue>) -> Result<(), HostValue> {
    let wanted = match key {
        Key::Hmac(_) => "HMAC",
        Key::Rsa { pss: false, .. } => "RSASSA-PKCS1-V1_5",
        Key::Rsa { pss: true, .. } => "RSA-PSS",
        Key::Ecdsa { .. } => "ECDSA",
    };
    if name_of(algorithm) == wanted {
        Ok(())
    } else {
        Err(thrown(
            "InvalidAccessError",
            format!("the key is a {wanted} key, and signs only as {wanted}"),
        ))
    }
}

/// The first private-key PEM block in `material`, skipping non-key blocks such as certificates.
fn pem_private_key(material: &[u8]) -> Result<(&str, &[u8]), HostValue> {
    let mut cursor = std::str::from_utf8(material)
        .map_err(|_| data_error("the PEM text holds no private key"))?;
    while let Some((_, after_begin)) = cursor.split_once("-----BEGIN ") {
        let Some((label, after_header)) = after_begin.split_once("-----") else {
            return Err(data_error("the PEM text holds no private key"));
        };
        let label = label.trim();
        let named = !label.is_empty()
            && label
                .bytes()
                .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b' ');
        if !named {
            return Err(data_error("the PEM text holds no private key"));
        }
        let end = format!("-----END {label}-----");
        let Some((body, tail)) = after_header.split_once(&end) else {
            return Err(data_error("the PEM text holds no private key"));
        };
        if matches!(label, "PRIVATE KEY" | "RSA PRIVATE KEY" | "EC PRIVATE KEY") {
            return Ok((label, body.as_bytes()));
        }
        cursor = tail;
    }
    Err(data_error("the PEM text holds no private key"))
}

/// One base64 digit, or None for anything else.
fn base64_digit(byte: u8) -> Option<u8> {
    Some(match byte {
        b'A'..=b'Z' => byte - b'A',
        b'a'..=b'z' => byte - b'a' + 26,
        b'0'..=b'9' => byte - b'0' + 52,
        b'+' => 62,
        b'/' => 63,
        _ => return None,
    })
}

/// Standard base64, with the padding PEM writes and ASCII whitespace between its lines ignored.
fn base64_decode(text: &[u8]) -> Option<Zeroizing<Vec<u8>>> {
    let compact = Zeroizing::new(
        text.iter()
            .copied()
            .filter(|byte| !byte.is_ascii_whitespace())
            .collect::<Vec<u8>>(),
    );
    if compact.is_empty() || !compact.len().is_multiple_of(4) {
        return None;
    }
    let groups = compact.len() / 4;
    let mut out = Zeroizing::new(Vec::with_capacity(groups * 3));
    for (index, group) in compact.as_chunks::<4>().0.iter().enumerate() {
        let last = index + 1 == groups;
        let first = base64_digit(group[0])?;
        let second = base64_digit(group[1])?;
        let third = match group[2] {
            b'=' => None,
            byte => Some(base64_digit(byte)?),
        };
        let fourth = match group[3] {
            b'=' => None,
            byte => Some(base64_digit(byte)?),
        };
        if (third.is_none() || fourth.is_none()) && !last {
            return None;
        }
        if third.is_none() && fourth.is_some() {
            return None;
        }
        out.push((u32::from(first) << 2 | u32::from(second) >> 4) as u8);
        match (third, fourth) {
            (Some(third), Some(fourth)) => {
                out.push((u32::from(second) << 4 | u32::from(third) >> 2) as u8);
                out.push((u32::from(third) << 6 | u32::from(fourth)) as u8);
            }
            (Some(third), None) => out.push((u32::from(second) << 4 | u32::from(third) >> 2) as u8),
            (None, None) => {}
            (None, Some(_)) => return None,
        }
    }
    Some(out)
}

/// Key material as DER: what was given, or the first private key a PEM text holds. A SEC1 key is refused by name:
/// it is the one form a caller has to convert, and saying so is more use than "not a key".
fn der(material: &[u8]) -> Result<Zeroizing<Vec<u8>>, HostValue> {
    let looks_pem = std::str::from_utf8(material).is_ok_and(|text| text.contains("-----BEGIN "));
    if !looks_pem {
        return Ok(Zeroizing::new(material.to_vec()));
    }
    let (label, body) = pem_private_key(material)?;
    match label {
        "EC PRIVATE KEY" => Err(not_supported(
            "EC keys must be in PKCS#8 format (BEGIN PRIVATE KEY), not SEC1 (BEGIN EC PRIVATE KEY)",
        )),
        "PRIVATE KEY" | "RSA PRIVATE KEY" => {
            base64_decode(body).ok_or_else(|| data_error("the PEM text holds no private key"))
        }
        _ => Err(data_error("the PEM text holds no private key")),
    }
}

fn import(algorithm: Option<&HostValue>, format: &str, material: &[u8]) -> Result<Key, HostValue> {
    match (name_of(algorithm).as_str(), format) {
        ("HMAC", "raw") => {
            let hash = hash_of(field(algorithm, "hash"))?;
            Ok(Key::Hmac(hmac::Key::new(hash.hmac(), material)))
        }
        (name @ ("RSASSA-PKCS1-V1_5" | "RSA-PSS"), "pkcs8") => {
            let hash = hash_of(field(algorithm, "hash"))?;
            if hash == Hash::Sha1 {
                return Err(not_supported("RSA signing with SHA-1 is not supported"));
            }
            let der = der(material)?;
            let pair = ring::rsa::KeyPair::from_pkcs8(&der)
                .or_else(|_| ring::rsa::KeyPair::from_der(&der))
                .map_err(|error| data_error(format!("not an RSA private key: {error}")))?;
            Ok(Key::Rsa {
                pair,
                pss: name == "RSA-PSS",
                hash,
            })
        }
        ("ECDSA", "pkcs8") => {
            let curve = match text(field(algorithm, "namedCurve")).as_deref() {
                Some("P-256") => Curve::P256,
                Some("P-384") => Curve::P384,
                _ => return Err(not_supported("the curves are P-256 and P-384")),
            };
            let pkcs8 = der(material)?;
            let pair = ecdsa_pair(&pkcs8, curve)?;
            Ok(Key::Ecdsa { pair, curve })
        }
        (name, format) => Err(not_supported(format!(
            "importKey takes HMAC as raw, and RSASSA-PKCS1-v1_5, RSA-PSS and ECDSA as pkcs8, not {name} as {format}"
        ))),
    }
}

fn ecdsa_pair(pkcs8: &[u8], curve: Curve) -> Result<signature::EcdsaKeyPair, HostValue> {
    let algorithm = match curve {
        Curve::P256 => &signature::ECDSA_P256_SHA256_FIXED_SIGNING,
        Curve::P384 => &signature::ECDSA_P384_SHA384_FIXED_SIGNING,
    };
    signature::EcdsaKeyPair::from_pkcs8(algorithm, pkcs8, &SystemRandom::new())
        .map_err(|error| data_error(format!("not an ECDSA private key for the curve: {error}")))
}

fn sign(key: &Key, algorithm: Option<&HostValue>, data: &[u8]) -> Result<Vec<u8>, HostValue> {
    let failed = || thrown("OperationError", "the signature could not be made");
    match key {
        Key::Hmac(key) => Ok(hmac::sign(key, data).as_ref().to_vec()),
        Key::Rsa { pair, pss, hash } => {
            let encoding: &'static dyn signature::RsaEncoding = match (pss, hash) {
                (false, Hash::Sha384) => &signature::RSA_PKCS1_SHA384,
                (false, Hash::Sha512) => &signature::RSA_PKCS1_SHA512,
                (false, _) => &signature::RSA_PKCS1_SHA256,
                (true, Hash::Sha384) => &signature::RSA_PSS_SHA384,
                (true, Hash::Sha512) => &signature::RSA_PSS_SHA512,
                (true, _) => &signature::RSA_PSS_SHA256,
            };
            if *pss {
                let salt = match field(algorithm, "saltLength") {
                    None => None,
                    Some(HostValue::Number(salt)) => Some(*salt),
                    Some(_) => return Err(type_error("saltLength is a number")),
                };
                if salt.is_some_and(|salt| salt != hash.digest().output_len() as f64) {
                    return Err(not_supported(
                        "RSA-PSS signs with a salt as long as the hash: leave saltLength out, or set it to that",
                    ));
                }
            }
            let mut out = vec![0u8; pair.public().modulus_len()];
            pair.sign(encoding, &SystemRandom::new(), data, &mut out)
                .map_err(|_| failed())?;
            Ok(out)
        }
        Key::Ecdsa { pair, curve } => {
            let hash = hash_of(field(algorithm, "hash"))?;
            let fits = matches!(
                (curve, hash),
                (Curve::P256, Hash::Sha256) | (Curve::P384, Hash::Sha384)
            );
            if !fits {
                return Err(not_supported(
                    "ECDSA signs P-256 with SHA-256 and P-384 with SHA-384",
                ));
            }
            let signed = pair
                .sign(&SystemRandom::new(), data)
                .map_err(|_| failed())?;
            Ok(signed.as_ref().to_vec())
        }
    }
}

fn random(length: usize) -> Result<Vec<u8>, HostValue> {
    let mut out = vec![0u8; length];
    SystemRandom::new()
        .fill(&mut out)
        .map_err(|_| thrown("OperationError", "the system has no random bytes to give"))?;
    Ok(out)
}

/// Characters drawn evenly from an alphabet: a byte that would favour the alphabet's start is drawn again.
fn random_text(length: usize, alphabet: &[char]) -> Result<Zeroizing<Vec<u8>>, HostValue> {
    let count = alphabet.len();
    let fair = 256 - (256 % count);
    let mut out = Zeroizing::new(Vec::with_capacity(length));
    let mut filled = 0;
    while filled < length {
        for byte in random(64)? {
            if usize::from(byte) < fair && filled < length {
                let mut utf8 = [0u8; 4];
                out.extend_from_slice(
                    alphabet[usize::from(byte) % count]
                        .encode_utf8(&mut utf8)
                        .as_bytes(),
                );
                filled += 1;
            }
        }
    }
    Ok(out)
}

fn lock(keys: &Mutex<Vec<(Key, bool)>>) -> std::sync::MutexGuard<'_, Vec<(Key, bool)>> {
    keys.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// How the data of a digest takes its handles: as a body of the algorithm's `contentType` takes them when fetch sends
/// it, or as they are.
fn syntax_of(algorithm: Option<&HostValue>) -> Result<Syntax, HostValue> {
    match field(algorithm, "contentType") {
        None => Ok(Syntax::Raw),
        Some(HostValue::String(content_type)) => {
            Ok(Syntax::of_content_type(&content_type.to_string_lossy()))
        }
        Some(_) => Err(type_error("contentType is a string")),
    }
}

/// The algorithm's `seal`: true, false or not given. Anything else is an error and not "not given", so a seal the
/// program means never reads as none.
fn seal_of(algorithm: Option<&HostValue>) -> Result<Option<bool>, HostValue> {
    // Read as it is, not with `field`: null is no more "not given" than any other value that isn't true or false.
    match algorithm.and_then(|algorithm| algorithm.get("seal")) {
        None | Some(HostValue::Undefined) => Ok(None),
        Some(HostValue::Bool(seal)) => Ok(Some(*seal)),
        Some(_) => Err(type_error("seal is true or false")),
    }
}

/// A digest or a signature as the program gets it: a handle when it is sealed, its bytes when not. The algorithm's
/// `seal` says which; without one, what was made from a secret is sealed.
fn given_back(
    made: Zeroizing<Vec<u8>>,
    seal: Option<bool>,
    from_secret: bool,
    secrets: &dyn Secrets,
) -> HostValue {
    if seal.unwrap_or(from_secret) {
        HostValue::from(secrets.seal(made))
    } else {
        HostValue::Bytes(made.to_vec())
    }
}

/// The 32 bytes of a sealed box's public key, read where the program's bytes are and not copied first.
fn sealed_box_key(value: Option<&HostValue>) -> Result<[u8; 32], HostValue> {
    let of = |bytes: &[u8]| {
        <[u8; 32]>::try_from(bytes)
            .map_err(|_| data_error("a sealed box's public key is the 32 bytes of an X25519 key"))
    };
    match value {
        Some(HostValue::Bytes(public) | HostValue::Buffer(public)) => of(public),
        Some(HostValue::TypedArray(public)) => public.with_bytes(of),
        _ => Err(type_error(
            "the public key is an ArrayBuffer or a view of one",
        )),
    }
}

/// Random per-run prefix for imported key handles so a `CryptoKey` carried across suspend/resume
/// or session restore can never alias a key imported after resume. Returns `None` if the OS RNG fails
/// so callers fail closed instead of falling back to a predictable prefix.
fn key_prefix() -> Option<Arc<str>> {
    let mut rand = [0u8; 16];
    SystemRandom::new().fill(&mut rand).ok()?;
    let mut prefix = String::with_capacity(33);
    for byte in rand {
        use std::fmt::Write as _;
        let _ = write!(prefix, "{byte:02x}");
    }
    prefix.push(':');
    Some(Arc::from(prefix))
}

fn key_index(value: Option<&HostValue>, prefix: Option<&str>) -> Option<usize> {
    let rest = value?.as_str()?.strip_prefix(prefix?)?;
    if rest.is_empty()
        || !rest.bytes().all(|byte| byte.is_ascii_digit())
        || (rest.len() > 1 && rest.starts_with('0'))
    {
        return None;
    }
    rest.parse().ok()
}

pub(crate) fn namespace(secrets: &Arc<dyn Secrets>) -> HostValue {
    // The keys of one run, each with whether it was made from a secret. A program holds an opaque per-run handle
    // and nothing else of it.
    let keys: Arc<Mutex<Vec<(Key, bool)>>> = Arc::new(Mutex::new(Vec::new()));
    let prefix = key_prefix();
    // Material, a message or a signature as the program passed it: a handle in it becomes its bytes here, written as
    // the syntax says. Whether one did says whether what is made from it is a secret too.
    let reveal = {
        let secrets = secrets.clone();
        move |value: Option<&HostValue>,
              syntax: &Syntax,
              what: &str|
              -> Result<(Zeroizing<Vec<u8>>, bool), HostValue> {
            let given = bytes(value).ok_or_else(|| {
                type_error(format!(
                    "{what} is a string, an ArrayBuffer or a view of one"
                ))
            })?;
            secrets
                .reveal_as(&given, syntax)
                .map(|revealed| (revealed.bytes, !revealed.secrets.is_empty()))
                .map_err(|error| type_error(error.to_string()))
        }
    };
    let random_bytes = HostFunction::new(|args, _| -> HostResult {
        let length = number(args.first()).unwrap_or(0.0).max(0.0) as usize;
        if length > MAX_RANDOM_BYTES {
            return Err(thrown(
                "QuotaExceededError",
                format!("getRandomValues fills at most {MAX_RANDOM_BYTES} bytes at a time"),
            ));
        }
        random(length).map(HostValue::Bytes)
    });
    let uuid = HostFunction::new(|_, _| -> HostResult {
        let mut bytes = random(16)?;
        // Version 4, variant 1 (RFC 9562).
        bytes[6] = (bytes[6] & 0x0f) | 0x40;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        Ok(HostValue::from(format!(
            "{}-{}-{}-{}-{}",
            &hex[0..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..32]
        )))
    });
    let digest_of = {
        let (reveal, secrets) = (reveal.clone(), secrets.clone());
        HostFunction::new(move |args, _| -> HostResult {
            let algorithm = algorithm_of(args.first())?;
            let hash = hash_of(algorithm)?;
            let seal = seal_of(algorithm)?;
            let (data, secret) = reveal(args.get(1), &syntax_of(algorithm)?, "the data to digest")?;
            let made = Zeroizing::new(digest::digest(hash.digest(), &data).as_ref().to_vec());
            Ok(given_back(made, seal, secret, secrets.as_ref()))
        })
    };
    let import_key = {
        let (keys, reveal, prefix) = (keys.clone(), reveal.clone(), prefix.clone());
        HostFunction::new(move |args, _| -> HostResult {
            let format = text(args.first()).unwrap_or_default();
            let algorithm = algorithm_of(args.get(2))?;
            let Some(prefix) = prefix.as_deref() else {
                return Err(thrown(
                    "OperationError",
                    "the system has no random bytes to give",
                ));
            };
            let mut keys = lock(&keys);
            if keys.len() >= MAX_KEYS {
                return Err(thrown(
                    "QuotaExceededError",
                    format!("at most {MAX_KEYS} keys may be imported in one run"),
                ));
            }
            let (material, secret) = reveal(args.get(1), &Syntax::Raw, "key material")?;
            let key = import(algorithm, &format, &material)?;
            keys.push((key, secret));
            Ok(HostValue::from(format!("{prefix}{}", keys.len() - 1)))
        })
    };
    let sign_with = {
        let (keys, reveal, secrets, prefix) = (
            keys.clone(),
            reveal.clone(),
            secrets.clone(),
            prefix.clone(),
        );
        HostFunction::new(move |args, _| -> HostResult {
            let algorithm = algorithm_of(args.first())?;
            let seal = seal_of(algorithm)?;
            let index = key_index(args.get(1), prefix.as_deref());
            let (data, secret_data) = reveal(args.get(2), &Syntax::Raw, "the data to sign")?;
            let keys = lock(&keys);
            let Some((key, secret_key)) = index.and_then(|i| keys.get(i)) else {
                return Err(thrown(
                    "InvalidAccessError",
                    "the key is not one importKey returned in this run; import it again after a resume or restore",
                ));
            };
            fits(key, algorithm)?;
            let signed = Zeroizing::new(sign(key, algorithm, &data)?);
            // A signature of a secret is a secret, and so is an HMAC with a key made from one: it may be the next key
            // of a chain. An RSA or ECDSA signature of data that is no secret is public, whatever its key: it is what
            // the key is for, and the key's public half verifies it.
            let from_secret = secret_data || (*secret_key && matches!(key, Key::Hmac(_)));
            Ok(given_back(signed, seal, from_secret, secrets.as_ref()))
        })
    };
    let verify = {
        let (keys, reveal, prefix) = (keys.clone(), reveal.clone(), prefix.clone());
        HostFunction::new(move |args, _| -> HostResult {
            let algorithm = algorithm_of(args.first())?;
            let index = key_index(args.get(1), prefix.as_deref());
            let (given, _) = reveal(args.get(2), &Syntax::Raw, "the signature")?;
            let (data, _) = reveal(args.get(3), &Syntax::Raw, "the signed data")?;
            let keys = lock(&keys);
            match index.and_then(|i| keys.get(i)) {
                Some((found @ Key::Hmac(key), _)) => {
                    fits(found, algorithm)?;
                    Ok(HostValue::Bool(hmac::verify(key, &data, &given).is_ok()))
                }
                Some(_) => Err(not_supported("verify works with HMAC keys")),
                None => Err(thrown(
                    "InvalidAccessError",
                    "the key is not one importKey returned in this run; import it again after a resume or restore",
                )),
            }
        })
    };
    let random_secret = {
        let secrets = secrets.clone();
        HostFunction::new(move |args, _| -> HostResult {
            let length = number(args.first()).unwrap_or(0.0);
            if !(1.0..=MAX_SECRET_LENGTH as f64).contains(&length) {
                return Err(type_error(format!(
                    "randomSecret makes 1 to {MAX_SECRET_LENGTH} characters"
                )));
            }
            let alphabet: Vec<char> = text(args.get(1)).unwrap_or_default().chars().collect();
            if alphabet.len() < 2 || alphabet.len() > 256 {
                return Err(type_error(
                    "the alphabet of randomSecret has 2 to 256 characters",
                ));
            }
            let made = random_text(length as usize, &alphabet)?;
            Ok(HostValue::from(secrets.seal(made)))
        })
    };
    let sealed = {
        let secrets = secrets.clone();
        HostFunction::new(move |args, _| -> HostResult {
            // The key first: one that can't seal stops the call before the message is copied or revealed.
            let public = sealed_box_key(args.first())?;
            let too_large = || {
                thrown(
                    "QuotaExceededError",
                    format!(
                        "a sealed box holds at most {} MiB",
                        MAX_SEALED_BOX_BYTES / 1024 / 1024
                    ),
                )
            };
            let length = match args.get(1) {
                Some(HostValue::String(text)) => text.as_str().map_or_else(
                    // Each unit of a string with an unpaired surrogate is at most three bytes of UTF-8.
                    || text.to_utf16().len().saturating_mul(3),
                    str::len,
                ),
                Some(HostValue::Bytes(given) | HostValue::Buffer(given)) => given.len(),
                Some(HostValue::TypedArray(given)) => given.byte_len(),
                _ => 0,
            };
            if length > MAX_SEALED_BOX_BYTES {
                return Err(too_large());
            }
            let given = Zeroizing::new(bytes(args.get(1)).ok_or_else(|| {
                type_error("the message is a string, an ArrayBuffer or a view of one")
            })?);
            // The message's handles are its bytes only here, on their way into the box.
            let message = secrets
                .reveal(&given)
                .map_err(|error| type_error(error.to_string()))?
                .bytes;
            drop(given);
            if message.len() > MAX_SEALED_BOX_BYTES {
                return Err(too_large());
            }
            match sealed_box::seal(&public, &message) {
                Ok(made) => Ok(HostValue::Bytes(made)),
                Err(sealed_box::SealError::WeakKey) => Err(data_error(
                    "the public key is a point of small order, which would let anyone open the box",
                )),
                Err(sealed_box::SealError::NoRandom) => Err(thrown(
                    "OperationError",
                    "the system has no random bytes to give",
                )),
            }
        })
    };
    object([
        ("random", HostValue::from(random_bytes)),
        ("uuid", HostValue::from(uuid)),
        ("digest", HostValue::from(digest_of)),
        ("importKey", HostValue::from(import_key)),
        ("sign", HostValue::from(sign_with)),
        ("verify", HostValue::from(verify)),
        ("randomSecret", HostValue::from(random_secret)),
        ("sealedBox", HostValue::from(sealed)),
    ])
}

#[cfg(test)]
mod tests {
    use crate::{Host, Std};
    use psychoscript::{ProgramOptions, Runtime, from_bytes, to_bytes};

    #[test]
    fn stale_crypto_key_from_before_session_restore_never_aliases_new_key() {
        let std = Std::new(Host::new(std::env::temp_dir())).expect("std builds");
        let rt = Runtime::make().extension(std);
        let (session, start) = rt.session(
            r#"
            const alg = { name: "HMAC", hash: "SHA-256" };
            const enc = (s) => new TextEncoder().encode(s);
            const keyA = await crypto.subtle.importKey("raw", enc("key-A"), alg, false, ["sign", "verify"]);
            return {
                async testAfterRestore() {
                    const keyB = await crypto.subtle.importKey("raw", enc("key-B"), alg, false, ["sign", "verify"]);
                    const msg = enc("payload");
                    const sigB = await crypto.subtle.sign("HMAC", keyB, msg);
                    const verifyB = await crypto.subtle.verify("HMAC", keyB, sigB, msg);
                    let signA = "succeeded";
                    try {
                        await crypto.subtle.sign("HMAC", keyA, msg);
                    } catch (e) {
                        signA = [e instanceof DOMException, e.name];
                    }
                    let verifyA = "succeeded";
                    try {
                        await crypto.subtle.verify("HMAC", keyA, sigB, msg);
                    } catch (e) {
                        verifyA = [e instanceof DOMException, e.name];
                    }
                    return { verifyB, signA, verifyA };
                }
            };
            "#,
            &ProgramOptions::default(),
        );
        start.result.expect("session starts");
        let saved = session.save().expect("session saves");
        let snap = from_bytes(&to_bytes(&saved)).expect("snapshot round-trips");
        let mut restored = rt.restore_session(&snap).expect("session restores");
        let out = restored.call("testAfterRestore", &[]);
        let val = out.json().expect("call succeeds");
        assert_eq!(val["verifyB"], true);
        assert_eq!(
            val["signA"],
            serde_json::json!([true, "InvalidAccessError"]),
            "stale keyA must not alias newly imported keyB after restore: {val}"
        );
        assert_eq!(
            val["verifyA"],
            serde_json::json!([true, "InvalidAccessError"]),
            "stale keyA must not verify with newly imported keyB after restore: {val}"
        );
    }

    #[test]
    fn import_key_caps_keys_per_run() {
        let std = Std::new(Host::new(std::env::temp_dir())).expect("std builds");
        let rt = Runtime::make().extension(std);
        let out = rt.execute(
            r#"
            const alg = { name: "HMAC", hash: "SHA-256" };
            const mat = new Uint8Array([1, 2, 3, 4]);
            const first = await crypto.subtle.importKey("raw", mat, alg, false, ["sign"]);
            for (let i = 1; i < 4096; i++) {
                await crypto.subtle.importKey("raw", mat, alg, false, ["sign"]);
            }
            let err = null;
            try {
                await crypto.subtle.importKey("raw", mat, alg, false, ["sign"]);
            } catch (e) {
                err = [e instanceof DOMException, e.name, e.message];
            }
            const sig = await crypto.subtle.sign("HMAC", first, mat);
            return { err, sigLen: sig.byteLength };
            "#,
        );
        let value = out.json().expect("script succeeds");
        assert_eq!(value["sigLen"], 32);
        assert_eq!(value["err"][0], true);
        assert_eq!(value["err"][1], "QuotaExceededError");
        assert!(
            value["err"][2]
                .as_str()
                .unwrap_or("")
                .contains("at most 4096"),
            "{value}"
        );
    }

    #[test]
    fn ecdsa_import_signs_and_verifies() {
        use ring::rand::SystemRandom;
        use ring::signature::KeyPair as _;
        use ring::signature::{
            ECDSA_P256_SHA256_FIXED, ECDSA_P256_SHA256_FIXED_SIGNING, UnparsedPublicKey,
        };

        let doc = ring::signature::EcdsaKeyPair::generate_pkcs8(
            &ECDSA_P256_SHA256_FIXED_SIGNING,
            &SystemRandom::new(),
        )
        .expect("generate pkcs8");
        let pub_bytes = ring::signature::EcdsaKeyPair::from_pkcs8(
            &ECDSA_P256_SHA256_FIXED_SIGNING,
            doc.as_ref(),
            &SystemRandom::new(),
        )
        .unwrap()
        .public_key()
        .as_ref()
        .to_vec();

        // Confirm Key::Ecdsa holds only the fixed-size parsed pair (no heap Vec<u8> of raw PKCS#8 bytes),
        // and signs validly through crypto.subtle.
        let std = Std::new(Host::new(std::env::temp_dir())).expect("std builds");
        let pkcs8 = doc.as_ref().to_vec();
        let rt = Runtime::make()
            .extension(std)
            .globals(move |_| [("KEY_BYTES", psychoscript::HostValue::Bytes(pkcs8.clone()))]);
        let out = rt.execute(
            r#"
            const key = await crypto.subtle.importKey(
                "pkcs8",
                KEY_BYTES,
                { name: "ECDSA", namedCurve: "P-256" },
                false,
                ["sign"],
            );
            const sig = await crypto.subtle.sign(
                { name: "ECDSA", hash: "SHA-256" },
                key,
                new TextEncoder().encode("hello"),
            );
            return Array.from(new Uint8Array(sig));
            "#,
        );
        let sig: Vec<u8> = out
            .json()
            .expect("ecdsa sign succeeds")
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_u64().unwrap() as u8)
            .collect();
        UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, &pub_bytes)
            .verify(b"hello", &sig)
            .expect("signature verifies against P-256 public key");
    }

    #[test]
    fn key_index_rejects_non_canonical_numeric_suffixes() {
        use super::key_index;
        use psychoscript::HostValue;

        let prefix = Some("0123456789abcdef0123456789abcdef:");
        let h = |s: &str| HostValue::from(format!("0123456789abcdef0123456789abcdef:{s}"));
        assert_eq!(key_index(Some(&h("0")), prefix), Some(0));
        assert_eq!(key_index(Some(&h("1")), prefix), Some(1));
        assert_eq!(key_index(Some(&h("42")), prefix), Some(42));
        for bad in ["", "+0", "+1", "-0", "00", "01", "007", " 0", "0 ", "0a"] {
            assert_eq!(
                key_index(Some(&h(bad)), prefix),
                None,
                "non-canonical suffix {bad:?} must be rejected"
            );
        }

        // End-to-end: forging prefix + "+0" or prefix + "00" on a CryptoKey fails with InvalidAccessError.
        let std = Std::new(Host::new(std::env::temp_dir())).expect("std builds");
        let rt = Runtime::make().extension(std);
        let out = rt.execute(
            r#"
            const alg = { name: "HMAC", hash: "SHA-256" };
            const enc = (s) => new TextEncoder().encode(s);
            const key = await crypto.subtle.importKey("raw", enc("secret"), alg, false, ["sign", "verify"]);
            const msg = enc("payload");
            const sig = await crypto.subtle.sign("HMAC", key, msg);
            const prefix = key._id.slice(0, key._id.lastIndexOf(":") + 1);
            const results = [];
            for (const suffix of ["+0", "00"]) {
                const forged = Object.create(Object.getPrototypeOf(key));
                forged._id = prefix + suffix;
                let signErr = "succeeded";
                try {
                    await crypto.subtle.sign("HMAC", forged, msg);
                } catch (e) {
                    signErr = [e instanceof DOMException, e.name];
                }
                let verifyErr = "succeeded";
                try {
                    await crypto.subtle.verify("HMAC", forged, sig, msg);
                } catch (e) {
                    verifyErr = [e instanceof DOMException, e.name];
                }
                results.push({ suffix, signErr, verifyErr });
            }
            return results;
            "#,
        );
        let val = out.json().expect("script succeeds");
        for entry in val.as_array().expect("array result") {
            assert_eq!(
                entry["signErr"],
                serde_json::json!([true, "InvalidAccessError"]),
                "forged sign must fail: {entry}"
            );
            assert_eq!(
                entry["verifyErr"],
                serde_json::json!([true, "InvalidAccessError"]),
                "forged verify must fail: {entry}"
            );
        }
    }
}
