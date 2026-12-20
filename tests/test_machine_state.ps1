# Execute both scripts on Linux against disposable storage and mocked Windows APIs.
$ErrorActionPreference = 'Stop'
if (!$IsLinux) { throw 'This fixture is for Linux pwsh only' }
$fixture = Join-Path ([IO.Path]::GetTempPath()) ([IO.Path]::GetRandomFileName())
[IO.Directory]::CreateDirectory($fixture) | Out-Null
function Get-FixtureScript($name) {
    $source = Get-Content -Encoding UTF8 -Raw -LiteralPath "$PSScriptRoot/../deploy/windows/$name.ps1"
    $location = "([Environment]::GetFolderPath('CommonApplicationData'))"
    if (!$source.Contains($location)) { throw 'Missing storage substitution' }
    [ScriptBlock]::Create($source.Replace($location,'$fixture').Replace('exit 0','return'))
}
function Get-CimInstance { @{BuildNumber=22000} }
function Get-WindowsOptionalFeature { @{State='Enabled'} }
function bcdedit.exe { 'OK' }
function icacls.exe { $global:LASTEXITCODE=0 }
$rules = @{}
function Get-NetFirewallRule($Name) {
    foreach ($entry in @($rules.Keys)) {
        if (!$Name -or $Name -eq $entry) { [pscustomobject]@{Name=$entry} }
    }
}
function New-NetFirewallRule($Name) { $rules[$Name] = $true }
function Remove-NetFirewallRule {
    process {
        if ($failRemoval) { throw 'simulated firewall error' }
        $rules.Remove($_.Name)
    }
}
function Expect-Failure([scriptblock]$op) {
    try { & $op } catch { return }
    throw 'Operation should have failed'
}
function Assert-Shared {
    if (!(Test-Path -LiteralPath $installed) -or $rules.Count -ne 2) { throw 'Lost shared resources' }
}
try {
    $setup = Get-FixtureScript 'setup-elevated'
    $uninstall = Get-FixtureScript 'uninstall-elevated'
    $kernel = Join-Path $fixture 'kernel'
    [IO.File]::WriteAllText($kernel,'mockkernel')
    $hash = (Get-FileHash $kernel).Hash
    $state = "$fixture/InkCast/machine-state.json"
    $installed = "$fixture/InkCast/bzImage-wsl2-binderfs"
    $a = 'S-1-5-21-1'
    $b = 'S-1-5-21-2'
    foreach ($sid in $a,$b,$a) {
        & $setup -TargetUserSid $sid -KernelPath $kernel -KernelSha256 $hash
    }
    if ((Get-Content -Raw $state | ConvertFrom-Json).registered_sids.Count -ne 2) { throw 'Duplicate registration' }
    $lock = [IO.File]::Open("$fixture/InkCast/machine-op.lock",'Open','ReadWrite','None')
    try {
        Expect-Failure { & $uninstall -TargetUserSid $a }
        Expect-Failure { & $setup -TargetUserSid $b -KernelPath $kernel -KernelSha256 $hash }
    } finally { $lock.Dispose() }
    & $uninstall -TargetUserSid $a
    Assert-Shared
    $last = Get-Content -Raw $state
    if ((($last | ConvertFrom-Json).registered_sids -join ',') -ne $b) { throw 'Unexpected SID' }
    Remove-Item -LiteralPath $state
    Expect-Failure { & $uninstall -TargetUserSid $b }
    Assert-Shared
    [IO.File]::WriteAllText($state,'{')
    Expect-Failure { & $uninstall -TargetUserSid $b }
    Assert-Shared
    [IO.File]::WriteAllText($state,$last)
    $failRemoval = $true
    Expect-Failure { & $uninstall -TargetUserSid $b }
    if (!(Get-Content -Raw $state | ConvertFrom-Json).needs_repair) { throw 'Missing repair flag' }
    $failRemoval = $false
    & $setup -TargetUserSid $b -KernelPath $kernel -KernelSha256 $hash
    Assert-Shared
    & $uninstall -TargetUserSid $b
    $final = Get-Content -Raw $state | ConvertFrom-Json
    if ($final.needs_repair -or $final.registered_sids.Count -or $rules.Count -or (Test-Path $installed)) {
        throw 'Final cleanup failed'
    }
    'WINDOWS_MACHINE_STATE_OK'
} finally { Remove-Item -LiteralPath $fixture -Recurse -Force }
