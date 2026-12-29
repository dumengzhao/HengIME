//! 跨设备剪贴板端到端加密（E2EE v1，纯 Rust、零额外 crate 依赖）。
//!
//! 线协议（与 `server/src/admin.html` 的 WebCrypto / 纯 JS 实现逐字节一致）：
//! - Salt: `UTF-8("heng-clipboard-e2ee-v1:" + username)`
//! - KDF:  `PBKDF2-HMAC-SHA256(passphrase, salt, 100_000, 32)` → 32 字节密钥
//! - 密文: `"e2ee:v1:" + base64_std(nonce[12] || ciphertext || tag[16])`
//!         采用标准 NIST FIPS 197 AES-256 + NIST SP 800-38D GCM（空 AAD）
//! - 摘要: `hex(HMAC-SHA256(key, plaintext_utf8))`（64 位小写十六进制，
//!         带密钥防离线字典撞库，兼作服务端去重与客户端防回环指纹）

use sha2::{Digest, Sha256};

pub const E2EE_PREFIX: &str = "e2ee:v1:";
pub const PBKDF2_ITERATIONS: u32 = 100_000;

// ---- HMAC-SHA256 & PBKDF2-HMAC-SHA256 ----

/// 预计算 HMAC-SHA256 的内外垫 midstate（PBKDF2 10 万次迭代提速约 2 倍）。
struct HmacMidstate {
    inner: Sha256,
    outer: Sha256,
}

impl HmacMidstate {
    fn new(key: &[u8]) -> Self {
        let mut block = [0u8; 64];
        if key.len() > 64 {
            let h = Sha256::digest(key);
            block[..32].copy_from_slice(&h);
        } else {
            block[..key.len()].copy_from_slice(key);
        }
        let mut ipad = [0u8; 64];
        let mut opad = [0u8; 64];
        for i in 0..64 {
            ipad[i] = block[i] ^ 0x36;
            opad[i] = block[i] ^ 0x5c;
        }
        let mut inner = Sha256::new();
        inner.update(ipad);
        let mut outer = Sha256::new();
        outer.update(opad);
        Self { inner, outer }
    }

    #[inline]
    fn mac(&self, data: &[u8]) -> [u8; 32] {
        let mut h_in = self.inner.clone();
        h_in.update(data);
        let inner_digest = h_in.finalize();

        let mut h_out = self.outer.clone();
        h_out.update(inner_digest);
        let out = h_out.finalize();
        let mut res = [0u8; 32];
        res.copy_from_slice(&out);
        res
    }
}

pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    HmacMidstate::new(key).mac(data)
}

pub fn pbkdf2_hmac_sha256(passphrase: &[u8], salt: &[u8], iterations: u32) -> [u8; 32] {
    let mid = HmacMidstate::new(passphrase);
    let mut s1 = Vec::with_capacity(salt.len() + 4);
    s1.extend_from_slice(salt);
    s1.extend_from_slice(&1u32.to_be_bytes());

    let mut u = mid.mac(&s1);
    let mut dk = u;
    for _ in 1..iterations {
        u = mid.mac(&u);
        for i in 0..32 {
            dk[i] ^= u[i];
        }
    }
    dk
}

/// 从用户本地口令与账号名派生 256-bit 剪贴板加密密钥。
pub fn derive_key(passphrase: &str, username: &str) -> [u8; 32] {
    let salt = format!("heng-clipboard-e2ee-v1:{username}");
    pbkdf2_hmac_sha256(passphrase.as_bytes(), salt.as_bytes(), PBKDF2_ITERATIONS)
}

/// 计算带密钥的去重/防回环指纹（64 位小写 hex）。
pub fn content_hash(key: &[u8; 32], plaintext: &str) -> String {
    let mac = hmac_sha256(key, plaintext.as_bytes());
    let mut hex = String::with_capacity(64);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for b in mac {
        hex.push(HEX[(b >> 4) as usize] as char);
        hex.push(HEX[(b & 0x0f) as usize] as char);
    }
    hex
}

// ---- AES-256 (FIPS 197) ----

#[rustfmt::skip]
const SBOX: [u8; 256] = [
    0x63,0x7c,0x77,0x7b,0xf2,0x6b,0x6f,0xc5,0x30,0x01,0x67,0x2b,0xfe,0xd7,0xab,0x76,
    0xca,0x82,0xc9,0x7d,0xfa,0x59,0x47,0xf0,0xad,0xd4,0xa2,0xaf,0x9c,0xa4,0x72,0xc0,
    0xb7,0xfd,0x93,0x26,0x36,0x3f,0xf7,0xcc,0x34,0xa5,0xe5,0xf1,0x71,0xd8,0x31,0x15,
    0x04,0xc7,0x23,0xc3,0x18,0x96,0x05,0x9a,0x07,0x12,0x80,0xe2,0xeb,0x27,0xb2,0x75,
    0x09,0x83,0x2c,0x1a,0x1b,0x6e,0x5a,0xa0,0x52,0x3b,0xd6,0xb3,0x29,0xe3,0x2f,0x84,
    0x53,0xd1,0x00,0xed,0x20,0xfc,0xb1,0x5b,0x6a,0xcb,0xbe,0x39,0x4a,0x4c,0x58,0xcf,
    0xd0,0xef,0xaa,0xfb,0x43,0x4d,0x33,0x85,0x45,0xf9,0x02,0x7f,0x50,0x3c,0x9f,0xa8,
    0x51,0xa3,0x40,0x8f,0x92,0x9d,0x38,0xf5,0xbc,0xb6,0xda,0x21,0x10,0xff,0xf3,0xd2,
    0xcd,0x0c,0x13,0xec,0x5f,0x97,0x44,0x17,0xc4,0xa7,0x7e,0x3d,0x64,0x5d,0x19,0x73,
    0x60,0x81,0x4f,0xdc,0x22,0x2a,0x90,0x88,0x46,0xee,0xb8,0x14,0xde,0x5e,0x0b,0xdb,
    0xe0,0x32,0x3a,0x0a,0x49,0x06,0x24,0x5c,0xc2,0xd3,0xac,0x62,0x91,0x95,0xe4,0x79,
    0xe7,0xc8,0x37,0x6d,0x8d,0xd5,0x4e,0xa9,0x6c,0x56,0xf4,0xea,0x65,0x7a,0xae,0x08,
    0xba,0x78,0x25,0x2e,0x1c,0xa6,0xb4,0xc6,0xe8,0xdd,0x74,0x1f,0x4b,0xbd,0x8b,0x8a,
    0x70,0x3e,0xb5,0x66,0x48,0x03,0xf6,0x0e,0x61,0x35,0x57,0xb9,0x86,0xc1,0x1d,0x9e,
    0xe1,0xf8,0x98,0x11,0x69,0xd9,0x8e,0x94,0x9b,0x1e,0x87,0xe9,0xce,0x55,0x28,0xdf,
    0x8c,0xa1,0x89,0x0d,0xbf,0xe6,0x42,0x68,0x41,0x99,0x2d,0x0f,0xb0,0x54,0xbb,0x16,
];

const RCON: [u8; 10] = [0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x1b, 0x36];

fn aes256_expand_key(key: &[u8; 32]) -> [u8; 240] {
    let mut rk = [0u8; 240];
    rk[..32].copy_from_slice(key);
    for i in 8..60 {
        let mut t = [
            rk[(i - 1) * 4],
            rk[(i - 1) * 4 + 1],
            rk[(i - 1) * 4 + 2],
            rk[(i - 1) * 4 + 3],
        ];
        if i % 8 == 0 {
            t = [
                SBOX[t[1] as usize] ^ RCON[(i / 8) - 1],
                SBOX[t[2] as usize],
                SBOX[t[3] as usize],
                SBOX[t[0] as usize],
            ];
        } else if i % 8 == 4 {
            t = [
                SBOX[t[0] as usize],
                SBOX[t[1] as usize],
                SBOX[t[2] as usize],
                SBOX[t[3] as usize],
            ];
        }
        let prev = (i - 8) * 4;
        let out = i * 4;
        for k in 0..4 {
            rk[out + k] = rk[prev + k] ^ t[k];
        }
    }
    rk
}

#[inline]
fn xtime(a: u8) -> u8 {
    (a << 1) ^ if (a & 0x80) != 0 { 0x1b } else { 0 }
}

fn aes256_encrypt_block(rk: &[u8; 240], input: &[u8; 16]) -> [u8; 16] {
    let mut s = [0u8; 16];
    for i in 0..16 {
        s[i] = input[i] ^ rk[i];
    }
    for r in 1..=14 {
        let t = [
            SBOX[s[0] as usize],  SBOX[s[5] as usize],  SBOX[s[10] as usize], SBOX[s[15] as usize],
            SBOX[s[4] as usize],  SBOX[s[9] as usize],  SBOX[s[14] as usize], SBOX[s[3] as usize],
            SBOX[s[8] as usize],  SBOX[s[13] as usize], SBOX[s[2] as usize],  SBOX[s[7] as usize],
            SBOX[s[12] as usize], SBOX[s[1] as usize],  SBOX[s[6] as usize],  SBOX[s[11] as usize],
        ];
        let ro = r * 16;
        if r < 14 {
            for c in 0..4 {
                let b = c * 4;
                let (a0, a1, a2, a3) = (t[b], t[b + 1], t[b + 2], t[b + 3]);
                let u = a0 ^ a1 ^ a2 ^ a3;
                s[b] = a0 ^ u ^ xtime(a0 ^ a1) ^ rk[ro + b];
                s[b + 1] = a1 ^ u ^ xtime(a1 ^ a2) ^ rk[ro + b + 1];
                s[b + 2] = a2 ^ u ^ xtime(a2 ^ a3) ^ rk[ro + b + 2];
                s[b + 3] = a3 ^ u ^ xtime(a3 ^ a0) ^ rk[ro + b + 3];
            }
        } else {
            for i in 0..16 {
                s[i] = t[i] ^ rk[ro + i];
            }
        }
    }
    s
}

// ---- GCM (NIST SP 800-38D) ----

fn gf_mul(x: &[u8; 16], y: &[u8; 16]) -> [u8; 16] {
    let mut z = [0u8; 16];
    let mut v = *y;
    for &xi in x {
        for bit in (0..8).rev() {
            if ((xi >> bit) & 1) != 0 {
                for j in 0..16 {
                    z[j] ^= v[j];
                }
            }
            let lsb = v[15] & 1;
            for j in (1..16).rev() {
                v[j] = (v[j] >> 1) | ((v[j - 1] & 1) << 7);
            }
            v[0] >>= 1;
            if lsb != 0 {
                v[0] ^= 0xe1;
            }
        }
    }
    z
}

fn ghash(h: &[u8; 16], aad: &[u8], ct: &[u8]) -> [u8; 16] {
    let mut y = [0u8; 16];
    for chunk in aad.chunks(16) {
        for (i, &b) in chunk.iter().enumerate() {
            y[i] ^= b;
        }
        y = gf_mul(&y, h);
    }
    for chunk in ct.chunks(16) {
        for (i, &b) in chunk.iter().enumerate() {
            y[i] ^= b;
        }
        y = gf_mul(&y, h);
    }
    let mut len_blk = [0u8; 16];
    let aad_bits = (aad.len() as u64).wrapping_mul(8);
    let ct_bits = (ct.len() as u64).wrapping_mul(8);
    len_blk[..8].copy_from_slice(&aad_bits.to_be_bytes());
    len_blk[8..].copy_from_slice(&ct_bits.to_be_bytes());
    for i in 0..16 {
        y[i] ^= len_blk[i];
    }
    gf_mul(&y, h)
}

fn gctr(rk: &[u8; 240], j0: &[u8; 16], data: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; data.len()];
    let mut ctr = *j0;
    for (off, chunk) in data.chunks(16).enumerate() {
        let base = off * 16;
        let c = u32::from_be_bytes([ctr[12], ctr[13], ctr[14], ctr[15]]).wrapping_add(1);
        ctr[12..16].copy_from_slice(&c.to_be_bytes());
        let ks = aes256_encrypt_block(rk, &ctr);
        for (i, &b) in chunk.iter().enumerate() {
            out[base + i] = b ^ ks[i];
        }
    }
    out
}

pub fn aes256_gcm_encrypt(key: &[u8; 32], nonce: &[u8; 12], aad: &[u8], pt: &[u8]) -> Vec<u8> {
    let rk = aes256_expand_key(key);
    let h = aes256_encrypt_block(&rk, &[0u8; 16]);
    let mut j0 = [0u8; 16];
    j0[..12].copy_from_slice(nonce);
    j0[15] = 1;

    let ct = gctr(&rk, &j0, pt);
    let s = ghash(&h, aad, &ct);
    let e0 = aes256_encrypt_block(&rk, &j0);

    let mut out = Vec::with_capacity(ct.len() + 16);
    out.extend_from_slice(&ct);
    for i in 0..16 {
        out.push(s[i] ^ e0[i]);
    }
    out
}

pub fn aes256_gcm_decrypt(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    ct_and_tag: &[u8],
) -> Result<Vec<u8>, String> {
    if ct_and_tag.len() < 16 {
        return Err("密文长度不足".into());
    }
    let split = ct_and_tag.len() - 16;
    let ct = &ct_and_tag[..split];
    let tag = &ct_and_tag[split..];

    let rk = aes256_expand_key(key);
    let h = aes256_encrypt_block(&rk, &[0u8; 16]);
    let mut j0 = [0u8; 16];
    j0[..12].copy_from_slice(nonce);
    j0[15] = 1;

    let s = ghash(&h, aad, ct);
    let e0 = aes256_encrypt_block(&rk, &j0);

    let mut diff = 0u8;
    for i in 0..16 {
        diff |= (s[i] ^ e0[i]) ^ tag[i];
    }
    if diff != 0 {
        return Err("口令不匹配或密文已损坏".into());
    }
    Ok(gctr(&rk, &j0, ct))
}

// ---- Standard Base64 (RFC 4648) ----

const B64_ENC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64_ENC[((triple >> 18) & 0x3f) as usize] as char);
        out.push(B64_ENC[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(B64_ENC[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(B64_ENC[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn b64_val(c: u8) -> Option<u8> {
    match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn base64_decode(s: &str) -> Result<Vec<u8>, String> {
    let bytes: Vec<u8> = s.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if bytes.len() % 4 != 0 {
        return Err("Base64 长度非法".into());
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for chunk in bytes.chunks_exact(4) {
        let v0 = b64_val(chunk[0]).ok_or("Base64 字符非法")? as u32;
        let v1 = b64_val(chunk[1]).ok_or("Base64 字符非法")? as u32;
        let pad2 = chunk[2] == b'=';
        let pad3 = chunk[3] == b'=';
        if pad2 && !pad3 {
            return Err("Base64 填充非法".into());
        }
        let v2 = if pad2 {
            0
        } else {
            b64_val(chunk[2]).ok_or("Base64 字符非法")? as u32
        };
        let v3 = if pad3 {
            0
        } else {
            b64_val(chunk[3]).ok_or("Base64 字符非法")? as u32
        };
        let triple = (v0 << 18) | (v1 << 12) | (v2 << 6) | v3;
        out.push(((triple >> 16) & 0xff) as u8);
        if !pad2 {
            out.push(((triple >> 8) & 0xff) as u8);
        }
        if !pad3 {
            out.push((triple & 0xff) as u8);
        }
    }
    Ok(out)
}

// ---- 高层封装 ----

/// 加密明文，返回 `(wire_content, content_hash)`。
pub fn encrypt_text(key: &[u8; 32], plaintext: &str) -> Result<(String, String), String> {
    let mut nonce = [0u8; 12];
    getrandom::fill(&mut nonce).map_err(|e| format!("系统随机数源不可用: {e}"))?;
    let ct_tag = aes256_gcm_encrypt(key, &nonce, b"", plaintext.as_bytes());
    let mut combined = Vec::with_capacity(12 + ct_tag.len());
    combined.extend_from_slice(&nonce);
    combined.extend_from_slice(&ct_tag);
    let wire = format!("{E2EE_PREFIX}{}", base64_encode(&combined));
    let hash = content_hash(key, plaintext);
    Ok((wire, hash))
}

/// 解密 `e2ee:v1:...` 密文。
pub fn decrypt_text(key: &[u8; 32], wire: &str) -> Result<String, String> {
    let b64 = wire
        .strip_prefix(E2EE_PREFIX)
        .ok_or_else(|| "非 E2EE v1 密文格式".to_string())?;
    let raw = base64_decode(b64)?;
    if raw.len() < 28 {
        return Err("密文数据过短".into());
    }
    let mut nonce = [0u8; 12];
    nonce.copy_from_slice(&raw[..12]);
    let pt = aes256_gcm_decrypt(key, &nonce, b"", &raw[12..])?;
    String::from_utf8(pt).map_err(|_| "解密结果不是合法 UTF-8".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn to_hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn from_hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    /// NIST SP 800-38D AES-256-GCM Test Case 13（空明文、空 AAD）与 Test Case 14（16 字节全零明文）
    #[test]
    fn nist_sp800_38d_aes256_gcm_vectors() {
        let key = [0u8; 32];
        let nonce = [0u8; 12];
        // Case 13: K=0, IV=0, P="", A="" -> Tag=530f8afbc74536b9a963b4f1c4cb738b
        let out13 = aes256_gcm_encrypt(&key, &nonce, b"", b"");
        assert_eq!(to_hex(&out13), "530f8afbc74536b9a963b4f1c4cb738b");
        assert_eq!(aes256_gcm_decrypt(&key, &nonce, b"", &out13).unwrap(), b"");

        // Case 14: K=0, IV=0, P=0^16, A=""
        // C=cea7403d4d606b6e074ec5d3baf39d18, Tag=d0d1c8a799996bf0265b98b5d48ab919
        let out14 = aes256_gcm_encrypt(&key, &nonce, b"", &[0u8; 16]);
        assert_eq!(
            to_hex(&out14),
            "cea7403d4d606b6e074ec5d3baf39d18d0d1c8a799996bf0265b98b5d48ab919"
        );
        assert_eq!(
            aes256_gcm_decrypt(&key, &nonce, b"", &out14).unwrap(),
            vec![0u8; 16]
        );

        // Case 15: 非全零密钥 + 64 字节明文（验证完整 14 轮密钥扩展与多块 GHASH）
        let k15_vec = from_hex(
            "feffe9928665731c6d6a8f9467308308feffe9928665731c6d6a8f9467308308",
        );
        let mut k15 = [0u8; 32];
        k15.copy_from_slice(&k15_vec);
        let iv15_vec = from_hex("cafebabefacedbaddecaf888");
        let mut iv15 = [0u8; 12];
        iv15.copy_from_slice(&iv15_vec);
        let p15 = from_hex(
            "d9313225f88406e5a55909c5aff5269a\
             86a7a9531534f7da2e4c303d8a318a72\
             1c3c0c95956809532fcf0e2449a6b525\
             b16aedf5aa0de657ba637b391aafd255",
        );
        let c15_expected =
            "522dc1f099567d07f47f37a32a84427d\
             643a8cdcbfe5c0c97598a2bd2555d1aa\
             8cb08e48590dbb3da7b08b1056828838\
             c5f61e6393ba7a0abcc9f662898015ad\
             b094dac5d93471bdec1a502270e3cc6c";
        let out15 = aes256_gcm_encrypt(&k15, &iv15, b"", &p15);
        assert_eq!(to_hex(&out15), c15_expected);
        assert_eq!(aes256_gcm_decrypt(&k15, &iv15, b"", &out15).unwrap(), p15);
    }

    /// RFC 6070 / PBKDF2-HMAC-SHA256 测试向量 + 与 admin.html / OpenSSL 互通校验
    #[test]
    fn pbkdf2_and_cross_platform_vector() {
        // 标准向量：password="password", salt="salt", c=1, dkLen=32
        let dk1 = pbkdf2_hmac_sha256(b"password", b"salt", 1);
        assert_eq!(
            to_hex(&dk1),
            "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b"
        );
        // 与 Web 端 Node.js/OpenSSL 实测完全一致的派生前缀
        let key = derive_key("my-secret-口令-2026!", "admin");
        assert!(to_hex(&key).starts_with("0ce870f65bf2e98f"));
    }

    #[test]
    fn roundtrip_utf8_and_tamper_rejection() {
        let key = derive_key("passphrase-123", "alice");
        let plain = "衡输入法 跨设备端到端加密剪贴板 🔒\nLine 2: 123456";
        let (wire, hash) = encrypt_text(&key, plain).unwrap();
        assert!(wire.starts_with(E2EE_PREFIX));
        assert_eq!(hash.len(), 64);
        assert_eq!(decrypt_text(&key, &wire).unwrap(), plain);

        // 空串也可加解密
        let (wire_empty, _) = encrypt_text(&key, "").unwrap();
        assert_eq!(decrypt_text(&key, &wire_empty).unwrap(), "");

        // 错口令必拒绝
        let wrong_key = derive_key("wrong-passphrase", "alice");
        assert!(decrypt_text(&wrong_key, &wire).is_err());

        // 篡改密文任意字节必拒绝
        let mut raw = base64_decode(wire.strip_prefix(E2EE_PREFIX).unwrap()).unwrap();
        raw[15] ^= 0x01;
        let tampered = format!("{E2EE_PREFIX}{}", base64_encode(&raw));
        assert!(decrypt_text(&key, &tampered).is_err());
    }
}
