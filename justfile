# crater 常用入口。`just` 不带参数 = 列出全部配方。

set windows-shell := ["powershell.exe", "-NoLogo", "-Command"]

# ~/.cargo/config.toml 配了 -fuse-ld=mold(D-079 提速),但没装 mold 的机器
# 会直接链接失败。空 RUSTFLAGS 覆盖掉它:装了 mold 想要提速,删这行即可。
export RUSTFLAGS := ""

# 换端口 `just ui 9000`,换工作区 `just ui 8899 127.0.0.1 /srv/crater`。
# (注意:UI 无认证,0.0.0.0 仅限可信内网)。
#
# **工作区默认在仓库之外**(~/crater):UI 在哪个目录起,点一下就在改那个
# 目录 —— 从仓库里起 UI,主机页上的一次编辑会直接落到随工具发行的
# library/ 文件里(真发生过:模板 inventory 被写进了实验机的真口令)。
# 想拿库里的蓝图,复制一份过去,而不是就地改。
#
# 一键拉起 UI(默认 127.0.0.1:8899,工作区 ~/crater)
[unix]
ui port="8899" bind="127.0.0.1" workspace="~/crater":
    #!/usr/bin/env bash
    set -euo pipefail
    WS=$(eval echo {{workspace}})    # 展开 ~
    mkdir -p "$WS"
    cargo build --release -p crater-cli
    ./target/release/crater ui --bind {{bind}} --port {{port}} --workspace "$WS"

# 一键拉起 UI(Windows 默认 127.0.0.1:8899,工作区 %USERPROFILE%\crater)
[windows]
ui port="8899" bind="127.0.0.1" workspace="":
    $ws = if ("{{workspace}}" -ne "") { "{{workspace}}" } else { Join-Path $env:USERPROFILE "crater" }; \
    New-Item -ItemType Directory -Force $ws | Out-Null; \
    cargo build --release -p crater-cli; \
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }; \
    .\target\release\crater.exe ui --bind {{bind}} --port {{port}} --workspace $ws

# release 构建
build:
    cargo build --release

# 构建 Windows 二进制并打包 dist/crater-<target>.{zip,tar.gz} + SHA256SUMS.windows
[windows]
build-windows target="x86_64-pc-windows-msvc":
    $ErrorActionPreference = 'Stop'; \
    $target = "{{target}}"; \
    $arch = if ($target -like 'aarch64-*') { 'arm64' } else { 'amd64' }; \
    cargo build --release --target $target -p crater-cli; \
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }; \
    $bin = "target\$target\release\crater.exe"; \
    & $bin --version; \
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }; \
    New-Item -ItemType Directory -Force dist | Out-Null; \
    $pkg = Join-Path dist ".pkg-$target"; \
    if (Test-Path $pkg) { Remove-Item -Recurse -Force $pkg }; \
    New-Item -ItemType Directory -Force $pkg | Out-Null; \
    Copy-Item $bin "dist\crater-windows-$arch.exe" -Force; \
    Copy-Item $bin (Join-Path $pkg "crater.exe") -Force; \
    $zip = "dist\crater-$target.zip"; \
    $tgz = "dist\crater-$target.tar.gz"; \
    Compress-Archive -Path (Join-Path $pkg "crater.exe") -DestinationPath $zip -Force; \
    tar.exe -czf $tgz -C $pkg crater.exe; \
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }; \
    Remove-Item -Recurse -Force $pkg; \
    $sums = @($zip, $tgz) | ForEach-Object { $h = (Get-FileHash $_ -Algorithm SHA256).Hash.ToLower(); "$h  $(Split-Path $_ -Leaf)" }; \
    Set-Content -Path "dist\SHA256SUMS.windows" -Value $sums -Encoding Ascii; \
    Write-Host "OK -> dist\crater-windows-$arch.exe, $zip, $tgz"

# 从 Linux/macOS 交叉构建 Windows 二进制(优先 cargo-xwin → msvc,其次 cargo-zigbuild/mingw → gnu)
[unix]
build-windows target="x86_64-pc-windows-msvc":
    #!/usr/bin/env bash
    set -euo pipefail
    TARGET="{{target}}"
    ARCH=$(echo "$TARGET" | grep -q '^aarch64-' && echo "arm64" || echo "amd64")
    if [[ "$TARGET" == *-msvc ]]; then
        command -v cargo-xwin >/dev/null || {
            echo "交叉构建 $TARGET 需要 cargo-xwin(cargo install cargo-xwin),或改用: just build-windows x86_64-pc-windows-gnu" >&2
            exit 1
        }
        rustup target add "$TARGET" >/dev/null
        cargo xwin build --release --target "$TARGET" -p crater-cli
    else
        rustup target add "$TARGET" >/dev/null
        if command -v cargo-zigbuild >/dev/null; then
            cargo zigbuild --release --target "$TARGET" -p crater-cli
        else
            cargo build --release --target "$TARGET" -p crater-cli
        fi
    fi
    BIN="target/${TARGET}/release/crater.exe"
    mkdir -p dist "dist/.pkg-${TARGET}"
    cp "$BIN" "dist/crater-windows-${ARCH}.exe"
    cp "$BIN" "dist/.pkg-${TARGET}/crater.exe"
    tar -czf "dist/crater-${TARGET}.tar.gz" -C "dist/.pkg-${TARGET}" crater.exe
    if command -v zip >/dev/null; then
        (cd "dist/.pkg-${TARGET}" && zip -q "../crater-${TARGET}.zip" crater.exe)
    fi
    rm -rf "dist/.pkg-${TARGET}"
    echo "OK -> dist/crater-windows-${ARCH}.exe & dist/crater-${TARGET}.*"

# 本地一键版本发布(改版本 → 零警告测试门禁 → 构建 Windows + Linux musl → 提交打 tag → gh release 发布 → 构建并推送 Docker Hub + ACR 镜像)
# 用法: just release v0.3.8
[windows]
release version:
    powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File scripts\release-local.ps1 -Version {{version}}

# 本地版本发布演练(只构建与生成 SHA256SUMS 及本地验证 Docker 镜像,不提交/不打 tag/不推远端)
[windows]
release-dry-run version:
    powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File scripts\release-local.ps1 -Version {{version}} -DryRun

# 仅基于已构建的 Linux musl 产物构建并推送 Docker Hub + ACR 镜像(手动补推用)
[windows]
docker-release version:
    powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File scripts\docker-push-local.ps1 -Version {{version}}

# 仅构建并本地自检 Docker 镜像(不推送)
[windows]
docker-release-dry-run version:
    powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File scripts\docker-push-local.ps1 -Version {{version}} -DryRun

# 仅基于已构建的 Linux musl 产物构建并推送 Docker Hub + ACR 镜像(手动补推用)
[unix]
docker-release version:
    sh scripts/docker-push-local.sh {{version}}

# 仅构建并本地自检 Docker 镜像(不推送)
[unix]
docker-release-dry-run version:
    sh scripts/docker-push-local.sh {{version}} --dry-run

# 本地一键版本发布(Unix:改版本 → check → 打包 Linux musl → 提交打 tag → gh release 发布 → 构建并推送 Docker Hub + ACR 镜像)
[unix]
release version:
    #!/usr/bin/env bash
    set -euo pipefail
    VER="{{version}}"
    VER="${VER#v}"
    TAG="v${VER}"
    [[ "$(git branch --show-current)" == "main" ]] || { echo "请在 main 分支执行发布" >&2; exit 1; }
    [[ -z "$(git status --porcelain)" ]] || { echo "工作区不干净,请先提交或暂存改动" >&2; exit 1; }
    gh auth status >/dev/null
    sed -i.bak -E "0,/^version *= *\"[^\"]+\"/s//version = \"${VER}\"/" Cargo.toml && rm -f Cargo.toml.bak
    cargo update --workspace --offline
    just check
    scripts/build-musl.sh x86_64
    REL_DIR="dist/release-${TAG}"
    rm -rf "$REL_DIR" && mkdir -p "$REL_DIR/.pkg"
    cp "dist/crater-linux-x86_64" "$REL_DIR/.pkg/crater"
    strip "$REL_DIR/.pkg/crater" || true
    tar -czf "$REL_DIR/crater-x86_64-unknown-linux-musl.tar.gz" -C "$REL_DIR/.pkg" crater
    rm -rf "$REL_DIR/.pkg"
    (cd "$REL_DIR" && sha256sum *.tar.gz > SHA256SUMS)
    if [[ -n "$(git status --porcelain Cargo.toml Cargo.lock)" ]]; then
        git add Cargo.toml Cargo.lock
        git commit -m "chore(release): ${TAG}"
    fi
    git tag -l "$TAG" | grep -qx "$TAG" || git tag -a "$TAG" -m "$TAG"
    git push origin main
    git push origin "$TAG"
    if gh release view "$TAG" >/dev/null 2>&1; then
        gh release upload "$TAG" "$REL_DIR"/*.tar.gz "$REL_DIR/SHA256SUMS" --clobber
    else
        gh release create "$TAG" --title "crater ${TAG}" --generate-notes --verify-tag "$REL_DIR"/*.tar.gz "$REL_DIR/SHA256SUMS"
    fi
    sh scripts/docker-push-local.sh "$TAG"

# 全量测试
test:
    cargo test --release

# 提交前自检:零警告 + 全量测试。
#
# `-D warnings` 只管得住本仓库(cargo 对 registry 依赖自动 --cap-lints allow),
# 所以不会被上游警告误伤。CI 用的是同一条口径。
#
# clippy 是 `cargo build` 看不见的那一半 lint(D-144)。两处 `-D warnings`
# 不是重复:RUSTFLAGS 那份只到 rustc,而 clippy 自己的 lint
# (type_complexity / unnecessary_unwrap / doc_lazy_continuation …)只认 `--`
# 后面这份 —— 少写后面那份,闸门就只剩个名字。
#
# 跟着 build/test 一起用 --release:同一份依赖产物,不为 lint 再编一遍 dev。
[unix]
check:
    # fmt 最先:它最快,而且排版一乱后面两道门的输出就难读了。
    # `--check` 只报不改 —— 闸门不该偷偷改你的代码然后说自己通过了。
    cargo fmt --all --check
    RUSTFLAGS="" cargo clippy --workspace --all-targets --release -- -D warnings
    RUSTFLAGS="-D warnings" cargo build --release --all-targets
    RUSTFLAGS="-D warnings" cargo test --release

# 提交前自检(Windows 原生:零警告 + 全量测试)
[windows]
check:
    cargo fmt --all --check; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }; \
    $env:RUSTFLAGS = ''; cargo clippy --workspace --all-targets --release -- -D warnings; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }; \
    $env:RUSTFLAGS = '-D warnings'; cargo build --release --all-targets; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }; \
    $env:RUSTFLAGS = '-D warnings'; cargo test --release; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

# 用 install 而不是 cp:它一步做完权限设置,且**先写再原子替换**,
# 不会像 cp 那样在覆盖正在运行的二进制时撞上 ETXTBSY。
#
# 构建 CLI 并装到 /usr/local/bin(需要 sudo)
[unix]
app:
    cargo build --release -p crater-cli
    sudo install -m 0755 target/release/crater /usr/local/bin/crater
    @echo "已安装 → $(command -v crater)"
    @crater --version

# 构建 CLI 并装到 %USERPROFILE%\.local\bin\crater.exe(无需管理员)
[windows]
app prefix="":
    $ErrorActionPreference = 'Stop'; \
    cargo build --release -p crater-cli; \
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }; \
    $dir = if ("{{prefix}}" -ne "") { "{{prefix}}" } else { Join-Path $env:USERPROFILE ".local\bin" }; \
    New-Item -ItemType Directory -Force $dir | Out-Null; \
    $dest = Join-Path $dir "crater.exe"; \
    $tmp = Join-Path $dir ".crater.new.exe"; \
    $old = Join-Path $dir "crater.exe.old"; \
    Copy-Item "target\release\crater.exe" $tmp -Force; \
    if (Test-Path $old) { Remove-Item $old -Force -ErrorAction SilentlyContinue }; \
    if (Test-Path $dest) { Move-Item $dest $old -Force }; \
    Move-Item $tmp $dest -Force; \
    if (Test-Path $old) { Remove-Item $old -Force -ErrorAction SilentlyContinue }; \
    Write-Host "已安装 -> $dest"; \
    & $dest --version

# 不接 traefik、不要证书、不设 token —— dev 要的是"改完立刻能点"。
# 换端口:`just dev 9090`
#
# 本地 dev 容器:构建二进制 → 打镜像 → compose 起来(默认 :8080)
dev port="8080":
    #!/usr/bin/env bash
    # shebang 配方:整段跑在**同一个 shell** 里(普通配方是一行一个 shell,
    # ARCH 活不过下一行)。
    set -euo pipefail
    # 与 CI 用同一个目标 —— 本地跑通而 CI 产物不同,等于没验。
    # 需要 musl-tools(aws-lc-sys 点名要 <arch>-linux-musl-gcc)。
    ARCH=$(uname -m | sed 's/x86_64/amd64/;s/aarch64/arm64/')
    TARGET=$(uname -m)-unknown-linux-musl
    command -v "$(uname -m)-linux-musl-gcc" >/dev/null || {
      echo "缺 musl 工具链:sudo apt-get install -y musl-tools"; exit 1; }
    rustup target add "$TARGET" >/dev/null
    cargo build --release --target "$TARGET" -p crater-cli
    mkdir -p dist
    cp "target/$TARGET/release/crater" "dist/crater-$ARCH"
    # TARGETARCH 只有 buildx/BuildKit 会自动注入,经典 builder 下是空的
    # (COPY 会去找 `dist/crater-` 然后失败)—— 本地显式给。
    docker build --build-arg TARGETARCH="$ARCH" -f docker/Dockerfile -t crater:dev .
    CRATER_DEV_PORT={{port}} docker compose -f deploy/docker-compose.dev.yaml up -d
    docker compose -f deploy/docker-compose.dev.yaml ps
    echo
    echo "→ http://127.0.0.1:{{port}}/?token=${CRATER_DEV_TOKEN:-dev}"
    echo "  (首访带 ?token= 会换成 cookie,之后直接开 http://127.0.0.1:{{port}} 即可)"

# 停掉本地 dev 容器
dev-down:
    docker compose -f deploy/docker-compose.dev.yaml down
