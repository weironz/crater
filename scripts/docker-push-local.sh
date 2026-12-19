#!/usr/bin/env sh
# Build and optionally push crater container image(s) locally using docker buildx.
#
# Reuses prebuilt static musl release archives from `dist/release-v<Ver>/` so we
# never compile Rust inside QEMU. Uses `--provenance=false --sbom=false` so
# Aliyun ACR accepts the pushed manifest (same contract as .github/workflows/release.yml).
#
# Usage:
#   just docker-release v0.3.8
#   just docker-release-dry-run v0.3.8
#   sh scripts/docker-push-local.sh v0.3.8 --dry-run
#   sh scripts/docker-push-local.sh --version v0.3.8 --dry-run
#
# Options:
#   -v, --version <ver>         Target version (e.g. v0.3.8 or 0.3.8); may also be positional
#       --archive <path>        Override amd64 musl tar.gz archive path
#       --arm64-archive <path>  Override arm64 musl tar.gz archive path
#       --dockerhub-image <img> Override Docker Hub repo (default: $CRATER_DOCKERHUB_IMAGE or willdockerhub/crater)
#       --acr-image <img>       Override Aliyun ACR repo (default: $CRATER_ACR_IMAGE or registry.cn-shenzhen.aliyuncs.com/willspace/crater)
#       --dry-run               Build locally and smoke-check (--version for single-arch); do not push
#   -h, --help                  Show this help message
set -eu

VERSION=""
ARCHIVE=""
ARM64_ARCHIVE=""
DOCKERHUB_IMAGE="${CRATER_DOCKERHUB_IMAGE:-willdockerhub/crater}"
ACR_IMAGE="${CRATER_ACR_IMAGE:-registry.cn-shenzhen.aliyuncs.com/willspace/crater}"
DRY_RUN=0

usage() {
    sed -n '2,21p' "$0" | sed 's/^# \{0,1\}//'
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        -v|--version)
            [ "$#" -ge 2 ] || { echo "Missing value for $1" >&2; exit 1; }
            VERSION="$2"
            shift 2
            ;;
        --version=*)
            VERSION="${1#*=}"
            shift
            ;;
        --archive)
            [ "$#" -ge 2 ] || { echo "Missing value for $1" >&2; exit 1; }
            ARCHIVE="$2"
            shift 2
            ;;
        --archive=*)
            ARCHIVE="${1#*=}"
            shift
            ;;
        --arm64-archive)
            [ "$#" -ge 2 ] || { echo "Missing value for $1" >&2; exit 1; }
            ARM64_ARCHIVE="$2"
            shift 2
            ;;
        --arm64-archive=*)
            ARM64_ARCHIVE="${1#*=}"
            shift
            ;;
        --dockerhub-image)
            [ "$#" -ge 2 ] || { echo "Missing value for $1" >&2; exit 1; }
            DOCKERHUB_IMAGE="$2"
            shift 2
            ;;
        --dockerhub-image=*)
            DOCKERHUB_IMAGE="${1#*=}"
            shift
            ;;
        --acr-image)
            [ "$#" -ge 2 ] || { echo "Missing value for $1" >&2; exit 1; }
            ACR_IMAGE="$2"
            shift 2
            ;;
        --acr-image=*)
            ACR_IMAGE="${1#*=}"
            shift
            ;;
        --dry-run)
            DRY_RUN=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        -*)
            echo "Unknown option: $1" >&2
            usage >&2
            exit 1
            ;;
        *)
            if [ -z "$VERSION" ]; then
                VERSION="$1"
                shift
            else
                echo "Unexpected positional argument: $1" >&2
                usage >&2
                exit 1
            fi
            ;;
    esac
done

if [ -z "$VERSION" ]; then
    echo "Version is required (e.g. scripts/docker-push-local.sh v0.3.8)." >&2
    exit 1
fi

VER="$(printf '%s' "$VERSION" | tr -d '[:space:]')"
VER="${VER#v}"
if ! printf '%s\n' "$VER" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$'; then
    echo "Invalid semver '$VERSION' (expected e.g. v0.3.8 or 0.3.8)." >&2
    exit 1
fi
TAG="v${VER}"

SCRIPT_DIR="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
REPO="$(CDPATH= cd -- "${SCRIPT_DIR}/.." && pwd)"
REL_DIR="${REPO}/dist/release-${TAG}"

if [ -z "$ARCHIVE" ]; then
    ARCHIVE="${REL_DIR}/crater-x86_64-unknown-linux-musl.tar.gz"
fi
if [ ! -f "$ARCHIVE" ]; then
    echo "Linux amd64 musl archive not found: $ARCHIVE (run 'just release $TAG' first)." >&2
    exit 1
fi

if [ -z "$ARM64_ARCHIVE" ]; then
    CANDIDATE_ARM="${REL_DIR}/crater-aarch64-unknown-linux-musl.tar.gz"
    if [ -f "$CANDIDATE_ARM" ]; then
        ARM64_ARCHIVE="$CANDIDATE_ARM"
    fi
fi

if ! docker info >/dev/null 2>&1; then
    echo "Docker is required to build and push crater container images." >&2
    exit 1
fi

DOCKERFILE="${REPO}/docker/Dockerfile"
CTX="$(mktemp -d "${TMPDIR:-/tmp}/crater-docker.XXXXXX")"
cleanup() {
    rm -rf "$CTX"
}
trap cleanup EXIT INT TERM

DIST_DIR="${CTX}/dist"
EXTRACT_AMD="${CTX}/.extract-amd64"
mkdir -p "$DIST_DIR" "$EXTRACT_AMD"
tar -xzf "$ARCHIVE" -C "$EXTRACT_AMD"
cp "${EXTRACT_AMD}/crater" "${DIST_DIR}/crater-amd64"
chmod +x "${DIST_DIR}/crater-amd64"

PLATFORM_ARG="linux/amd64"
MULTI_ARCH=0
if [ -n "$ARM64_ARCHIVE" ] && [ -f "$ARM64_ARCHIVE" ]; then
    EXTRACT_ARM="${CTX}/.extract-arm64"
    mkdir -p "$EXTRACT_ARM"
    tar -xzf "$ARM64_ARCHIVE" -C "$EXTRACT_ARM"
    cp "${EXTRACT_ARM}/crater" "${DIST_DIR}/crater-arm64"
    chmod +x "${DIST_DIR}/crater-arm64"
    PLATFORM_ARG="linux/amd64,linux/arm64"
    MULTI_ARCH=1
fi

DH_VER_TAG="${DOCKERHUB_IMAGE}:${VER}"
DH_LATEST_TAG="${DOCKERHUB_IMAGE}:latest"
ACR_VER_TAG="${ACR_IMAGE}:${VER}"
ACR_LATEST_TAG="${ACR_IMAGE}:latest"

echo "==> Building crater Docker image (${PLATFORM_ARG})"
if [ "$DRY_RUN" -eq 1 ]; then
    if [ "$MULTI_ARCH" -eq 0 ]; then
        docker buildx build \
            --platform "$PLATFORM_ARG" \
            --provenance=false \
            --sbom=false \
            -f "$DOCKERFILE" \
            -t "$DH_VER_TAG" \
            -t "$DH_LATEST_TAG" \
            -t "$ACR_VER_TAG" \
            -t "$ACR_LATEST_TAG" \
            --load \
            "$CTX"
        VER_OUT="$(docker run --rm "$DH_VER_TAG" --version | tr -d '\r')"
        if [ "$VER_OUT" != "crater ${VER}" ]; then
            echo "Container version check failed: expected 'crater ${VER}', got '${VER_OUT}'." >&2
            exit 1
        fi
        echo "  Verified Docker image: ${VER_OUT}"
    else
        docker buildx build \
            --platform "$PLATFORM_ARG" \
            --provenance=false \
            --sbom=false \
            -f "$DOCKERFILE" \
            -t "$DH_VER_TAG" \
            -t "$DH_LATEST_TAG" \
            -t "$ACR_VER_TAG" \
            -t "$ACR_LATEST_TAG" \
            "$CTX"
    fi
    echo "==> DryRun complete. Tags built (not pushed): ${DH_VER_TAG}, ${DH_LATEST_TAG}, ${ACR_VER_TAG}, ${ACR_LATEST_TAG}"
else
    docker buildx build \
        --platform "$PLATFORM_ARG" \
        --provenance=false \
        --sbom=false \
        -f "$DOCKERFILE" \
        -t "$DH_VER_TAG" \
        -t "$DH_LATEST_TAG" \
        -t "$ACR_VER_TAG" \
        -t "$ACR_LATEST_TAG" \
        --push \
        "$CTX"
    echo "==> Pushed Docker images:"
    echo "  ${DH_VER_TAG}"
    echo "  ${DH_LATEST_TAG}"
    echo "  ${ACR_VER_TAG}"
    echo "  ${ACR_LATEST_TAG}"
fi
