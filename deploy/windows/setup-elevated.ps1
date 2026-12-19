param(
    [Parameter(Mandatory = $true)][string]$KernelPath,
    [Parameter(Mandatory = $true)][string]$ResumeExe
)

$ErrorActionPreference = "Stop"

function Test-FeatureEnabled([string]$Name) {
    $f = Get-WindowsOptionalFeature -Online -FeatureName $Name -ErrorAction SilentlyContinue
    return ($null -ne $f -and $f.State -eq "Enabled")
}

$needReboot = $false

# 1. Enable Windows Subsystem for Linux & Virtual Machine Platform (no Docker Desktop needed!)
foreach ($feat in @("Microsoft-Windows-Subsystem-Linux", "VirtualMachinePlatform")) {
    if (-not (Test-FeatureEnabled $feat)) {
        $res = Enable-WindowsOptionalFeature -Online -FeatureName $feat -All -NoRestart -ErrorAction Stop
        if ($res.RestartNeeded) {
            $needReboot = $true
        }
    }
}

# 2. Configure %USERPROFILE%\.wslconfig with bundled BinderFS kernel (preserving existing user settings & backup)
$wslCfgPath = Join-Path $env:USERPROFILE ".wslconfig"
$wslBakPath = Join-Path $env:USERPROFILE ".wslconfig.inkcast-bak"
$escapedKernel = $KernelPath.Replace("\", "\\")

if (Test-Path $wslCfgPath) {
    if (-not (Test-Path $wslBakPath)) {
        Copy-Item -Path $wslCfgPath -Destination $wslBakPath -Force
    }
    $lines = Get-Content -Path $wslCfgPath -ErrorAction SilentlyContinue
    if ($null -eq $lines) { $lines = @() }
    $out = New-Object System.Collections.Generic.List[string]
    $inWsl2 = $false
    $wroteKernel = $false
    $sawWsl2 = $false
    foreach ($ln in $lines) {
        $trim = $ln.Trim()
        if ($trim -match '^\[(.+)\]$') {
            if ($inWsl2 -and -not $wroteKernel) {
                $out.Add("kernel=$escapedKernel")
                $wroteKernel = $true
            }
            $inWsl2 = ($Matches[1].ToLower() -eq "wsl2")
            if ($inWsl2) { $sawWsl2 = $true }
            $out.Add($ln)
            continue
        }
        if ($inWsl2 -and $trim -match '^(?i)kernel\s*=') {
            if (-not $wroteKernel) {
                $out.Add("kernel=$escapedKernel")
                $wroteKernel = $true
            }
            continue
        }
        $out.Add($ln)
    }
    if (-not $sawWsl2) {
        $out.Add("")
        $out.Add("[wsl2]")
        $out.Add("kernel=$escapedKernel")
        $out.Add("localhostForwarding=true")
    } elseif ($inWsl2 -and -not $wroteKernel) {
        $out.Add("kernel=$escapedKernel")
    }
    $utf8NoBom = New-Object System.Text.UTF8Encoding($false)
    [System.IO.File]::WriteAllText($wslCfgPath, ($out -join "`r`n") + "`r`n", $utf8NoBom)
} else {
    $utf8NoBom = New-Object System.Text.UTF8Encoding($false)
    $defaultCfg = @(
        "[wsl2]"
        "kernel=$escapedKernel"
        "localhostForwarding=true"
    ) -join "`r`n"
    [System.IO.File]::WriteAllText($wslCfgPath, $defaultCfg + "`r`n", $utf8NoBom)
}

# 3. Allow Kindle Wi-Fi connections through Windows Firewall (TCP 8766 + UDP 8767)
foreach ($rule in @(
    @{ Name = "InkCast-TCP-8766"; Protocol = "TCP"; Port = 8766 },
    @{ Name = "InkCast-UDP-8767"; Protocol = "UDP"; Port = 8767 }
)) {
    $existing = Get-NetFirewallRule -DisplayName $rule.Name -ErrorAction SilentlyContinue
    if (-not $existing) {
        New-NetFirewallRule `
            -DisplayName $rule.Name `
            -Direction Inbound `
            -Action Allow `
            -Protocol $rule.Protocol `
            -LocalPort $rule.Port `
            -Profile Any | Out-Null
    }
}

# 4. Set WSL default version to 2 (best-effort; succeeds once WSL2 is active)
try {
    & wsl.exe --set-default-version 2 2>$null | Out-Null
} catch {}

# 5. If enabling WSL2 requires a reboot, arm one-shot HKCU RunOnce so setup resumes automatically after login
if ($needReboot) {
    $runOncePath = "HKCU:\Software\Microsoft\Windows\CurrentVersion\RunOnce"
    if (-not (Test-Path $runOncePath)) {
        New-Item -Path $runOncePath -Force | Out-Null
    }
    Set-ItemProperty -Path $runOncePath -Name "InkCastDeployResume" -Value "`"$ResumeExe`" --resume-deploy"
    exit 3010
}

exit 0
