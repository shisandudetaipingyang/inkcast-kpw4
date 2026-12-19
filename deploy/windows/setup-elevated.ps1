param(
    [Parameter(Mandatory = $true)][string]$KernelPath,
    [Parameter(Mandatory = $true)][string]$ResumeExe,
    [Parameter(Mandatory = $false)][string]$TargetUserProfile = ""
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
# WSL2 requires Windows 10 2004 (build 19041) or newer. Fail with a useful message
# instead of leaving the user with an opaque `wsl --import` error on older systems.
try {
    $osBuild = [int](Get-CimInstance -ClassName Win32_OperatingSystem -ErrorAction Stop).BuildNumber
    if ($osBuild -lt 19041) {
        throw "当前 Windows 版本过旧（build $osBuild），Redroid 需要 Windows 10 2004 / build 19041 或更新版本"
    }
} catch {
    if ($_.Exception.Message -like "当前 Windows 版本过旧*") { throw }
}
# Ensure Windows Hypervisor launch is enabled (fixes 0x80370102 on laptops where VMware/anti-cheat disabled it)
try {
    $bcd = & bcdedit.exe /enum "{current}" 2>$null | Out-String
    if ($bcd -and $bcd -match '(?i)hypervisorlaunchtype\s+off') {
        & bcdedit.exe /set hypervisorlaunchtype auto 2>$null | Out-Null
        $needReboot = $true
    }
} catch {}

# 2. Copy BinderFS kernel to a guaranteed pure-ASCII path (WSL2 .wslconfig rejects non-ASCII/Chinese paths!)
#    and configure %USERPROFILE%\.wslconfig with low-footprint RAM/CPU caps (preserving existing user settings).
$asciiKernelDir = Join-Path $env:ProgramData "InkCast"
if (-not (Test-Path $asciiKernelDir)) {
    New-Item -Path $asciiKernelDir -ItemType Directory -Force | Out-Null
}
# Tighten ACL on C:\ProgramData\InkCast (Admins/SYSTEM full, Users read-only) so non-admins cannot tamper kernel
try {
    & icacls.exe $asciiKernelDir /inheritance:r /grant:r "*S-1-5-18:(OI)(CI)F" "*S-1-5-32-544:(OI)(CI)F" "*S-1-5-32-545:(OI)(CI)RX" 2>$null | Out-Null
} catch {}
$asciiKernelPath = Join-Path $asciiKernelDir "bzImage-wsl2-binderfs"
if (Test-Path $KernelPath) {
    Copy-Item -Path $KernelPath -Destination $asciiKernelPath -Force
}
$effectiveKernel = if (Test-Path $asciiKernelPath) { $asciiKernelPath } else { $KernelPath }

$targetProfile = if ($TargetUserProfile -and (Test-Path $TargetUserProfile)) { $TargetUserProfile } else { $env:USERPROFILE }
$wslCfgPath = Join-Path $targetProfile ".wslconfig"
$wslBakPath = Join-Path $targetProfile ".wslconfig.inkcast-bak"
$escapedKernel = $effectiveKernel.Replace("\", "\\")

$hostRamGb = 8
try {
    $cs = Get-CimInstance -ClassName Win32_ComputerSystem -ErrorAction SilentlyContinue
    if ($cs -and $cs.TotalPhysicalMemory) {
        $hostRamGb = [math]::Round($cs.TotalPhysicalMemory / 1GB)
    }
} catch {}
$hostCores = [int]([Environment]::ProcessorCount)
$wslMem = if ($hostRamGb -le 8) { "1536MB" } else { "2048MB" }
$wslProcs = if ($hostCores -le 4) { "2" } else { "3" }

$desiredWsl2 = [ordered]@{
    "kernel"                = $escapedKernel
    "memory"                = $wslMem
    "processors"            = $wslProcs
    "swap"                  = "512MB"
    "localhostForwarding"   = "true"
    "guiApplications"       = "false"
    "pageReporting"         = "true"
    "nestedVirtualization"  = "false"
}
$desiredExp = [ordered]@{
    "autoMemoryReclaim"     = "gradual"
    "sparseVhd"             = "true"
}

if (Test-Path $wslCfgPath) {
    if (-not (Test-Path $wslBakPath)) {
        Copy-Item -Path $wslCfgPath -Destination $wslBakPath -Force
    }
    $lines = Get-Content -Path $wslCfgPath -ErrorAction SilentlyContinue
    if ($null -eq $lines) { $lines = @() }
    $out = New-Object System.Collections.Generic.List[string]
    $section = ""
    $sawWsl2 = $false
    $sawExp = $false
    $seenWsl2 = @{}
    $seenExp = @{}

    foreach ($ln in $lines) {
        $trim = $ln.Trim()
        if ($trim -match '^\[(.+)\]$') {
            if ($section -eq "wsl2") {
                foreach ($k in $desiredWsl2.Keys) {
                    if (-not $seenWsl2.ContainsKey($k.ToLower())) {
                        $out.Add("$k=$($desiredWsl2[$k])")
                        $seenWsl2[$k.ToLower()] = $true
                    }
                }
            } elseif ($section -eq "experimental") {
                foreach ($k in $desiredExp.Keys) {
                    if (-not $seenExp.ContainsKey($k.ToLower())) {
                        $out.Add("$k=$($desiredExp[$k])")
                        $seenExp[$k.ToLower()] = $true
                    }
                }
            }
            $section = $Matches[1].ToLower()
            if ($section -eq "wsl2") { $sawWsl2 = $true }
            if ($section -eq "experimental") { $sawExp = $true }
            $out.Add($ln)
            continue
        }
        if ($section -eq "wsl2" -and $trim -match '^([A-Za-z0-9_]+)\s*=') {
            $keyLower = $Matches[1].ToLower()
            if ($keyLower -eq "kernel") {
                if (-not $seenWsl2.ContainsKey("kernel")) {
                    $out.Add("kernel=$escapedKernel")
                    $seenWsl2["kernel"] = $true
                }
                continue
            }
            $seenWsl2[$keyLower] = $true
            $out.Add($ln)
            continue
        }
        if ($section -eq "experimental" -and $trim -match '^([A-Za-z0-9_]+)\s*=') {
            $seenExp[$Matches[1].ToLower()] = $true
            $out.Add($ln)
            continue
        }
        $out.Add($ln)
    }

    if ($section -eq "wsl2") {
        foreach ($k in $desiredWsl2.Keys) {
            if (-not $seenWsl2.ContainsKey($k.ToLower())) {
                $out.Add("$k=$($desiredWsl2[$k])")
            }
        }
    } elseif ($section -eq "experimental") {
        foreach ($k in $desiredExp.Keys) {
            if (-not $seenExp.ContainsKey($k.ToLower())) {
                $out.Add("$k=$($desiredExp[$k])")
            }
        }
    }
    if (-not $sawWsl2) {
        $out.Add("")
        $out.Add("[wsl2]")
        foreach ($k in $desiredWsl2.Keys) {
            $out.Add("$k=$($desiredWsl2[$k])")
        }
    }
    if (-not $sawExp) {
        $out.Add("")
        $out.Add("[experimental]")
        foreach ($k in $desiredExp.Keys) {
            $out.Add("$k=$($desiredExp[$k])")
        }
    }
    $utf8NoBom = New-Object System.Text.UTF8Encoding($false)
    [System.IO.File]::WriteAllText($wslCfgPath, ($out -join "`r`n") + "`r`n", $utf8NoBom)
} else {
    $utf8NoBom = New-Object System.Text.UTF8Encoding($false)
    $defaultCfg = @(
        "[wsl2]"
        "kernel=$escapedKernel"
        "memory=$wslMem"
        "processors=$wslProcs"
        "swap=512MB"
        "localhostForwarding=true"
        "guiApplications=false"
        "pageReporting=true"
        "nestedVirtualization=false"
        ""
        "[experimental]"
        "autoMemoryReclaim=gradual"
        "sparseVhd=true"
    ) -join "`r`n"
    [System.IO.File]::WriteAllText($wslCfgPath, $defaultCfg + "`r`n", $utf8NoBom)
}

# 3. Allow Kindle LAN connections through Windows Firewall (TCP 8766 + UDP 8767 scoped to LocalSubnet only)
foreach ($rule in @(
    @{ Name = "InkCast-TCP-8766"; Protocol = "TCP"; Port = 8766 },
    @{ Name = "InkCast-UDP-8767"; Protocol = "UDP"; Port = 8767 }
)) {
    $existing = Get-NetFirewallRule -DisplayName $rule.Name -ErrorAction SilentlyContinue
    if ($existing) {
        Remove-NetFirewallRule -DisplayName $rule.Name -ErrorAction SilentlyContinue
    }
    New-NetFirewallRule `
        -DisplayName $rule.Name `
        -Direction Inbound `
        -Action Allow `
        -Protocol $rule.Protocol `
        -LocalPort $rule.Port `
        -RemoteAddress LocalSubnet `
        -Profile Private,Domain | Out-Null
}
# Remove legacy wildcard program rule if present from earlier versions
$legacyAppRule = Get-NetFirewallRule -DisplayName "InkCast-App" -ErrorAction SilentlyContinue
if ($legacyAppRule) {
    Remove-NetFirewallRule -DisplayName "InkCast-App" -ErrorAction SilentlyContinue
}

# 4. Set WSL default version to 2 (best-effort; succeeds once WSL2 is active)
if (-not (Test-Path (Join-Path $env:WINDIR "System32\wsl.exe"))) {
    throw "找不到 wsl.exe。请确认已启用 Windows Subsystem for Linux，或更新 Windows 10/11 后重试"
}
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
