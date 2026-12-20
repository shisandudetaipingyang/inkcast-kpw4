use inkcast_server::auth::Sha256;
use serde::{Deserialize, Serialize};
use std::{
    fmt::Write,
    io::{self, Read},
};

pub fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        write!(out, "{b:02x}").unwrap();
    }
    out
}
pub fn digest(mut file: impl Read) -> io::Result<String> {
    let mut h = Sha256::new();
    let mut buf = [0; 65536];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            return Ok(hex(&h.finalize()));
        }
        h.update(&buf[..n]);
    }
}
pub fn checksum(text: &str, name: &str) -> io::Result<String> {
    let mut found = None;
    for line in text.trim_start_matches('\u{feff}').lines() {
        let mut fields = line.split_whitespace();
        if let (Some(hash), Some(file)) = (fields.next(), fields.next()) {
            if file.trim_start_matches('*') != name {
                continue;
            }
            if found.is_some()
                || fields.next().is_some()
                || hash.len() != 64
                || !hash.bytes().all(|b| b.is_ascii_hexdigit())
            {
                return Err(io::Error::other("无效或重复的 SHA256SUMS 记录"));
            }
            found = Some(hash.to_ascii_lowercase());
        }
    }
    found.ok_or_else(|| io::Error::other("SHA256SUMS 缺少离线包记录"))
}
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadMeta {
    pub url: String,
    pub expected_sha256: String,
}
impl DownloadMeta {
    pub fn resume(&self, previous: Option<&Self>, bytes: u64, response: Option<u16>) -> bool {
        previous == Some(self) && bytes > 0 && matches!(response, None | Some(206))
    }
}

pub fn check_space(
    install_free: u64,
    wsl_free: u64,
    same_volume: bool,
    download: bool,
    import: bool,
) -> io::Result<()> {
    const MIB: u64 = 1 << 20;
    // ZIP, extracted assets and headroom. Existing runtime is renamed in place.
    let install = if download { (1024 * 2 + 512) * MIB } else { 0 };
    let data = if import { 2048 * MIB } else { 0 };
    let required = install + if same_volume { data } else { 0 };
    if install_free < required {
        return Err(io::Error::other(format!(
            "安装卷空间不足，需要 {} MiB",
            required / MIB
        )));
    }
    if wsl_free < data {
        return Err(io::Error::other("WSL 数据卷必须至少有 2 GiB 可用空间"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sums_and_streaming() {
        let hash = digest(&b"abc"[..]).unwrap();
        assert_eq!(
            hash,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let sums = format!("{hash}  other.zip\n{hash} *a.zip");
        assert_eq!(checksum(&sums, "a.zip").unwrap(), hash);
        assert!(checksum(&sums, "zip").is_err());
        let data = vec![1; 140003];
        assert_eq!(
            digest(&data[..]).unwrap(),
            hex(&inkcast_server::auth::sha256(&data))
        );
    }
    #[test]
    fn require_matching_range() {
        let meta = |s: &str| DownloadMeta {
            url: "a".into(),
            expected_sha256: s.into(),
        };
        let a = meta("a");
        assert!(a.resume(Some(&a), 42, Some(206)));
        assert!(!a.resume(Some(&meta("b")), 42, None));
        for status in [416, 200] {
            assert!(!a.resume(Some(&a), 42, Some(status)));
        }
    }
    #[test]
    fn offline_import_and_aggregate_peak() {
        let gb = 1 << 30;
        assert!(check_space(3 * gb, gb, false, false, true).is_err());
        assert!(check_space(3 * gb, 3 * gb, true, true, true).is_err());
        assert!(check_space(3 * gb, 3 * gb, false, true, true).is_ok());
    }
}
