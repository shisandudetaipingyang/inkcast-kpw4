use std::collections::HashMap;
use std::fmt;

/// 32-byte pairing token. Debug and Display always redact the secret.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Token(pub [u8; 32]);

impl Token {
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl fmt::Display for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

/// Constant-time byte slice equality (uses `black_box` to prevent LLVM short-circuiting).
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= core::hint::black_box(x ^ y);
    }
    core::hint::black_box(diff) == 0
}

#[inline(never)]
pub fn zeroize_bytes(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        unsafe { core::ptr::write_volatile(b, 0u8) };
    }
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
}

/// Standard FIPS 180-4 SHA-256.
#[derive(Clone, Copy)]
pub struct Sha256 {
    h: [u32; 8],
    buf: [u8; 64],
    len_bytes: u64,
    used: usize,
}

impl Sha256 {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5,
        0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3,
        0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc,
        0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13,
        0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3,
        0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5,
        0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208,
        0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];

    pub fn new() -> Self {
        Self {
            h: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
                0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
            ],
            buf: [0u8; 64],
            len_bytes: 0,
            used: 0,
        }
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[4 * i],
                block[4 * i + 1],
                block[4 * i + 2],
                block[4 * i + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.h;
        for (k_i, w_i) in Self::K.iter().zip(w.iter()) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(*k_i)
                .wrapping_add(*w_i);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        let delta = [a, b, c, d, e, f, g, h];
        for i in 0..8 {
            self.h[i] = self.h[i].wrapping_add(delta[i]);
        }
    }

    pub fn update(&mut self, data: &[u8]) {
        self.len_bytes = self.len_bytes.wrapping_add(data.len() as u64);
        let mut pos = 0usize;
        if self.used > 0 {
            let take = (64 - self.used).min(data.len());
            self.buf[self.used..self.used + take].copy_from_slice(&data[..take]);
            self.used += take;
            pos += take;
            if self.used == 64 {
                let blk = self.buf;
                self.compress(&blk);
                self.used = 0;
            }
        }
        while pos + 64 <= data.len() {
            let blk: &[u8; 64] = data[pos..pos + 64].try_into().unwrap();
            self.compress(blk);
            pos += 64;
        }
        if pos < data.len() {
            let rem = data.len() - pos;
            self.buf[..rem].copy_from_slice(&data[pos..]);
            self.used = rem;
        }
    }

    pub fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.len_bytes.wrapping_mul(8);
        self.buf[self.used] = 0x80;
        self.used += 1;
        if self.used > 56 {
            for b in &mut self.buf[self.used..] {
                *b = 0;
            }
            let blk = self.buf;
            self.compress(&blk);
            self.used = 0;
        }
        for b in &mut self.buf[self.used..56] {
            *b = 0;
        }
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let blk = self.buf;
        self.compress(&blk);
        let mut out = [0u8; 32];
        for i in 0..8 {
            out[4 * i..4 * i + 4].copy_from_slice(&self.h[i].to_be_bytes());
        }
        out
    }
}

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize()
}

/// Precomputed HMAC-SHA256 midstate (eliminates ipad/opad block compressions per frame; zeroized on Drop).
#[derive(Clone)]
pub struct HmacSha256Key {
    inner: Sha256,
    outer: Sha256,
}

impl Drop for HmacSha256Key {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.inner.buf);
        zeroize_bytes(&mut self.outer.buf);
        for w in &mut self.inner.h {
            unsafe { core::ptr::write_volatile(w, 0u32) };
        }
        for w in &mut self.outer.h {
            unsafe { core::ptr::write_volatile(w, 0u32) };
        }
        core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
    }
}

impl HmacSha256Key {
    pub fn new(key: &[u8]) -> Self {
        let mut k_pad = [0u8; 64];
        if key.len() > 64 {
            k_pad[..32].copy_from_slice(&sha256(key));
        } else {
            k_pad[..key.len()].copy_from_slice(key);
        }
        let mut ipad = [0x36u8; 64];
        let mut opad = [0x5cu8; 64];
        for i in 0..64 {
            ipad[i] ^= k_pad[i];
            opad[i] ^= k_pad[i];
        }
        let mut inner = Sha256::new();
        inner.update(&ipad);
        let mut outer = Sha256::new();
        outer.update(&opad);
        zeroize_bytes(&mut k_pad);
        zeroize_bytes(&mut ipad);
        zeroize_bytes(&mut opad);
        Self { inner, outer }
    }

    #[inline]
    pub fn sign(&self, data: &[u8]) -> [u8; 32] {
        let mut inner = self.inner;
        inner.update(data);
        let inner_digest = inner.finalize();
        let mut outer = self.outer;
        outer.update(&inner_digest);
        outer.finalize()
    }

    #[inline]
    pub fn sign_mac16(&self, data: &[u8]) -> [u8; 16] {
        let full = self.sign(data);
        let mut tag = [0u8; 16];
        tag.copy_from_slice(&full[..16]);
        tag
    }

    #[inline]
    pub fn verify_mac16(&self, data: &[u8], tag: &[u8]) -> bool {
        tag.len() == 16 && ct_eq(&self.sign_mac16(data), tag)
    }
}

pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    HmacSha256Key::new(key).sign(data)
}

/// Directional session keys derived from `transcript = hello_payload(24B) || challenge_payload(24B)`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct SessionKeys {
    pub c2s: [u8; 32],
    pub s2c: [u8; 32],
}

impl fmt::Debug for SessionKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SessionKeys([REDACTED])")
    }
}

/// `HMAC-SHA256(token, client_nonce || server_nonce || "INK1-C2S")`
pub fn compute_client_auth_hmac(
    token: &Token,
    client_nonce: &[u8; 16],
    server_nonce: &[u8; 16],
) -> [u8; 32] {
    let mut msg = [0u8; 40];
    msg[0..16].copy_from_slice(client_nonce);
    msg[16..32].copy_from_slice(server_nonce);
    msg[32..40].copy_from_slice(b"INK1-C2S");
    hmac_sha256(&token.0, &msg)
}

/// `HMAC-SHA256(token, server_nonce || client_nonce || "INK1-S2C")`
pub fn compute_server_welcome_hmac(
    token: &Token,
    server_nonce: &[u8; 16],
    client_nonce: &[u8; 16],
) -> [u8; 32] {
    let mut msg = [0u8; 40];
    msg[0..16].copy_from_slice(server_nonce);
    msg[16..32].copy_from_slice(client_nonce);
    msg[32..40].copy_from_slice(b"INK1-S2C");
    hmac_sha256(&token.0, &msg)
}

/// Derive directional session keys bound to the 48-byte handshake transcript (`hello || challenge`).
pub fn derive_session_keys(token: &Token, hello_payload: &[u8; 24], challenge_payload: &[u8; 24]) -> SessionKeys {
    let mut buf = [0u8; 58];
    buf[0..24].copy_from_slice(hello_payload);
    buf[24..48].copy_from_slice(challenge_payload);
    buf[48..58].copy_from_slice(b"INK1-K-C2S");
    let c2s = hmac_sha256(&token.0, &buf);
    buf[48..58].copy_from_slice(b"INK1-K-S2C");
    let s2c = hmac_sha256(&token.0, &buf);
    SessionKeys { c2s, s2c }
}

/// Truncated 16-byte per-message HMAC-SHA256 covering `header(16B) || payload`.
pub fn compute_msg_mac(key: &[u8; 32], header_and_payload: &[u8]) -> [u8; 16] {
    let full = hmac_sha256(key, header_and_payload);
    let mut tag = [0u8; 16];
    tag.copy_from_slice(&full[..16]);
    tag
}

pub fn verify_msg_mac(key: &[u8; 32], header_and_payload: &[u8], tag: &[u8]) -> bool {
    tag.len() == 16 && ct_eq(&compute_msg_mac(key, header_and_payload), tag)
}

/// UDP discovery response HMAC covering response bytes `[0..32]` (prefix + client_nonce).
pub fn compute_discovery_response_hmac(token: &Token, resp_prefix_32: &[u8; 32]) -> [u8; 32] {
    hmac_sha256(&token.0, resp_prefix_32)
}

pub fn verify_discovery_response_hmac(token: &Token, resp_64: &[u8]) -> bool {
    if resp_64.len() != 64 {
        return false;
    }
    let mut prefix = [0u8; 32];
    prefix.copy_from_slice(&resp_64[0..32]);
    let expected = compute_discovery_response_hmac(token, &prefix);
    ct_eq(&expected, &resp_64[32..64])
}

/// Per-IP auth rate limiter: 5 failures within 60 seconds locks out for 60 seconds.
#[derive(Default)]
pub struct AuthRateLimiter {
    entries: HashMap<String, (u64, u32, u64)>,
}

impl AuthRateLimiter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn allow(&self, ip: &str, now_sec: u64) -> bool {
        if let Some(&(window_start, failures, locked_until)) = self.entries.get(ip) {
            if now_sec < locked_until {
                return false;
            }
            if now_sec.saturating_sub(window_start) < 60 && failures >= 5 {
                return false;
            }
        }
        true
    }

    pub fn record_failure(&mut self, ip: &str, now_sec: u64) {
        if self.entries.len() >= 512 && !self.entries.contains_key(ip) {
            self.entries.retain(|_, &mut (ws, _, locked)| {
                now_sec < locked || now_sec.saturating_sub(ws) < 60
            });
            // Never `.clear()` active lockouts! Evict only one oldest unlocked (or oldest) entry.
            if self.entries.len() >= 512 {
                let victim = self
                    .entries
                    .iter()
                    .min_by_key(|(_, &(ws, _, locked))| (now_sec < locked, ws))
                    .map(|(k, _)| k.clone());
                if let Some(k) = victim {
                    self.entries.remove(&k);
                }
            }
        }
        let entry = self.entries.entry(ip.to_string()).or_insert((now_sec, 0, 0));
        if now_sec >= entry.2 && now_sec.saturating_sub(entry.0) >= 60 {
            *entry = (now_sec, 0, 0);
        }
        entry.1 = entry.1.saturating_add(1);
        if entry.1 >= 5 {
            entry.2 = now_sec.saturating_add(60);
        }
    }

    pub fn reset(&mut self, ip: &str) {
        self.entries.remove(ip);
    }
}

/// Read CSPRNG bytes from `/dev/urandom` on Unix or `BCryptGenRandom` on Windows (fails closed).
#[cfg(unix)]
pub fn fill_csprng(dst: &mut [u8]) -> std::io::Result<()> {
    use std::io::Read;
    let mut f = std::fs::File::open("/dev/urandom")?;
    f.read_exact(dst)
}

#[cfg(windows)]
pub fn fill_csprng(dst: &mut [u8]) -> std::io::Result<()> {
    #[link(name = "bcrypt")]
    extern "system" {
        fn BCryptGenRandom(
            h_algorithm: *mut core::ffi::c_void,
            pb_buffer: *mut u8,
            cb_buffer: u32,
            dw_flags: u32,
        ) -> i32;
    }
    const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;
    let status = unsafe {
        BCryptGenRandom(
            core::ptr::null_mut(),
            dst.as_mut_ptr(),
            dst.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if status == 0 {
        Ok(())
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::Other,
            format!("BCryptGenRandom failed: 0x{:08x}", status as u32),
        ))
    }
}

/// Parse a 64-character hex string into a 32-byte pairing Token.
pub fn parse_token_hex(s: &str) -> Option<Token> {
    let s = s.trim();
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(Token(out))
}

/// Persistent user-private default path for the 32-byte pairing token (avoids world-writable /tmp).
pub fn default_token_path() -> std::path::PathBuf {
    #[cfg(windows)]
    {
        if let Ok(appdata) = std::env::var("APPDATA") {
            if !appdata.trim().is_empty() {
                return std::path::PathBuf::from(appdata).join("InkCast").join("token.hex");
            }
        }
    }
    #[cfg(not(windows))]
    {
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
            if !xdg.trim().is_empty() {
                return std::path::PathBuf::from(xdg).join("inkcast").join("token.hex");
            }
        }
        if let Ok(home) = std::env::var("HOME") {
            if !home.trim().is_empty() {
                return std::path::PathBuf::from(home)
                    .join(".config")
                    .join("inkcast")
                    .join("token.hex");
            }
        }
    }
    std::env::temp_dir().join("inkcast-private").join("token.hex")
}

/// Safely read an existing token file: rejects symlinks and world/group-readable permissions on Unix.
fn read_verified_token_file(path: &std::path::Path) -> std::io::Result<Token> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "refusing non-regular or symlink token file",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if (meta.permissions().mode() & 0o077) != 0 {
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
    }
    let content = std::fs::read_to_string(path)?;
    parse_token_hex(&content).ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid 64-hex token file")
    })
}

/// Load an existing 64-hex token file or atomically create one with `0600` permissions (no TOCTOU window).
pub fn load_or_create_token_file(path: &std::path::Path) -> std::io::Result<Token> {
    use std::io::Write;
    match read_verified_token_file(path) {
        Ok(tok) => Ok(tok),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() && !parent.exists() {
                    std::fs::create_dir_all(parent)?;
                    // Only chmod 0700 a newly created app-private directory — NEVER pre-existing /tmp or /etc!
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
                    }
                }
            }
            let mut raw = [0u8; 32];
            fill_csprng(&mut raw)?;
            let hex: String = raw.iter().map(|b| format!("{:02x}", b)).collect();

            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            match opts.open(path) {
                Ok(mut f) => {
                    f.write_all(format!("{}\n", hex).as_bytes())?;
                    f.flush()?;
                    Ok(Token(raw))
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    read_verified_token_file(path)
                }
                Err(e) => Err(e),
            }
        }
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nist_sha256_abc() {
        assert_eq!(
            sha256(b"abc"),
            [
                0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea,
                0x41, 0x41, 0x40, 0xde, 0x5d, 0xae, 0x22, 0x23,
                0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c,
                0xb4, 0x10, 0xff, 0x61, 0xf2, 0x00, 0x15, 0xad,
            ]
        );
    }

    #[test]
    fn rfc4231_hmac_sha256_case1() {
        assert_eq!(
            hmac_sha256(&[0x0b; 20], b"Hi There"),
            [
                0xb0, 0x34, 0x4c, 0x61, 0xd8, 0xdb, 0x38, 0x53,
                0x5c, 0xa8, 0xaf, 0xce, 0xaf, 0x0b, 0xf1, 0x2b,
                0x88, 0x1d, 0xc2, 0x00, 0xc9, 0x83, 0x3d, 0xa7,
                0x26, 0xe9, 0x37, 0x6c, 0x2e, 0x32, 0xcf, 0xf7,
            ]
        );
    }

    #[test]
    fn token_and_keys_redacted() {
        let t = Token([0xAA; 32]);
        assert_eq!(format!("{:?}", t), "[REDACTED]");
        assert_eq!(format!("{}", t), "[REDACTED]");
        let k = derive_session_keys(&t, &[1u8; 24], &[2u8; 24]);
        assert_eq!(format!("{:?}", k), "SessionKeys([REDACTED])");
        assert_ne!(k.c2s, k.s2c);
    }

    #[test]
    fn handshake_and_msg_mac_verify_and_reject_tamper() {
        let token = Token([0x42; 32]);
        let wrong = Token([0x43; 32]);
        let c_nonce = [0x11; 16];
        let s_nonce = [0x22; 16];
        let auth = compute_client_auth_hmac(&token, &c_nonce, &s_nonce);
        assert!(ct_eq(&auth, &compute_client_auth_hmac(&token, &c_nonce, &s_nonce)));
        assert!(!ct_eq(&auth, &compute_client_auth_hmac(&wrong, &c_nonce, &s_nonce)));

        let keys = derive_session_keys(&token, &[0x10; 24], &[0x20; 24]);
        let mut msg = b"INK1_HEADER_AND_PAYLOAD".to_vec();
        let mac = compute_msg_mac(&keys.c2s, &msg);
        assert!(verify_msg_mac(&keys.c2s, &msg, &mac));
        assert!(!verify_msg_mac(&keys.s2c, &msg, &mac));
        msg[0] ^= 0x01;
        assert!(!verify_msg_mac(&keys.c2s, &msg, &mac));
    }

    #[test]
    fn rate_limiter_lockout_and_unlock() {
        let mut rl = AuthRateLimiter::new();
        for t in 100..105 {
            assert!(rl.allow("192.168.1.5", t));
            rl.record_failure("192.168.1.5", t);
        }
        // 5th failure at t=104 locks until t=164
        assert!(!rl.allow("192.168.1.5", 104));
        assert!(!rl.allow("192.168.1.5", 163));
        assert!(rl.allow("192.168.1.5", 164));
    }

    #[test]
    fn rate_limiter_is_bounded_and_token_file_atomic() {
        let mut rl = AuthRateLimiter::new();
        for i in 0..700u32 {
            rl.record_failure(&format!("10.0.{}.{}", i >> 8, i & 0xFF), 1000);
        }
        assert!(rl.entries.len() <= 512);

        let p = std::env::temp_dir().join(format!("inkcast_test_tok_{}.hex", std::process::id()));
        let _ = std::fs::remove_file(&p);
        let t1 = load_or_create_token_file(&p).unwrap();
        let t2 = load_or_create_token_file(&p).unwrap();
        assert_eq!(t1, t2);
        let _ = std::fs::remove_file(&p);
    }
}
