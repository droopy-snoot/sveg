# Release build with no local paths (and so no user name) inside the exe.
$ErrorActionPreference = 'Stop'
if ($env:RUSTFLAGS -or $env:CARGO_ENCODED_RUSTFLAGS) { throw 'Unset RUSTFLAGS: it replaces the flags in .cargo/config.toml.' }
Set-Location $PSScriptRoot
$cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { "$env:USERPROFILE\.cargo" }
# rustc applies the last matching prefix, so the more specific ones come later.
$flags = @("$env:USERPROFILE=~", "$PSScriptRoot=sveg", "$cargoHome=cargo") |
    ForEach-Object { "'''--remap-path-prefix=$_'''" }
# Cargo appends these to the flags of .cargo/config.toml.
cargo build --release --config "target.x86_64-pc-windows-msvc.rustflags=[$($flags -join ',')]"
if ($LASTEXITCODE) { throw 'Build failed.' }

$bytes = [IO.File]::ReadAllBytes("$PSScriptRoot\target\release\sveg.exe")
# The profile folder is not always named after the account.
$names = @($env:USERNAME, (Split-Path $env:USERPROFILE -Leaf)) | Select-Object -Unique
foreach ($encoding in [Text.Encoding]::GetEncoding(28591), [Text.Encoding]::UTF8, [Text.Encoding]::Unicode) {
    $text = $encoding.GetString($bytes)
    foreach ($name in $names) {
        if ($text.IndexOf($name, [StringComparison]::OrdinalIgnoreCase) -ge 0) {
            throw 'The user name is still inside sveg.exe.'
        }
    }
}
'OK: target\release\sveg.exe, user name not found.'
