﻿param(
    [Parameter(Mandatory = $true)][string]$TargetUserSid,
    [Parameter(Mandatory = $false)][string]$ProgramDataDir = "",
    [Parameter(Mandatory = $false)][switch]$NonInteractive
)

$ErrorActionPreference = "Stop"

if (-not $ProgramDataDir) {
    $ProgramDataDir = Join-Path $env:ProgramData "InkCast"
}
$lockPath = Join-Path $ProgramDataDir "machine-op.lock"
$statePath = Join-Path $ProgramDataDir "machine-state.json"
$kernelPath = Join-Path $ProgramDataDir "bzImage-wsl2-binderfs"
$ruleNames = @("InkCast-TCP-8766", "InkCast-UDP-8767", "InkCast-App")

$errors = New-Object System.Collections.Generic.List[string]
$lockStream = $null

try {
    if (-not (Test-Path -LiteralPath $ProgramDataDir)) {
        exit 0
    }
    $lockStream = [System.IO.File]::Open(
        $lockPath,
        [System.IO.FileMode]::OpenOrCreate,
        [System.IO.FileAccess]::ReadWrite,
        [System.IO.FileShare]::None
    )

    if (-not (Test-Path -LiteralPath $statePath)) {
        Write-Warning "缺少机器共享状态文件 ($statePath)；为避免影响其他用户，已保留共享内核与防火墙规则。"
        exit 0
    }

    $state = $null
    try {
        $raw = Get-Content -LiteralPath $statePath -Raw -Encoding UTF8
        $state = $raw | ConvertFrom-Json
    } catch {
        Write-Warning "机器共享状态文件损坏 ($statePath)；为避免影响其他用户，已保留共享内核与防火墙规则，请修复后重试。"
        exit 2
    }

    if ($null -eq $state -or $null -eq $state.registered_sids) {
        Write-Warning "机器共享状态缺少 registered_sids 字段；已保留共享内核与防火墙规则。"
        exit 2
    }

    $remaining = @()
    foreach ($sid in @($state.registered_sids)) {
        if ($sid -and ($sid.ToString().Trim() -ne $TargetUserSid.Trim())) {
            $remaining += $sid.ToString().Trim()
        }
    }
    $remaining = @($remaining | Select-Object -Unique)

    $shouldCleanShared = ($remaining.Count -eq 0)
    $stateObj = [ordered]@{
        schema_version  = 1
        registered_sids = $remaining
        needs_repair    = $false
        last_error      = $null
    }

    if ($shouldCleanShared) {
        foreach ($name in $ruleNames) {
            try {
                $existing = Get-NetFirewallRule -DisplayName $name -ErrorAction SilentlyContinue
                if ($existing) {
                    Remove-NetFirewallRule -DisplayName $name -ErrorAction Stop
                }
            } catch {
                $errors.Add("移除防火墙规则 ${name} 失败: $($_.Exception.Message)")
            }
        }
        if (Test-Path -LiteralPath $kernelPath) {
            try {
                Remove-Item -LiteralPath $kernelPath -Force -ErrorAction Stop
            } catch {
                $errors.Add("移除共享内核 ${kernelPath} 失败: $($_.Exception.Message)")
            }
        }
    }

    if ($errors.Count -gt 0) {
        $stateObj.needs_repair = $true
        $stateObj.last_error = ($errors -join "; ")
    }

    $utf8NoBom = New-Object System.Text.UTF8Encoding($false)
    $json = $stateObj | ConvertTo-Json -Depth 4
    $tmpPath = "$statePath.tmp"
    [System.IO.File]::WriteAllText($tmpPath, $json + "`r`n", $utf8NoBom)
    Move-Item -LiteralPath $tmpPath -Destination $statePath -Force
} catch {
    $errors.Add($_.Exception.Message)
} finally {
    if ($null -ne $lockStream) {
        $lockStream.Dispose()
    }
}

if ($errors.Count -gt 0) {
    foreach ($e in $errors) {
        Write-Error $e
    }
    if (-not $NonInteractive) {
        Read-Host "按回车键退出"
    }
    exit 1
}
exit 0
