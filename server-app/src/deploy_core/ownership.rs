/// ADB observations only. Only a verified WSL distribution may provision markers.
pub fn matches_device(boot: &str, hardware: &str, marker: &str, expected: &str) -> bool {
    boot.trim() == "1"
        && hardware.to_ascii_lowercase().contains("redroid")
        && !expected.trim().is_empty()
        && marker.trim() == expected
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn never_adopt_a_device_by_geometry_or_port() {
        assert!(!matches_device("1", "redroid", "", ""));
        assert!(!matches_device("0", "redroid", "abc", "abc"));
        assert!(!matches_device("1", "other", "abc", "abc"));
        for wrong in ["", "other-id"] {
            let devices = [(5550, wrong), (5555, "our-id\r\n")];
            let found = devices
                .iter()
                .find(|(_, id)| matches_device("1", "redroid", id, "our-id"));
            assert_eq!(found.map(|d| d.0), Some(5555));
        }
    }
}

use super::state::{InstallState, DISTRO};
use std::path::Path;

pub fn owned(s: &InstallState, sid: &str, path: &Path, marker: &str) -> bool {
    s.schema_version == 1
        && s.owner_sid == sid
        && !sid.is_empty()
        && s.wsl_distro == DISTRO
        && path.is_absolute()
        && path.parent().is_some()
        && path == s.wsl_data_dir
        && s.instance_id.len() == 32
        && s.instance_id.bytes().all(|c| c.is_ascii_hexdigit())
        && marker.trim() == s.instance_id
}

pub fn legacy_allowed(
    sid: &str,
    expected_sid: &str,
    path: &Path,
    known: &[std::path::PathBuf],
    has_layout: bool,
) -> bool {
    !sid.is_empty()
        && sid == expected_sid
        && path.is_absolute()
        && has_layout
        && known.iter().any(|old| old == path)
}
#[test]
fn legacy_needs_matching_layout_path_and_sid() {
    let path = super::sandbox();
    let old = [path.clone()];
    assert!(legacy_allowed("a", "a", &path, &old, true));
    assert!(!legacy_allowed("a", "b", &path, &old, true));
    assert!(!legacy_allowed("a", "a", &path, &old, false));
    assert!(!legacy_allowed("a", "a", &path.join("other"), &old, true));
    std::fs::remove_dir(path).unwrap();
}
