use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

fn newest_mtime(path: &Path) -> Option<SystemTime> {
    if path.is_file() {
        return fs::metadata(path).ok().and_then(|m| m.modified().ok());
    }
    let mut best: Option<SystemTime> = None;
    if let Ok(entries) = fs::read_dir(path) {
        for ent in entries.flatten() {
            let p = ent.path();
            if p.file_name().and_then(|n| n.to_str()) == Some("build") {
                continue;
            }
            if let Some(t) = newest_mtime(&p) {
                if best.map(|b| t > b).unwrap_or(true) {
                    best = Some(t);
                }
            }
        }
    }
    best
}

fn copy_lf_normalized(src: &Path, dst: &Path) {
    let raw = fs::read_to_string(src)
        .unwrap_or_else(|e| panic!("failed to read {}: {}", src.display(), e));
    let normalized = raw.replace("\r\n", "\n").replace('\r', "");
    fs::write(dst, normalized)
        .unwrap_or_else(|e| panic!("failed to write {}: {}", dst.display(), e));
}

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let root = manifest_dir.parent().unwrap().to_path_buf();
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());

    let agent_src = root.join("android-agent/InkcastAgent.java");
    let agent_build_sh = root.join("android-agent/build.sh");
    let agent_jar = root.join("android-agent/build/inkcast-agent.jar");
    let debloat_list = root.join("deploy/config/redroid-debloat.txt");
    let fanqie_domains = root.join("deploy/config/fanqie-domains.txt");
    let win_setup_ps1 = root.join("deploy/windows/setup-elevated.ps1");
    let win_uninstall_elevated_ps1 = root.join("deploy/windows/uninstall-elevated.ps1");
    let win_uninstall_ps1 = root.join("deploy/windows/uninstall.ps1");

    let kpw4_arm = root.join("client-kpw4/build/arm/inkcast-kpw4-arm");
    let kpw4_probe = root.join("client-kpw4/build/arm/kpw4-probe-arm");
    let kpw4_start_sh = root.join("client-kpw4/kual/bin/start-inkcast.sh");
    let kpw4_config_xml = root.join("client-kpw4/kual/config.xml");
    let kpw4_menu_json = root.join("client-kpw4/kual/menu.json");

    let kpw4_src_dir = root.join("client-kpw4/src");
    let proto_dir = root.join("proto");
    for p in [
        &agent_src,
        &agent_build_sh,
        &debloat_list,
        &fanqie_domains,
        &win_setup_ps1,
        &win_uninstall_elevated_ps1,
        &win_uninstall_ps1,
        &kpw4_start_sh,
        &kpw4_config_xml,
        &kpw4_menu_json,
        &kpw4_arm,
        &kpw4_probe,
        &kpw4_src_dir,
        &proto_dir,
    ] {
        println!("cargo:rerun-if-changed={}", p.display());
    }

    println!("cargo:rerun-if-env-changed=INKCAST_USE_PREBUILT");
    let use_prebuilt = env::var("INKCAST_USE_PREBUILT").ok().as_deref() == Some("1");
    let host_windows = cfg!(target_os = "windows");

    let need_agent_build = if !agent_jar.is_file() {
        true
    } else if use_prebuilt || host_windows {
        false
    } else {
        match (fs::metadata(&agent_src), fs::metadata(&agent_jar)) {
            (Ok(sm), Ok(jm)) => sm.modified().ok() > jm.modified().ok(),
            _ => true,
        }
    };
    if need_agent_build {
        if host_windows {
            panic!(
                "missing prebuilt {} (build android-agent on Linux/CI first or place inkcast-agent.jar there)",
                agent_jar.display()
            );
        }
        let status = Command::new("bash")
            .arg(&agent_build_sh)
            .status()
            .expect("failed to execute android-agent/build.sh");
        assert!(status.success(), "android-agent/build.sh failed");
    }

    let need_kpw4_build = if !kpw4_arm.is_file() || !kpw4_probe.is_file() {
        true
    } else if use_prebuilt || host_windows {
        false
    } else {
        let src_newest = [newest_mtime(&kpw4_src_dir), newest_mtime(&proto_dir)]
            .into_iter()
            .flatten()
            .max();
        let bin_oldest = [
            fs::metadata(&kpw4_arm).ok().and_then(|m| m.modified().ok()),
            fs::metadata(&kpw4_probe).ok().and_then(|m| m.modified().ok()),
        ]
        .into_iter()
        .flatten()
        .min();
        match (src_newest, bin_oldest) {
            (Some(s), Some(b)) => s > b,
            _ => false,
        }
    };
    if need_kpw4_build {
        if host_windows {
            panic!(
                "missing prebuilt Kindle ARMv7 binaries ({} / {}); build client-kpw4 on Linux/CI first",
                kpw4_arm.display(),
                kpw4_probe.display()
            );
        }
        let status = Command::new("make")
            .args(["-C", root.join("client-kpw4").to_str().unwrap(), "all"])
            .status()
            .expect("failed to build client-kpw4");
        assert!(status.success(), "client-kpw4 build failed");
    }

    fs::copy(&agent_jar, out_dir.join("inkcast-agent.jar"))
        .expect("failed to copy inkcast-agent.jar into OUT_DIR");
    copy_lf_normalized(&debloat_list, &out_dir.join("redroid-debloat.txt"));
    copy_lf_normalized(&fanqie_domains, &out_dir.join("fanqie-domains.txt"));
    // Preserve exact UTF-8 BOM + CRLF bytes for embedded PowerShell scripts
    fs::copy(&win_setup_ps1, out_dir.join("setup-elevated.ps1"))
        .expect("failed to copy setup-elevated.ps1 into OUT_DIR");
    fs::copy(
        &win_uninstall_elevated_ps1,
        out_dir.join("uninstall-elevated.ps1"),
    )
    .expect("failed to copy uninstall-elevated.ps1 into OUT_DIR");
    fs::copy(&win_uninstall_ps1, out_dir.join("uninstall.ps1"))
        .expect("failed to copy uninstall.ps1 into OUT_DIR");
    fs::copy(&kpw4_arm, out_dir.join("inkcast-kpw4-arm"))
        .expect("failed to copy inkcast-kpw4-arm into OUT_DIR");
    fs::copy(&kpw4_probe, out_dir.join("kpw4-probe-arm"))
        .expect("failed to copy kpw4-probe-arm into OUT_DIR");
    copy_lf_normalized(&kpw4_start_sh, &out_dir.join("start-inkcast.sh"));
    copy_lf_normalized(&kpw4_config_xml, &out_dir.join("config.xml"));
    copy_lf_normalized(&kpw4_menu_json, &out_dir.join("menu.json"));

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_else(|_| "linux".to_string());
    if target_os == "windows" {
        // Native zero-crate Win32 GUI subsystem (Microsoft YaHei UI, no black console popup)
        println!("cargo:rustc-link-lib=user32");
        println!("cargo:rustc-link-lib=gdi32");
        println!("cargo:rustc-link-lib=kernel32");
        println!("cargo:rustc-link-lib=ws2_32");
        println!("cargo:rustc-link-lib=bcrypt");
        println!("cargo:rustc-link-lib=shell32");
        println!("cargo:rustc-link-lib=comdlg32");
        let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
        if target_env == "msvc" {
            println!("cargo:rustc-link-arg=/SUBSYSTEM:WINDOWS");
            println!("cargo:rustc-link-arg=/ENTRY:mainCRTStartup");
        } else {
            println!("cargo:rustc-link-arg=-Wl,--subsystem,windows");
        }
    } else {
        // Link directly to system GTK4 runtime shared objects across x86_64/ARM64/Debian/Fedora/Arch
        println!("cargo:rustc-link-arg=-Wl,--as-needed");
        for dir in [
            "/usr/lib/x86_64-linux-gnu",
            "/usr/lib/aarch64-linux-gnu",
            "/usr/lib64",
            "/usr/lib",
        ] {
            if std::path::Path::new(dir).is_dir() {
                println!("cargo:rustc-link-arg=-L{}", dir);
            }
        }
        println!("cargo:rustc-link-arg=-l:libgtk-4.so.1");
        println!("cargo:rustc-link-arg=-l:libgio-2.0.so.0");
        println!("cargo:rustc-link-arg=-l:libgobject-2.0.so.0");
        println!("cargo:rustc-link-arg=-l:libglib-2.0.so.0");
    }
}
