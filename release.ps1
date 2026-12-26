# Make a ZimaView release in dist\, and publish it on GitHub only with -Publish.
# Usage: .\release.ps1 -Version 1.0.0                  build and check; nothing leaves the laptop
#        .\release.ps1 -Version 1.0.0 -Notes "..." -Publish
#        .\release.ps1 -NewKey                          make the signing key, once
param([string]$Version, [string]$Notes, [switch]$Publish, [switch]$NewKey)

$ErrorActionPreference = 'Stop'

$repoName = 'bilalazeem1047/ZimaView'
$repoUrl = "https://github.com/$repoName.git"
# the committer of the public commits: never the laptop's own git identity
$authorName = 'bilalazeem1047'
$authorEmail = '70612347+bilalazeem1047@users.noreply.github.com'
# what may be in the public repo
$publicPaths = 'Cargo.toml', 'Cargo.lock', 'LICENSE', 'README.md', '.gitignore', 'build.ps1', 'release.ps1', 'installer', 'crates'
$mpvVersion = 'v0.41.0-524-g5921fe50b'

# addresses that may be published (other people's, found inside libraries)
$allowedEmails = @(
    '^[^@]+@users\.noreply\.github\.com$',
    '^[^@]+@example\.(com|org|net)$',
    '^appro@openssl\.org$',
    '^info@e-szigno\.hu$'
)

function Stop-Release($message) {
    Write-Host $message -ForegroundColor Red
    exit 1
}

# native programs write progress to stderr; only the exit code counts
function Invoke-Tool([string]$exe, [string[]]$arguments) {
    $ErrorActionPreference = 'Continue'
    & $exe @arguments
    if ($LASTEXITCODE -ne 0) {
        throw "$(Split-Path $exe -Leaf) $($arguments -join ' ') failed ($LASTEXITCODE)"
    }
}

function Find-Tool([string]$what, [string[]]$places) {
    foreach ($place in $places) {
        if ($place -and (Test-Path -LiteralPath $place)) { return $place }
    }
    throw "$what not found. Looked for:`n  $($places -join "`n  ")"
}

# ---- signing key -------------------------------------------------------

function Initialize-Crypto {
    Add-Type -AssemblyName System.Core
    Add-Type -AssemblyName System.Security
}

# the key file: an ECCPRIVATEBLOB protected for this Windows user
function New-SigningKey([string]$path) {
    Initialize-Crypto
    if (Test-Path -LiteralPath $path) { throw "$path already exists: not overwritten" }
    $how = New-Object System.Security.Cryptography.CngKeyCreationParameters
    $how.ExportPolicy = [System.Security.Cryptography.CngExportPolicies]::AllowPlaintextExport
    # (NullString: PowerShell turns $null into "", which would store the key under that name)
    $key = [System.Security.Cryptography.CngKey]::Create([System.Security.Cryptography.CngAlgorithm]::ECDsaP256, [NullString]::Value, $how)
    try {
        $blob = $key.Export([System.Security.Cryptography.CngKeyBlobFormat]::EccPrivateBlob)
    } finally {
        $key.Dispose()
    }
    $sealed = [System.Security.Cryptography.ProtectedData]::Protect($blob, $null, [System.Security.Cryptography.DataProtectionScope]::CurrentUser)
    [Array]::Clear($blob, 0, $blob.Length)
    [IO.Directory]::CreateDirectory((Split-Path $path)) | Out-Null
    # CreateNew: never over an existing key
    $file = New-Object IO.FileStream($path, [IO.FileMode]::CreateNew)
    try { $file.Write($sealed, 0, $sealed.Length) } finally { $file.Dispose() }
}

function Get-SigningKey([string]$path) {
    Initialize-Crypto
    $sealed = [IO.File]::ReadAllBytes($path)
    $blob = [System.Security.Cryptography.ProtectedData]::Unprotect($sealed, $null, [System.Security.Cryptography.DataProtectionScope]::CurrentUser)
    try {
        [System.Security.Cryptography.CngKey]::Import($blob, [System.Security.Cryptography.CngKeyBlobFormat]::EccPrivateBlob)
    } finally {
        [Array]::Clear($blob, 0, $blob.Length)
    }
}

# x then y, 64 bytes (the public blob has an 8 byte header)
function Get-PublicKeyBytes($key) {
    $blob = $key.Export([System.Security.Cryptography.CngKeyBlobFormat]::EccPublicBlob)
    $out = New-Object byte[] 64
    [Array]::Copy($blob, 8, $out, 0, 64)
    , $out
}

function Format-RustKey([byte[]]$bytes) {
    $text = "pub(crate) const PUBLIC_KEY: [u8; 64] = [`n"
    for ($i = 0; $i -lt $bytes.Length; $i += 8) {
        $row = $bytes[$i..($i + 7)] | ForEach-Object { '0x{0:x2}' -f $_ }
        $text += '    ' + ($row -join ', ') + ",`n"
    }
    $text + '];'
}

# PUBLIC_KEY as written in online.rs, as hex; $null if it cannot be read
function Get-RustKeyHex([string]$source) {
    $m = [regex]::Match($source, 'PUBLIC_KEY\s*:\s*\[\s*u8\s*;\s*64\s*\]\s*=\s*\[([^\]]*)\]')
    if (-not $m.Success) { return $null }
    $body = [regex]::Replace($m.Groups[1].Value, '//[^\n]*', '')
    if ($body -match '^\s*0(u8)?\s*;\s*64\s*$') { return '00' * 64 }
    $hex = ''
    foreach ($item in $body.Split(',')) {
        $item = $item.Trim() -replace 'u8$'
        if (-not $item) { continue }
        if ($item -match '^0x[0-9a-fA-F]{1,2}$') { $n = [Convert]::ToInt32($item.Substring(2), 16) }
        elseif ($item -match '^\d{1,3}$') { $n = [int]$item }
        else { return $null }
        $hex += '{0:x2}' -f $n
    }
    if ($hex.Length -ne 128) { return $null }
    $hex
}

# r then s, 32 bytes each, as 128 hex characters
function Get-Signature($key, [byte[]]$bytes) {
    $dsa = New-Object System.Security.Cryptography.ECDsaCng($key)
    $dsa.HashAlgorithm = [System.Security.Cryptography.CngAlgorithm]::Sha256
    try {
        $sig = $dsa.SignData($bytes)
        if ($sig.Length -ne 64 -or -not $dsa.VerifyData($bytes, $sig)) { throw 'signing failed' }
    } finally {
        $dsa.Dispose()
    }
    -join ($sig | ForEach-Object { '{0:x2}' -f $_ })
}

# ---- privacy gate ------------------------------------------------------

# the places a path must not have in the public repo ('' = fine)
function Test-PublicName([string]$path) {
    $p = $path -replace '\\', '/'
    if ($p -match '^(notes|app|data|backup-[^/]*|target|dist)(/|$)') { return 'a folder that is never published' }
    if ($p -match '\.(reg|db|log|tsv|part)$') { return 'a file type that is never published' }
    ''
}

# Hits in one file, as 'name:line: what' (byte offset in binaries). Kind:
#   text    source and texts: everything
#   binary  exes and images: everything, plain search for paths
#   notices licence texts of others: no e-mail check
#   paths   big or compressed binaries: the profile path only (and no regex)
function Get-PrivacyHits([string]$file, [string]$name, [string]$kind, [string]$profilePath, [string]$userName) {
    $latin = [Text.Encoding]::GetEncoding(28591)
    $isText = $kind -eq 'text' -or $kind -eq 'notices'
    if ($isText) { $body = [IO.File]::ReadAllText($file) }
    else { $body = $latin.GetString([IO.File]::ReadAllBytes($file)) }

    # plain strings, searched without case: the profile path in its spellings
    # ordinal: a culture comparison ignores the zeros and would merge the UTF-16 spellings
    $needles = New-Object System.Collections.Specialized.OrderedDictionary ([StringComparer]::OrdinalIgnoreCase)
    $back = $profilePath.TrimEnd('\')
    foreach ($s in $back, $back.Replace('\', '/'), $back.Replace('\', '\\')) { $needles[$s] = 'the user profile path' }
    if ($kind -ne 'paths') {
        foreach ($s in "\$userName\", "/$userName/") {
            if (-not $needles.Contains($s)) { $needles[$s] = 'the Windows user name in a path' }
        }
    }
    if (-not $isText) {
        # the same as UTF-16
        foreach ($s in @($needles.Keys)) {
            $needles[($s.ToCharArray() -join "`0")] = $needles[$s]
        }
    }

    $found = @()
    foreach ($s in $needles.Keys) {
        $at = $body.IndexOf($s, [StringComparison]::OrdinalIgnoreCase)
        if ($at -ge 0) { $found += , @($at, $needles[$s]) }
    }
    if ($kind -ne 'paths') {
        # written so that this file does not match itself
        $tokens = 'gh[pousr]_[A-Za-z0-9]{30,}|github_pat_[A-Za-z0-9_]{30,}|AKIA[0-9A-Z]{16}|PRIVATE[ ]KEY'
        foreach ($m in [regex]::Matches($body, $tokens)) { $found += , @($m.Index, 'a token or private key') }
        if ($kind -ne 'notices') {
            # ignoring case in text; in binaries a lower case ending, or noise matches
            $ending = '[A-Za-z]{2,24}'
            if (-not $isText) { $ending = '[a-z]{2,24}(?![A-Za-z])' }
            $mail = "(?<![A-Za-z0-9._%+-])[A-Za-z0-9._%+-]{1,64}@[A-Za-z0-9-]{1,63}(?:\.[A-Za-z0-9-]{1,63}){0,4}\.$ending"
            foreach ($m in [regex]::Matches($body, $mail)) {
                $address = $m.Value
                if (-not ($allowedEmails | Where-Object { $address -match $_ })) {
                    $found += , @($m.Index, "an e-mail address ($address)")
                }
            }
        }
        if ($isText) {
            # a path that ends at the user name
            $last = '(?i)[\\/]Users[\\/]+' + [regex]::Escape($userName) + '(?![A-Za-z0-9._-])'
            foreach ($m in [regex]::Matches($body, $last)) { $found += , @($m.Index, 'the Windows user name in a path') }
        }
    }
    $lines = @()
    foreach ($hit in $found) {
        if ($isText) { $where = $body.Substring(0, $hit[0]).Split("`n").Length }
        else { $where = "byte $($hit[0])" }
        $lines += "${name}:${where}: $($hit[1])"
    }
    $lines | Select-Object -Unique
}

# ---- public commit -----------------------------------------------------

# The tree of the allowed paths, built in an index of its own: the working tree,
# the real index and main are not touched.
function New-PublicTree([string]$git, [string]$repo, [string[]]$paths) {
    $index = Join-Path ([IO.Path]::GetTempPath()) ('zimaview-index-' + [guid]::NewGuid().ToString('N'))
    $before = $env:GIT_INDEX_FILE
    try {
        $env:GIT_INDEX_FILE = $index
        $present = @($paths | Where-Object { Test-Path -LiteralPath (Join-Path $repo $_) })
        Invoke-Tool $git (@('-C', $repo, 'add', '--') + $present) | Out-Null
        $tree = Invoke-Tool $git @('-C', $repo, 'write-tree')
        $files = @(Invoke-Tool $git @('-C', $repo, '-c', 'core.quotepath=false', 'ls-tree', '-r', '--name-only', $tree))
        @{ Tree = "$tree"; Files = $files }
    } finally {
        $env:GIT_INDEX_FILE = $before
        Remove-Item -LiteralPath $index -Force -ErrorAction SilentlyContinue
    }
}

# a commit on top of refs/heads/public (the branch itself moves only once pushed)
function New-PublicCommit([string]$git, [string]$repo, [string]$tree, [string]$messageFile, [string]$name, [string]$email) {
    $parent = & $git -C $repo rev-parse -q --verify refs/heads/public
    $arguments = @('-C', $repo, 'commit-tree', $tree, '-F', $messageFile)
    if ($parent) { $arguments += '-p', "$parent" }
    $names = 'GIT_AUTHOR_NAME', 'GIT_AUTHOR_EMAIL', 'GIT_COMMITTER_NAME', 'GIT_COMMITTER_EMAIL'
    $values = $name, $email, $name, $email
    $before = $names | ForEach-Object { [Environment]::GetEnvironmentVariable($_) }
    try {
        for ($i = 0; $i -lt 4; $i++) { [Environment]::SetEnvironmentVariable($names[$i], $values[$i]) }
        "$(Invoke-Tool $git $arguments)"
    } finally {
        for ($i = 0; $i -lt 4; $i++) { [Environment]::SetEnvironmentVariable($names[$i], $before[$i]) }
    }
}

# ---- third party notices -----------------------------------------------

function Get-MitText([string]$holder) {
    @"
Copyright (c) $holder

Permission is hereby granted, free of charge, to any person obtaining a copy of
this software and associated documentation files (the "Software"), to deal in
the Software without restriction, including without limitation the rights to
use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of
the Software, and to permit persons to whom the Software is furnished to do so,
subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS
FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR
COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER
IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN
CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
"@
}

# $tree: lines of cargo tree with --format "{p}|{l}"
function New-ThirdParty([string[]]$tree, [string]$cargoHome, [string]$repo, [string]$gplFile, [string]$mpv, [string]$out) {
    $texts = New-Object System.Collections.Specialized.OrderedDictionary ([StringComparer]::Ordinal)
    $addText = {
        param($text)
        $text = ($text -replace "`r").Trim()
        if (-not $texts.Contains($text)) { $texts.Add($text, $texts.Count + 1) }
        "[$($texts[$text])]"
    }
    $list = @()
    $crates = $tree | ForEach-Object { $_ -replace ' \(\*\)' -replace ' \(proc-macro\)' } | Where-Object { $_ } | Sort-Object -Unique
    foreach ($line in $crates) {
        $p, $licence = $line.Split('|')
        if ($p -notmatch '^(\S+) v(\S+)(?: \((.*)\))?$') { throw "cannot read cargo tree line: $line" }
        $name = $Matches[1]
        $version = $Matches[2]
        $from = $Matches[3]
        # our own crates
        if ($from -and $from.StartsWith("$repo\crates\", [StringComparison]::OrdinalIgnoreCase)) { continue }
        $dir = Get-ChildItem -Path "$cargoHome\registry\src\*\$name-$version" -Directory -ErrorAction SilentlyContinue | Select-Object -First 1
        if (-not $dir) { throw "no source in the cargo registry for $name $version" }
        $files = @(Get-ChildItem -LiteralPath $dir.FullName -File | Where-Object { $_.Name -match '^(licen[cs]e|copying|copyright|unlicense|notice)' })
        # bundled fonts have licences of their own
        if (Test-Path -LiteralPath "$($dir.FullName)\fonts") {
            $files += @(Get-ChildItem -LiteralPath "$($dir.FullName)\fonts" -File -Filter *.txt)
        }
        $refs = @()
        foreach ($f in $files) { $refs += & $addText ([IO.File]::ReadAllText($f.FullName)) }
        if (-not ($files | Where-Object { $_.DirectoryName -eq $dir.FullName })) {
            if ($licence -notmatch '\bMIT\b') { throw "$name $version ($licence) has no licence file: add its text by hand" }
            $manifest = [IO.File]::ReadAllText("$($dir.FullName)\Cargo.toml")
            $holder = "the $name developers"
            if ($manifest -match '(?m)^authors\s*=\s*\[([^\]]*)\]') {
                $authors = ([regex]::Matches($Matches[1], '"([^"]*)"') | ForEach-Object { $_.Groups[1].Value }) -join ', '
                if ($authors) { $holder = $authors }
            }
            $refs += & $addText (Get-MitText $holder)
        }
        $list += "$name $version - $licence - text $($refs -join ' ')"
    }
    $gpl = & $addText ([IO.File]::ReadAllText($gplFile))
    $fluent = & $addText (Get-MitText 'Microsoft Corporation')
    $sha = $mpv -replace '^.*-g'
    $doc = @"
ZimaView is free software under the GNU General Public License, version 3
(LICENSE.txt). It includes the work of others, listed here.

libmpv (libmpv-2.dll), the video player of the mpv project
Version $mpv. GNU General Public License - text $gpl
Source: https://github.com/mpv-player/mpv/tree/$sha
It contains FFmpeg (https://github.com/FFmpeg/FFmpeg/tree/c92304f8c), x264
(https://code.videolan.org/videolan/x264), x265
(https://bitbucket.org/multicoreware/x265_git) and other libraries under
licences that allow use under the GPL.

Fluent UI System Icons, (c) Microsoft Corporation - MIT - text $fluent
https://github.com/microsoft/fluentui-system-icons

Map data (c) OpenStreetMap contributors, Open Database License (ODbL)
https://www.openstreetmap.org/copyright

The Rust standard library - MIT OR Apache-2.0
https://github.com/rust-lang/rust

Rust libraries

$($list -join "`n")

Licence texts
"@
    foreach ($text in $texts.Keys) { $doc += "`n`n---- [$($texts[$text])] ----`n`n$text" }
    [IO.File]::WriteAllText($out, (($doc -replace "`r") -replace "`n", "`r`n") + "`r`n", (New-Object System.Text.UTF8Encoding $true))
}

# ---- the release -------------------------------------------------------

$keyFile = "$env:USERPROFILE\.zimaview\release-key.dpapi"

if ($NewKey) {
    try {
        New-SigningKey $keyFile
        $key = Get-SigningKey $keyFile
        Write-Host "New key in $keyFile (only this Windows user can read it; keep a backup of the laptop's user)."
        Write-Host 'Put this in crates\tv-app\src\online.rs:'
        Write-Host (Format-RustKey (Get-PublicKeyBytes $key))
        $key.Dispose()
    } catch { Stop-Release $_.Exception.Message }
    exit 0
}

$root = $PSScriptRoot
Set-Location -LiteralPath $root
$dist = "$root\dist"
$app = "$root\app"
$release = "$root\target\release"
$tag = "v$Version"

if ($Version -notmatch '^\d{1,6}\.\d{1,6}\.\d{1,6}$') { Stop-Release 'give -Version x.y.z' }

$cargoHome = $env:CARGO_HOME
if (-not $cargoHome) { $cargoHome = "$env:USERPROFILE\.cargo" }

try {
    # ---- tools and key, before anything is changed
    $git = Get-Command git.exe -ErrorAction SilentlyContinue
    if ($git) { $git = $git.Source }
    else { $git = Find-Tool 'git' @("$env:ProgramFiles\Git\cmd\git.exe", "$env:LOCALAPPDATA\Programs\Git\cmd\git.exe") }
    $cargo = Get-Command cargo.exe -ErrorAction SilentlyContinue
    if ($cargo) { $cargo = $cargo.Source }
    else { $cargo = Find-Tool 'cargo' @("$cargoHome\bin\cargo.exe") }
    $iscc = Find-Tool 'Inno Setup 7 (ISCC.exe)' @(
        "$env:USERPROFILE\Tools\InnoSetup7\ISCC.exe",
        "$env:ProgramFiles\Inno Setup 7\ISCC.exe",
        "${env:ProgramFiles(x86)}\Inno Setup 7\ISCC.exe",
        "$env:LOCALAPPDATA\Programs\Inno Setup 7\ISCC.exe")
    $credentials = @()
    if ($Publish) {
        $gh = Find-Tool 'GitHub CLI (gh.exe)' @(
            "$env:USERPROFILE\Tools\gh\bin\gh.exe",
            "$env:ProgramFiles\GitHub CLI\gh.exe",
            "$env:LOCALAPPDATA\Programs\GitHub CLI\gh.exe")
        Invoke-Tool $gh @('auth', 'status') | Out-Null
        # gh's sign-in, for these git commands only; git's config is not changed
        $helper = "credential.helper=!'$($gh -replace '\\', '/')' auth git-credential"
        $credentials = @('-c', 'credential.helper=', '-c', $helper)
    }
    foreach ($need in "$root\LICENSE", "$app\libmpv-2.dll", "$root\installer\ZimaView.iss") {
        if (-not (Test-Path -LiteralPath $need)) { throw "missing: $need" }
    }
    if (-not (Test-Path -LiteralPath $keyFile)) { throw "no signing key: run .\release.ps1 -NewKey once" }
    $online = "$root\crates\tv-app\src\online.rs"
    if (-not (Test-Path -LiteralPath $online)) { throw "missing: $online" }
    $key = Get-SigningKey $keyFile
    $mine = -join ((Get-PublicKeyBytes $key) | ForEach-Object { '{0:x2}' -f $_ })
    $theirs = Get-RustKeyHex ([IO.File]::ReadAllText($online))
    if ($mine -ne $theirs) {
        throw "PUBLIC_KEY in online.rs is not the key in $keyFile. It should be:`n$(Format-RustKey (Get-PublicKeyBytes $key))"
    }

    # higher than every release so far
    $tags = @(Invoke-Tool $git @('-C', $root, 'tag', '-l', 'v*'))
    if ($Publish) {
        $tags += @(Invoke-Tool $git ($credentials + @('ls-remote', '--tags', $repoUrl))) -replace '^.*refs/tags/' -replace '\^\{\}$'
    }
    foreach ($old in $tags) {
        if ($old -match '^v(\d+\.\d+\.\d+)$' -and [version]$Version -le [version]$Matches[1]) {
            throw "-Version $Version is not higher than the released $old"
        }
    }

    # ---- version
    $toml = "$root\Cargo.toml"
    $bytes = [IO.File]::ReadAllBytes($toml)
    $bom = $bytes.Length -ge 3 -and $bytes[0] -eq 0xef -and $bytes[1] -eq 0xbb -and $bytes[2] -eq 0xbf
    $text = [IO.File]::ReadAllText($toml)
    $line = [regex]'(?m)^(\[workspace\.package\][^\[]*?^version\s*=\s*")[^"]*(")'
    if (-not $line.IsMatch($text)) { throw 'no [workspace.package] version in Cargo.toml' }
    [IO.File]::WriteAllText($toml, $line.Replace($text, "`${1}$Version`${2}", 1), (New-Object System.Text.UTF8Encoding $bom))
    Invoke-Tool $cargo @('update', '--workspace', '--offline')

    # ---- build (in its own PowerShell, so nothing of it stays in this one)
    $stampFile = "$release\zimaview.build"
    Remove-Item -LiteralPath $stampFile -Force -ErrorAction SilentlyContinue
    $started = Get-Date
    $startedUnix = [DateTimeOffset]::UtcNow.ToUnixTimeSeconds()
    Invoke-Tool "$PSHOME\powershell.exe" @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', "$root\build.ps1")
    if (-not (Test-Path -LiteralPath $stampFile)) { throw 'build.ps1 did not finish: no build stamp' }
    $build = [long][IO.File]::ReadAllText($stampFile)
    if ($build -lt $startedUnix) { throw 'build.ps1 did not finish: old build stamp' }

    # ---- dist
    [IO.Directory]::CreateDirectory($dist) | Out-Null
    Get-ChildItem -LiteralPath $dist -File | Remove-Item -Force
    $staged = Test-Path -LiteralPath "$app\update\ready"
    foreach ($name in 'ZimaView.exe', 'tv-index.exe') {
        $from = "$app\$name"
        if ($staged) { $from = "$app\update\$name.new" }
        Copy-Item -LiteralPath $from -Destination "$dist\$name"
    }
    Copy-Item -LiteralPath "$release\tv-map-fetch.exe" -Destination "$dist\tv-map-fetch.exe"
    Copy-Item -LiteralPath "$app\libmpv-2.dll" -Destination "$dist\libmpv-2.dll"
    $exe = Get-Item -LiteralPath "$dist\ZimaView.exe"
    if ($exe.LastWriteTime -lt $started.AddSeconds(-2)) { throw 'ZimaView.exe is older than this build' }
    if ($exe.VersionInfo.FileVersion -ne $Version) { throw "ZimaView.exe says version '$($exe.VersionInfo.FileVersion)', not $Version" }
    $dll = [Text.Encoding]::GetEncoding(28591).GetString([IO.File]::ReadAllBytes("$dist\libmpv-2.dll"))
    if ($dll.IndexOf($mpvVersion, [StringComparison]::Ordinal) -lt 0) {
        throw "libmpv-2.dll is not $mpvVersion any more: set `$mpvVersion in release.ps1"
    }
    $dll = $null

    Copy-Item -LiteralPath "$root\LICENSE" -Destination "$dist\LICENSE.txt"
    $tree = @(Invoke-Tool $cargo @('tree', '--target', 'x86_64-pc-windows-msvc', '-e', 'normal', '--prefix', 'none', '--format', '{p}|{l}', '--offline'))
    New-ThirdParty $tree $cargoHome $root "$root\LICENSE" $mpvVersion "$dist\THIRD-PARTY.txt"
    if (-not $Notes) { $Notes = "ZimaView $Version" }
    [IO.File]::WriteAllText("$dist\notes.txt", "$Notes`n", (New-Object System.Text.UTF8Encoding $false))

    # ---- privacy gate
    $public = New-PublicTree $git $root $publicPaths
    $hits = @()
    foreach ($path in $public.Files) {
        $bad = Test-PublicName $path
        if ($bad) { $hits += "${path}: $bad"; continue }
        $kind = 'text'
        if ($path -match '\.(exe|dll|ico|png)$') { $kind = 'binary' }
        $hits += @(Get-PrivacyHits (Join-Path $root $path) $path $kind $env:USERPROFILE $env:USERNAME)
    }
    $checks = @{
        'ZimaView.exe' = 'binary'; 'tv-index.exe' = 'binary'; 'tv-map-fetch.exe' = 'binary'
        'libmpv-2.dll' = 'paths'; 'THIRD-PARTY.txt' = 'notices'; 'LICENSE.txt' = 'text'; 'notes.txt' = 'text'
    }
    foreach ($name in $checks.Keys) {
        $hits += @(Get-PrivacyHits "$dist\$name" "dist\$name" $checks[$name] $env:USERPROFILE $env:USERNAME)
    }
    if ($hits) { throw "privacy gate: nothing is published`n  $($hits -join "`n  ")" }

    # ---- installer
    Invoke-Tool $iscc @('/Qp', "/DAppVersion=$Version", "/DSourceDir=$dist", "/DOutputDir=$dist", "$root\installer\ZimaView.iss")
    $hits = @(Get-PrivacyHits "$dist\ZimaView-Setup.exe" 'dist\ZimaView-Setup.exe' 'paths' $env:USERPROFILE $env:USERNAME)
    if ($hits) { throw "privacy gate: nothing is published`n  $($hits -join "`n  ")" }

    # ---- signed manifest (only what the app swaps: not the setup)
    $manifest = "zimaview 1`nversion $Version`nbuild $build`n"
    foreach ($name in 'ZimaView.exe', 'tv-index.exe', 'tv-map-fetch.exe', 'libmpv-2.dll') {
        $hash = (Get-FileHash -LiteralPath "$dist\$name" -Algorithm SHA256).Hash.ToLower()
        $size = (Get-Item -LiteralPath "$dist\$name").Length
        $manifest += "$hash $size $name`n"
    }
    $manifestBytes = [Text.Encoding]::ASCII.GetBytes($manifest)
    [IO.File]::WriteAllBytes("$dist\update.txt", $manifestBytes)
    [IO.File]::WriteAllText("$dist\update.sig", (Get-Signature $key $manifestBytes) + "`n", [Text.Encoding]::ASCII)
    $key.Dispose()

    # ---- public commit
    $commit = New-PublicCommit $git $root $public.Tree "$dist\notes.txt" $authorName $authorEmail

    $assets = 'ZimaView-Setup.exe', 'ZimaView.exe', 'tv-index.exe', 'tv-map-fetch.exe', 'libmpv-2.dll', 'update.txt', 'update.sig' |
        ForEach-Object { "$dist\$_" }
    if (-not $Publish) {
        Write-Host "Release $Version is in $dist. Nothing was published. Public commit (not on any branch): $commit" -ForegroundColor Green
        exit 0
    }

    # ---- publish
    Invoke-Tool $git ($credentials + @('-C', $root, 'push', $repoUrl, "${commit}:refs/heads/main"))
    Invoke-Tool $git @('-C', $root, 'update-ref', 'refs/heads/public', $commit)
    Invoke-Tool $git ($credentials + @('-C', $root, 'push', $repoUrl, "${commit}:refs/tags/$tag"))
    try {
        Invoke-Tool $gh (@('release', 'create', $tag) + $assets + @('--repo', $repoName, '--draft', '--verify-tag', '--title', "ZimaView $Version", '--notes-file', "$dist\notes.txt"))
        $json = (Invoke-Tool $gh @('release', 'view', $tag, '--repo', $repoName, '--json', 'assets')) -join "`n"
        $uploaded = @((ConvertFrom-Json $json).assets)
        foreach ($file in $assets) {
            $item = Get-Item -LiteralPath $file
            $there = $uploaded | Where-Object { $_.name -eq $item.Name }
            if (-not $there -or $there.size -ne $item.Length) { throw "upload of $($item.Name) is not complete" }
        }
        Invoke-Tool $gh @('release', 'edit', $tag, '--repo', $repoName, '--draft=false', '--latest')
    } catch {
        $why = $_.Exception.Message
        # take back the draft and the tag, so the same version can be tried again
        try {
            Invoke-Tool $gh @('release', 'delete', $tag, '--repo', $repoName, '--yes')
        } catch { Write-Host "no draft release removed: $($_.Exception.Message)" }
        try {
            Invoke-Tool $git ($credentials + @('-C', $root, 'push', $repoUrl, ":refs/tags/$tag"))
        } catch { Write-Host "tag $tag is still on GitHub: $($_.Exception.Message)" }
        throw "$why`nThe last public release is still the latest."
    }
    Invoke-Tool $git @('-C', $root, 'tag', $tag, $commit)
    Write-Host "Published: https://github.com/$repoName/releases/tag/$tag" -ForegroundColor Green
} catch {
    Stop-Release "release failed: $($_.Exception.Message)"
}
exit 0
