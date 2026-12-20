param(
    [Parameter(Mandatory)][ValidatePattern('^S-1-[0-9-]+$')][string]$TargetUserSid
)
$ErrorActionPreference = 'Stop'
$root = Join-Path ([Environment]::GetFolderPath('CommonApplicationData')) 'InkCast'
$statePath = Join-Path $root 'machine-state.json'
$kernel = Join-Path $root 'bzImage-wsl2-binderfs'
$lockPath = Join-Path $root 'machine-op.lock'
$errors = New-Object 'System.Collections.Generic.List[string]'
function Save-Record($record) {
    $temp = Join-Path $root ([IO.Path]::GetRandomFileName())
    [IO.File]::WriteAllText($temp, ($record | ConvertTo-Json -Depth 4), [Text.UTF8Encoding]::new($false))
    [IO.File]::Replace($temp,$statePath,[NullString]::Value)
}
foreach ($path in $root,$lockPath,$statePath,$kernel) {
    if ((Test-Path -LiteralPath $path) -and ((Get-Item -LiteralPath $path -Force).Attributes -band [IO.FileAttributes]::ReparsePoint)) {
        throw "拒绝重定向路径 $path"
    }
}
if (!(Test-Path -LiteralPath $root)) { throw '缺少机器状态目录，保留共享资源，请修复记录' }
$lock = [IO.File]::Open($lockPath,'OpenOrCreate','ReadWrite','None')
$record = $null
try {
    if (!(Test-Path -LiteralPath $statePath)) { throw '找不到机器登记文件，保留共享资源，请修复记录' }
    $old = Get-Content -Raw -Encoding UTF8 -LiteralPath $statePath | ConvertFrom-Json
    if ($old.schema_version -ne 1 -or $old.registered_sids -isnot [array] -or
        $old.needs_repair -isnot [bool] -or $old.needs_repair -or
        @($old.registered_sids | Where-Object { $_ -notmatch '^S-1-[0-9-]+$' }).Count) {
        throw '机器状态异常，保留共享资源，请先修复记录'
    }
    if ($old.registered_sids -contains $TargetUserSid) {
        $remaining = @($old.registered_sids | Where-Object { $_ -ne $TargetUserSid } | Sort-Object -Unique)
        $record = [ordered]@{
            schema_version = 1
            registered_sids = @($old.registered_sids)
            needs_repair = $true
            last_error = '卸载中断，需修复机器记录'
        }
        Save-Record $record
        if ($remaining.Count -eq 0) {
            foreach ($name in 'InkCast-TCP-8766','InkCast-UDP-8767') {
                try {
                    Get-NetFirewallRule -ErrorAction Stop | Where-Object { $_.Name -eq $name } | Remove-NetFirewallRule -ErrorAction Stop
                } catch { $errors.Add("$name " + $_.Exception.Message) }
            }
            try { [IO.File]::Delete($kernel) }
            catch { $errors.Add("内核清理失败 " + $_.Exception.Message) }
        }
        if ($errors.Count -gt 0) { throw ($errors -join ' / ') }
        $record.registered_sids = $remaining
        $record.needs_repair = $false
        $record.last_error = $null
        Save-Record $record
    }
} catch {
    if ($null -ne $record) {
        $record.needs_repair = $true
        $record.last_error = $_.Exception.Message
        Save-Record $record
    }
    throw
} finally { $lock.Dispose() }
exit 0
