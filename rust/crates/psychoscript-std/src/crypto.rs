//! crypto: a subset of Web Crypto that works on secret handles.
//!
//! digest, HMAC, RSA and ECDSA signing, and random bytes. A key never leaves the host: importKey takes its material
//! as bytes or as a handle, the key it returns is a number the program can only sign with, and a signature that
//! is itself a key (as in a chain of HMACs) can stay in the host as a handle too. So a driver signs a request with
//! a secret access key, or a token with a private key, and never holds either.
//!
//! Private keys arrive as DER, or as the PEM text a key file holds. PEM is unwrapped here, by a decoder of its own,
//! so that this part needs no TLS stack: the crypto feature alone builds without rustls.

use std::sync::{Arc, Mutex};

use psychoscript::{HostFunction, HostResult, HostValue};
use ring::rand::{SecureRandom, SystemRandom};
use ring::{digest, hmac, signature};
use zeroize::Zeroizing;

use crate::convert::{bytes, field, flag, number, object, text, thrown, type_error};
use crate::secrets::Secrets;

/// The most random bytes one call hands out, as in Web Crypto's getRandomValues.
const MAX_RANDOM_BYTES: usize = 65_536;
/// The longest secret randomSecret makes.
const MAX_SECRET_LENGTH: usize = 4_096;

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

/// A key the host holds for a run. The program has its index.
enum Key {
    Hmac(hmac::Key),
    Rsa {
        pair: ring::rsa::KeyPair,
        pss: bool,
        hash: Hash,
    },
    /// The curve is fixed at import and the hash is named at sign, so the key is built then.
    Ecdsa {
        pkcs8: Zeroizing<Vec<u8>>,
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
            // Checked now, so that a bad key fails at import and not at the first signature.
            ecdsa_pair(&pkcs8, curve)?;
            Ok(Key::Ecdsa { pkcs8, curve })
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
            if *pss
                && let Some(salt) = number(field(algorithm, "saltLength"))
                && salt as usize != hash.digest().output_len()
            {
                return Err(not_supported(
                    "RSA-PSS signs with a salt as long as the hash: leave saltLength out, or set it to that",
                ));
            }
            let mut out = vec![0u8; pair.public().modulus_len()];
            pair.sign(encoding, &SystemRandom::new(), data, &mut out)
                .map_err(|_| failed())?;
            Ok(out)
        }
        Key::Ecdsa { pkcs8, curve } => {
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
            let signed = ecdsa_pair(pkcs8, *curve)?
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

fn lock(keys: &Mutex<Vec<Key>>) -> std::sync::MutexGuard<'_, Vec<Key>> {
    keys.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(crate) fn namespace(secrets: &Arc<dyn Secrets>) -> HostValue {
    // The keys of one run. A program holds a key's index and nothing else of it.
    let keys: Arc<Mutex<Vec<Key>>> = Arc::new(Mutex::new(Vec::new()));
    // Material, a message or a signature as the program passed it: a handle in it becomes its bytes here.
    let reveal = {
        let secrets = secrets.clone();
        move |value: Option<&HostValue>, what: &str| -> Result<Zeroizing<Vec<u8>>, HostValue> {
            let given = bytes(value).ok_or_else(|| {
                type_error(format!(
                    "{what} is a string, an ArrayBuffer or a view of one"
                ))
            })?;
            secrets
                .reveal(&given)
                .map(|revealed| revealed.bytes)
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
        let reveal = reveal.clone();
        HostFunction::new(move |args, _| -> HostResult {
            let hash = hash_of(args.first())?;
            let data = reveal(args.get(1), "the data to digest")?;
            Ok(HostValue::Bytes(
                digest::digest(hash.digest(), &data).as_ref().to_vec(),
            ))
        })
    };
    let import_key = {
        let (keys, reveal) = (keys.clone(), reveal.clone());
        HostFunction::new(move |args, _| -> HostResult {
            let format = text(args.first()).unwrap_or_default();
            let material = reveal(args.get(1), "key material")?;
            let key = import(args.get(2), &format, &material)?;
            let mut keys = lock(&keys);
            keys.push(key);
            Ok(HostValue::from((keys.len() - 1) as f64))
        })
    };
    let sign_with = {
        let (keys, reveal, secrets) = (keys.clone(), reveal.clone(), secrets.clone());
        HostFunction::new(move |args, _| -> HostResult {
            let algorithm = args.first();
            let index = number(args.get(1)).unwrap_or(-1.0);
            let data = reveal(args.get(2), "the data to sign")?;
            let keys = lock(&keys);
            let Some(key) = keys.get(index as usize).filter(|_| index >= 0.0) else {
                return Err(thrown(
                    "InvalidAccessError",
                    "the key is not one importKey returned",
                ));
            };
            let signed = Zeroizing::new(sign(key, algorithm, &data)?);
            if flag(field(algorithm, "seal")) {
                // The signature is a secret itself, the next key of a chain: it stays in the host.
                return Ok(HostValue::from(secrets.seal(signed)));
            }
            Ok(HostValue::Bytes(signed.to_vec()))
        })
    };
    let verify = {
        let (keys, reveal) = (keys.clone(), reveal.clone());
        HostFunction::new(move |args, _| -> HostResult {
            let index = number(args.get(1)).unwrap_or(-1.0);
            let given = reveal(args.get(2), "the signature")?;
            let data = reveal(args.get(3), "the signed data")?;
            let keys = lock(&keys);
            match keys.get(index as usize).filter(|_| index >= 0.0) {
                Some(Key::Hmac(key)) => {
                    Ok(HostValue::Bool(hmac::verify(key, &data, &given).is_ok()))
                }
                Some(_) => Err(not_supported("verify works with HMAC keys")),
                None => Err(thrown(
                    "InvalidAccessError",
                    "the key is not one importKey returned",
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
    object([
        ("random", HostValue::from(random_bytes)),
        ("uuid", HostValue::from(uuid)),
        ("digest", HostValue::from(digest_of)),
        ("importKey", HostValue::from(import_key)),
        ("sign", HostValue::from(sign_with)),
        ("verify", HostValue::from(verify)),
        ("randomSecret", HostValue::from(random_secret)),
    ])
}
