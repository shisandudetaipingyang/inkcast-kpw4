use super::*;
use crate::deploy_core::{
    download_meta,
    state::{Binding, PendingResume},
    txn::{Phase, Transaction, BACKUP, JOURNAL, STAGE},
};

const REQUIRED: [&str; 6] = [
    ROOTFS,
    KERNEL,
    "adb.exe",
    "AdbWinApi.dll",
    "AdbWinUsbApi.dll",
    "ADBKeyboard.apk",
];
pub(super) fn complete(dir: &Path) -> bool {
    REQUIRED.iter().all(|n| {
        dir.join(n)
            .metadata()
            .is_ok_and(|m| m.is_file() && m.len() > 0)
    }) && state::read::<state::RuntimeVersion>(&dir.join("runtime-version.json"))
        .is_ok_and(|v| v.is_none_or(|v| v.config_version == 2))
}

fn offline_version(dir: &Path) -> io::Result<String> {
    let mut buf = Vec::new();
    for name in REQUIRED {
        let digest = download_meta::digest(fs::File::open(dir.join(name))?)?;
        buf.extend(digest.as_bytes());
    }
    download_meta::digest(buf.as_slice())
}

pub(super) fn stop_local_adb(ctx: &Context) -> io::Result<()> {
    let path = normal(&ctx.dir).join("runtime").join("adb.exe");
    let exe = ps_quote(&path.to_string_lossy());
    ps(&format!(
        r#"
        $sid=[Security.Principal.WindowsIdentity]::GetCurrent().User.Value
        foreach ($p in @(Get-Process -Name adb -ErrorAction SilentlyContinue)) {{
            if ($p.Path -ne {exe}) {{ continue }}
            $proc=Get-CimInstance Win32_Process -Filter ("ProcessId=" + $p.Id)
            if ($proc -and (Invoke-CimMethod -InputObject $proc -MethodName GetOwnerSid).Sid -eq $sid) {{
                $p.Kill()
                if (!$p.WaitForExit(5000)) {{ throw 'ADB exit timeout' }}
            }}
        }}
        "#,
    ))?;
    Ok(())
}

pub(super) fn finish(ctx: &Context, st: &mut InstallState, tx: &Transaction) -> io::Result<()> {
    tx.authorize(&ctx.dir, &ctx.sid, receipt(st))?;
    if tx.phase != Phase::Committed {
        return Err(io::Error::other("尚未提交"));
    }
    st.last_commit = Some(tx.binding.clone());
    st.pending_resume = None;
    ctx.save(st)?;
    ctx.run_once(false)?;
    tx.cleanup()
}
fn receipt(st: &InstallState) -> Option<&Binding> {
    st.pending_resume
        .as_ref()
        .map(|p| &p.binding)
        .or(st.last_commit.as_ref())
}

pub(super) fn prepare(
    engine: &ServerEngine,
    ctx: &Context,
    st: &mut InstallState,
) -> io::Result<Option<Transaction>> {
    let dir = &ctx.dir;
    let mut recovered = state::read::<Transaction>(&dir.join(JOURNAL))?;
    if let Some(tx) = recovered.as_mut() {
        let proof = if tx.phase == Phase::Committed {
            receipt(st)
        } else {
            st.pending_resume.as_ref().map(|p| &p.binding)
        };
        if tx.recover_interrupted_runtime_txn(dir, &ctx.sid, proof)? == Phase::Committed {
            finish(ctx, st, tx)?;
            return Ok(None);
        }
    } else if let Some(p) = &st.pending_resume {
        if p.binding.owner_sid != ctx.sid
            || p.binding.canonical_install_dir != *dir
            || p.completed_phase != Completed::Prepared
            || dir.join(BACKUP).try_exists()?
        {
            return Err(io::Error::other("缺少匹配的部署事务，保留现场"));
        }
        // Crash between saving the initial user receipt and creating the directory journal.
        let mut tx = Transaction {
            binding: p.binding.clone(),
            phase: Phase::Staging,
            has_backup: false,
        };
        tx.record(Phase::Staging)?;
        recovered = Some(tx);
    }
    let active = dir.join("runtime");
    let staged = dir.join(STAGE);
    let switching = recovered
        .as_ref()
        .is_some_and(|tx| tx.phase == Phase::ActivePendingVerify);
    if switching && !complete(&active) {
        return Err(io::Error::other("待验收运行时不完整，请修复后重试"));
    }
    let download = !complete(&active)
        || recovered
            .as_ref()
            .is_some_and(|tx| tx.phase == Phase::Staging && staged.join("download.meta").exists());
    download::preflight(
        ctx,
        &st.wsl_data_dir,
        download,
        wsl::registered_path()?.is_none(),
    )?;
    if switching {
        let tx = recovered.as_ref().unwrap();
        let version = state::read::<serde_json::Value>(&active.join("runtime-version.json"))?;
        let actual = match version.as_ref().and_then(|v| v["bundle_sha256"].as_str()) {
            Some(hash) => hash.to_owned(),
            None => offline_version(&active)?,
        };
        if actual != tx.binding.target_version {
            return Err(io::Error::other("待续装运行时版本已变化，保留事务和备份"));
        }
        return Ok(recovered);
    }
    if dir.join(BACKUP).try_exists()? {
        return Err(io::Error::other("发现无归属的 runtime.bak，保留备份"));
    }
    let meta = if download {
        Some(download::manifest()?)
    } else {
        None
    };
    let version = match &meta {
        Some(m) => m.expected_sha256.clone(),
        None => match state::read::<serde_json::Value>(&active.join("runtime-version.json"))?
            .as_ref()
            .and_then(|v| v["bundle_sha256"].as_str())
        {
            Some(hash) => hash.to_owned(),
            None => offline_version(&active)?,
        },
    };
    let mut tx = match recovered {
        Some(t) if t.binding.target_version == version => t,
        _ => {
            // A different upstream release invalidates staged bytes, never an active backup.
            let binding = Binding {
                txn_id: state::random_id()?,
                owner_sid: ctx.sid.clone(),
                canonical_install_dir: dir.clone(),
                target_version: version,
            };
            if dir.join(JOURNAL).try_exists()? {
                // Retire the previous, authorized Staging receipt before preparing a new one.
                fs::remove_file(dir.join(JOURNAL))?;
            }
            st.pending_resume = Some(PendingResume {
                binding: binding.clone(),
                completed_phase: Completed::Prepared,
            });
            ctx.save(st)?;
            let mut t = Transaction {
                binding,
                phase: Phase::Staging,
                has_backup: false,
            };
            t.record(Phase::Staging)?;
            t
        }
    };
    if let Some(meta) = meta {
        let new = download::stage(engine, &staged, &meta)?;
        stop_local_adb(ctx)?;
        if let Err(e) = tx.activate(&new) {
            tx.rollback()?;
            return Err(e);
        }
    } else {
        tx.record(Phase::ActivePendingVerify)?;
    }
    Ok(Some(tx))
}
