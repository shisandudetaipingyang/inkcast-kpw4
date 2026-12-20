use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, io};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ConfigRecord {
    pub created: bool,
    pub managed_keys: BTreeMap<String, Change>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Change {
    pub original: Option<String>,
    pub written: String,
}

fn locate(
    lines: &[String],
    section: &str,
    key: &str,
) -> io::Result<(Option<usize>, Option<usize>)> {
    let (mut start, mut pos, mut inside) = (None, None, false);
    for (i, line) in lines.iter().enumerate() {
        let line = line.trim().trim_start_matches('\u{feff}');
        if let Some(name) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            inside = name.trim().eq_ignore_ascii_case(section);
            if inside && start.replace(i + 1).is_some() {
                return Err(io::Error::other("WSL 配置存在重复分区"));
            }
        } else if inside
            && line
                .split_once('=')
                .is_some_and(|(k, _)| k.trim().eq_ignore_ascii_case(key))
            && pos.replace(i).is_some()
        {
            return Err(io::Error::other("WSL 配置存在重复键"));
        }
    }
    Ok((start, pos))
}

fn value(line: &str) -> &str {
    line.split_once('=').map_or("", |(_, s)| s.trim())
}

impl ConfigRecord {
    /// Keep original lines verbatim. Never take ownership of existing non-kernel preferences.
    pub fn merge(&mut self, text: &str, kernel: &str) -> io::Result<String> {
        let mut lines: Vec<_> = text.lines().map(str::to_owned).collect();
        for (section, key, wanted) in [
            ("wsl2", "kernel", kernel),
            ("wsl2", "memory", "2048MB"),
            ("wsl2", "processors", "2"),
            ("wsl2", "swap", "512MB"),
            ("wsl2", "localhostForwarding", "true"),
            ("wsl2", "guiApplications", "false"),
            ("wsl2", "pageReporting", "true"),
            ("wsl2", "nestedVirtualization", "false"),
            ("experimental", "autoMemoryReclaim", "gradual"),
            ("experimental", "sparseVhd", "true"),
        ] {
            let name = format!("{section}.{key}");
            let (section_at, index) = locate(&lines, section, key)?;
            let original = index.map(|i| lines[i].clone());
            let current = original.as_deref().map(value);
            if let Some(change) = self.managed_keys.get(&name) {
                if current != Some(&change.written) && original != change.original {
                    if key == "kernel" && current != Some(wanted) {
                        return Err(io::Error::other("用户已修改 WSL kernel，请确认后重试"));
                    }
                    continue;
                }
            } else if current.is_some() && (key != "kernel" || current == Some(wanted)) {
                continue;
            }
            let entry = self.managed_keys.entry(name).or_insert(Change {
                original,
                written: wanted.into(),
            });
            entry.written = wanted.into();
            let new = format!("{key}={wanted}");
            if let Some(i) = index {
                lines[i] = new
            } else if let Some(i) = section_at {
                lines.insert(i, new)
            } else {
                lines.push(format!("[{section}]"));
                lines.push(new)
            }
        }
        Ok(render(text, &lines))
    }

    pub fn restore(&self, text: &str) -> io::Result<Option<String>> {
        let mut lines: Vec<_> = text.lines().map(str::to_owned).collect();
        for (name, change) in &self.managed_keys {
            let (section, key) = name
                .split_once('.')
                .ok_or_else(|| io::Error::other("配置记录无效"))?;
            if let (_, Some(i)) = locate(&lines, section, key)? {
                if value(&lines[i]) == change.written {
                    if let Some(old) = &change.original {
                        lines[i] = old.clone()
                    } else {
                        lines.remove(i);
                    }
                }
            }
        }
        if self.created
            && lines
                .iter()
                .all(|l| matches!(l.trim(), "" | "[wsl2]" | "[experimental]"))
        {
            return Ok(None);
        }
        Ok(Some(render(text, &lines)))
    }
}
fn render(src: &str, lines: &[String]) -> String {
    let sep = if src.is_empty() || src.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut out = lines.join(sep);
    if !out.is_empty() && (src.is_empty() || src.ends_with('\n')) {
        out.push_str(sep);
    }
    out
}
#[test]
fn preserve_user_edits_on_retry_and_restore() {
    let mut rec = ConfigRecord::default();
    let old = "[wsl2]\nmemory=4GB\nKernel = old\n# comment\n";
    let first = rec
        .merge(old, "ours")
        .unwrap()
        .replace("processors=2", "processors=6");
    let next = rec.merge(&first, "ours").unwrap();
    let restored = rec.restore(&next).unwrap().unwrap();
    for expected in ["memory=4GB", "processors=6", "Kernel = old", "# comment"] {
        assert!(restored.contains(expected));
    }
    assert!(!restored.contains("swap="));
    let user = first.replace("kernel=ours", "kernel=user");
    assert!(rec.restore(&user).unwrap().unwrap().contains("kernel=user"));
    assert!(rec.merge(&user, "ours").is_err());
    let mut created = ConfigRecord {
        created: true,
        ..Default::default()
    };
    let merged = created.merge("", "ours").unwrap();
    assert_eq!(created.restore(&merged).unwrap(), None);
}
