# Downloads what one of ZimaView's smart features needs, once:
#   -Pack search: MobileCLIP2 S2 (search by description) -> <Models>\clip   (about 400 MB)
#   -Pack faces:  SCRFD-10G + ArcFace R50 (InsightFace buffalo_l) -> <Models>\faces (about 290 MB)
# Both need ONNX Runtime with DirectML (GPU), put beside ZimaView.exe the
# first time either is downloaded (about 25 MB, from the onnxruntime-directml
# wheel on PyPI). Progress goes to <Models>\download.progress as
# "<bytes done> <bytes total>", steps to <Models>\download.log.
# ZimaView runs this from Settings > Smart Features; it can also be run by hand:
#   powershell -ExecutionPolicy Bypass -File get-models.ps1 -Models app\data\models -AppDir app -Pack search
param(
    [Parameter(Mandatory = $true)][string]$Models,
    [Parameter(Mandatory = $true)][string]$AppDir,
    [Parameter(Mandatory = $true)][ValidateSet("search", "faces")][string]$Pack
)
$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
Add-Type -AssemblyName System.Net.Http

New-Item -ItemType Directory -Force -Path $Models, (Join-Path $Models "clip"), (Join-Path $Models "faces") | Out-Null
$log = Join-Path $Models "download.log"
$prog = Join-Path $Models "download.progress"
function Say($m) { Add-Content -Path $log -Value $m; Write-Host $m }
$tmp = Join-Path $env:TEMP "zimaview-models"
New-Item -ItemType Directory -Force -Path $tmp | Out-Null

$wheel = "https://files.pythonhosted.org/packages/88/ea/33814eb0ec96775eda4c1d30b0d86e91d7d2cd0d84c66d3915aef0e06fa3/onnxruntime_directml-1.24.4-cp312-cp312-win_amd64.whl"
$hf = "https://huggingface.co/plhery/mobileclip2-onnx/resolve/main/onnx/s2"
$ortDll = Join-Path $AppDir "onnxruntime.dll"
$dmlDll = Join-Path $AppDir "DirectML.dll"
$det = Join-Path $Models "faces\det_10g.onnx"
$rec = Join-Path $Models "faces\w600k_r50.onnx"

# what to fetch: url, where to, what it is
$todo = @()
if (-not ((Test-Path $ortDll) -and (Test-Path $dmlDll))) {
    $todo += , @($wheel, (Join-Path $tmp "onnxruntime-directml.zip"), "GPU runtime")
}
if ($Pack -eq "search") {
    foreach ($f in @(
            @("$hf/preprocessor_config.json", "clip\preprocessor_config.json", "search model settings"),
            @("$hf/vision_model.onnx", "clip\vision_model.onnx", "search model, images"),
            @("$hf/text_model.onnx", "clip\text_model.onnx", "search model, words"),
            @("https://huggingface.co/openai/clip-vit-base-patch32/resolve/main/tokenizer.json", "clip\tokenizer.json", "search model vocabulary"))) {
        $out = Join-Path $Models $f[1]
        if (-not (Test-Path $out)) { $todo += , @($f[0], $out, $f[2]) }
    }
} elseif (-not ((Test-Path $det) -and (Test-Path $rec))) {
    $todo += , @("https://github.com/deepinsight/insightface/releases/download/v0.7/buffalo_l.zip", (Join-Path $tmp "buffalo_l.zip"), "face models")
}

$http = New-Object System.Net.Http.HttpClient
$http.Timeout = [TimeSpan]::FromHours(6)
$script:done = [int64]0
$script:total = [int64]0
$script:shown = [DateTime]::MinValue
function Show([bool]$now) {
    if ($now -or ([DateTime]::UtcNow - $script:shown).TotalMilliseconds -ge 200) {
        $script:shown = [DateTime]::UtcNow
        try { [IO.File]::WriteAllText($prog, "$($script:done) $($script:total)") } catch {}
    }
}

function Fetch($url, $out, $what) {
    Say "Downloading $what"
    $r = $http.GetAsync($url, [System.Net.Http.HttpCompletionOption]::ResponseHeadersRead).GetAwaiter().GetResult()
    $r.EnsureSuccessStatusCode() | Out-Null
    $src = $r.Content.ReadAsStreamAsync().GetAwaiter().GetResult()
    $dst = [IO.File]::Create("$out.part")
    try {
        $buf = New-Object byte[] 262144
        while (($n = $src.Read($buf, 0, $buf.Length)) -gt 0) {
            $dst.Write($buf, 0, $n)
            $script:done += $n
            if ($script:done -gt $script:total) { $script:total = $script:done }
            Show $false
        }
    } finally {
        $dst.Close()
        $src.Close()
    }
    Move-Item -Force "$out.part" $out
    Show $true
}

try {
    # sizes first, for "x / y MB"
    foreach ($t in $todo) {
        $q = New-Object System.Net.Http.HttpRequestMessage([System.Net.Http.HttpMethod]::Head, $t[0])
        $h = $http.SendAsync($q).GetAwaiter().GetResult()
        if ($h.Content.Headers.ContentLength) { $script:total += [int64]$h.Content.Headers.ContentLength }
    }
    Show $true
    foreach ($t in $todo) { Fetch $t[0] $t[1] $t[2] }

    $zip = Join-Path $tmp "onnxruntime-directml.zip"
    if (Test-Path $zip) {
        Say "Unpacking the GPU runtime"
        $dir = Join-Path $tmp "onnxruntime-directml"
        Expand-Archive -Force $zip $dir
        Copy-Item -Force (Join-Path $dir "onnxruntime\capi\onnxruntime.dll") $ortDll
        Copy-Item -Force (Join-Path $dir "onnxruntime\capi\DirectML.dll") $dmlDll
    }
    $zip = Join-Path $tmp "buffalo_l.zip"
    if (Test-Path $zip) {
        Say "Unpacking the face models"
        $dir = Join-Path $tmp "buffalo_l"
        Expand-Archive -Force $zip $dir
        $d = Get-ChildItem -Recurse $dir -Filter "det_10g.onnx" | Select-Object -First 1
        $r = Get-ChildItem -Recurse $dir -Filter "w600k_r50.onnx" | Select-Object -First 1
        Copy-Item -Force $d.FullName $det
        Copy-Item -Force $r.FullName $rec
    }
    Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
    Say "Done"
} catch {
    $e = $_.Exception
    while ($e.InnerException) { $e = $e.InnerException }
    Say "Failed: $($e.Message)"
    exit 1
}
