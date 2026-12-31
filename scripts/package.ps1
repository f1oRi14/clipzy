# Makes the ZIP in dist/: clipzy.exe, the guide and the licenses.
# Keep this file ASCII-only: Windows PowerShell 5.1 misreads UTF-8 without BOM.
$ErrorActionPreference = "Stop"
$root = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$exe = Join-Path $root "target/release/clipzy.exe"
if (-not (Test-Path -LiteralPath $exe)) {
    throw "Build it first: scripts/build.ps1"
}
$version = [regex]::Match((Get-Content -Raw (Join-Path $root "Cargo.toml")), '(?m)^version = "(.+?)"').Groups[1].Value

$content = [Text.Encoding]::GetEncoding(28591).GetString([IO.File]::ReadAllBytes($exe))
if ($content.Contains("VCRUNTIME140")) {
    throw "clipzy.exe needs the Visual C++ runtime. Build it with scripts/build.ps1."
}
if ($content.Contains($env:USERPROFILE)) {
    throw "clipzy.exe has the folders of this PC inside. Build it with scripts/build.ps1."
}

$zip = Join-Path $root "dist/clipzy-$version.zip"
if (Test-Path -LiteralPath $zip) { throw "$zip already exists. Change the version in Cargo.toml." }

$files = [ordered]@{
    "target/release/clipzy.exe"                       = "clipzy.exe"
    "package/LEEME.txt"                               = "LEEME.txt"
    "LICENSE"                                         = "LICENSE.txt"
    "THIRD_PARTY_NOTICES.txt"                         = "LICENSES/THIRD_PARTY_NOTICES.txt"
    "THIRD_PARTY_LICENSES/GPL-3.0.txt"                = "LICENSES/GPL-3.0.txt"
    "THIRD_PARTY_LICENSES/Inter-OFL.txt"              = "LICENSES/Inter-OFL.txt"
    "THIRD_PARTY_LICENSES/Prompt-OFL.txt"             = "LICENSES/Prompt-OFL.txt"
    "THIRD_PARTY_LICENSES/windows-capture-LICENCE.txt" = "LICENSES/windows-capture-LICENCE.txt"
}
$stage = Join-Path ([IO.Path]::GetTempPath()) ("clipzy-" + [Guid]::NewGuid().ToString("N"))
try {
    New-Item -ItemType Directory -Force (Join-Path $stage "LICENSES"), (Split-Path $zip) | Out-Null
    foreach ($file in $files.GetEnumerator()) {
        Copy-Item -LiteralPath (Join-Path $root $file.Key) (Join-Path $stage $file.Value)
    }
    & (Join-Path $PSScriptRoot "collect-licenses.ps1") -OutputDirectory (Join-Path $stage "LICENSES")
    Compress-Archive -Path (Join-Path $stage "*") -DestinationPath $zip
}
finally {
    if (Test-Path -LiteralPath $stage) { Remove-Item -LiteralPath $stage -Recurse -Force }
}
Write-Host $zip
Write-Host "SHA-256 $((Get-FileHash -LiteralPath $zip).Hash.ToLowerInvariant())"
