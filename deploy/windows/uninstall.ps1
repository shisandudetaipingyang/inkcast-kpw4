$ErrorActionPreference = "Continue"

Write-Host "=== InkCast Windows 环境卸载与还原 ===" -ForegroundColor Cyan

# 1. Stop & unregister isolated InkCast-Redroid WSL2 distro (never touches user's other WSL distros)
Write-Host "[1/4] 正在停止并卸载 InkCast-Redroid 安卓容器环境..."
& wsl.exe -d InkCast-Redroid -- /opt/inkcast/stop-redroid.sh 2>$null | Out-Null
& wsl.exe --terminate InkCast-Redroid 2>$null | Out-Null
& wsl.exe --unregister InkCast-Redroid 2>$null | Out-Null

# 2. Remove local app data & RunOnce key
Write-Host "[2/4] 正在清理本地缓存与自动续装项..."
$dataDir = Join-Path $env:LOCALAPPDATA "InkCast"
if (Test-Path $dataDir) {
    Remove-Item -Path $dataDir -Recurse -Force -ErrorAction SilentlyContinue
}
Remove-ItemProperty -Path "HKCU:\Software\Microsoft\Windows\CurrentVersion\RunOnce" -Name "InkCastDeployResume" -ErrorAction SilentlyContinue

# 3. Restore original .wslconfig if we backed it up (or remove ours if none existed before)
Write-Host "[3/4] 正在还原 .wslconfig..."
$wslCfgPath = Join-Path $env:USERPROFILE ".wslconfig"
$wslBakPath = Join-Path $env:USERPROFILE ".wslconfig.inkcast-bak"
if (Test-Path $wslBakPath) {
    Move-Item -Path $wslBakPath -Destination $wslCfgPath -Force
} elseif (Test-Path $wslCfgPath) {
    $txt = Get-Content -Path $wslCfgPath -Raw -ErrorAction SilentlyContinue
    if ($txt -and $txt.ToLower().Contains("bzimage-wsl2-binderfs")) {
        Remove-Item -Path $wslCfgPath -Force -ErrorAction SilentlyContinue
    }
}

# 4. Remove Windows Firewall rules added by InkCast
Write-Host "[4/4] 正在移除 InkCast 防火墙放行规则..."
foreach ($name in @("InkCast-TCP-8766", "InkCast-UDP-8767")) {
    Remove-NetFirewallRule -DisplayName $name -ErrorAction SilentlyContinue
}

Write-Host ""
Write-Host "完成！InkCast Windows 运行环境已清理并恢复原状，可直接删除本文件夹。" -ForegroundColor Green
Read-Host "按回车键退出"
