use super::*;
use crate::deploy_core::ownership;
use std::io::Write;
use std::process::Stdio;

pub(super) fn registered_path() -> io::Result<Option<PathBuf>> {
    let path = ps(r#"$k='HKCU:\Software\Microsoft\Windows\CurrentVersion\Lxss'
if(Test-Path $k){Get-ChildItem $k | Where-Object {$_.GetValue('DistributionName') -eq 'InkCast-Redroid'} | ForEach-Object {$_.GetValue('BasePath')}}"#)?;
    if path.is_empty() {
        return Ok(None);
    }
    let path = normal(Path::new(&path));
    if !path.is_absolute() || normal(&path.canonicalize()?) != path {
        return Err(io::Error::other("发行版注册目录无效或存在重定向"));
    }
    Ok(Some(path))
}
fn shell(script: &str) -> io::Result<String> {
    checked(wsl_cmd().args(["-d", WSL_DISTRO_NAME, "--", "/bin/sh", "-c", script]))
}
fn write_guest(path: &str, data: &[u8]) -> io::Result<()> {
    // Paths are fixed internal constants. Data is piped, never interpolated into a script.
    let command=format!("set -eu; umask 022; f='{path}'; test ! -L \"$f\"; tmp=$(mktemp \"$f.XXXXXX\"); cat > \"$tmp\"; chmod 644 \"$tmp\"; mv -f \"$tmp\" \"$f\"");
    let mut child = wsl_cmd()
        .args(["-d", WSL_DISTRO_NAME, "--", "/bin/sh", "-c", &command])
        .stdin(Stdio::piped())
        .spawn()?;
    let result = child.stdin.take().unwrap().write_all(data);
    let status = child.wait()?;
    result?;
    if !status.success() {
        return Err(io::Error::other(format!("WSL 写入失败 {path}")));
    }
    Ok(())
}
fn marker() -> io::Result<String> {
    shell("if test -e /opt/inkcast/instance-id; then cat /opt/inkcast/instance-id; fi")
}
pub(super) fn verify_owned(ctx: &Context, st: &InstallState) -> io::Result<()> {
    let path = registered_path()?.ok_or_else(|| io::Error::other("未找到目标 WSL 发行版"))?;
    if !st.provisioned
        || path != st.wsl_data_dir
        || !ownership::owned(st, &ctx.sid, &path, &marker()?)
    {
        return Err(io::Error::other("WSL 发行版归属不匹配，已跳过操作"));
    }
    Ok(())
}
pub(super) fn configure(ctx: &Context, st: &mut InstallState) -> io::Result<()> {
    let file = ctx.profile.join(".wslconfig");
    let exists = file.try_exists()?;
    let text = if exists {
        fs::read_to_string(&file)?
    } else {
        String::new()
    };
    if st.wslconfig.managed_keys.is_empty() {
        st.wslconfig.created = !exists;
    }
    let kernel = st.kernel_path.to_string_lossy().replace('\\', r"\\");
    let updated = st.wslconfig.merge(&text, &kernel)?;
    let kernel_changed = !text.lines().any(|l| {
        l.split_once('=')
            .is_some_and(|(k, v)| k.trim().eq_ignore_ascii_case("kernel") && v.trim() == kernel)
    });
    if updated != text {
        let running = if kernel_changed {
            checked(wsl_cmd().args(["--list", "--running", "--quiet"]))?
        } else {
            String::new()
        };
        let restart = !running.is_empty();
        if running
            .lines()
            .any(|n| !n.trim().eq_ignore_ascii_case(WSL_DISTRO_NAME))
        {
            let yes=ps("Add-Type -AssemblyName System.Windows.Forms; [Windows.Forms.MessageBox]::Show('切换内核需要重启当前用户的全部 WSL 发行版。请保存工作。是否现在继续？','InkCast','YesNo','Warning')")?;
            if yes != "Yes" {
                return Err(io::Error::other("已取消重启 WSL，请保存工作后重试"));
            }
        }
        ctx.save(st)?;
        state::atomic_write(&file, updated.as_bytes())?;
        if restart {
            // Do not terminate a same-name, unverified distribution.
            if running
                .lines()
                .all(|s| s.trim().eq_ignore_ascii_case(WSL_DISTRO_NAME))
            {
                if st.provisioned {
                    terminate(ctx, st)?;
                } else {
                    return Err(io::Error::other("请手动重启 WSL 后继续迁移"));
                }
            } else {
                checked(wsl_cmd().arg("--shutdown"))?;
            }
        }
    }
    if !st.provisioned {
        st.pending_resume.as_mut().unwrap().completed_phase = Completed::Configured;
    }
    ctx.save(st)
}
fn migrate_runtime_if_needed() -> io::Result<()> {
    let raw=shell("if test -e /opt/inkcast/runtime-version.json; then cat /opt/inkcast/runtime-version.json; fi")?;
    if !raw.is_empty() && serde_json::from_str::<state::RuntimeVersion>(&raw)?.config_version >= 2 {
        return Ok(());
    }
    let mut config: serde_json::Value =
        serde_json::from_str(&shell("cat /opt/inkcast/bundle/config.json")?)?;
    let args = config["process"]["args"]
        .as_array_mut()
        .ok_or_else(|| io::Error::other("WSL OCI 配置无效"))?;
    for arg in [
        "androidboot.redroid_fps=12",
        "persist.logd.size=128K",
        "dalvik.vm.heapstartsize=16m",
        "dalvik.vm.heapgrowthlimit=192m",
        "dalvik.vm.heapsize=384m",
        "dalvik.vm.heaptargetutilization=0.75",
        "ro.surface_flinger.max_frame_buffer_acquired_buffers=2",
    ] {
        let key = arg.split_once('=').unwrap().0;
        args.retain(|a| {
            a.as_str()
                .and_then(|s| s.split_once('='))
                .is_none_or(|(k, _)| k != key)
        });
        args.push(arg.into());
    }
    write_guest(
        "/opt/inkcast/bundle/config.json",
        &serde_json::to_vec_pretty(&config)?,
    )?;
    write_guest(
        "/opt/inkcast/runtime-version.json",
        br#"{"config_version":2}"#,
    )
}
pub(super) fn provision(ctx: &Context, st: &mut InstallState) -> io::Result<()> {
    if registered_path()?.is_none() {
        if st.provisioned {
            return Err(io::Error::other("已登记的 WSL 发行版丢失，拒绝覆盖数据"));
        }
        fs::create_dir_all(&st.wsl_data_dir)?;
        if normal(&st.wsl_data_dir.canonicalize()?) != st.wsl_data_dir
            || fs::read_dir(&st.wsl_data_dir)?.next().is_some()
        {
            return Err(io::Error::other("WSL 导入目录不为空或存在重定向"));
        }
        checked(
            wsl_cmd()
                .args(["--import", WSL_DISTRO_NAME])
                .arg(&st.wsl_data_dir)
                .arg(runtime_dir().join(ROOTFS))
                .args(["--version", "2"]),
        )?;
        invalidate_wsl_cache();
    }
    let path = registered_path()?.ok_or_else(|| io::Error::other("无法核验 WSL 注册目录"))?;
    if path != st.wsl_data_dir {
        return Err(io::Error::other("WSL 数据目录不匹配"));
    }
    let id = marker()?;
    if id.is_empty() && !st.provisioned {
        let layout=shell("test -f /opt/inkcast/start-redroid.sh && test -f /opt/inkcast/bundle/config.json && test -d /opt/inkcast/data && test ! -L /opt/inkcast/data").is_ok();
        if !ownership::legacy_allowed(&ctx.sid, &st.owner_sid, &path, &ctx.known_data(), layout) {
            return Err(io::Error::other("无法确认旧版归属，暂停迁移"));
        }
        let old=shell("if test -e /opt/inkcast/data/.inkcast_instance_id; then cat /opt/inkcast/data/.inkcast_instance_id; fi")?;
        if !old.is_empty() && old != st.instance_id {
            return Err(io::Error::other("Android 数据目录已有其他实例标记"));
        }
        write_guest("/opt/inkcast/instance-id", st.instance_id.as_bytes())?;
    } else if id != st.instance_id {
        return Err(io::Error::other("WSL 实例标记不匹配"));
    }
    if !st.provisioned {
        write_guest(
            "/opt/inkcast/data/.inkcast_instance_id",
            st.instance_id.as_bytes(),
        )?;
    }
    migrate_runtime_if_needed()?;
    st.provisioned = true;
    st.pending_resume.as_mut().unwrap().completed_phase = Completed::Imported;
    ctx.save(st)
}

pub(super) fn verified(serial: &str, expected: &str) -> bool {
    let Ok(out) = checked(adb_command().args([
        "-s",
        serial,
        "shell",
        "getprop sys.boot_completed; getprop ro.hardware; cat /data/.inkcast_instance_id",
    ])) else {
        return false;
    };
    let mut lines = out.lines();
    match (lines.next(), lines.next(), lines.next(), lines.next()) {
        (Some(boot), Some(hw), Some(id), None) => ownership::matches_device(boot, hw, id, expected),
        _ => false,
    }
}
fn collect_wsl_redroid_diag() -> String {
    shell("runc state inkcast-redroid 2>&1 || true; tail -n 80 /var/log/redroid-start.log 2>/dev/null || true").unwrap_or_default()
}
pub fn ensure_wsl_redroid_awake(engine: &ServerEngine) -> io::Result<String> {
    let ctx = Context::new()?;
    let st = ctx
        .load()?
        .ok_or_else(|| io::Error::other("请先完成内置环境迁移"))?;
    verify_owned(&ctx, &st)?;
    engine.log("正在唤醒并核验内置 Redroid");
    shell("/opt/inkcast/start-redroid.sh").map_err(|e| {
        io::Error::other(format!(
            "启动 Redroid 失败：{e} {}",
            collect_wsl_redroid_diag()
        ))
    })?;
    let deadline = Instant::now() + Duration::from_secs(40);
    while Instant::now() < deadline {
        for port in [5550, 5555] {
            let addr = SocketAddr::from(([127, 0, 0, 1], port));
            if TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_err() {
                continue;
            }
            let serial = addr.to_string();
            let _ = adb_command().args(["connect", &serial]).output();
            if verified(&serial, &st.instance_id) {
                apk::ensure_adb_keyboard(&serial)?;
                return Ok(serial);
            }
        }
        std::thread::sleep(Duration::from_millis(800));
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        format!(
            "没有身份匹配的 Redroid 设备。{}",
            collect_wsl_redroid_diag()
        ),
    ))
}
pub(super) fn terminate(ctx: &Context, st: &InstallState) -> io::Result<()> {
    verify_owned(ctx, st)?;
    shell("/opt/inkcast/stop-redroid.sh")?;
    checked(wsl_cmd().args(["--terminate", WSL_DISTRO_NAME]))?;
    Ok(())
}
pub fn stop_wsl_redroid_graceful() -> io::Result<()> {
    let ctx = Context::new()?;
    let _locks = ctx.lock()?;
    let st = ctx
        .load()?
        .ok_or_else(|| io::Error::other("缺少安装记录，已跳过停止发行版"))?;
    terminate(&ctx, &st)
}
