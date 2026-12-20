param(
    [Parameter(Mandatory)][ValidatePattern('^S-1-[0-9-]+$')][string]$TargetUserSid,
    [Parameter(Mandatory)][string]$KernelPath,
    [Parameter(Mandatory)][ValidatePattern('^[a-fA-F0-9]{64}$')][string]$KernelSha256
)
$ErrorActionPreference = 'Stop'
if ([int](Get-CimInstance Win32_OperatingSystem).BuildNumber -lt 19041) {
    throw '需要 Windows 10 2004 或更新版本'
}
$needReboot = $false
foreach ($name in 'Microsoft-Windows-Subsystem-Linux','VirtualMachinePlatform') {
    $feature = Get-WindowsOptionalFeature -Online -FeatureName $name
    if ($feature.State -eq 'EnablePending') { $needReboot = $true }
    elseif ($feature.State -ne 'Enabled') {
        $result = Enable-WindowsOptionalFeature -Online -FeatureName $name -All -NoRestart
        if ($result.RestartNeeded) { $needReboot = $true }
    }
}
$bcd = & bcdedit.exe /enum '{current}' | Out-String
if ($bcd -match 'hypervisorlaunchtype\s+off') {
    & bcdedit.exe /set hypervisorlaunchtype auto | Out-Null
    if ($LASTEXITCODE) { throw '无法启用 Hypervisor' }
    $needReboot = $true
}

$root = Join-Path ([Environment]::GetFolderPath('CommonApplicationData')) 'InkCast'
$statePath = Join-Path $root 'machine-state.json'
$kernel = Join-Path $root 'bzImage-wsl2-binderfs'
function Assert-PlainPath($path) {
    if ((Test-Path -LiteralPath $path) -and ((Get-Item -Force -LiteralPath $path).Attributes -band [IO.FileAttributes]::ReparsePoint)) {
        throw "拒绝重定向路径 $path"
    }
}
function Save-Record($record) {
    $temp = Join-Path $root ([IO.Path]::GetRandomFileName())
    [IO.File]::WriteAllText($temp, ($record | ConvertTo-Json -Depth 4), [Text.UTF8Encoding]::new($false))
    if ([IO.File]::Exists($statePath)) { [IO.File]::Replace($temp,$statePath,[NullString]::Value) }
    else { [IO.File]::Move($temp,$statePath) }
}
Assert-PlainPath $root
[IO.Directory]::CreateDirectory($root) | Out-Null
& icacls.exe $root /inheritance:r /grant:r '*S-1-5-18:(OI)(CI)F' '*S-1-5-32-544:(OI)(CI)F' '*S-1-5-32-545:(OI)(CI)RX' | Out-Null
if ($LASTEXITCODE) { throw '无法设置共享目录权限' }
$lockPath = Join-Path $root 'machine-op.lock'
Assert-PlainPath $lockPath
$lock = [IO.File]::Open($lockPath,'OpenOrCreate','ReadWrite','None')
$record = $null
try {
    Assert-PlainPath $statePath
    Assert-PlainPath $kernel
    $owners = @()
    if (Test-Path -LiteralPath $statePath) {
        $old = Get-Content -Raw -Encoding UTF8 -LiteralPath $statePath | ConvertFrom-Json
        if ($old.schema_version -ne 1 -or $old.registered_sids -isnot [array] -or
            $old.needs_repair -isnot [bool] -or @($old.registered_sids | Where-Object { $_ -notmatch '^S-1-[0-9-]+$' }).Count) {
            throw '机器记录损坏，请先修复。已保留共享资源。'
        }
        $owners = @($old.registered_sids)
    }
    $record = [ordered]@{
        schema_version=1
        registered_sids=@(($owners + $TargetUserSid) | Sort-Object -Unique)
        needs_repair=$true
        last_error='安装中断，请重新运行安装程序'
    }
    Save-Record $record

    $dataRoot = Join-Path $root 'wsl-data'
    $dataDir = Join-Path $dataRoot $TargetUserSid
    Assert-PlainPath $dataRoot
    Assert-PlainPath $dataDir
    [IO.Directory]::CreateDirectory($dataDir) | Out-Null
    & icacls.exe $dataDir /inheritance:r /grant:r '*S-1-5-18:(OI)(CI)F' '*S-1-5-32-544:(OI)(CI)F' "*${TargetUserSid}:(OI)(CI)F" | Out-Null
    if ($LASTEXITCODE) { throw '无法设置用户数据目录权限' }

    $tempKernel = Join-Path $root ([IO.Path]::GetRandomFileName())
    try {
        [IO.File]::Copy($KernelPath,$tempKernel)
        if ((Get-FileHash -Algorithm SHA256 -LiteralPath $tempKernel).Hash -ne $KernelSha256) { throw '内核校验失败' }
        if ([IO.File]::Exists($kernel)) {
            if ((Get-FileHash -Algorithm SHA256 -LiteralPath $kernel).Hash -ne $KernelSha256) {
                [IO.File]::Replace($tempKernel,$kernel,[NullString]::Value)
            }
        } else { [IO.File]::Move($tempKernel,$kernel) }
    } finally { [IO.File]::Delete($tempKernel) }

    foreach ($rule in @(@{Name='InkCast-TCP-8766';Proto='TCP';Port=8766},@{Name='InkCast-UDP-8767';Proto='UDP';Port=8767})) {
        $existing = Get-NetFirewallRule -Name $rule.Name -ErrorAction SilentlyContinue
        if ($existing) { $existing | Remove-NetFirewallRule }
        New-NetFirewallRule -Name $rule.Name -DisplayName $rule.Name -Direction Inbound -Action Allow -Protocol $rule.Proto -LocalPort $rule.Port -RemoteAddress LocalSubnet -Profile Private,Domain | Out-Null
    }
    $record.needs_repair = $false
    $record.last_error = $null
    Save-Record $record
} catch {
    if ($null -ne $record) {
        $record.needs_repair = $true
        $record.last_error = $_.Exception.Message
        Save-Record $record
    }
    throw
} finally { $lock.Dispose() }
if ($needReboot) { exit 3010 }
exit 0
