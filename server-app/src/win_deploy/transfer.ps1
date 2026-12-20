$ErrorActionPreference = 'Stop'
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
$file = $env:INKCAST_PART
$offset = if (Test-Path -LiteralPath $file) { (Get-Item -LiteralPath $file).Length } else { 0 }
$r = [Net.HttpWebRequest]::Create($env:INKCAST_URL)
$r.Timeout = 30000
$r.ReadWriteTimeout = 60000
if ($offset -gt 0) { $r.AddRange([long]$offset) }
try { $response = $r.GetResponse() }
catch [Net.WebException] {
    if ($_.Exception.Response) { [Console]::Write([int]$_.Exception.Response.StatusCode) }
    exit 1
}
try {
    $code = [int]$response.StatusCode
    [Console]::Write($code)
    if ($response.ResponseUri.Scheme -ne 'https' -or ($offset -gt 0 -and $code -ne 206)) { exit 1 }
    $stream = [IO.File]::Open($file,[IO.FileMode]::Append,[IO.FileAccess]::Write,[IO.FileShare]::Read)
    try { $response.GetResponseStream().CopyTo($stream,65536) } finally { $stream.Dispose() }
} finally { $response.Close() }
