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
