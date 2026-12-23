<#
.SYNOPSIS
    Builds the mod and packs it for a release: dist\leonida-news-<version>.zip and its SHA-256.
#>
$ErrorActionPreference = 'Stop'
Push-Location $PSScriptRoot
try {
    $version = (Select-String -Path mod\mod.toml -Pattern '^version = "([^"]+)"').Matches[0].Groups[1].Value
    # Panic messages name source files: without the folders of the build machine.
    $cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
    $rustSrc = & rustc --print sysroot
    $env:CARGO_ENCODED_RUSTFLAGS = @(
        '-Ctarget-cpu=x86-64-v3', '-Clink-arg=/PDBALTPATH:%_PDB%',
        "--remap-path-prefix=$cargoHome=cargo", "--remap-path-prefix=$rustSrc=rust", "--remap-path-prefix=$PSScriptRoot=."
    ) -join [char]0x1f
    cargo build --release --locked -p news
    if ($LASTEXITCODE -ne 0) { throw 'build failed' }
    $target = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { 'target' }
    New-Item -ItemType Directory -Force dist | Out-Null
    $zip = "dist\leonida-news-$version.zip"
    if (Test-Path $zip) { Remove-Item $zip }
    # Not Compress-Archive: Windows PowerShell writes backslashes into the zip.
    Add-Type -AssemblyName System.IO.Compression, System.IO.Compression.FileSystem
    $archive = [IO.Compression.ZipFile]::Open((Join-Path $PSScriptRoot $zip), 'Create')
    try {
        foreach ($file in "$target\release\news.dll", 'mod\mod.toml', 'LICENSE', 'README.md') {
            $path = (Resolve-Path $file).Path
            $name = 'mods/a6/news/' + (Split-Path $path -Leaf)
            [void][IO.Compression.ZipFileExtensions]::CreateEntryFromFile($archive, $path, $name)
        }
    } finally {
        $archive.Dispose()
    }
    $hash = (Get-FileHash $zip -Algorithm SHA256).Hash.ToLower()
    [IO.File]::WriteAllText((Join-Path $PSScriptRoot "$zip.sha256"), "$hash  leonida-news-$version.zip`n")
    Write-Host "$zip  $hash"
} finally {
    Pop-Location
}
