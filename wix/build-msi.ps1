[CmdletBinding()]
param(
    [switch]$Build,
    [ValidateSet("x64", "arm64", "x86")]
    [string]$Arch = "x64",
    [string]$TargetBinDir = "target\release",
    [string]$Notes = "",
    [switch]$Publish,
    [string]$Tag = "",
    [string]$ReleaseTitle = "",
    [string]$Repo = "",
    [switch]$Draft,
    [switch]$Prerelease,
    [switch]$Clobber
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

foreach ($toolDir in @(
    (Join-Path $env:USERPROFILE ".cargo\bin"),
    (Join-Path $env:USERPROFILE ".dotnet\tools")
)) {
    if ((Test-Path $toolDir) -and -not ($env:PATH -split ";" | Where-Object { $_ -ieq $toolDir })) {
        $env:PATH = "$toolDir;$env:PATH"
    }
}

$repoRoot = Split-Path -Parent $PSScriptRoot
Push-Location $repoRoot
try {
    # OVMF firmware is staged by firmware\fetch.ps1 and installed next to myvm.exe.
    $firmwareDir = "firmware\ovmf"
    $firmwareFiles = @("code.fd", "vars.fd", "shell.efi")
    $missingFirmware = @($firmwareFiles | Where-Object { -not (Test-Path (Join-Path $firmwareDir $_)) })
    if ($missingFirmware.Count -gt 0) {
        throw "OVMF firmware is missing from '$firmwareDir' ($($missingFirmware -join ', ')). Run firmware\fetch.ps1 first."
    }

    foreach ($artwork in @("assets\icon.ico", "wix\banner.bmp", "wix\dialog.bmp")) {
        if (-not (Test-Path $artwork)) {
            throw "Missing '$artwork'. Generate the artwork with: cargo run -p myvm --example render_assets"
        }
    }

    # The Linux Docker manager is built inside the engine by scripts\build-dock.ps1. A development build may go
    # without it, with a warning. A release may not.
    $dockBinary = "apps\myvm\assets\dock\myvm-dock"
    $hasDock = Test-Path $dockBinary
    if (-not $hasDock) {
        if ($Publish) {
            throw "'$dockBinary' is missing. Run scripts\build-dock.ps1 first: a release ships the Docker manager."
        }
        Write-Warning "'$dockBinary' is missing, so the MSI will not include the Docker manager. Run scripts\build-dock.ps1 first for a complete build."
    }

    # The desktop agent (phase 4a) is built inside the engine by scripts\build-agent.ps1 and goes into the desktop
    # image. Without it the desktop still works, but the clipboard, the Desktop view and `myvm docker agent` do not.
    $agentBinary = "apps\myvm\assets\desktop\myvm-agent"
    $hasAgent = Test-Path $agentBinary
    if (-not $hasAgent) {
        if ($Publish) {
            throw "'$agentBinary' is missing. Run scripts\build-agent.ps1 first: a release ships the desktop agent."
        }
        Write-Warning "'$agentBinary' is missing, so the MSI will not include the desktop agent. Run scripts\build-agent.ps1 first for a complete build."
    }

    if ($Build) {
        # Windows PowerShell 5.1 turns native stderr (cargo's progress output) into a terminating
        # error under ErrorActionPreference=Stop, so relax it for this call and check the exit code.
        $prevEap = $ErrorActionPreference
        $ErrorActionPreference = "Continue"
        & cargo build --release -p myvm -p myvm-img 2>&1 | ForEach-Object { "$_" } | Write-Host
        $ErrorActionPreference = $prevEap
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build --release failed with exit code $LASTEXITCODE"
        }
    }

    foreach ($bin in @("myvm.exe", "myvmw.exe", "myvm-img.exe")) {
        $binPath = Join-Path $TargetBinDir $bin
        if (-not (Test-Path $binPath)) {
            throw "Release binary not found at '$binPath'. Run 'cargo build --release -p myvm -p myvm-img' first or pass -Build."
        }
    }

    # The version lives in the workspace package table, which the apps inherit.
    $cargoToml = Get-Content -Path "Cargo.toml" -Raw
    if ($cargoToml -notmatch '(?ms)^\[workspace\.package\]\s*$.*?^version\s*=\s*"([^"]+)"') {
        throw "Could not parse [workspace.package] version from Cargo.toml."
    }
    $version = $Matches[1]

    $outDir = "target\wix"
    New-Item -ItemType Directory -Force -Path $outDir | Out-Null

    $archLabel = switch ($Arch) {
        "x64"   { "x86_64" }
        "arm64" { "aarch64" }
        "x86"   { "x86" }
    }
    $msiPath = Join-Path $outDir "myvm-$version-$archLabel.msi"

    $wixArgs = @(
        "build",
        "wix\main.wxs",
        "-arch", $Arch,
        "-ext", "WixToolset.UI.wixext",
        "-d", "Version=$version",
        "-d", "CargoTargetBinDir=$TargetBinDir",
        "-d", "FirmwareDir=$firmwareDir",
        "-pdbtype", "none",
        "-o", $msiPath
    )

    if ($hasDock) {
        $wixArgs += @("-d", "HasDockBinary=1", "-d", "DockBinary=$dockBinary")
    }

    if ($hasAgent) {
        $wixArgs += @("-d", "HasAgentBinary=1", "-d", "AgentBinary=$agentBinary")
    }

    Write-Host "Building MSI: $msiPath"
    & wix @wixArgs
    if ($LASTEXITCODE -ne 0) {
        throw "wix build failed with exit code $LASTEXITCODE"
    }

    Write-Host "Validating MSI..."
    & wix msi validate $msiPath
    if ($LASTEXITCODE -ne 0) {
        throw "wix msi validate failed with exit code $LASTEXITCODE"
    }

    $msi = Get-Item $msiPath
    $hash = (Get-FileHash -Path $msi.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
    $metaPath = "$msiPath.json"
    $meta = [ordered]@{
        version    = $version
        arch       = $archLabel
        file_name  = $msi.Name
        size_bytes = $msi.Length
        sha256     = $hash
        notes      = $Notes
    }
    $metaJson = ($meta | ConvertTo-Json -Depth 4) + "`n"
    $metaFullPath = Join-Path $repoRoot $metaPath
    [System.IO.File]::WriteAllText($metaFullPath, $metaJson, [System.Text.UTF8Encoding]::new($false))

    Write-Host "Built: $($msi.FullName) ($([math]::Round($msi.Length / 1MB, 2)) MB)"
    Write-Host "Meta:  $((Get-Item $metaPath).FullName)"
    Write-Host "SHA256: $hash"

    if ($Publish) {
        if (-not (Get-Command gh -ErrorAction SilentlyContinue)) {
            throw "GitHub CLI ('gh') not found in PATH. Install it from https://cli.github.com/ and run 'gh auth login'."
        }

        $releaseTag = if ([string]::IsNullOrWhiteSpace($Tag)) { "v$version" } else { $Tag.Trim() }
        $title = if ([string]::IsNullOrWhiteSpace($ReleaseTitle)) { "MyVM v$version" } else { $ReleaseTitle.Trim() }
        $repoArgs = if ([string]::IsNullOrWhiteSpace($Repo)) { @() } else { @("--repo", $Repo.Trim()) }

        $prevEap = $ErrorActionPreference
        $ErrorActionPreference = "Continue"
        & gh release view $releaseTag @repoArgs 2>&1 | Out-Null
        $releaseExists = ($LASTEXITCODE -eq 0)
        $ErrorActionPreference = $prevEap

        if ($releaseExists) {
            if (-not $Clobber) {
                throw "GitHub release '$releaseTag' already exists. Pass -Clobber to upload/replace assets on the existing release."
            }

            Write-Host "Uploading MSI assets to existing GitHub release '$releaseTag'..."
            & gh release upload $releaseTag $msi.FullName $metaFullPath --clobber @repoArgs
            if ($LASTEXITCODE -ne 0) {
                throw "gh release upload failed with exit code $LASTEXITCODE"
            }

            $editArgs = @("release", "edit", $releaseTag)
            $needsEdit = $false
            if (-not [string]::IsNullOrWhiteSpace($ReleaseTitle)) {
                $editArgs += @("--title", $title)
                $needsEdit = $true
            }
            if (-not [string]::IsNullOrWhiteSpace($Notes)) {
                $editArgs += @("--notes", $Notes)
                $needsEdit = $true
            }
            if ($needsEdit) {
                $editArgs += $repoArgs
                & gh @editArgs
                if ($LASTEXITCODE -ne 0) {
                    throw "gh release edit failed with exit code $LASTEXITCODE"
                }
            }
        }
        else {
            Write-Host "Creating GitHub release '$releaseTag' ($title)..."
            $createArgs = @(
                "release", "create", $releaseTag,
                $msi.FullName, $metaFullPath,
                "--title", $title
            )
            if (-not [string]::IsNullOrWhiteSpace($Notes)) {
                $createArgs += @("--notes", $Notes)
            }
            else {
                $createArgs += "--generate-notes"
            }
            if ($Draft) {
                $createArgs += "--draft"
            }
            if ($Prerelease) {
                $createArgs += "--prerelease"
            }
            $createArgs += $repoArgs

            & gh @createArgs
            if ($LASTEXITCODE -ne 0) {
                throw "gh release create failed with exit code $LASTEXITCODE"
            }
        }

        Write-Host "Published to GitHub release '$releaseTag'."
    }
}
finally {
    Pop-Location
}
