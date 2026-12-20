//! Decisions are shared by the CLI and the GUI launch path.
use std::io;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Request {
    pub purge_data: bool,
    pub wait_pid: Option<u32>,
}
impl Request {
    pub fn parse(args: &[String]) -> io::Result<Option<Self>> {
        if !args
            .iter()
            .any(|arg| matches!(arg.as_str(), "--uninstall" | "--purge-data" | "--wait-pid"))
        {
            return Ok(None);
        }
        let mut enabled = false;
        let mut req = Self::default();
        let mut it = args.iter();
        while let Some(arg) = it.next() {
            match arg.as_str() {
                "--uninstall" if !enabled => enabled = true,
                "--purge-data" if !req.purge_data => req.purge_data = true,
                "--wait-pid" if req.wait_pid.is_none() => {
                    let pid = it
                        .next()
                        .and_then(|v| v.parse::<u32>().ok())
                        .filter(|&n| n != 0 && n != std::process::id())
                        .ok_or_else(|| io::Error::other("无效的 --wait-pid"))?;
                    req.wait_pid = Some(pid);
                }
                _ => return Err(io::Error::other(format!("无效的卸载选项 {arg}"))),
            }
        }
        if !enabled {
            return Err(io::Error::other("请明确指定 --uninstall"));
        }
        Ok(Some(req))
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    Unknown,
    Keep,
    Purge,
}
pub fn decide(owned: bool, purge: bool) -> Decision {
    match (owned, purge) {
        (false, _) => Decision::Unknown,
        (true, false) => Decision::Keep,
        (true, true) => Decision::Purge,
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn parse(s: &str) -> io::Result<Option<Request>> {
        Request::parse(&s.split_whitespace().map(str::to_owned).collect::<Vec<_>>())
    }
    #[test]
    fn purge_and_wait_require_explicit_uninstall() {
        assert_eq!(parse("--resume-deploy").unwrap(), None);
        assert_eq!(parse("--uninstall").unwrap(), Some(Request::default()));
        assert_eq!(
            parse("--uninstall --wait-pid 12345678 --purge-data").unwrap(),
            Some(Request {
                purge_data: true,
                wait_pid: Some(12345678)
            })
        );
        for invalid in [
            "--purge-data",
            "--wait-pid 1",
            "--uninstall --resume-deploy",
            "--uninstall --wait-pid 0",
            "--uninstall --wait-pid",
            "--uninstall --purge-data --purge-data",
        ] {
            assert!(parse(invalid).is_err());
        }
    }
    #[test]
    fn no_destructive_fallback() {
        assert_eq!(decide(false, false), Decision::Unknown);
        assert_eq!(decide(false, true), Decision::Unknown);
        assert_eq!(decide(true, false), Decision::Keep);
        assert_eq!(decide(true, true), Decision::Purge);
    }
}
