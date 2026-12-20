use super::*;
pub(super) fn ensure_adb_keyboard(ser: &str) -> io::Result<()> {
    let adbkb = runtime_dir().join("ADBKeyboard.apk");
    if !adbkb.is_file() {
        return Ok(());
    }
    let has_kb = adb_command()
        .args(["-s", ser, "shell", "pm path com.android.adbkeyboard"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).contains("package:"))
        .unwrap_or(false);
    if !has_kb {
        let out = adb_command()
            .args(["-s", ser, "install", "-r", &adbkb.display().to_string()])
            .output()?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(io::Error::other(if err.is_empty() {
                "ADBKeyboard 安装失败".to_string()
            } else {
                err
            }));
        }
    }
    let verified = adb_command()
        .args(["-s", ser, "shell", "pm path com.android.adbkeyboard"])
        .output()
        .map(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).contains("package:"))
        .unwrap_or(false);
    if !verified {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "ADBKeyboard 安装后未检测到 com.android.adbkeyboard",
        ));
    }
    Ok(())
}

fn install_fanqie_apk(engine: &ServerEngine, ser: &str, apk: &Path) -> io::Result<()> {
    if !engine.cfg.adb_serial_explicit && managed_install() {
        let st = Context::new()?
            .load()?
            .ok_or_else(|| io::Error::other("缺少安装记录"))?;
        if !wsl::verified(ser, &st.instance_id) {
            return Err(io::Error::other("安装前设备身份已变化"));
        }
    }
    engine.log(format!(
        "正在安装番茄小说 {} ...",
        apk.file_name().and_then(|s| s.to_str()).unwrap_or("APK")
    ));
    let out = adb_command()
        .args(["-s", ser, "install", "-r", &apk.display().to_string()])
        .output()?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        return Err(io::Error::other(if err.is_empty() { stdout } else { err }));
    }
    let verified = adb_command()
        .args(["-s", ser, "shell", "pm path com.dragon.read"])
        .output()
        .map(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).contains("package:"))
        .unwrap_or(false);
    if !verified {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "安装后的 APK 未检测到 com.dragon.read",
        ));
    }
    engine.fanqie_installed.store(true, Ordering::Release);
    let _ = adb_command()
        .args([
            "-s",
            ser,
            "shell",
            "cmd deviceidle whitelist +com.dragon.read >/dev/null 2>&1 || true; \
             COMP=$(cmd package resolve-activity --brief com.dragon.read 2>/dev/null | tail -n 1); \
             case \"$COMP\" in com.dragon.read/*) ;; *) COMP='com.dragon.read/.pages.splash.SplashActivity' ;; esac; \
             am start -n \"$COMP\" -f 0x10200000 >/dev/null 2>&1 || true",
        ])
        .output();
    let _=adb_command().args(["-s",ser,"shell","nohup sh -c 'cmd package compile -m speed-profile com.dragon.read >/dev/null 2>&1' >/dev/null 2>&1 &"]).output();
    engine.log("✓ 番茄小说已安装到 Redroid 并启动");
    Ok(())
}

fn download_fanqie_apk_blocking(engine: &ServerEngine) -> io::Result<PathBuf> {
    engine.log("正在从番茄小说官网获取安装包");
    let dst = std::env::temp_dir().join(format!("inkcast-{}.apk", state::random_id()?));
    let result = checked(
        ps_cmd()
            .env("INKCAST_APK_FILE", &dst)
            .env(
                "INKCAST_ALLOWED",
                crate::engine::fanqie_allowed_domain_regex(),
            )
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                include_str!("fanqie.ps1"),
            ]),
    );
    match result {
        Ok(url)
            if crate::deploy_core::apk_policy::allowed_https(&url) && dst.metadata()?.len() > 0 =>
        {
            Ok(dst)
        }
        other => {
            let _ = fs::remove_file(&dst);
            Err(other
                .err()
                .unwrap_or_else(|| io::Error::other("番茄下载地址无效")))
        }
    }
}
pub(super) fn ensure_bundled_fanqie(
    hwnd: HWND,
    engine: &ServerEngine,
    ser: &str,
) -> io::Result<()> {
    let installed = adb_command()
        .args(["-s", ser, "shell", "pm path com.dragon.read"])
        .output()
        .map(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).contains("package:"))
        .unwrap_or(false);
    if installed {
        engine.log("已检测到番茄小说，跳过离线安装");
        return Ok(());
    }

    let bundled = runtime_dir().join("fanqie.apk");
    if bundled.is_file() {
        return install_fanqie_apk(engine, ser, &bundled);
    }
    let downloaded = match download_fanqie_apk_blocking(engine) {
        Ok(path) => path,
        Err(e) => {
            engine.log(format!("自动下载失败，请选择本地 APK: {e}"));
            let apk = pick_apk_file_dialog(hwnd).ok_or(e)?;
            return install_fanqie_apk(engine, ser, &apk);
        }
    };
    let result = install_fanqie_apk(engine, ser, &downloaded);
    let _ = fs::remove_file(&downloaded);
    result
}

#[link(name = "user32")]
extern "system" {
    fn MessageBoxW(owner: HWND, text: *const u16, caption: *const u16, flags: u32) -> i32;
}

/// Download official Fanqie Novel APK first; only fall back to local `.apk` picker on download failure.
pub fn install_fanqie_auto_with_fallback_async(engine: Arc<ServerEngine>, hwnd_raw: usize) {
    static DL_LOCK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if DL_LOCK.swap(true, Ordering::SeqCst) {
        engine.log("已在下载番茄小说安装包，请稍候...");
        return;
    }
    std::thread::spawn(move || {
        struct ResetFlag(&'static std::sync::atomic::AtomicBool);
        impl Drop for ResetFlag {
            fn drop(&mut self) {
                self.0.store(false, Ordering::SeqCst);
            }
        }
        let _dl_guard = ResetFlag(&DL_LOCK);
        match download_fanqie_apk_blocking(&engine) {
            Ok(dst) => {
                if let Err(e) = install_manual(&engine, &dst) {
                    engine.log(format!("✗ 安装番茄小说失败: {}", e));
                }
                let _ = fs::remove_file(&dst);
            }
            Err(e) => {
                engine.log(format!("✗ 自动下载失败: {}", e));
                let prompt = to_wide(&format!(
                    "自动从番茄官网下载失败：\n{e}\n\n是否选择电脑里已有的番茄小说 .apk 文件进行本地安装？"
                ));
                let cap = to_wide("安装番茄小说（本地兜底）");
                // MB_YESNO (0x04) | MB_ICONWARNING (0x30) -> IDYES == 6
                let ans = unsafe { MessageBoxW(hwnd_raw as HWND, prompt.as_ptr(), cap.as_ptr(), 0x34) };
                if ans == 6 {
                    if let Some(apk) = pick_apk_file_dialog(hwnd_raw as HWND) {
                        if let Err(err) = install_manual(&engine, &apk) {
                            engine.log(format!("✗ 安装番茄小说失败: {}", err));
                        }
                    }
                }
            }
        }
    });
}

fn install_manual(engine: &ServerEngine, apk: &Path) -> io::Result<()> {
    let serial = engine.current_adb_serial();
    if !engine.cfg.adb_serial_explicit && managed_install() {
        let ctx = Context::new()?;
        let st = ctx
            .load()?
            .ok_or_else(|| io::Error::other("缺少部署记录"))?;
        wsl::verify_owned(&ctx, &st)?;
        if !wsl::verified(&serial, &st.instance_id) {
            return Err(io::Error::other("设备标记不符"));
        }
    }
    install_fanqie_apk(engine, &serial, apk)
}
