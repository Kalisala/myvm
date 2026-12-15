# Downloads the pinned OVMF (UEFI) firmware into firmware/ovmf and verifies it.
# Source: https://github.com/rust-osdev/ovmf-prebuilt (edk2-stable202611, RELEASE,
# OvmfPkgX64, TPM1/TPM2 enabled, no SMM). License: BSD-2-Clause-Patent (edk2).
$ErrorActionPreference = 'Stop'
$tag = 'edk2-stable202611-r1'
$url = "https://github.com/rust-osdev/ovmf-prebuilt/releases/download/$tag/$tag-bin.tar.xz"
$expected = @{
    'code.fd'   = '8cea846094969a264c1232d3ca04dd076b0f3eae916cb8603f64a5bf06559b30'
    'vars.fd'   = '5d2ac383371b408398accee7ec27c8c09ea5b74a0de0ceea6513388b15be5d1e'
    'shell.efi' = '9fdab4acac90ec429c533e8693517b3c44732646df1c67435a459b5fa628c78c'
}
$dest = Join-Path $PSScriptRoot 'ovmf'
$tmp = Join-Path ([IO.Path]::GetTempPath()) "myvm-ovmf-$tag"
New-Item -ItemType Directory -Force $tmp, $dest | Out-Null
$archive = Join-Path $tmp 'ovmf.tar.xz'
Invoke-WebRequest -Uri $url -OutFile $archive
tar -xJf $archive -C $tmp
foreach ($name in $expected.Keys) {
    $src = Join-Path $tmp "$tag-bin/x64/$name"
    $hash = (Get-FileHash -Algorithm SHA256 $src).Hash.ToLower()
    if ($hash -ne $expected[$name]) { throw "$name checksum mismatch: $hash" }
    Copy-Item $src (Join-Path $dest $name) -Force
}
Write-Host "OVMF $tag installed in $dest"
