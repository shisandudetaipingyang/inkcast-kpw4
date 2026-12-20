use super::*;
fn windows_bundle_url() -> String {
    let candidate = std::env::var("INKCAST_WINDOWS_BUNDLE_URL").unwrap_or_default();
    if candidate.starts_with("https://github.com/shisandudetaipingyang/inkcast-kpw4/releases/")
        && candidate.ends_with("InkCast-Windows-Offline.zip")
    {
        candidate
    } else {
        WINDOWS_BUNDLE_URL.to_string()
    }
}

use crate::deploy_core::{
    download_meta::{self, DownloadMeta},
    state::DownloadProgress,
};
use std::os::windows::ffi::OsStrExt;
use std::process::Stdio;

extern "system" {
    fn GetDiskFreeSpaceExW(
        path: *const u16,
        free: *mut u64,
        total: *mut u64,
        total_free: *mut u64,
    ) -> i32;
    fn GetVolumePathNameW(path: *const u16, root: *mut u16, len: u32) -> i32;
    fn GetVolumeNameForVolumeMountPointW(root: *const u16, name: *mut u16, len: u32) -> i32;
}
fn volume(path: &Path) -> io::Result<(Vec<u16>, u64)> {
    let existing = path
        .ancestors()
        .find(|p| p.is_dir())
        .ok_or_else(|| io::Error::other("数据卷不可用"))?;
    let name: Vec<u16> = existing.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut root = vec![0u16; 32768];
    let mut id = vec![0u16; 128];
    let mut free = 0u64;
    // All buffers remain allocated through these synchronous Win32 calls.
    unsafe {
        if GetVolumePathNameW(name.as_ptr(), root.as_mut_ptr(), root.len() as u32) == 0
            || GetVolumeNameForVolumeMountPointW(root.as_ptr(), id.as_mut_ptr(), id.len() as u32)
                == 0
            || GetDiskFreeSpaceExW(name.as_ptr(), &mut free, ptr::null_mut(), ptr::null_mut()) == 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok((id, free))
}
pub(super) fn preflight(
    ctx: &Context,
    data: &Path,
    download: bool,
    import: bool,
) -> io::Result<()> {
    let version = ps("(Get-CimInstance Win32_OperatingSystem).BuildNumber")?;
    if version.parse::<u32>().unwrap_or(0) < 19041 {
        return Err(io::Error::other("需要 Windows 10 2004 (19041) 或更新版本"));
    }
    let (a, x) = volume(&ctx.dir)?;
    let (b, y) = volume(data)?;
    download_meta::check_space(x, y, a == b, download, import)
        .map_err(|e| io::Error::other(format!("{e} ({} / {})", ctx.dir.display(), data.display())))
}

pub(super) fn manifest() -> io::Result<DownloadMeta> {
    let url = windows_bundle_url();
    let base = url.rsplit_once('/').unwrap().0;
    let sums = ps(&format!(
        "[Net.ServicePointManager]::SecurityProtocol=[Net.SecurityProtocolType]::Tls12; $response=Invoke-WebRequest -UseBasicParsing -TimeoutSec 45 -Uri {}; if ($response.Content -is [byte[]]) {{ [Text.Encoding]::UTF8.GetString($response.Content) }} else {{ $response.Content }}",
        ps_quote(&format!("{base}/SHA256SUMS.txt"))
    ))?;
    let expected_sha256 = download_meta::checksum(&sums, "InkCast-Windows-Offline.zip")?;
    Ok(DownloadMeta {
        url,
        expected_sha256,
    })
}
fn transfer(
    engine: &ServerEngine,
    path: &Path,
    meta: &DownloadMeta,
    attempt: u8,
) -> io::Result<()> {
    let offset = path.metadata().map_or(0, |m| m.len());
    let curl = system32().join("curl.exe");
    let mut cmd = if curl.is_file() {
        let mut c = Command::new(curl);
        c.creation_flags(CREATE_NO_WINDOW).args([
            "-fsSL",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--connect-timeout",
            "25",
            "--max-time",
            "1800",
            "--write-out",
            "%{http_code}",
        ]);
        if offset > 0 {
            c.args(["-C", "-"]);
        }
        c.arg("-o").arg(path).arg(&meta.url);
        c
    } else {
        let mut c = ps_cmd();
        c.env("INKCAST_PART", path)
            .env("INKCAST_URL", &meta.url)
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                include_str!("transfer.ps1"),
            ]);
        c
    };
    let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
    while child.try_wait()?.is_none() {
        engine.set_download_progress(DownloadProgress {
            downloaded_bytes: path.metadata().map_or(0, |m| m.len()),
            total_bytes: None,
            attempt,
            max_attempts: 3,
        });
        std::thread::sleep(Duration::from_millis(250));
    }
    let result = child.wait_with_output()?;
    let status = decode_wsl_output(&result.stdout).trim().parse::<u16>().ok();
    if offset > 0
        && (!meta.resume(Some(meta), offset, status)
            || matches!(result.status.code(), Some(33 | 36)))
    {
        fs::remove_file(path)?;
        return Err(io::Error::other("服务器拒绝断点续传，将重新下载"));
    }
    if !result.status.success() {
        return Err(io::Error::other(format!("下载中断，HTTP {status:?}")));
    }
    Ok(())
}
pub(super) fn stage(engine: &ServerEngine, dir: &Path, meta: &DownloadMeta) -> io::Result<PathBuf> {
    fs::create_dir_all(dir)?;
    if dir.canonicalize()? != dir {
        return Err(io::Error::other("不允许暂存目录重定向"));
    }
    let info = dir.join("download.meta");
    let part = dir.join("runtime.zip.part");
    let previous = state::read::<DownloadMeta>(&info).unwrap_or(None);
    if part.try_exists()? && !meta.resume(previous.as_ref(), part.metadata()?.len(), None) {
        fs::remove_file(&part)?;
    }
    state::save(&info, meta)?;
    engine.set_stage(DeploymentState::Downloading, "下载 Windows 离线包");
    for attempt in 1..=3 {
        match transfer(engine, &part, meta, attempt) {
            Ok(()) => break,
            Err(e) if attempt < 3 => engine.log(format!("{e}，正在重试")),
            Err(e) => return Err(e),
        }
    }
    engine.set_stage(DeploymentState::Verifying, "校验 SHA-256");
    if download_meta::digest(fs::File::open(&part)?)? != meta.expected_sha256 {
        fs::remove_file(part)?;
        return Err(io::Error::other("离线包 SHA-256 校验失败"));
    }
    engine.set_stage(DeploymentState::Extracting, "同盘解压和校验运行时");
    let extract = dir.join("extract");
    if extract.try_exists()? {
        fs::remove_dir_all(&extract)?;
    }
    ps(&format!("Add-Type -AssemblyName System.IO.Compression.FileSystem; [IO.Compression.ZipFile]::ExtractToDirectory({},{})",ps_quote(&normal(&part).to_string_lossy()),ps_quote(&normal(&extract).to_string_lossy())))?;
    let new = [
        extract.join("runtime"),
        extract.join("InkCast-Windows-Offline/runtime"),
    ]
    .into_iter()
    .find(|p| runtime::complete(p))
    .ok_or_else(|| io::Error::other("离线包缺少必需文件"))?;
    state::save(
        &new.join("runtime-version.json"),
        &serde_json::json!({"config_version":2,"bundle_sha256":meta.expected_sha256}),
    )?;
    Ok(new)
}
