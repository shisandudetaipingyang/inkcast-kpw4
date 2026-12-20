param(
    [switch]$PurgeData,
    [uint32]$WaitPid = 0,
    [string]$InstallDir = (Split-Path -Parent $PSScriptRoot)
)
$ErrorActionPreference = 'Stop'
# This compatibility entry must run as the original desktop user.
$exe = Join-Path $InstallDir 'InkCast-Windows.exe'
if (!(Test-Path -LiteralPath $exe -PathType Leaf)) {
    $exe = Join-Path $InstallDir 'inkcast-server-windows.exe'
}
if (!(Test-Path -LiteralPath $exe -PathType Leaf)) {
    throw '请先将 InkCast-Windows.exe 恢复至原目录，再运行卸载。未修改任何资源。'
}
$options = @('--uninstall')
if ($PurgeData) { $options += '--purge-data' }
if ($WaitPid) { $options += @('--wait-pid', $WaitPid.ToString()) }
$child = Start-Process -FilePath $exe -ArgumentList $options -PassThru -Wait
exit $child.ExitCode
