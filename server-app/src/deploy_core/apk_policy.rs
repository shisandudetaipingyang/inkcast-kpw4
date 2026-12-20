pub fn allowed_https(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let host = rest
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if host.is_empty()
        || !host
            .split('.')
            .all(|s| !s.is_empty() && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-'))
    {
        return false;
    }
    crate::engine::parse_manifest_lines(crate::engine::EMBEDDED_FANQIE_DOMAINS)
        .iter()
        .any(|d| host == *d || host.ends_with(&format!(".{d}")))
}
#[test]
fn exact_domains_only() {
    assert!(allowed_https("https://www.changdunovel.com/"));
    for url in [
        "http://ugapk.cn/a",
        "https://fakeugapk.cn/a",
        "https://ugapk.cn.evil.org",
        "https://abc@ugapk.cn",
    ] {
        assert!(!allowed_https(url));
    }
}
