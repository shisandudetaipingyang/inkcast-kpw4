$ErrorActionPreference = 'Stop'
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
function Open-Official([Uri]$uri) {
    for ($i=0; $i -lt 10; $i++) {
        if ($uri.Scheme -ne 'https' -or $uri.UserInfo -or $uri.Host -notmatch $env:INKCAST_ALLOWED) {
            throw "Invalid Fanqie URL"
        }
        $r = [Net.HttpWebRequest]::Create($uri)
        $r.AllowAutoRedirect = $false
        $r.Timeout = 30000
        $r.ReadWriteTimeout = 60000
        $r.UserAgent = 'Mozilla/5.0'
        $response = $r.GetResponse()
        if ([int]$response.StatusCode -eq 200) { return $response }
        $location = $response.Headers['Location']
        $response.Close()
        if (!$location) { throw "Missing location" }
        $uri = [Uri]::new($uri, $location)
    }
    throw "Too many redirects"
}
$homePage = Open-Official 'https://www.changdunovel.com/'
try {
    $html = [IO.StreamReader]::new($homePage.GetResponseStream()).ReadToEnd()
} finally { $homePage.Close() }
$m = [regex]::Match($html, 'https://[^"\x27\s<>]+\.apk[^"\x27\s<>]*')
$url = if ($m.Success) { $m.Value } else { 'https://fqnovel.ugurl.cn/ncX3' }
$apk = Open-Official $url
try {
    if (!$apk.ResponseUri.AbsolutePath.ToLowerInvariant().EndsWith('.apk')) { throw 'Not an APK' }
    $inputStream = $apk.GetResponseStream()
    $file = [IO.File]::Open($env:INKCAST_APK_FILE, [IO.FileMode]::CreateNew)
    try {
        $buf = New-Object byte[] 65536
        while (($count = $inputStream.Read($buf,0,$buf.Length)) -gt 0) {
            if ($file.Length + $count -gt 512MB) { throw 'APK too large' }
            $file.Write($buf,0,$count)
        }
    } finally { $file.Dispose() }
    $apk.ResponseUri.AbsoluteUri
} finally { $apk.Close() }
