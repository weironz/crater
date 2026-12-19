# Local release script for crater (invoked via `just release vX.Y.Z`).
#
# Performs an end-to-end local release without triggering CI production deploy:
#   1. Validates clean working tree and target semver.
#   2. Bumps Cargo.toml + Cargo.lock to <version> (if needed).
#   3. Runs fmt / clippy -D warnings / test gate.
#   4. Builds & verifies Windows (x86_64-pc-windows-msvc) + Linux static musl
#      (x86_64-unknown-linux-musl via Docker) release archives and SHA256SUMS.
#   5. Commits `chore(release): vX.Y.Z`, tags `vX.Y.Z`, pushes to origin/main,
#      and publishes the GitHub Release via `gh release create/upload`.
param(
    [Parameter(Mandatory = $true)]
    [string]$Version,
    [switch]$DryRun,
    [switch]$SkipDocker,
    [string]$DockerHubImage = "",
    [string]$AcrImage = ""
)

$ErrorActionPreference = "Stop"

# Normalize version ("0.3.5" / "v0.3.5" -> Ver="0.3.5", Tag="v0.3.5").
$Ver = $Version.Trim().TrimStart('v')
if ($Ver -notmatch '^\d+\.\d+\.\d+(-[0-9A-Za-z.-]+)?$') {
    throw "Invalid semver '$Version' (expected e.g. v0.3.5 or 0.3.5)."
}
$Tag = "v$Ver"

$Repo = Split-Path -Parent $PSScriptRoot
Push-Location $Repo
try {
    # 1. Pre-flight checks.
    $branch = (git branch --show-current).Trim()
    if ($branch -ne "main") {
        throw "Refusing to release from branch '$branch' (switch to 'main' first)."
    }
    $dirty = git status --porcelain
    if ($dirty) {
        throw "Working tree is not clean. Commit or stash changes before running release:`n$($dirty -join "`n")"
    }
    if (-not $DryRun) {
        gh auth status | Out-Null
        if ($LASTEXITCODE -ne 0) { throw "gh CLI is not authenticated (run `gh auth login`)." }
    }
    $prevEap = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    docker info 2>&1 | Out-Null
    $dockerOk = ($LASTEXITCODE -eq 0)
    $ErrorActionPreference = $prevEap
    if (-not $dockerOk) {
        throw "Docker is required to build the Linux static musl release artifact locally."
    }

    Write-Host "==> Preparing local release $Tag ($Ver)" -ForegroundColor Cyan

    # 2. Bump workspace version in Cargo.toml & sync Cargo.lock.
    $cargoTomlPath = Join-Path $Repo "Cargo.toml"
    $cargoToml = [System.IO.File]::ReadAllText($cargoTomlPath, (New-Object System.Text.UTF8Encoding($false)))
    if ($cargoToml -notmatch '(?m)^version\s*=\s*"([^"]+)"') {
        throw "Could not find workspace version in Cargo.toml."
    }
    $currentVer = $Matches[1]
    if ($currentVer -ne $Ver) {
        Write-Host "==> Bumping Cargo.toml version: $currentVer -> $Ver" -ForegroundColor Cyan
        $updated = [regex]::Replace($cargoToml, '(?m)^(version\s*=\s*")[^"]+(")', "`${1}$Ver`${2}", 1)
        # Preserve LF/UTF-8 without BOM so Cargo.toml diff stays minimal.
        [System.IO.File]::WriteAllText($cargoTomlPath, $updated, (New-Object System.Text.UTF8Encoding($false)))
        cargo update --workspace --offline
        if ($LASTEXITCODE -ne 0) { throw "cargo update --workspace failed ($LASTEXITCODE)." }
    } else {
        Write-Host "==> Cargo.toml already at version $Ver" -ForegroundColor DarkGray
    }

    # 3. Zero-warning verification gate on Windows.
    Write-Host "==> Running fmt, clippy, and test gate" -ForegroundColor Cyan
    cargo fmt --all --check
    if ($LASTEXITCODE -ne 0) { throw "cargo fmt --check failed." }

    $prevRustflags = $env:RUSTFLAGS
    try {
        $env:RUSTFLAGS = ""
        cargo clippy --workspace --all-targets --locked -- -D warnings
        if ($LASTEXITCODE -ne 0) { throw "cargo clippy failed." }

        $env:RUSTFLAGS = "-D warnings"
        cargo test --workspace --locked
        if ($LASTEXITCODE -ne 0) { throw "cargo test failed." }

        # 4. Build Windows x86_64-pc-windows-msvc release binary.
        Write-Host "==> Building Windows x86_64-pc-windows-msvc release binary" -ForegroundColor Cyan
        $winTarget = "x86_64-pc-windows-msvc"
        cargo build --release --locked --target $winTarget -p crater-cli
        if ($LASTEXITCODE -ne 0) { throw "Windows release build failed." }
    } finally {
        $env:RUSTFLAGS = $prevRustflags
    }

    $winBin = Join-Path $Repo "target\$winTarget\release\crater.exe"
    $winVerOut = (& $winBin --version).Trim()
    if ($LASTEXITCODE -ne 0 -or $winVerOut -ne "crater $Ver") {
        throw "Windows binary version check failed: expected 'crater $Ver', got '$winVerOut'."
    }
    Write-Host "  Verified Windows binary: $winVerOut" -ForegroundColor Green

    # Prepare clean release staging directory.
    $relDir = Join-Path $Repo "dist\release-$Tag"
    if (Test-Path $relDir) { Remove-Item -Recurse -Force $relDir }
    New-Item -ItemType Directory -Force $relDir | Out-Null

    $winPkg = Join-Path $relDir ".pkg-win"
    New-Item -ItemType Directory -Force $winPkg | Out-Null
    Copy-Item $winBin (Join-Path $winPkg "crater.exe") -Force

    $winZip = Join-Path $relDir "crater-$winTarget.zip"
    $winTgz = Join-Path $relDir "crater-$winTarget.tar.gz"
    Compress-Archive -Path (Join-Path $winPkg "crater.exe") -DestinationPath $winZip -Force
    tar.exe -czf $winTgz -C $winPkg crater.exe
    if ($LASTEXITCODE -ne 0) { throw "tar.exe failed to package Windows archive." }
    Remove-Item -Recurse -Force $winPkg

    # 5. Build Linux x86_64-unknown-linux-musl static release binary via Docker.
    Write-Host "==> Building Linux x86_64-unknown-linux-musl static binary in Docker" -ForegroundColor Cyan
    $linuxTarget = "x86_64-unknown-linux-musl"
    $dockerScript = @'
#!/bin/sh
set -eu
if ! command -v musl-gcc >/dev/null 2>&1; then
  apt-get update -qq && apt-get install -y -qq musl-tools binutils >/dev/null
fi
rustup target add "$LINUX_TARGET" >/dev/null 2>&1 || true
cargo build --release --locked --target "$LINUX_TARGET" -p crater-cli
BIN="/tmp/target/$LINUX_TARGET/release/crater"
GOT="$("$BIN" --version)"
if [ "$GOT" != "crater $CRATER_VER" ]; then
  echo "Linux binary version mismatch: expected 'crater $CRATER_VER', got '$GOT'" >&2
  exit 1
fi
if readelf -l "$BIN" | grep -q INTERP; then
  echo "Linux binary is NOT statically linked (INTERP segment found)" >&2
  exit 1
fi
rm -rf /tmp/pkg && mkdir -p /tmp/pkg
cp "$BIN" /tmp/pkg/crater
strip /tmp/pkg/crater || true
tar -czf "/out/crater-$LINUX_TARGET.tar.gz" -C /tmp/pkg crater
echo "Verified Linux static musl binary: $GOT"
'@
    $dockerScriptPath = Join-Path $relDir ".docker-build.sh"
    [System.IO.File]::WriteAllText(
        $dockerScriptPath,
        ($dockerScript -replace "`r`n", "`n") + "`n",
        (New-Object System.Text.UTF8Encoding($false))
    )
    docker run --rm `
        -v "${Repo}:/work:ro" `
        -v "${relDir}:/out" `
        -v "crater-linux-cargo:/usr/local/cargo/registry" `
        -v "crater-linux-musl-target:/tmp/target" `
        -w /work `
        -e "CARGO_TARGET_DIR=/tmp/target" `
        -e "RUSTFLAGS=-D warnings" `
        -e "LINUX_TARGET=$linuxTarget" `
        -e "CRATER_VER=$Ver" `
        rust:1.98.0-trixie sh /out/.docker-build.sh
    $dockerExit = $LASTEXITCODE
    Remove-Item -Path $dockerScriptPath -Force -ErrorAction SilentlyContinue
    if ($dockerExit -ne 0) { throw "Linux static musl build in Docker failed." }

    # 6. Generate unified SHA256SUMS (LF line endings, GNU sha256sum format).
    $archives = Get-ChildItem -Path $relDir -File |
        Where-Object { $_.Name -like "*.tar.gz" -or $_.Name -like "*.zip" } |
        Sort-Object Name
    if ($archives.Count -eq 0) { throw "No release archives found in $relDir." }

    $sumLines = foreach ($a in $archives) {
        $h = (Get-FileHash -Path $a.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
        "$h  $($a.Name)"
    }
    $sumsPath = Join-Path $relDir "SHA256SUMS"
    [System.IO.File]::WriteAllText(
        $sumsPath,
        ($sumLines -join "`n") + "`n",
        (New-Object System.Text.UTF8Encoding($false))
    )
    Write-Host "==> Generated $sumsPath`:" -ForegroundColor Cyan
    Get-Content $sumsPath | ForEach-Object { Write-Host "  $_" }

    if ($DryRun) {
        if (-not $SkipDocker) {
            & (Join-Path $PSScriptRoot "docker-push-local.ps1") -Version $Ver -DryRun -DockerHubImage $DockerHubImage -AcrImage $AcrImage
            if ($LASTEXITCODE -ne 0) { throw "Local Docker image dry-run failed." }
        }
        Write-Host "==> DryRun complete. Artifacts staged in $relDir (nothing committed, tagged, or published)." -ForegroundColor Yellow
        return
    }

    # 7. Commit version bump, tag, and push to origin/main.
    $changed = git status --porcelain Cargo.toml Cargo.lock
    if ($changed) {
        git add Cargo.toml Cargo.lock
        git commit -m "chore(release): $Tag"
        if ($LASTEXITCODE -ne 0) { throw "git commit failed." }
    }

    $existingTag = git tag -l $Tag
    if (-not $existingTag) {
        git tag -a $Tag -m $Tag
        if ($LASTEXITCODE -ne 0) { throw "git tag $Tag failed." }
    }

    Write-Host "==> Pushing main and tag $Tag to origin" -ForegroundColor Cyan
    git push origin main
    if ($LASTEXITCODE -ne 0) { throw "git push origin main failed." }
    git push origin $Tag
    if ($LASTEXITCODE -ne 0) { throw "git push origin $Tag failed." }

    # 8. Publish GitHub Release via gh CLI.
    $uploadFiles = @($archives | ForEach-Object { $_.FullName }) + @($sumsPath)
    Write-Host "==> Publishing GitHub Release $Tag" -ForegroundColor Cyan
    $prevEap = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    gh release view $Tag 2>&1 | Out-Null
    $releaseExists = ($LASTEXITCODE -eq 0)
    $ErrorActionPreference = $prevEap
    if ($releaseExists) {
        gh release upload $Tag @uploadFiles --clobber
        if ($LASTEXITCODE -ne 0) { throw "gh release upload failed." }
    } else {
        gh release create $Tag --title "crater $Tag" --generate-notes --verify-tag @uploadFiles
        if ($LASTEXITCODE -ne 0) { throw "gh release create failed." }
    }

    Write-Host "==> Release $Tag published successfully!" -ForegroundColor Green
    gh release view $Tag --json url,assets --jq '.url'

    # 9. Build and push Docker Hub + Aliyun ACR image (reuses staged musl archive).
    if (-not $SkipDocker) {
        Write-Host "==> Building and pushing Docker Hub + ACR images for $Tag" -ForegroundColor Cyan
        & (Join-Path $PSScriptRoot "docker-push-local.ps1") -Version $Ver -DockerHubImage $DockerHubImage -AcrImage $AcrImage
        if ($LASTEXITCODE -ne 0) { throw "Local Docker image build/push failed." }
    } else {
        Write-Host "==> Skipped Docker image build/push (-SkipDocker)" -ForegroundColor DarkGray
    }
} finally {
    Pop-Location
}
