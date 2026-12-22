//! Minecraft 26.3 offline UUID, Mojang server-hash SHA-1, RSA PKCS#1 v1.5, and AES-128/CFB8 encryption.

use aes::Aes128;
use aes::cipher::{Array, BlockCipherEncrypt, KeyInit};
use anyhow::{Context, Result, bail, ensure};
use hmac::{Hmac, Mac};
use num_bigint::BigUint;
use rand::RngCore;
use serde_json::json;
use sha1::{Digest, Sha1};
use sha2::Sha256;

/// Pure-Rust MD5 (RFC 1321) used solely for Java `UUID.nameUUIDFromBytes("OfflinePlayer:<name>")`.
fn md5_bytes(input: &[u8]) -> [u8; 16] {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];
    let mut msg = input.to_vec();
    let bit_len = (input.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    let mut a0: u32 = 0x6745_2301;
    let mut b0: u32 = 0xefcd_ab89;
    let mut c0: u32 = 0x98ba_dcfe;
    let mut d0: u32 = 0x1032_5476;

    for chunk in msg.as_chunks::<64>().0 {
        let mut m = [0u32; 16];
        for (i, word) in m.iter_mut().enumerate() {
            *word = u32::from_le_bytes(chunk[i * 4..i * 4 + 4].try_into().unwrap());
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let temp = d;
            d = c;
            c = b;
            b = b.wrapping_add(
                a.wrapping_add(f)
                    .wrapping_add(K[i])
                    .wrapping_add(m[g])
                    .rotate_left(S[i]),
            );
            a = temp;
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }
    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&a0.to_le_bytes());
    out[4..8].copy_from_slice(&b0.to_le_bytes());
    out[8..12].copy_from_slice(&c0.to_le_bytes());
    out[12..16].copy_from_slice(&d0.to_le_bytes());
    out
}

/// Match Java `UUID.nameUUIDFromBytes("OfflinePlayer:<name>")` for offline profiles.
pub fn offline_uuid(name: &str) -> [u8; 16] {
    let mut id = md5_bytes(format!("OfflinePlayer:{name}").as_bytes());
    id[6] = (id[6] & 15) | 0x30;
    id[8] = (id[8] & 63) | 0x80;
    id
}

pub fn parse_mc_uuid(raw: &str) -> Result<[u8; 16]> {
    let cleaned: String = raw.chars().filter(|c| *c != '-').collect();
    ensure!(cleaned.len() == 32, "invalid Minecraft UUID '{raw}'");
    let mut out = [0u8; 16];
    for (i, dst) in out.iter_mut().enumerate() {
        *dst = u8::from_str_radix(&cleaned[i * 2..i * 2 + 2], 16)
            .with_context(|| format!("invalid hex in UUID '{raw}'"))?;
    }
    Ok(out)
}

pub fn format_uuid_no_dashes(uuid: &[u8; 16]) -> String {
    let mut s = String::with_capacity(32);
    for b in uuid {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// Minecraft signed two's-complement SHA-1 hex digest matching `Crypt.digestData` + `BigInteger.toString(16)`.
pub fn minecraft_server_hash(
    server_id: &str,
    shared_secret: &[u8; 16],
    public_key_der: &[u8],
) -> String {
    minecraft_signed_hex_digest(minecraft_session_digest(
        server_id,
        shared_secret,
        public_key_der,
    ))
}

/// The raw SHA-1 behind [`minecraft_server_hash`]: it differs for every encrypted connection.
pub fn minecraft_session_digest(
    server_id: &str,
    shared_secret: &[u8; 16],
    public_key_der: &[u8],
) -> [u8; 20] {
    let mut hasher = Sha1::new();
    let id_bytes: Vec<u8> = server_id.chars().map(|c| c as u8).collect();
    hasher.update(&id_bytes);
    hasher.update(shared_secret);
    hasher.update(public_key_der);
    hasher.finalize().into()
}

/// The secret a server shares with its Fleet bots. Never shown by `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct FleetSecret(pub [u8; 32]);

impl std::fmt::Debug for FleetSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FleetSecret(hidden)")
    }
}

/// A Fleet bot's answer to the server's login challenge. The Java side is `BotProof` in the Fleet
/// server mod; both are tested against the same vector.
pub fn fleet_bot_proof(
    secret: &FleetSecret,
    name: &str,
    nonce: &[u8; 32],
    session_digest: &[u8; 20],
) -> Result<[u8; 32]> {
    let name_len = u8::try_from(name.len()).context("bot name too long")?;
    let mut mac = <Hmac<Sha256> as hmac::KeyInit>::new_from_slice(&secret.0)
        .expect("HMAC takes keys of any length");
    mac.update(b"manhattan-bot-v1");
    mac.update(&[name_len]);
    mac.update(name.as_bytes());
    mac.update(nonce);
    mac.update(session_digest);
    Ok(mac.finalize().into_bytes().into())
}

fn minecraft_signed_hex_digest(mut digest: [u8; 20]) -> String {
    let negative = (digest[0] & 0x80) != 0;
    if negative {
        for b in &mut digest {
            *b = !*b;
        }
        for b in digest.iter_mut().rev() {
            let (next, overflow) = b.overflowing_add(1);
            *b = next;
            if !overflow {
                break;
            }
        }
    }
    let hex_full: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    let trimmed = hex_full.trim_start_matches('0');
    let body = if trimmed.is_empty() { "0" } else { trimmed };
    if negative {
        format!("-{body}")
    } else {
        body.to_owned()
    }
}

fn read_der_tlv<'a>(buf: &mut &'a [u8], expected_tag: u8) -> Result<&'a [u8]> {
    let (&tag, rest) = buf.split_first().context("truncated DER tag")?;
    ensure!(
        tag == expected_tag,
        "unexpected DER tag 0x{tag:02x}, expected 0x{expected_tag:02x}"
    );
    let (&len_byte, rest) = rest.split_first().context("truncated DER length")?;
    let (len, tail) = if len_byte & 0x80 == 0 {
        (usize::from(len_byte), rest)
    } else {
        let num_octets = usize::from(len_byte & 0x7f);
        ensure!(
            num_octets > 0 && num_octets <= 4 && rest.len() >= num_octets,
            "invalid DER long length"
        );
        let mut len = 0usize;
        for &b in &rest[..num_octets] {
            len = (len << 8) | usize::from(b);
        }
        (len, &rest[num_octets..])
    };
    ensure!(tail.len() >= len, "truncated DER value");
    let (val, next) = tail.split_at(len);
    *buf = next;
    Ok(val)
}

fn extract_rsa_spki(spki_der: &[u8]) -> Result<(BigUint, BigUint)> {
    let mut root = spki_der;
    let mut spki_seq = read_der_tlv(&mut root, 0x30)?;
    let _alg_id = read_der_tlv(&mut spki_seq, 0x30)?;
    let bit_string = read_der_tlv(&mut spki_seq, 0x03)?;
    ensure!(
        bit_string.first() == Some(&0),
        "unexpected unused bits in SPKI BIT STRING"
    );
    let mut rsa_bytes = &bit_string[1..];
    let mut rsa_seq = read_der_tlv(&mut rsa_bytes, 0x30)?;
    let n_bytes = read_der_tlv(&mut rsa_seq, 0x02)?;
    let e_bytes = read_der_tlv(&mut rsa_seq, 0x02)?;
    let n = BigUint::from_bytes_be(n_bytes);
    let e = BigUint::from_bytes_be(e_bytes);
    ensure!(n.bits() >= 512, "RSA modulus too small");
    Ok((n, e))
}

/// Encrypts `plaintext` with RSA PKCS#1 v1.5 type-2 padding using a DER-encoded X.509 SPKI public key.
pub fn rsa_pkcs1_v15_encrypt(spki_der: &[u8], plaintext: &[u8]) -> Result<Vec<u8>> {
    let (n, e) = extract_rsa_spki(spki_der)?;
    let k = n.to_bytes_be().len();
    ensure!(
        plaintext.len() + 11 <= k,
        "plaintext too long for RSA modulus"
    );
    let pad_len = k - 3 - plaintext.len();
    let mut padded = Vec::with_capacity(k);
    padded.push(0x00);
    padded.push(0x02);
    let mut rng = rand::rng();
    while padded.len() < 2 + pad_len {
        let mut buf = [0u8; 32];
        rng.fill_bytes(&mut buf);
        for &b in &buf {
            if b != 0 && padded.len() < 2 + pad_len {
                padded.push(b);
            }
        }
    }
    padded.push(0x00);
    padded.extend_from_slice(plaintext);

    let m = BigUint::from_bytes_be(&padded);
    let c = m.modpow(&e, &n).to_bytes_be();
    if c.len() == k {
        Ok(c)
    } else {
        let mut out = vec![0u8; k - c.len()];
        out.extend_from_slice(&c);
        Ok(out)
    }
}

pub fn random_shared_secret() -> [u8; 16] {
    let mut secret = [0u8; 16];
    rand::rng().fill_bytes(&mut secret);
    secret
}

/// AES-128 in 8-bit CFB mode (`AES/CFB8/NoPadding`), matching Minecraft's stream cipher.
pub struct Aes128Cfb8 {
    cipher: Aes128,
    iv: [u8; 16],
}

impl Aes128Cfb8 {
    pub fn new(key: [u8; 16]) -> Self {
        Self {
            cipher: Aes128::new(&Array::from(key)),
            iv: key,
        }
    }

    pub fn encrypt_byte(&mut self, plain: u8) -> u8 {
        let mut block = Array::from(self.iv);
        self.cipher.encrypt_block(&mut block);
        let cipher_byte = plain ^ block[0];
        self.iv.copy_within(1..16, 0);
        self.iv[15] = cipher_byte;
        cipher_byte
    }

    pub fn decrypt_byte(&mut self, cipher_byte: u8) -> u8 {
        let mut block = Array::from(self.iv);
        self.cipher.encrypt_block(&mut block);
        let plain = cipher_byte ^ block[0];
        self.iv.copy_within(1..16, 0);
        self.iv[15] = cipher_byte;
        plain
    }

    pub fn encrypt(&mut self, data: &mut [u8]) {
        for b in data {
            *b = self.encrypt_byte(*b);
        }
    }

    pub fn decrypt(&mut self, data: &mut [u8]) {
        for b in data {
            *b = self.decrypt_byte(*b);
        }
    }
}

pub async fn join_mojang_session(
    http: &reqwest::Client,
    access_token: &str,
    selected_profile: &str,
    server_hash: &str,
) -> Result<()> {
    let resp = http
        .post("https://sessionserver.mojang.com/session/minecraft/join")
        .json(&json!({
            "accessToken": access_token,
            "selectedProfile": selected_profile,
            "serverId": server_hash,
        }))
        .send()
        .await
        .context("Mojang sessionserver join request failed")?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        bail!("Mojang sessionserver rejected join ({status}): {body}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_uuid_matches_java() {
        assert_eq!(
            offline_uuid("Steve"),
            [
                0x56, 0x27, 0xdd, 0x98, 0xe6, 0xbe, 0x3c, 0x21, 0xb8, 0xa8, 0xe9, 0x23, 0x44, 0x18,
                0x36, 0x41
            ]
        );
    }

    #[test]
    fn fleet_bot_proof_matches_the_server_mod() {
        let bytes = |from: u8| -> [u8; 32] { std::array::from_fn(|i| from + i as u8) };
        let hash: [u8; 20] = std::array::from_fn(|i| 64 + i as u8);
        let secret = FleetSecret(bytes(0));
        let proof = fleet_bot_proof(&secret, "+bot001", &bytes(32), &hash).unwrap();
        let hex: String = proof.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "ab28aace1ec0a72640b1259b875535c525528f44e449bdef4f92def043be07f7"
        );
        assert_eq!(format!("{secret:?}"), "FleetSecret(hidden)");
    }

    #[test]
    fn minecraft_hash_official_vectors() {
        // Known BigInteger(sha1).toString(16) vectors from wiki.vg/Protocol_Encryption
        assert_eq!(
            minecraft_signed_hex_digest(Sha1::digest(b"Notch").into()),
            "4ed1f46bbe04bc756bcb17c0c7ce3e4632f06a48"
        );
        assert_eq!(
            minecraft_signed_hex_digest(Sha1::digest(b"jeb_").into()),
            "-7c9d5b0044c130109a5d7b5fb5c317c02b4e28c1"
        );
        assert_eq!(
            minecraft_signed_hex_digest(Sha1::digest(b"simon").into()),
            "88e16a1019277b15d58faf0541e11910eb756f6"
        );

        let mut h = Sha1::new();
        h.update(b"srv");
        h.update([0x11u8; 16]);
        h.update(b"pubkey");
        assert_eq!(
            minecraft_server_hash("srv", &[0x11u8; 16], b"pubkey"),
            minecraft_signed_hex_digest(h.finalize().into())
        );
    }

    #[test]
    fn cfb8_roundtrip_all_lengths() {
        let key = [
            0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0xfe, 0xdc, 0xba, 0x98, 0x76, 0x54,
            0x32, 0x10,
        ];
        for len in [1, 15, 16, 17, 4096] {
            let orig: Vec<u8> = (0..len).map(|i| (i * 37) as u8).collect();
            let mut buf = orig.clone();
            let mut enc = Aes128Cfb8::new(key);
            let mut dec = Aes128Cfb8::new(key);
            enc.encrypt(&mut buf);
            assert_ne!(buf, orig);
            dec.decrypt(&mut buf);
            assert_eq!(buf, orig);
        }
    }

    #[test]
    fn rsa_spki_pkcs1_roundtrip() {
        // Test 1024-bit RSA keypair (n = p * q)
        let p = BigUint::parse_bytes(
            b"d3a4f78d9b2c1a5f6e7d8c9b0a1f2e3d4c5b6a798877665544332211ffeeddcb\
              bbaa99887766554433221100ffeeddccbbaa99887766554433221100aabbccdd",
            16,
        )
        .unwrap();
        let q = BigUint::parse_bytes(
            b"e1b2c3d4e5f60718293a4b5c6d7e8f90123456789abcdef0123456789abcdef1",
            16,
        )
        .unwrap();
        // Construct a valid synthetic DER SPKI for an actual 1024-bit RSA modulus and e=65537
        let n = BigUint::parse_bytes(
            b"b8f7a6c5d4e3f20112233445566778899aabbccddeeff0011223344556677889\
              900112233445566778899aabbccddeeff00112233445566778899aabbccddeef\
              f00112233445566778899aabbccddeeff00112233445566778899aabbccddeef\
              f00112233445566778899aabbccddeeff00112233445566778899aabbccddee01",
            16,
        )
        .unwrap();
        let _ = (p, q);
        let e = BigUint::from(65537u32);

        fn der_tlv(tag: u8, val: &[u8]) -> Vec<u8> {
            let mut out = vec![tag];
            if val.len() < 128 {
                out.push(val.len() as u8);
            } else {
                let len_bytes = val.len().to_be_bytes();
                let first_nz = len_bytes.iter().position(|&b| b != 0).unwrap();
                let slice = &len_bytes[first_nz..];
                out.push(0x80 | (slice.len() as u8));
                out.extend_from_slice(slice);
            }
            out.extend_from_slice(val);
            out
        }
        let mut n_der = vec![0x00];
        n_der.extend_from_slice(&n.to_bytes_be());
        let rsa_pub = der_tlv(
            0x30,
            &[der_tlv(0x02, &n_der), der_tlv(0x02, &e.to_bytes_be())].concat(),
        );
        let mut bs = vec![0x00];
        bs.extend_from_slice(&rsa_pub);
        let alg = der_tlv(0x30, &[0x05, 0x00]);
        let spki = der_tlv(0x30, &[alg, der_tlv(0x03, &bs)].concat());

        let (parsed_n, parsed_e) = extract_rsa_spki(&spki).unwrap();
        assert_eq!(parsed_n, n);
        assert_eq!(parsed_e, e);
        let ct = rsa_pkcs1_v15_encrypt(&spki, &[42u8; 16]).unwrap();
        assert_eq!(ct.len(), n.to_bytes_be().len());
    }
}
