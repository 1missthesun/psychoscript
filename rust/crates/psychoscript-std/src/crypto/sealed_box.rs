//! Sealed boxes, as libsodium makes them (crypto_box_seal): a message encrypted to an X25519 public key with a key
//! pair made for it alone, so only the holder of the public key's private half can open it, and nothing says who
//! sent it. GitHub's API takes the value of an Actions secret this way.
//!
//! A box is the public key of a fresh pair, then the message as crypto_box encrypts it from that pair to the
//! recipient: XSalsa20-Poly1305 under the HSalsa20 of their X25519 shared secret, with the BLAKE2b of the two public
//! keys as its nonce. ring makes the pair and the shared secret. ring has no Salsa20, Poly1305 or BLAKE2b, so they are
//! here, as their papers and RFC 7693 and RFC 8439 write them; the tests hold them to libsodium's own output.

use ring::agreement::{self, EphemeralPrivateKey, UnparsedPublicKey, X25519};
use ring::rand::SystemRandom;
use zeroize::{Zeroize, Zeroizing};

/// How much longer a box is than its message: the sender's public key and the tag.
pub(super) const OVERHEAD: usize = 32 + 16;

/// Why a message can't be sealed.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum SealError {
    /// The public key is a point of small order: every shared secret with it is zero, so anyone could open the box.
    WeakKey,
    /// The system has no random bytes to give.
    NoRandom,
}

/// Seals a message to a public key: the box is the sender's public key, then the tag and the ciphertext.
pub(super) fn seal(recipient: &[u8; 32], message: &[u8]) -> Result<Vec<u8>, SealError> {
    let ephemeral = EphemeralPrivateKey::generate(&X25519, &SystemRandom::new())
        .map_err(|_| SealError::NoRandom)?;
    let sender: [u8; 32] = ephemeral
        .compute_public_key()
        .ok()
        .and_then(|public| public.as_ref().try_into().ok())
        .ok_or(SealError::NoRandom)?;
    // ring refuses a shared secret of zero, which is what a point of small order makes. The private half of the
    // pair is dropped with the agreement.
    agreement::agree_ephemeral(
        ephemeral,
        &UnparsedPublicKey::new(&X25519, recipient),
        |shared| boxed(shared, &sender, recipient, message),
    )
    .map_err(|_| SealError::WeakKey)
}

/// The box for a shared secret: crypto_box_beforenm's key, crypto_box_seal's nonce, then crypto_secretbox.
fn boxed(shared: &[u8], sender: &[u8; 32], recipient: &[u8; 32], message: &[u8]) -> Vec<u8> {
    let mut point = Zeroizing::new([0u8; 32]);
    point.copy_from_slice(shared);
    let key = hsalsa20(&point, &[0u8; 16]);
    let mut keys = [0u8; 64];
    keys[..32].copy_from_slice(sender);
    keys[32..].copy_from_slice(recipient);
    let digest = blake2b(24, &keys);
    let mut nonce = [0u8; 24];
    nonce.copy_from_slice(&digest);
    // The box is written in place, once: the sender's key, then the secretbox.
    let mut out = Vec::with_capacity(OVERHEAD + message.len());
    out.extend_from_slice(sender);
    secretbox_into(&key, &nonce, message, &mut out);
    out
}

// ---- Salsa20 ---------------------------------------------------------------------------------------------------

/// "expand 32-byte k".
const SIGMA: [u32; 4] = [0x6170_7865, 0x3320_646e, 0x7962_2d32, 0x6b20_6574];

/// The state Salsa20 and HSalsa20 start from: the constants, the key, and 16 bytes of nonce and counter. The key's
/// words are read straight into it, so no other copy of them is left on the stack.
fn salsa_state(key: &[u8; 32], input: &[u8; 16]) -> [u32; 16] {
    let word = |bytes: &[u8], at: usize| {
        u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
    };
    [
        SIGMA[0],
        word(key, 0),
        word(key, 4),
        word(key, 8),
        word(key, 12),
        SIGMA[1],
        word(input, 0),
        word(input, 4),
        word(input, 8),
        word(input, 12),
        SIGMA[2],
        word(key, 16),
        word(key, 20),
        word(key, 24),
        word(key, 28),
        SIGMA[3],
    ]
}

/// Salsa20's twenty rounds: ten column rounds, each followed by a row round.
fn salsa_rounds(x: &mut [u32; 16]) {
    fn quarter(x: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
        x[b] ^= x[a].wrapping_add(x[d]).rotate_left(7);
        x[c] ^= x[b].wrapping_add(x[a]).rotate_left(9);
        x[d] ^= x[c].wrapping_add(x[b]).rotate_left(13);
        x[a] ^= x[d].wrapping_add(x[c]).rotate_left(18);
    }
    for _ in 0..10 {
        quarter(x, 0, 4, 8, 12);
        quarter(x, 5, 9, 13, 1);
        quarter(x, 10, 14, 2, 6);
        quarter(x, 15, 3, 7, 11);
        quarter(x, 0, 1, 2, 3);
        quarter(x, 5, 6, 7, 4);
        quarter(x, 10, 11, 8, 9);
        quarter(x, 15, 12, 13, 14);
    }
}

/// HSalsa20: the rounds without their sum, of which the words at the constants and the input are the output.
fn hsalsa20(key: &[u8; 32], input: &[u8; 16]) -> Zeroizing<[u8; 32]> {
    let mut x = salsa_state(key, input);
    salsa_rounds(&mut x);
    let mut out = Zeroizing::new([0u8; 32]);
    for (chunk, index) in out
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip([0, 5, 10, 15, 6, 7, 8, 9])
    {
        *chunk = x[index].to_le_bytes();
    }
    x.zeroize();
    out
}

/// One 64-byte block of Salsa20's stream under a key, an 8-byte nonce and a block counter.
fn salsa20_block(key: &[u8; 32], nonce: &[u8; 8], counter: u64) -> Zeroizing<[u8; 64]> {
    let mut input = [0u8; 16];
    input[..8].copy_from_slice(nonce);
    input[8..].copy_from_slice(&counter.to_le_bytes());
    let mut start = salsa_state(key, &input);
    let mut x = start;
    salsa_rounds(&mut x);
    let mut out = Zeroizing::new([0u8; 64]);
    for ((chunk, word), initial) in out.as_chunks_mut::<4>().0.iter_mut().zip(x).zip(start) {
        *chunk = word.wrapping_add(initial).to_le_bytes();
    }
    // The key is in both states.
    start.zeroize();
    x.zeroize();
    out
}

/// crypto_secretbox (XSalsa20-Poly1305), as crypto_box_easy lays it out: the tag, then the ciphertext.
#[cfg(test)]
fn secretbox(key: &[u8; 32], nonce: &[u8; 24], message: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(16 + message.len());
    secretbox_into(key, nonce, message, &mut out);
    out
}

/// crypto_secretbox (XSalsa20-Poly1305) written onto the end of `out`: the tag, then the ciphertext. XSalsa20's key is
/// the HSalsa20 of the key and the nonce's first 16 bytes; the first 32 bytes of its stream are Poly1305's key, and
/// the message is encrypted with the stream from byte 32 on.
fn secretbox_into(key: &[u8; 32], nonce: &[u8; 24], message: &[u8], out: &mut Vec<u8>) {
    let mut first = [0u8; 16];
    first.copy_from_slice(&nonce[..16]);
    let subkey = hsalsa20(key, &first);
    let mut rest = [0u8; 8];
    rest.copy_from_slice(&nonce[16..]);
    let mut block = salsa20_block(&subkey, &rest, 0);
    let mut one_time = Zeroizing::new([0u8; 32]);
    one_time.copy_from_slice(&block[..32]);
    let start = out.len();
    out.reserve(16 + message.len());
    out.extend_from_slice(&[0u8; 16]);
    let (mut counter, mut at) = (0u64, 32);
    for byte in message {
        if at == 64 {
            counter += 1;
            block = salsa20_block(&subkey, &rest, counter);
            at = 0;
        }
        out.push(byte ^ block[at]);
        at += 1;
    }
    let tag = poly1305(&one_time, &out[start + 16..]);
    out[start..start + 16].copy_from_slice(&tag);
}

// ---- Poly1305 --------------------------------------------------------------------------------------------------

/// Poly1305 of a message under a one-time key (RFC 8439), in 26-bit limbs, without a branch on a secret.
fn poly1305(key: &[u8; 32], message: &[u8]) -> [u8; 16] {
    const MASK: u32 = 0x03ff_ffff;
    let le = |bytes: &[u8]| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let r0 = le(&key[0..]) & 0x03ff_ffff;
    let r1 = (le(&key[3..]) >> 2) & 0x03ff_ff03;
    let r2 = (le(&key[6..]) >> 4) & 0x03ff_c0ff;
    let r3 = (le(&key[9..]) >> 6) & 0x03f0_3fff;
    let r4 = (le(&key[12..]) >> 8) & 0x000f_ffff;
    let (s1, s2, s3, s4) = (r1 * 5, r2 * 5, r3 * 5, r4 * 5);
    let (mut h0, mut h1, mut h2, mut h3, mut h4) = (0u32, 0u32, 0u32, 0u32, 0u32);
    let wide = |a: u32, b: u32| u64::from(a) * u64::from(b);
    for chunk in message.chunks(16) {
        // A block is its bytes and a 1 after them: past the 16th byte for a whole block (2^128), else the byte
        // after the last one.
        let mut block = [0u8; 17];
        block[..chunk.len()].copy_from_slice(chunk);
        block[chunk.len()] = 1;
        h0 += le(&block[0..]) & MASK;
        h1 += (le(&block[3..]) >> 2) & MASK;
        h2 += (le(&block[6..]) >> 4) & MASK;
        h3 += (le(&block[9..]) >> 6) & MASK;
        h4 += (le(&block[12..]) >> 8) | (u32::from(block[16]) << 24);
        let d0 = wide(h0, r0) + wide(h1, s4) + wide(h2, s3) + wide(h3, s2) + wide(h4, s1);
        let d1 = wide(h0, r1) + wide(h1, r0) + wide(h2, s4) + wide(h3, s3) + wide(h4, s2);
        let d2 = wide(h0, r2) + wide(h1, r1) + wide(h2, r0) + wide(h3, s4) + wide(h4, s3);
        let d3 = wide(h0, r3) + wide(h1, r2) + wide(h2, r1) + wide(h3, r0) + wide(h4, s4);
        let d4 = wide(h0, r4) + wide(h1, r3) + wide(h2, r2) + wide(h3, r1) + wide(h4, r0);
        let mut carry = (d0 >> 26) as u32;
        h0 = d0 as u32 & MASK;
        let d1 = d1 + u64::from(carry);
        carry = (d1 >> 26) as u32;
        h1 = d1 as u32 & MASK;
        let d2 = d2 + u64::from(carry);
        carry = (d2 >> 26) as u32;
        h2 = d2 as u32 & MASK;
        let d3 = d3 + u64::from(carry);
        carry = (d3 >> 26) as u32;
        h3 = d3 as u32 & MASK;
        let d4 = d4 + u64::from(carry);
        carry = (d4 >> 26) as u32;
        h4 = d4 as u32 & MASK;
        h0 += carry * 5;
        carry = h0 >> 26;
        h0 &= MASK;
        h1 += carry;
    }
    let mut carry = h1 >> 26;
    h1 &= MASK;
    h2 += carry;
    carry = h2 >> 26;
    h2 &= MASK;
    h3 += carry;
    carry = h3 >> 26;
    h3 &= MASK;
    h4 += carry;
    carry = h4 >> 26;
    h4 &= MASK;
    h0 += carry * 5;
    carry = h0 >> 26;
    h0 &= MASK;
    h1 += carry;
    // h - p, and h itself where that is negative: a mask, not a branch.
    let mut g0 = h0 + 5;
    carry = g0 >> 26;
    g0 &= MASK;
    let mut g1 = h1 + carry;
    carry = g1 >> 26;
    g1 &= MASK;
    let mut g2 = h2 + carry;
    carry = g2 >> 26;
    g2 &= MASK;
    let mut g3 = h3 + carry;
    carry = g3 >> 26;
    g3 &= MASK;
    let mut g4 = (h4 + carry).wrapping_sub(1 << 26);
    let take = (g4 >> 31).wrapping_sub(1);
    let keep = !take;
    g0 &= take;
    g1 &= take;
    g2 &= take;
    g3 &= take;
    g4 &= take;
    h0 = (h0 & keep) | g0;
    h1 = (h1 & keep) | g1;
    h2 = (h2 & keep) | g2;
    h3 = (h3 & keep) | g3;
    h4 = (h4 & keep) | g4;
    // h mod 2^128, plus the key's second half.
    let h = [
        h0 | (h1 << 26),
        (h1 >> 6) | (h2 << 20),
        (h2 >> 12) | (h3 << 14),
        (h3 >> 18) | (h4 << 8),
    ];
    let mut out = [0u8; 16];
    let mut sum = 0u64;
    for (index, (chunk, word)) in out.as_chunks_mut::<4>().0.iter_mut().zip(h).enumerate() {
        sum = u64::from(word) + u64::from(le(&key[16 + 4 * index..])) + (sum >> 32);
        *chunk = (sum as u32).to_le_bytes();
    }
    out
}

// ---- BLAKE2b ---------------------------------------------------------------------------------------------------

const BLAKE2B_IV: [u64; 8] = [
    0x6a09_e667_f3bc_c908,
    0xbb67_ae85_84ca_a73b,
    0x3c6e_f372_fe94_f82b,
    0xa54f_f53a_5f1d_36f1,
    0x510e_527f_ade6_82d1,
    0x9b05_688c_2b3e_6c1f,
    0x1f83_d9ab_fb41_bd6b,
    0x5be0_cd19_137e_2179,
];

const BLAKE2B_SIGMA: [[usize; 16]; 12] = [
    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
    [14, 10, 4, 8, 9, 15, 13, 6, 1, 12, 0, 2, 11, 7, 5, 3],
    [11, 8, 12, 0, 5, 2, 15, 13, 10, 14, 3, 6, 7, 1, 9, 4],
    [7, 9, 3, 1, 13, 12, 11, 14, 2, 6, 5, 10, 4, 0, 15, 8],
    [9, 0, 5, 7, 2, 4, 10, 15, 14, 1, 11, 12, 6, 8, 3, 13],
    [2, 12, 6, 10, 0, 11, 8, 3, 4, 13, 7, 5, 15, 14, 1, 9],
    [12, 5, 1, 15, 14, 13, 4, 10, 0, 7, 6, 3, 9, 2, 8, 11],
    [13, 11, 7, 14, 12, 1, 3, 9, 5, 0, 15, 4, 8, 6, 2, 10],
    [6, 15, 14, 9, 11, 3, 0, 8, 12, 2, 13, 7, 1, 4, 10, 5],
    [10, 2, 8, 4, 7, 6, 1, 5, 15, 11, 9, 14, 3, 12, 13, 0],
    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
    [14, 10, 4, 8, 9, 15, 13, 6, 1, 12, 0, 2, 11, 7, 5, 3],
];

/// BLAKE2b's compression of one 128-byte block, "count" bytes into the message (RFC 7693, 3.2).
fn blake2b_compress(h: &mut [u64; 8], block: &[u8; 128], count: u128, last: bool) {
    fn mix(v: &mut [u64; 16], [a, b, c, d]: [usize; 4], x: u64, y: u64) {
        v[a] = v[a].wrapping_add(v[b]).wrapping_add(x);
        v[d] = (v[d] ^ v[a]).rotate_right(32);
        v[c] = v[c].wrapping_add(v[d]);
        v[b] = (v[b] ^ v[c]).rotate_right(24);
        v[a] = v[a].wrapping_add(v[b]).wrapping_add(y);
        v[d] = (v[d] ^ v[a]).rotate_right(16);
        v[c] = v[c].wrapping_add(v[d]);
        v[b] = (v[b] ^ v[c]).rotate_right(63);
    }
    let mut m = [0u64; 16];
    for (word, chunk) in m.iter_mut().zip(block.as_chunks::<8>().0) {
        *word = u64::from_le_bytes(*chunk);
    }
    let mut v = [0u64; 16];
    v[..8].copy_from_slice(h);
    v[8..].copy_from_slice(&BLAKE2B_IV);
    v[12] ^= count as u64;
    v[13] ^= (count >> 64) as u64;
    if last {
        v[14] = !v[14];
    }
    for s in &BLAKE2B_SIGMA {
        mix(&mut v, [0, 4, 8, 12], m[s[0]], m[s[1]]);
        mix(&mut v, [1, 5, 9, 13], m[s[2]], m[s[3]]);
        mix(&mut v, [2, 6, 10, 14], m[s[4]], m[s[5]]);
        mix(&mut v, [3, 7, 11, 15], m[s[6]], m[s[7]]);
        mix(&mut v, [0, 5, 10, 15], m[s[8]], m[s[9]]);
        mix(&mut v, [1, 6, 11, 12], m[s[10]], m[s[11]]);
        mix(&mut v, [2, 7, 8, 13], m[s[12]], m[s[13]]);
        mix(&mut v, [3, 4, 9, 14], m[s[14]], m[s[15]]);
    }
    for (index, word) in h.iter_mut().enumerate() {
        *word ^= v[index] ^ v[index + 8];
    }
}

/// BLAKE2b without a key, of 1 to 64 bytes of output.
fn blake2b(length: usize, data: &[u8]) -> Vec<u8> {
    let mut h = BLAKE2B_IV;
    h[0] ^= 0x0101_0000 ^ length as u64;
    let blocks = data.len().div_ceil(128).max(1);
    for index in 0..blocks {
        let chunk = &data[(index * 128).min(data.len())..((index + 1) * 128).min(data.len())];
        let mut block = [0u8; 128];
        block[..chunk.len()].copy_from_slice(chunk);
        let count = (index * 128 + chunk.len()) as u128;
        blake2b_compress(&mut h, &block, count, index + 1 == blocks);
    }
    h.iter()
        .flat_map(|word| word.to_le_bytes())
        .take(length)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    fn unhex<const N: usize>(text: &str) -> [u8; N] {
        let mut out = [0u8; N];
        for (byte, index) in out.iter_mut().zip((0..text.len()).step_by(2)) {
            *byte = u8::from_str_radix(&text[index..index + 2], 16).unwrap();
        }
        out
    }

    fn unhex_vec(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|index| u8::from_str_radix(&text[index..index + 2], 16).unwrap())
            .collect()
    }

    // The vectors below are libsodium 1.0.22's output (crypto_core_hsalsa20, crypto_onetimeauth,
    // crypto_secretbox_easy, crypto_generichash, crypto_scalarmult, crypto_box_easy), and RFC 7693's and RFC 8439's.

    #[test]
    fn hsalsa20_makes_nacl_s_first_key_of_alice_and_bob() {
        // The X25519 shared secret of RFC 7748's Alice and Bob, NaCl's tests/core1.c.
        let shared = unhex("4a5d9d5ba4ce2de1728e3bf480350f25e07e21c947d19e3376f09b3c1e161742");
        assert_eq!(
            hex(&*hsalsa20(&shared, &[0u8; 16])),
            "1b27556473e985d462cd51197a9a46c76009549eac6474f206c4ee0844f68389"
        );
    }

    #[test]
    fn poly1305_matches_rfc_8439() {
        let key = unhex("85d6be7857556d337f4452fe42d506a80103808afb0db2fd4abff6af4149f51b");
        assert_eq!(
            hex(&poly1305(&key, b"Cryptographic Forum Research Group")),
            "a8061dc1305136c6c22b8baf0c0127a9"
        );
        // A key whose r is zero tags anything with s.
        let mut zero_r = [0u8; 32];
        zero_r[16..].copy_from_slice(&[0xab; 16]);
        assert_eq!(hex(&poly1305(&zero_r, &[0xff; 100])), "ab".repeat(16));
    }

    #[test]
    fn secretbox_matches_libsodium_across_blocks() {
        let key: [u8; 32] = std::array::from_fn(|index| index as u8);
        let nonce: [u8; 24] = std::array::from_fn(|index| 100 + index as u8);
        let message: Vec<u8> = (0..131u32)
            .map(|index| ((index * 7 + 3) % 256) as u8)
            .collect();
        assert_eq!(
            hex(&secretbox(&key, &nonce, &message)),
            "6cf8d5b419e21f98e549c71d7f977a1801b388d12590e3dd8bbf6ac460dac6744dd0b92f6b30d6bf0dbefb54cd451c544b8505e0b03196f0ee343e52372d982992cacf707df044db8873caa47c1c2bd880419db517daa57e428d16e257ddc8bf67adcc4fe8a92666f9e9f0a7ff68705a596358c3501ff713d899967b4ba290346b35b762f81d7d4d0bde57c3837fa3403d8a9c"
        );
        assert_eq!(
            hex(&secretbox(&key, &nonce, b"")),
            "f49572d6194281e3c87fbb4e2106932c"
        );
    }

    #[test]
    fn blake2b_matches_rfc_7693_and_libsodium() {
        assert_eq!(
            hex(&blake2b(64, b"abc")),
            "ba80a53f981c4d0d6a2797b69f12f6e94c212f14685ac4b74b12bb6fdbffa2d17d87c5392aab792dc252d5de4533cc9518d38aa8dbf1925ab92386edd4009923"
        );
        let long: Vec<u8> = (0..300u32).map(|index| (index % 251) as u8).collect();
        let sixty_four: Vec<u8> = (0..64u8).collect();
        for (data, expected) in [
            (&b""[..], "ab3b5331a7135ed50d0f182d026e60abdb3646fd51bcf8a3"),
            (b"abc", "56a17e38cc371a46b12c32f18e0c61de2a84e9c2555b114e"),
            (
                &sixty_four,
                "aa054507b4916837a6d2b35b1ce7c525facdb7868ed55a8a",
            ),
            (&long, "fdddba3306d69e1243d7b6aac355ba0d0eeea4f7459bca6c"),
        ] {
            assert_eq!(hex(&blake2b(24, data)), expected, "{} bytes", data.len());
        }
    }

    #[test]
    fn a_box_is_what_libsodium_makes_for_the_same_key_pair() {
        // RFC 7748's Alice receives, from the pair of its Bob: crypto_box_seal with Bob's key pair as the fresh one,
        // which crypto_box_seal_open opens with Alice's.
        let recipient = unhex("8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a");
        let sender = unhex("de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f");
        let shared =
            unhex::<32>("4a5d9d5ba4ce2de1728e3bf480350f25e07e21c947d19e3376f09b3c1e161742");
        let message = unhex_vec(
            "6768705f7365637265742076616c756520666f7220616e20416374696f6e732073656372657420e29c93",
        );
        let made = boxed(&shared, &sender, &recipient, &message);
        assert_eq!(
            hex(&made),
            "de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f9c03a206795e1b3f312bc7f262076d48ecc7f68ab3e428ca1b96705e689a49f465866ec26cf540a740f5eb225266ab82b4d0b28fde36427c83be"
        );
        assert_eq!(made.len(), OVERHEAD + message.len());
    }

    /// Opens a box with the recipient's key pair: what libsodium's crypto_box_seal_open does.
    fn open(recipient: EphemeralPrivateKey, public: &[u8; 32], made: &[u8]) -> Option<Vec<u8>> {
        let sender: [u8; 32] = made.get(..32)?.try_into().ok()?;
        agreement::agree_ephemeral(
            recipient,
            &UnparsedPublicKey::new(&X25519, sender),
            |shared| {
                let mut point = [0u8; 32];
                point.copy_from_slice(shared);
                let key = hsalsa20(&point, &[0u8; 16]);
                let mut keys = [0u8; 64];
                keys[..32].copy_from_slice(&sender);
                keys[32..].copy_from_slice(public);
                let nonce: [u8; 24] = blake2b(24, &keys).try_into().ok()?;
                // Encrypting is its own inverse in a stream cipher: the box of the ciphertext holds the plaintext.
                let ciphertext = made.get(48..)?;
                let reopened = secretbox(&key, &nonce, ciphertext);
                // The tag is of the ciphertext, which is what a box of the plaintext tags: check it against the box's.
                let expected = secretbox(&key, &nonce, &reopened[16..]);
                (expected[..16] == made[32..48]).then(|| reopened[16..].to_vec())
            },
        )
        .ok()?
    }

    #[test]
    fn a_box_opens_with_the_recipient_s_key_and_with_nothing_else() {
        let rng = SystemRandom::new();
        let recipient = EphemeralPrivateKey::generate(&X25519, &rng).unwrap();
        let public: [u8; 32] = recipient
            .compute_public_key()
            .unwrap()
            .as_ref()
            .try_into()
            .unwrap();
        let message = b"ghp_0123456789abcdefghijklmnopqrstuvwxyz";
        let made = seal(&public, message).unwrap();
        assert_eq!(made.len(), OVERHEAD + message.len());
        assert!(made.windows(message.len()).all(|window| window != message));
        // A fresh key pair each time: the same message seals to another box.
        let again = seal(&public, message).unwrap();
        assert_ne!(made[..32], again[..32]);
        assert_ne!(made[32..], again[32..]);
        assert_eq!(
            open(recipient, &public, &made).as_deref(),
            Some(&message[..])
        );
        // Another key pair doesn't open it, and neither does a box with a byte changed.
        let stranger = EphemeralPrivateKey::generate(&X25519, &rng).unwrap();
        assert_eq!(open(stranger, &public, &made), None);
        let recipient = EphemeralPrivateKey::generate(&X25519, &rng).unwrap();
        let public: [u8; 32] = recipient
            .compute_public_key()
            .unwrap()
            .as_ref()
            .try_into()
            .unwrap();
        let mut made = seal(&public, message).unwrap();
        made[40] ^= 1;
        assert_eq!(open(recipient, &public, &made), None);
    }

    #[test]
    fn a_key_of_small_order_seals_nothing() {
        // Points of small order on Curve25519 and their non-canonical forms: every shared secret with them is zero,
        // so their box would open for anyone.
        let mut points = vec![[0u8; 32], {
            let mut one = [0u8; 32];
            one[0] = 1;
            one
        }];
        points.push(unhex(
            "e0eb7a7c3b41b8ae1656e3faf19fc46ada098deb9c32b1fd866205165f49b800",
        ));
        points.push(unhex(
            "5f9c95bca3508c24b1d0b1559c83ef5b04445cc4581c8e86d8224eddd09f1157",
        ));
        points.push(unhex(
            "ecffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
        ));
        points.push(unhex(
            "edffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
        ));
        points.push(unhex(
            "eeffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
        ));
        for point in points {
            assert_eq!(
                seal(&point, b"x"),
                Err(SealError::WeakKey),
                "{}",
                hex(&point)
            );
        }
    }
}
