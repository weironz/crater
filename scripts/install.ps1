# crater one-line installer for Windows (PowerShell 5.1 & PowerShell 7+).
#
#   powershell -ExecutionPolicy ByPass -c "irm https://raw.githubusercontent.com/weironz/crater/main/scripts/install.ps1 | iex"
#
# Customize version or install directory via environment variables (or script params):
#   $env:CRATER_VERSION = "v0.3.5"
#   $env:CRATER_PREFIX  = "$env:USERPROFILE\.local\bin"
#
# Design principles (same as scripts/install.sh and `crater update`):
# - Mandatory SHA256SUMS verification (no opt-out flag).
# - Installs to a user-owned directory by default (%USERPROFILE%\.local\bin) — no admin/UAC.
# - Fail fast on any error; atomic-safe swap for running crater.exe.
param(
    [string]$Version = $(if ($env:CRATER_VERSION) { $env:CRATER_VERSION } else { "latest" }),
    [string]$Prefix  = $(if ($env:CRATER_PREFIX)  { $env:CRATER_PREFIX }  else { Join-Path $env:USERPROFILE ".local\bin" })
)

$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"

# Ensure TLS 1.2 on Windows PowerShell 5.1 (required by GitHub).
try {
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
} catch {
    # PowerShell 7+ uses OS defaults and does not require ServicePointManager.
}

$Repo = "weironz/crater"
$Headers = @{ "User-Agent" = "crater-installer" }

function Die([string]$Message) {
    Write-Error "crater install failed: $Message"
    exit 1
}

function Resolve-Target {
    $arch = $env:PROCESSOR_ARCHITECTURE
    if ($env:PROCESSOR_ARCHITEW6432) {
        $arch = $env:PROCESSOR_ARCHITEW6432
    }
    switch -Regex ($arch) {
        '^(AMD64|x86_64|X64)$' { return @("x86_64-pc-windows-msvc") }
        '^(ARM64|aarch64)$'    { return @("aarch64-pc-windows-msvc", "x86_64-pc-windows-msvc") }
        default                { Die "Unsupported Windows architecture '$arch' (supported: AMD64, ARM64)." }
    }
}

function Resolve-Version([string]$Requested) {
    if ($Requested -ne "latest") {
        if ($Requested.StartsWith("v")) { return $Requested }
        return "v$Requested"
    }
    $apiUrl = "https://api.github.com/repos/$Repo/releases/latest"
    try {
        $release = Invoke-RestMethod -Uri $apiUrl -Headers $Headers -UseBasicParsing
    } catch {
        Die "Unable to query latest release from GitHub API ($($_.Exception.Message)). Set `$env:CRATER_VERSION='vX.Y.Z' to pin a version."
    }
    if (-not $release.tag_name) {
        Die "GitHub API response did not contain tag_name."
    }
    return [string]$release.tag_name
}

function Find-Checksum([string[]]$Lines, [string]$AssetName) {
    foreach ($line in $Lines) {
        if ($line -match '^\s*([0-9a-fA-F]{64})\s+[* ]?(.+?)\s*$') {
            $hash = $Matches[1].ToLowerInvariant()
            $name = $Matches[2].Trim()
            if ($name -eq $AssetName) {
                return $hash
            }
        }
    }
    return $null
}

function Ensure-UserPath([string]$Dir) {
    $normDir = $Dir.TrimEnd('\')
    $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
    $entries = @()
    if ($userPath) {
        $entries = $userPath.Split(';') | Where-Object { $_ -and $_.Trim() -ne "" }
    }
    $alreadyInUser = $false
    foreach ($e in $entries) {
        if ($e.Trim().TrimEnd('\').Equals($normDir, [System.StringComparison]::OrdinalIgnoreCase)) {
            $alreadyInUser = $true
            break
        }
    }
    if (-not $alreadyInUser) {
        $newUserPath = if ($entries.Count -gt 0) { ($entries -join ';') + ';' + $normDir } else { $normDir }
        [Environment]::SetEnvironmentVariable("Path", $newUserPath, "User")
        Write-Host "  Added $normDir to User PATH (effective in new terminals)."
    }

    # Also update current session PATH so `crater` works immediately.
    $sessionEntries = $env:Path.Split(';') | Where-Object { $_ -and $_.Trim() -ne "" }
    $inSession = $false
    foreach ($e in $sessionEntries) {
        if ($e.Trim().TrimEnd('\').Equals($normDir, [System.StringComparison]::OrdinalIgnoreCase)) {
            $inSession = $true
            break
        }
    }
    if (-not $inSession) {
        $env:Path = "$normDir;$env:Path"
    }
}

$Tag = Resolve-Version $Version
$Candidates = Resolve-Target
$BaseUrl = "https://github.com/$Repo/releases/download/$Tag"

$TmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("crater-install-" + [System.Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $TmpDir -Force | Out-Null

try {
    # 1. Fetch SHA256SUMS first so we can select the best available Windows asset
    #    (prefers .zip, falls back to .tar.gz; on ARM64 falls back to x86_64 if needed).
    $SumsPath = Join-Path $TmpDir "SHA256SUMS"
    try {
        Invoke-WebRequest -Uri "$BaseUrl/SHA256SUMS" -OutFile $SumsPath -Headers $Headers -UseBasicParsing
    } catch {
        Die "Failed to download $BaseUrl/SHA256SUMS ($($_.Exception.Message))."
    }
    $SumLines = Get-Content -Path $SumsPath

    $SelectedTarget = $null
    $SelectedAsset = $null
    $ExpectedHash = $null
    foreach ($t in $Candidates) {
        foreach ($ext in @("zip", "tar.gz")) {
            $asset = "crater-$t.$ext"
            $h = Find-Checksum -Lines $SumLines -AssetName $asset
            if ($h) {
                $SelectedTarget = $t
                $SelectedAsset = $asset
                $ExpectedHash = $h
                break
            }
        }
        if ($SelectedAsset) { break }
    }

    if (-not $SelectedAsset) {
        Die "Release $Tag does not contain a Windows binary in SHA256SUMS (checked: $($Candidates -join ', '))."
    }

    Write-Host "crater $Tag ($SelectedTarget) -> $Prefix"

    # 2. Download archive.
    $ArchivePath = Join-Path $TmpDir $SelectedAsset
    try {
        Invoke-WebRequest -Uri "$BaseUrl/$SelectedAsset" -OutFile $ArchivePath -Headers $Headers -UseBasicParsing
    } catch {
        Die "Failed to download $BaseUrl/$SelectedAsset ($($_.Exception.Message))."
    }

    # 3. Verify SHA256 checksum (mandatory).
    $ActualHash = (Get-FileHash -Path $ArchivePath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($ActualHash -ne $ExpectedHash) {
        Die "SHA256 mismatch for $SelectedAsset!`n  expected: $ExpectedHash`n  actual:   $ActualHash`nDo NOT bypass checksum verification."
    }
    Write-Host "  SHA256 verified"

    # 4. Extract crater.exe.
    $ExtractDir = Join-Path $TmpDir "extract"
    New-Item -ItemType Directory -Path $ExtractDir -Force | Out-Null
    if ($SelectedAsset.EndsWith(".zip")) {
        Expand-Archive -Path $ArchivePath -DestinationPath $ExtractDir -Force
    } else {
        $tarCmd = Get-Command tar.exe -ErrorAction SilentlyContinue
        if (-not $tarCmd) {
            Die "tar.exe not found to extract $SelectedAsset."
        }
        & $tarCmd.Source -xzf $ArchivePath -C $ExtractDir
        if ($LASTEXITCODE -ne 0) {
            Die "tar extraction failed (exit code $LASTEXITCODE)."
        }
    }

    $ExtractedBin = Get-ChildItem -Path $ExtractDir -Filter "crater.exe" -Recurse | Select-Object -First 1
    if (-not $ExtractedBin) {
        Die "Archive $SelectedAsset did not contain crater.exe."
    }

    # 5. Install safely into Prefix (handles overwriting a running crater.exe).
    New-Item -ItemType Directory -Path $Prefix -Force | Out-Null
    $DestExe = Join-Path $Prefix "crater.exe"
    $TmpExe  = Join-Path $Prefix ".crater.new.exe"
    $OldExe  = Join-Path $Prefix "crater.exe.old"

    Copy-Item -Path $ExtractedBin.FullName -Destination $TmpExe -Force
    if (Test-Path $OldExe) {
        Remove-Item -Path $OldExe -Force -ErrorAction SilentlyContinue
    }
    if (Test-Path $DestExe) {
        Move-Item -Path $DestExe -Destination $OldExe -Force
    }
    try {
        Move-Item -Path $TmpExe -Destination $DestExe -Force
    } catch {
        if (Test-Path $OldExe) {
            Move-Item -Path $OldExe -Destination $DestExe -Force -ErrorAction SilentlyContinue
        }
        Remove-Item -Path $TmpExe -Force -ErrorAction SilentlyContinue
        Die "Failed to install crater.exe into $Prefix ($($_.Exception.Message))."
    }
    if (Test-Path $OldExe) {
        Remove-Item -Path $OldExe -Force -ErrorAction SilentlyContinue
    }

    # 6. Ensure Prefix is in User PATH and self-test the installed binary.
    Ensure-UserPath $Prefix
    Write-Host "  Installed -> $DestExe"

    $verOut = & $DestExe --version
    if ($LASTEXITCODE -ne 0) {
        Die "crater.exe installed but failed --version check (exit code $LASTEXITCODE)."
    }
    Write-Host "  $verOut"
    Write-Host ""
    Write-Host "Next steps:"
    Write-Host "  crater types                     list built-in resource types"
    Write-Host "  crater lint <blueprint.yaml>     static check without SSH"
    Write-Host "  crater plan -f <bp> -i <inv>     read-only dry-run plan"
    Write-Host "  crater update                    upgrade crater in place"
} finally {
    if (Test-Path $TmpDir) {
        Remove-Item -Path $TmpDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}
