<#
.SYNOPSIS
    Builds the Linux Docker manager (myvm-dock) inside the engine VM and writes the binary to
    apps/myvm/assets/dock/myvm-dock. That file is git-ignored; the installer ships it.

.DESCRIPTION
    1. Makes sure the engine answers on tcp://127.0.0.1:<Port>, starting it with `myvm docker start` if not.
    2. Assembles a build context in a temporary folder: a generated workspace Cargo.toml that holds the three
       crates (dockerkit, dockui, myvm-dock) with the workspace entries they use, the root Cargo.lock, the
       crates' sources, and the icon assets that dockui embeds (assets/icon.svg and assets/icons).
    3. Builds apps/myvm/assets/dock/Dockerfile.build on the engine with the classic builder, so no BuildKit
       is needed.
    4. Copies the binary out of the export image with `docker create` and `docker cp`, and checks that it is
       an ELF file.

    With -Image it also builds the myvm/dock runtime image from apps/myvm/assets/dock/Dockerfile.

.PARAMETER MyVm
    The myvm CLI, used to start the engine. Default: target\release\myvm.exe in this repository.

.PARAMETER Port
    The engine's API port on 127.0.0.1. Default: 2375.

.PARAMETER Image
    Also build the myvm/dock runtime image from the binary. That image is built on the desktop image (the
    Dockerfile's BASE argument), so the engine must have a myvm/desktop image: turn the desktop on first.

.PARAMETER Base
    The desktop image the dock is built on, such as myvm/desktop:b6d63e5ab892. Default: the newest
    myvm/desktop image on the engine. Only used with -Image.
#>
[CmdletBinding()]
param(
    [string]$MyVm = '',
    [int]$Port = 2375,
    [switch]$Image,
    [string]$Base = ''
)

$ErrorActionPreference = 'Stop'

$Root = Split-Path -Parent $PSScriptRoot
if (-not $MyVm) { $MyVm = Join-Path $Root 'target\release\myvm.exe' }
$DockDir = Join-Path $Root 'apps\myvm\assets\dock'
$Output = Join-Path $DockDir 'myvm-dock'
$DockerHost = "tcp://127.0.0.1:$Port"
$Crates = @('crates/dockerkit', 'crates/dockui', 'apps/myvm-dock')
# The workspace keys the generated manifest must not invent: these come from [workspace.package].
$PackageKeys = @('version', 'edition', 'license')

if (-not (Get-Command docker -ErrorAction SilentlyContinue)) {
    throw 'The docker CLI was not found on PATH. Install Docker Desktop, or add its bin folder to PATH.'
}
if (-not (Test-Path $MyVm)) {
    throw "myvm.exe was not found at $MyVm. Build it first (cargo build --release) or pass -MyVm."
}

function Test-Engine {
    & docker -H $DockerHost version | Out-Null
    return ($LASTEXITCODE -eq 0)
}

if (-not (Test-Engine)) {
    Write-Host "The engine does not answer on $DockerHost. Starting it with 'myvm docker start'."
    & $MyVm docker start
    if ($LASTEXITCODE -ne 0) { throw "myvm docker start failed with exit code $LASTEXITCODE." }
    if (-not (Test-Engine)) { throw "The engine still does not answer on $DockerHost." }
}

# A temporary folder holds both build contexts. It is removed at the end, whatever happens.
$Work = Join-Path $env:TEMP ('myvm-dock-build-' + [guid]::NewGuid().ToString('N'))
$BuildCtx = Join-Path $Work 'build'
New-Item -ItemType Directory -Force -Path $BuildCtx | Out-Null

try {
    # ----- the generated workspace manifest -----------------------------------------------------
    # Which workspace dependencies the three crates use, by name.
    $needed = @{}
    foreach ($crate in $Crates) {
        $manifest = Join-Path $Root (Join-Path $crate 'Cargo.toml')
        foreach ($line in [System.IO.File]::ReadAllLines($manifest)) {
            if ($line -match '^\s*([A-Za-z0-9_-]+)\.workspace\s*=\s*true') { $needed[$Matches[1]] = $true }
            elseif ($line -match '^\s*([A-Za-z0-9_-]+)\s*=\s*\{\s*workspace\s*=\s*true') { $needed[$Matches[1]] = $true }
        }
    }

    # Copy [workspace.package] as it is, and the [workspace.dependencies] lines the crates need.
    $section = ''
    $packageLines = New-Object System.Collections.Generic.List[string]
    $depLines = New-Object System.Collections.Generic.List[string]
    $found = @{}
    foreach ($raw in [System.IO.File]::ReadAllLines((Join-Path $Root 'Cargo.toml'))) {
        $line = $raw.TrimEnd()
        if ($line -match '^\[(.+)\]\s*$') { $section = $Matches[1]; continue }
        if ($line -eq '') { continue }
        if ($section -eq 'workspace.package') {
            $packageLines.Add($line)
        }
        elseif ($section -eq 'workspace.dependencies' -and $line -match '^([A-Za-z0-9_-]+)\s*=') {
            $name = $Matches[1]
            if ($needed.ContainsKey($name)) {
                $depLines.Add($line)
                $found[$name] = $true
            }
        }
    }
    foreach ($name in $needed.Keys) {
        if ($PackageKeys -notcontains $name -and -not $found.ContainsKey($name)) {
            throw "The crates use workspace dependency '$name', but the root Cargo.toml does not define it."
        }
    }

    $manifestLines = New-Object System.Collections.Generic.List[string]
    $manifestLines.Add('# Generated by scripts/build-dock.ps1 from the root Cargo.toml. Only what the dock needs.')
    $manifestLines.Add('[workspace]')
    $manifestLines.Add('resolver = "3"')
    $manifestLines.Add('members = ["crates/dockerkit", "crates/dockui", "apps/myvm-dock"]')
    $manifestLines.Add('')
    $manifestLines.Add('[workspace.package]')
    foreach ($line in $packageLines) { $manifestLines.Add($line) }
    $manifestLines.Add('')
    $manifestLines.Add('[workspace.dependencies]')
    foreach ($line in $depLines) { $manifestLines.Add($line) }
    $utf8 = New-Object System.Text.UTF8Encoding $false
    [System.IO.File]::WriteAllText((Join-Path $BuildCtx 'Cargo.toml'), (($manifestLines -join "`n") + "`n"), $utf8)

    # ----- the rest of the context ---------------------------------------------------------------
    Copy-Item -Path (Join-Path $Root 'Cargo.lock') -Destination $BuildCtx
    Copy-Item -Path (Join-Path $DockDir 'Dockerfile.build') -Destination $BuildCtx
    foreach ($crate in $Crates) {
        $dest = Join-Path $BuildCtx $crate
        New-Item -ItemType Directory -Force -Path $dest | Out-Null
        Copy-Item -Path (Join-Path (Join-Path $Root $crate) '*') -Destination $dest -Recurse -Force
    }
    # dockui embeds these with include_str!("../../../assets/...") from crates/dockui/src.
    $assetsDest = Join-Path $BuildCtx 'assets'
    New-Item -ItemType Directory -Force -Path (Join-Path $assetsDest 'icons') | Out-Null
    Copy-Item -Path (Join-Path $Root 'assets\icon.svg') -Destination $assetsDest
    Copy-Item -Path (Join-Path $Root 'assets\icons\*') -Destination (Join-Path $assetsDest 'icons')

    # ----- build on the engine -----------------------------------------------------------------
    Push-Location $BuildCtx
    try {
        & docker -H $DockerHost build -f Dockerfile.build -t myvm/dock-build .
        if ($LASTEXITCODE -ne 0) { throw "docker build failed with exit code $LASTEXITCODE." }
    }
    finally {
        Pop-Location
    }

    # ----- copy the binary out -----------------------------------------------------------------
    # The export stage is a scratch image with no command, so `create` names one (it never runs).
    $cid = [string](& docker -H $DockerHost create myvm/dock-build /myvm-dock)
    if ($LASTEXITCODE -ne 0) { throw "docker create failed with exit code $LASTEXITCODE." }
    $cid = $cid.Trim()
    $tmp = Join-Path $DockDir ('myvm-dock.' + [guid]::NewGuid().ToString('N') + '.tmp')
    try {
        New-Item -ItemType Directory -Force -Path $DockDir | Out-Null
        & docker -H $DockerHost cp "${cid}:/myvm-dock" $tmp
        if ($LASTEXITCODE -ne 0) { throw "docker cp failed with exit code $LASTEXITCODE." }
        $magic = [System.IO.File]::ReadAllBytes($tmp) | Select-Object -First 4
        $isElf = ($magic.Count -eq 4) -and ($magic[0] -eq 0x7F) -and ($magic[1] -eq 0x45) -and ($magic[2] -eq 0x4C) -and ($magic[3] -eq 0x46)
        if (-not $isElf) { throw 'The extracted file is not an ELF binary.' }
        Move-Item -Force -Path $tmp -Destination $Output
    }
    finally {
        & docker -H $DockerHost rm -f $cid | Out-Null
        if (Test-Path $tmp) { Remove-Item -Force -Path $tmp }
    }
    $sizeMiB = [math]::Round((Get-Item $Output).Length / 1MB, 1)
    Write-Host "Wrote $Output ($sizeMiB MiB)."

    # ----- the runtime image (optional) --------------------------------------------------------
    if ($Image) {
        # The Dockerfile starts FROM ${BASE}, the desktop image, so the dock shares its layers.
        $baseTag = $Base
        if (-not $baseTag) {
            $baseTag = [string](& docker -H $DockerHost image ls myvm/desktop --format '{{.Repository}}:{{.Tag}}' | Select-Object -First 1)
        }
        if (-not $baseTag) {
            throw 'No myvm/desktop image is on the engine, and the dock is built on it. Turn the desktop on (myvm docker desktop enable), or pass -Base.'
        }
        Write-Host "Building the dock on $baseTag"
        $ImageCtx = Join-Path $Work 'image'
        New-Item -ItemType Directory -Force -Path $ImageCtx | Out-Null
        Copy-Item -Path (Join-Path $DockDir 'Dockerfile') -Destination $ImageCtx
        Copy-Item -Path $Output -Destination (Join-Path $ImageCtx 'myvm-dock')
        Push-Location $ImageCtx
        try {
            & docker -H $DockerHost build --build-arg "BASE=$baseTag" -t myvm/dock .
            if ($LASTEXITCODE -ne 0) { throw "docker build of myvm/dock failed with exit code $LASTEXITCODE." }
        }
        finally {
            Pop-Location
        }
        Write-Host 'Built the myvm/dock image.'
    }
}
finally {
    if (Test-Path $Work) { Remove-Item -Recurse -Force -Path $Work }
}
