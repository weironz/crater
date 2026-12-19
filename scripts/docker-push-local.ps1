# Build and optionally push crater container image(s) locally using docker buildx.
#
# Reuses prebuilt static musl release archives from `dist/release-v<Ver>/` so we
# never compile Rust inside QEMU. Uses `--provenance=false --sbom=false` so
# Aliyun ACR accepts the pushed manifest (same contract as .github/workflows/release.yml).
#
# Usage:
#   just docker-release v0.3.8
#   just docker-release-dry-run v0.3.8
#   pwsh scripts/docker-push-local.ps1 -Version v0.3.8 -DryRun
param(
    [Parameter(Mandatory = $true)]
    [string]$Version,
    [string]$Archive = "",
    [string]$Arm64Archive = "",
    [string]$DockerHubImage = "",
    [string]$AcrImage = "",
    [switch]$DryRun
)

$ErrorActionPreference = "Stop"

$Ver = $Version.Trim().TrimStart('v')
if ($Ver -notmatch '^\d+\.\d+\.\d+(-[0-9A-Za-z.-]+)?$') {
    throw "Invalid semver '$Version' (expected e.g. v0.3.8 or 0.3.8)."
}
$Tag = "v$Ver"

if (-not $DockerHubImage) {
    $DockerHubImage = if ($env:CRATER_DOCKERHUB_IMAGE) { $env:CRATER_DOCKERHUB_IMAGE } else { "willdockerhub/crater" }
}
if (-not $AcrImage) {
    $AcrImage = if ($env:CRATER_ACR_IMAGE) { $env:CRATER_ACR_IMAGE } else { "registry.cn-shenzhen.aliyuncs.com/willspace/crater" }
}

$Repo = Split-Path -Parent $PSScriptRoot
$RelDir = Join-Path $Repo "dist\release-$Tag"
if (-not $Archive) {
    $Archive = Join-Path $RelDir "crater-x86_64-unknown-linux-musl.tar.gz"
}
if (-not (Test-Path $Archive)) {
    throw "Linux amd64 musl archive not found: $Archive (run 'just release-dry-run $Tag' or 'just release $Tag' first)."
}
if (-not $Arm64Archive) {
    $CandidateArm = Join-Path $RelDir "crater-aarch64-unknown-linux-musl.tar.gz"
    if (Test-Path $CandidateArm) { $Arm64Archive = $CandidateArm }
}

$prevEap = $ErrorActionPreference
$ErrorActionPreference = "Continue"
docker info 2>&1 | Out-Null
$dockerOk = ($LASTEXITCODE -eq 0)
$ErrorActionPreference = $prevEap
if (-not $dockerOk) {
    throw "Docker is required to build and push crater container images."
}

$Dockerfile = Join-Path $Repo "docker\Dockerfile"
$Ctx = Join-Path ([System.IO.Path]::GetTempPath()) ("crater-docker-" + [System.Guid]::NewGuid().ToString("N"))
$DistDir = Join-Path $Ctx "dist"
New-Item -ItemType Directory -Force $DistDir | Out-Null

try {
    $ExtractAmd = Join-Path $Ctx ".extract-amd64"
    New-Item -ItemType Directory -Force $ExtractAmd | Out-Null
    tar.exe -xzf $Archive -C $ExtractAmd
    if ($LASTEXITCODE -ne 0) { throw "Failed to extract $Archive" }
    Copy-Item (Join-Path $ExtractAmd "crater") (Join-Path $DistDir "crater-amd64") -Force

    $Platforms = @("linux/amd64")
    if ($Arm64Archive -and (Test-Path $Arm64Archive)) {
        $ExtractArm = Join-Path $Ctx ".extract-arm64"
        New-Item -ItemType Directory -Force $ExtractArm | Out-Null
        tar.exe -xzf $Arm64Archive -C $ExtractArm
        if ($LASTEXITCODE -ne 0) { throw "Failed to extract $Arm64Archive" }
        Copy-Item (Join-Path $ExtractArm "crater") (Join-Path $DistDir "crater-arm64") -Force
        $Platforms += "linux/arm64"
    }

    $PlatformArg = $Platforms -join ","
    $Tags = @(
        "${DockerHubImage}:${Ver}",
        "${DockerHubImage}:latest",
        "${AcrImage}:${Ver}",
        "${AcrImage}:latest"
    )
    $TagArgs = foreach ($t in $Tags) { @("-t", $t) }

    Write-Host "==> Building crater Docker image ($PlatformArg)" -ForegroundColor Cyan
    if ($DryRun) {
        if ($Platforms.Count -eq 1) {
            docker buildx build --platform $PlatformArg --provenance=false --sbom=false -f $Dockerfile @TagArgs --load $Ctx
            if ($LASTEXITCODE -ne 0) { throw "docker buildx build (--load) failed ($LASTEXITCODE)." }
            $verOut = (docker run --rm "${DockerHubImage}:${Ver}" --version).Trim()
            if ($LASTEXITCODE -ne 0 -or $verOut -ne "crater $Ver") {
                throw "Container version check failed: expected 'crater $Ver', got '$verOut'."
            }
            Write-Host "  Verified Docker image: $verOut" -ForegroundColor Green
        } else {
            docker buildx build --platform $PlatformArg --provenance=false --sbom=false -f $Dockerfile @TagArgs $Ctx
            if ($LASTEXITCODE -ne 0) { throw "docker buildx build (multi-arch dry-run) failed ($LASTEXITCODE)." }
        }
        Write-Host "==> DryRun complete. Tags built (not pushed): $($Tags -join ', ')" -ForegroundColor Yellow
    } else {
        docker buildx build --platform $PlatformArg --provenance=false --sbom=false -f $Dockerfile @TagArgs --push $Ctx
        if ($LASTEXITCODE -ne 0) { throw "docker buildx build (--push) failed ($LASTEXITCODE)." }
        Write-Host "==> Pushed Docker images:" -ForegroundColor Green
        $Tags | ForEach-Object { Write-Host "  $_" }
    }
} finally {
    Remove-Item -Recurse -Force $Ctx -ErrorAction SilentlyContinue
}
