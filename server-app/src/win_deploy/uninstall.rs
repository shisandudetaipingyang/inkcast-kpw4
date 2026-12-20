use super::*;
use crate::deploy_core::uninstall::{decide, Decision, Request};

const SCRIPT: &str = include_str!(concat!(env!("OUT_DIR"), "/uninstall-elevated.ps1"));
#[link(name = "user32")]
extern "system" {
    fn MessageBoxW(owner: HWND, text: *const u16, caption: *const u16, flags: u32) -> i32;
}
fn message(text: &str, flags: u32) -> i32 {
    unsafe {
        MessageBoxW(
            ptr::null_mut(),
            to_wide(text).as_ptr(),
            to_wide("InkCast 卸载环境").as_ptr(),
            flags,
        )
    }
}
fn wait_gui(ctx: &Context, pid: u32) -> io::Result<()> {
    let allowed = allowed_apps(ctx);
    ps(&format!(
        r#"
        $p=Get-Process -Id {pid} -ErrorAction SilentlyContinue
        if($p){{
            if($p.Path -notin @({allowed})){{throw 'PID does not belong to this installation'}}
            if(!$p.WaitForExit(30000)){{throw 'GUI exit timeout'}}
        }}"#
    ))?;
    Ok(())
}
fn allowed_apps(ctx: &Context) -> String {
    ["InkCast-Windows.exe", "inkcast-server-windows.exe"]
        .map(|name| ps_quote(&normal(&ctx.dir).join(name).to_string_lossy()))
        .join(",")
}
fn stop_apps(ctx: &Context) -> io::Result<()> {
    let allowed = allowed_apps(ctx);
    let own = std::process::id();
    ps(&format!(
        r#"
        $sid=[Security.Principal.WindowsIdentity]::GetCurrent().User.Value
        foreach ($p in @(Get-Process -Name InkCast-Windows,inkcast-server-windows -ErrorAction SilentlyContinue)) {{
            if ($p.Id -eq {own} -or $p.Path -notin @({allowed})) {{ continue }}
            $proc=Get-CimInstance Win32_Process -Filter ("ProcessId=" + $p.Id)
            if ($proc -and (Invoke-CimMethod -InputObject $proc -MethodName GetOwnerSid).Sid -eq $sid) {{
                if ($p.CloseMainWindow()) {{ [void]$p.WaitForExit(5000) }}
                if (!$p.HasExited) {{
                    $p.Kill()
                    if (!$p.WaitForExit(5000)) {{ throw 'GUI exit timeout' }}
                }}
            }}
        }}"#
    ))?;
    runtime::stop_local_adb(ctx)
}
fn restore(ctx: &Context, st: &InstallState) -> io::Result<()> {
    let path = ctx.profile.join(".wslconfig");
    if path.try_exists()? {
        let text = fs::read_to_string(&path)?;
        match st.wslconfig.restore(&text)? {
            Some(restored) if restored != text => state::atomic_write(&path, restored.as_bytes())?,
            None => fs::remove_file(&path)?,
            _ => {}
        }
    }
    Ok(())
}
fn unregister(ctx: &Context, st: &InstallState) -> io::Result<()> {
    // Re-check immediately before the irreversible action, including after any UAC delay.
    wsl::verify_owned(ctx, st)?;
    checked(wsl_cmd().args(["--unregister", WSL_DISTRO_NAME]))?;
    invalidate_wsl_cache();
    if wsl::registered_path()?.is_some() {
        return Err(io::Error::other("发行版仍在注册表中，保留目录"));
    }
    // WSL owns deletion of the VHD. Never recursively delete unknown sibling files.
    let data = &st.wsl_data_dir;
    if data.try_exists()? {
        if normal(&data.canonicalize()?) != *data || !ctx.known_data().contains(data) {
            return Err(io::Error::other("拒绝清理重定向目录"));
        }
        fs::remove_dir(data).map_err(|e| {
            io::Error::other(format!(
                "发行版已注销，保留非空或不可写目录 {}: {e}",
                data.display()
            ))
        })?;
    }
    fs::remove_file(ctx.state_path())
}
fn cleanup(ctx: &Context, req: Request) -> io::Result<String> {
    if let Some(pid) = req.wait_pid {
        wait_gui(ctx, pid)?;
    }
    let _locks = ctx.lock()?;
    if ctx.dir.join(txn::JOURNAL).try_exists()? {
        return Err(io::Error::other(
            "此目录有未完成的部署事务，请先从原账户恢复部署",
        ));
    }
    let verified = ctx.load().and_then(|s| {
        let st = s.ok_or_else(|| io::Error::other("缺少安装记录"))?;
        if st.pending_resume.is_some() {
            return Err(io::Error::other("仍有待续装任务"));
        }
        wsl::verify_owned(ctx, &st)?;
        Ok(st)
    });
    let mode = decide(verified.is_ok(), req.purge_data);
    let mut st = match verified {
        Ok(st) => st,
        Err(e) => {
            // The exact executable and arguments in this user's HKCU prove this
            // entry independently. Never cancel an outstanding deployment.
            let resume = match ctx.load() {
                Ok(Some(st)) if st.pending_resume.is_some() => "保留待续装任务。".to_string(),
                _ => match ctx.run_once(false) {
                    Ok(()) => "已检查 RunOnce，仅清理与当前程序完全匹配的续装命令。".into(),
                    Err(err) => format!("RunOnce 清理失败：{err}。"),
                },
            };
            let reason = format!(
                "未确认资源归属：{e}。已跳过进程、WSL、用户配置、数据目录与共享资源清理。{resume}"
            );
            if req.purge_data {
                return Err(io::Error::other(format!("未完成完全卸载。{reason}")));
            }
            return Ok(reason);
        }
    };
    if mode == Decision::Purge {
        let prompt = format!(
            "将永久删除 {} 的全部数据，包括登录信息和书架。\n目录 {}\n此操作不可撤销。确认完全卸载？",
            st.wsl_distro, st.wsl_data_dir.display()
        );
        // Yes/No, warning icon, default No.
        if message(&prompt, 0x134) != 6 {
            return Err(io::Error::other("用户取消，未清除数据"));
        }
        wsl::verify_owned(ctx, &st)?;
    }
    stop_apps(ctx)?;
    wsl::terminate(ctx, &st)?;
    let mut errors = Vec::new();
    if let Err(e) = ctx.run_once(false) {
        errors.push(format!("清理 RunOnce: {e}"));
    }
    if let Err(e) = restore(ctx, &st) {
        errors.push(format!("还原 .wslconfig: {e}"));
    }
    if !errors.is_empty() {
        return Err(io::Error::other(errors.join("\n")));
    }
    if st.registered {
        let rc = elevated(
            ptr::null_mut(),
            SCRIPT,
            &format!("-TargetUserSid {}", ctx.sid),
        )?;
        if rc != 0 {
            return Err(io::Error::other(format!(
                "共享资源清理失败 ({rc})，请检查并修复 machine-state.json 后重试。阅读数据已保留。"
            )));
        }
        st.registered = false;
        st.wslconfig = Default::default();
        ctx.save(&st)?;
    }
    if mode == Decision::Purge {
        unregister(ctx, &st)?;
        Ok("已清除本实例的发行版与阅读数据。".into())
    } else {
        Ok("已停止本实例并还原环境。已保留发行版、登录信息与书架。".into())
    }
}

pub fn spawn_gui_uninstall(purge_data: bool) -> io::Result<()> {
    let exe = std::env::current_exe()?;
    let pid = std::process::id().to_string();
    let mut cmd = Command::new(exe);
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.arg("--uninstall").arg("--wait-pid").arg(pid);
    if purge_data {
        cmd.arg("--purge-data");
    }
    cmd.spawn()?;
    Ok(())
}

pub fn run_uninstall_cli(request: Request) -> i32 {
    match Context::new().and_then(|ctx| cleanup(&ctx, request)) {
        Ok(report) => {
            println!("{report}");
            message(&report, 0x40);
            0
        }
        Err(e) => {
            eprintln!("{e}");
            message(&e.to_string(), 0x10);
            1
        }
    }
}
