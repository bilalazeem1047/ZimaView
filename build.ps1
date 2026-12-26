# Build ZimaView and install it into app\ (the only copy to run).
# Usage: .\build.ps1            build + copy (staged instead if ZimaView is running)
#        .\build.ps1 -Test      also run the tests first; copy only if they pass
#        .\build.ps1 -Rollback  no build; put back the version before the last one
#        -AppDir <path>         another app folder (for tests)
#        -NoBuild               use the exes already in target\release
param([switch]$Test, [switch]$Rollback, [switch]$NoBuild, [string]$AppDir, [string]$From)
$root = $PSScriptRoot
# relative paths are taken from where the script was called, so resolve them first
function Get-FullFolder($path) {
    $full = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($path)
    [IO.Path]::GetFullPath($full).TrimEnd('\')
}
$app = if ($AppDir) { Get-FullFolder $AppDir } else { "$root\app" }
$src = if ($From) { Get-FullFolder $From } else { "$root\target\release" }
$upd = "$app\update"
$prev = "$app\previous"
Set-Location -LiteralPath $root
# cargo's settings, put back afterwards so they don't stay in the caller's shell
$before = @{}
foreach ($name in 'CARGO_ENCODED_RUSTFLAGS', 'ZIMAVIEW_BUILD', 'TV_MPV_DLL') {
    $before[$name] = [Environment]::GetEnvironmentVariable($name)
}
function Restore-Env {
    foreach ($name in $before.Keys) { [Environment]::SetEnvironmentVariable($name, $before[$name]) }
}
# no paths of this laptop in the exes; rustc takes the LAST match, so the more
# specific ones come later
$cargoHome = $env:CARGO_HOME
if (-not $cargoHome) { $cargoHome = "$env:USERPROFILE\.cargo" }
$env:CARGO_ENCODED_RUSTFLAGS = @(
    "--remap-path-prefix=$env:USERPROFILE=home"
    "--remap-path-prefix=$cargoHome=cargo"
    "--remap-path-prefix=$root=zimaview"
) -join [char]0x1f
if ($Test -and -not $Rollback) {
    if (Test-Path -LiteralPath "$root\app\libmpv-2.dll") { $env:TV_MPV_DLL = "$root\app\libmpv-2.dll" }
    cargo test --release
    if ($LASTEXITCODE -ne 0) { Restore-Env; Write-Host 'tests failed: app\ left unchanged' -ForegroundColor Red; exit 1 }
}
if (-not ($NoBuild -or $Rollback)) {
    # when this build was made: an older release never replaces it
    $stamp = [DateTimeOffset]::UtcNow.ToUnixTimeSeconds()
    $env:ZIMAVIEW_BUILD = "$stamp"
    cargo build --release
    if ($LASTEXITCODE -ne 0) { Restore-Env; Write-Host 'build failed: app\ left unchanged' -ForegroundColor Red; exit 1 }
    # release.ps1 puts it in the manifest
    [IO.File]::WriteAllText("$root\target\release\zimaview.build", "$stamp")
}
Restore-Env
# not before cargo: it writes progress to stderr
$ErrorActionPreference = 'Stop'

function Stop-Build($message) {
    Write-Host $message -ForegroundColor Red
    exit 1
}

# the new exe must at least start
function Test-NewExe($exe) {
    $info = New-Object System.Diagnostics.ProcessStartInfo $exe, '--check'
    $info.UseShellExecute = $false
    $p = [Diagnostics.Process]::Start($info)
    if (-not $p.WaitForExit(15000)) {
        $p.Kill()
        Stop-Build 'ZimaView.exe --check did not finish in 15 s: app\ left unchanged'
    }
    if ($p.ExitCode -ne 0) { Stop-Build "ZimaView.exe --check failed ($($p.ExitCode)): app\ left unchanged" }
}

# (a process whose path cannot be read counts as running: staging is always safe)
function Test-AppRunning {
    $here = Get-Process ZimaView, MyPhotos, tv-index, tv-map-fetch -ErrorAction SilentlyContinue |
        Where-Object { -not $_.Path -or (Split-Path $_.Path) -eq $app }
    [bool]$here
}

# drop whatever was staged before; 'ready' goes first so it is never half true
function Clear-Staged {
    Remove-Item -LiteralPath "$upd\ready" -Force -ErrorAction SilentlyContinue
    if (Test-Path -LiteralPath "$upd\ready") { Stop-Build "cannot delete $upd\ready: app\ left unchanged" }
    Get-ChildItem -LiteralPath $upd -File |
        Where-Object { $_.Name -in 'bad', 'swapping', 'build' -or $_.Name -like '*.new' -or $_.Name -like '*.part' } |
        Remove-Item -Force
}

# leave the new files for the running app to swap in
function Install-Staged($files) {
    $lines = ''
    foreach ($name in $files.Keys) {
        $new = "$upd\$name.new"
        Copy-Item -LiteralPath $files[$name] -Destination $new -Force
        $hash = (Get-FileHash -LiteralPath $new -Algorithm SHA256).Hash.ToLower()
        $size = (Get-Item -LiteralPath $new).Length
        $lines += "$hash $size $name`n"
    }
    [IO.File]::WriteAllText("$upd\ready.part", $lines, (New-Object System.Text.UTF8Encoding $false))
    Move-Item -LiteralPath "$upd\ready.part" -Destination "$upd\ready" -Force
}

# swap the files now; any failure puts the old ones back
function Install-Direct($files) {
    # all new files are in update\ before previous\ is touched (-Rollback reads from it)
    foreach ($name in $files.Keys) {
        Copy-Item -LiteralPath $files[$name] -Destination "$upd\$name.new" -Force
    }
    [IO.Directory]::CreateDirectory($prev) | Out-Null
    $saved = @()
    $added = @()
    try {
        foreach ($name in $files.Keys) {
            if (Test-Path -LiteralPath "$app\$name") {
                # keep the older backup until the whole swap worked
                if (Test-Path -LiteralPath "$prev\$name.old") {
                    Move-Item -LiteralPath "$prev\$name.old" -Destination "$prev\$name.bak" -Force
                }
                Move-Item -LiteralPath "$app\$name" -Destination "$prev\$name.old" -Force
                $saved += $name
            } else {
                $added += $name
            }
            Move-Item -LiteralPath "$upd\$name.new" -Destination "$app\$name" -Force
        }
    } catch {
        $why = $_.Exception.Message
        $lost = @()
        foreach ($name in $saved) {
            try { Move-Item -LiteralPath "$prev\$name.old" -Destination "$app\$name" -Force }
            catch { $lost += $name }
        }
        foreach ($name in $added) {
            Remove-Item -LiteralPath "$app\$name" -Force -ErrorAction SilentlyContinue
        }
        foreach ($name in $files.Keys) {
            if ((Test-Path -LiteralPath "$prev\$name.bak") -and -not (Test-Path -LiteralPath "$prev\$name.old")) {
                Move-Item -LiteralPath "$prev\$name.bak" -Destination "$prev\$name.old"
            }
        }
        Clear-Staged
        if ($lost) { Stop-Build "install failed: $why`nNOT restored: $($lost -join ', ') (old files are in $prev)" }
        Stop-Build "install failed: $why`napp\ left unchanged"
    }
    # previous\ is one version only
    if ($saved) {
        Get-ChildItem -LiteralPath $prev -File |
            Where-Object { $_.Name -like '*.exe.bak' -or ($_.Name -like '*.exe.old' -and $saved -notcontains ($_.Name -replace '\.old$')) } |
            Remove-Item -Force
    }
    Get-ChildItem -LiteralPath $upd -File | Remove-Item -Force
}

if (-not $Rollback) {
    foreach ($exe in 'tv-index.exe', 'ZimaView.exe') {
        if (-not (Test-Path -LiteralPath "$src\$exe")) { Stop-Build "no $exe in ${src}: app\ left unchanged" }
    }
    Test-NewExe "$src\ZimaView.exe"
}

# one stager or swapper at a time (the app takes the same mutex)
$mutexName = 'Local\ZimaView.Update'
if ($env:ZIMAVIEW_SCRATCH) { $mutexName += "-$env:ZIMAVIEW_SCRATCH" }
$mutex = New-Object System.Threading.Mutex($false, $mutexName)
$held = $false
$staged = $false
try {
    try { $held = $mutex.WaitOne(60000) }
    catch [System.Threading.AbandonedMutexException] { $held = $true }
    if (-not $held) { Stop-Build 'another update is still under way: app\ left unchanged' }

    # name -> where the new file is; ZimaView.exe goes last
    $files = [ordered]@{}
    if ($Rollback) {
        if (Test-Path -LiteralPath $prev) {
            Get-ChildItem -LiteralPath $prev -File |
                Where-Object { $_.Name -like '*.exe.old' } |
                Sort-Object { $_.Name -eq 'ZimaView.exe.old' }, Name |
                ForEach-Object { $files[($_.Name -replace '\.old$')] = $_.FullName }
        }
        if (-not $files.Count) { Stop-Build "nothing to roll back in $prev" }
    } else {
        foreach ($exe in 'tv-index.exe', 'ZimaView.exe') { $files[$exe] = "$src\$exe" }
    }

    [IO.Directory]::CreateDirectory($upd) | Out-Null
    Clear-Staged
    $staged = Test-AppRunning
    if ($staged) { Install-Staged $files } else { Install-Direct $files }
    # a release already out must not undo the rollback
    if ($Rollback) {
        [IO.File]::WriteAllText("$upd\hold", "$([DateTimeOffset]::UtcNow.ToUnixTimeSeconds())")
    }
} catch {
    Stop-Build "install failed: $($_.Exception.Message)"
} finally {
    if ($held) { $mutex.ReleaseMutex() }
    $mutex.Dispose()
}

if (-not $staged) {
    # the old name is gone once the new exe is in place
    Remove-Item -LiteralPath "$app\MyPhotos.exe" -Force -ErrorAction SilentlyContinue
}
if (-not ($AppDir -or $NoBuild -or $From -or $Rollback)) {
    # no second ZimaView.exe to open by mistake (it has no data folder beside it)
    Remove-Item "$root\target\release\ZimaView.exe" -Force -ErrorAction SilentlyContinue
    # older builds' copies in cargo's build folders: only the newest of each kind
    # (the app, its test runner) is kept, so a search finds just app\ZimaView.exe
    $built = Get-ChildItem "$root\target" -Recurse -Include 'ZimaView*.exe','MyPhotos*.exe' -File -ErrorAction SilentlyContinue
    foreach ($kind in @($built | Where-Object Name -eq 'ZimaView.exe'), @($built | Where-Object Name -ne 'ZimaView.exe')) {
        $kind | Sort-Object LastWriteTime -Descending | Select-Object -Skip 1 | Remove-Item -Force -ErrorAction SilentlyContinue
    }
}
if ($staged) {
    Write-Host 'Staged. Click Update ZimaView in the tray menu, or it goes in at the next start.' -ForegroundColor Green
} else {
    Get-Item -LiteralPath "$app\ZimaView.exe" | Select-Object FullName, Length, LastWriteTime
}
exit 0
