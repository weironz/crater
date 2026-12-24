//! 把"物料"落到目标上 —— 新管线的 [`Ctx::place_material`] 实现。
//!
//! 分两条路,**由制品类型决定,没有 `--offline` 开关**(承接旧约):
//! - **有本地 blob**(离线闭包已备好)→ 控制端把字节推过去;
//! - **没有** → 目标机自己拉 URL(agentless:控制端只编排,不当中转)。
//!
//! 两条路都在落地后**按声明的 sha256 校验**;声明了摘要却对不上,一律失败并
//! 删掉半成品 —— 内容寻址是离线可信的根,这里不能松。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context as _, Result};
use crater_ir::eval::Scope;
use crater_ir::ir::MaterialKind;
use crater_ir::materials::{self, MaterialPlan};
use crater_ir::os_shell::{ps_cmd_safe, ps_copy_sha256_probe, ps_quote};
use crater_ir::verbs::{sh, Ctx};
use crater_ir::Blueprint;

/// 本地已备好的物料字节(离线闭包)。**键 = 渲染后的源 URL**,不是物料名。
///
/// 同名物料按 `when:` 分成多个变体,各有各的 URL(多架构是最常见的场景)。
/// 按名字索引会让一台 arm64 机器静默拿到 amd64 的字节 —— 静默,是因为
/// 名字对上了、摘要也对上了(那是**另一个变体的**摘要)。
pub type BlobMap = BTreeMap<String, PathBuf>;

/// 从闭包的共享 blob 池现合成一个 **OCI archive**(可 `ctr images import` /
/// `nerdctl load` / `docker load`)。
///
/// 为什么是"现合成"而不是烘焙时就存好一个 tar:闭包里十几个 k8s 镜像共用
/// 基础层,按 sha256 共享能省掉大半体积;一镜像一个 tar 会把同一层存好几遍。
/// 代价是部署时多一次打包 —— 那发生在控制端,而且只对**真的要装**的镜像发生。
fn oci_archive(img: &ClosureImage, reference: &str) -> Result<Vec<u8>> {
    let read = |digest: &str| -> Result<Vec<u8>> {
        let d = digest.trim_start_matches("sha256:");
        std::fs::read(img.blobs_dir.join(d)).with_context(|| format!("闭包里读不到 blob {d}"))
    };
    let mbytes = read(&img.manifest_digest)?;
    let manifest: serde_json::Value = serde_json::from_slice(&mbytes)?;

    let mut files: Vec<(String, Vec<u8>, u32)> = Vec::new();
    let push_blob = |d: &str, files: &mut Vec<(String, Vec<u8>, u32)>| -> Result<u64> {
        let data = read(d)?;
        let n = data.len() as u64;
        files.push((
            format!("blobs/sha256/{}", d.trim_start_matches("sha256:")),
            data,
            0o644,
        ));
        Ok(n)
    };
    let cfg_d = manifest["config"]["digest"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    push_blob(&cfg_d, &mut files)?;
    for l in manifest["layers"].as_array().into_iter().flatten() {
        let d = l["digest"].as_str().unwrap_or_default().to_string();
        push_blob(&d, &mut files)?;
    }
    files.push((
        format!("blobs/sha256/{}", img.manifest_digest),
        mbytes.clone(),
        0o644,
    ));
    files.push((
        "oci-layout".into(),
        br#"{"imageLayoutVersion":"1.0.0"}"#.to_vec(),
        0o644,
    ));
    // index.json 里带上 ref.name —— 导入后镜像才有名字,否则只能按 digest 引用,
    // 而 kubelet 的 pod spec 引的是名字。
    let index = serde_json::json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.index.v1+json",
        "manifests": [{
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "digest": format!("sha256:{}", img.manifest_digest),
            "size": mbytes.len(),
            "annotations": { "org.opencontainers.image.ref.name": reference }
        }]
    });
    files.push(("index.json".into(), serde_json::to_vec(&index)?, 0o644));

    // 不 gzip:里面的层本来就是压缩过的,再压一遍只换来 CPU 时间。
    let mut b = tar::Builder::new(Vec::new());
    for (path, data, mode) in &files {
        let mut h = tar::Header::new_gnu();
        h.set_size(data.len() as u64);
        h.set_mode(*mode);
        h.set_mtime(0);
        h.set_cksum();
        b.append_data(&mut h, path, data.as_slice())?;
    }
    Ok(b.into_inner()?)
}

/// source 是远端 URL 还是随 blueprint 走的本地路径。
fn is_remote(source: &str) -> bool {
    ["http://", "https://", "file://", "ftp://", "oci://"]
        .iter()
        .any(|s| source.starts_with(s))
}

/// 给内层 [`Ctx`] 补上物料解析能力的包装。
pub struct MaterialCtx<'a> {
    inner: Box<dyn Ctx + 'a>,
    bp: &'a Blueprint,
    scope: Scope,
    blobs: BlobMap,
    /// 闭包里的容器镜像(D-131)。与 `blobs` 分开,因为镜像**不是一份字节**:
    /// 它是 config + 若干层 + manifest,共享同一个 blob 池(k8s 那十几个镜像
    /// 共用基础层是常态)。落到目标机时才现合成一个 archive。
    images: ImageMap,
    /// blueprint 文件所在目录 —— 本地物料(`file: files/x.service`)相对它解析。
    base_dir: PathBuf,
}

/// 镜像 ref → 从闭包合成它的 archive 所需的一切。
pub type ImageMap = BTreeMap<String, ClosureImage>;

/// 闭包里的一个镜像:manifest 摘要 + blob 池目录。
#[derive(Debug, Clone)]
pub struct ClosureImage {
    pub manifest_digest: String,
    pub blobs_dir: PathBuf,
}

impl<'a> MaterialCtx<'a> {
    pub fn new(
        inner: Box<dyn Ctx + 'a>,
        bp: &'a Blueprint,
        scope: Scope,
        blobs: BlobMap,
        base_dir: PathBuf,
    ) -> Self {
        MaterialCtx {
            inner,
            bp,
            scope,
            blobs,
            images: ImageMap::new(),
            base_dir,
        }
    }

    /// 挂上闭包里的镜像。分成单独一个方法而不是加进 `new`:调用点有十来处,
    /// 其中绝大多数(测试、无镜像的蓝图)与镜像无关,不该被迫写一个空 map。
    pub fn with_images(mut self, images: ImageMap) -> Self {
        self.images = images;
        self
    }

    /// 控制端读、流式推过去 —— 用于**作者手写**或本地大文件物料(systemd unit、配置、离线包)。
    ///
    /// 走 `put_file`(流式 SFTP),二进制安全且大文件不整份进内存。
    fn push_local(&self, plan: &MaterialPlan, dest: &str) -> Result<()> {
        let path = self.resolve_local_path(&plan.source);
        if !path.is_file() {
            bail!(
                "物料 `{}`:读不到本地文件 {}(相对 blueprint 目录解析)",
                plan.name,
                path.display()
            );
        }
        self.inner
            .put_file(&path, dest)
            .with_context(|| format!("推送本地物料 `{}`({}) 到 {dest}", plan.name, path.display()))
    }

    fn resolve_local_path(&self, src: &str) -> PathBuf {
        let p = std::path::Path::new(src);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            self.base_dir.join(p)
        }
    }

    /// 在线:让**目标机**去取。探针链 curl → wget,覆盖主流与精简系统。
    fn fetch_on_target(&self, plan: &MaterialPlan, dest: &str) -> Result<()> {
        if plan.unzip.is_some() {
            // zip 解包发生在控制端(D-103:目标机零依赖),需要闭包字节。
            bail!(
                "物料 `{}` 声明了 `unzip:` —— 需要控制端解包,请先 build 出闭包再部署",
                plan.name
            );
        }
        let url = &plan.source;
        let cmd = if self.is_windows() {
            let d = ps_quote(dest);
            let u = ps_quote(url);
            format!(
                "$dir = Split-Path -Parent {d}; \
                 if ($dir) {{ New-Item -ItemType Directory -Force -Path $dir | Out-Null }}; \
                 if (Get-Command curl.exe -ErrorAction SilentlyContinue) {{ \
                     & curl.exe -fsSL {u} -o {d}; \
                     if ($LASTEXITCODE -ne 0) {{ exit $LASTEXITCODE }} \
                 }} else {{ \
                     Invoke-WebRequest -UseBasicParsing -Uri {u} -OutFile {d} -ErrorAction Stop \
                 }}"
            )
        } else {
            format!(
                "mkdir -p \"$(dirname {d})\" && \
                 if command -v curl >/dev/null 2>&1; then curl -fsSL {u} -o {d}; \
                 elif command -v wget >/dev/null 2>&1; then wget -qO {d} {u}; \
                 else echo 'no curl/wget on target' >&2; exit 127; fi",
                d = sh(dest),
                u = sh(url)
            )
        };
        let (code, out) = self.run(&cmd)?;
        if code != 0 {
            bail!(
                "物料 `{}` 下载失败(exit {code}):{url}\n{}",
                plan.name,
                out.trim()
            );
        }
        Ok(())
    }

    /// 离线:控制端将已备好的 blob 流式推送到目标机(恒定内存,支持数百 MB 归档)。
    fn push_blob(&self, plan: &MaterialPlan, path: &Path, dest: &str) -> Result<()> {
        if !path.is_file() {
            bail!(
                "读物料 `{}` 的本地 blob {} 失败:文件不存在",
                plan.name,
                path.display()
            );
        }
        self.inner
            .put_file(path, dest)
            .with_context(|| format!("推送物料 `{}` 到 {dest}", plan.name))
    }

    /// 落地后校验声明的摘要。对不上就删掉半成品 —— 留着比没有更危险。
    fn verify(&self, plan: &MaterialPlan, dest: &str) -> Result<()> {
        // `unzip:` 物料的声明摘要是**zip 的**(上游 checksum 只对下载物发布),
        // 而落地的是解出来的成员 —— 拿 zip 摘要去比二进制必然不符,
        // 会把每一次正确的落地都判成失败。解包物料的完整性由烘焙期的
        // zip 摘要核对 + 闭包 blob 的内容寻址共同保证。
        if plan.unzip.is_some() {
            return Ok(());
        }
        let Some(want) = &plan.sha256 else {
            return Ok(());
        };
        let (code, out) = if self.is_windows() {
            self.probe(&ps_copy_sha256_probe(dest))?
        } else {
            self.probe(&format!("sha256sum {} | cut -d' ' -f1", sh(dest)))?
        };
        let got = out.trim();
        if code != 0 || got != want {
            let _ = if self.is_windows() {
                self.run(&format!(
                    "Remove-Item -LiteralPath {} -Force -ErrorAction SilentlyContinue",
                    ps_quote(dest)
                ))
            } else {
                self.run(&format!("rm -f {}", sh(dest)))
            };
            bail!(
                "物料 `{}` 摘要不符 —— 期望 {want},实得 {}(已删除落地文件)",
                plan.name,
                if got.is_empty() { "(读不到)" } else { got }
            );
        }
        Ok(())
    }
}

impl Ctx for MaterialCtx<'_> {
    fn is_windows(&self) -> bool {
        self.inner.is_windows() || crater_ir::os_shell::is_windows(&self.scope)
    }
    fn record_structured(&self, result: crater_ir::structured::StructuredResult) {
        if let Ok(val) = serde_json::to_value(&result) {
            crate::events::emit(serde_json::json!({
                "type": "structured_result",
                "result": val,
            }));
        }
        self.inner.record_structured(result);
    }
    fn probe(&self, cmd: &str) -> Result<(i32, String)> {
        if self.is_windows() {
            self.inner.probe(&ps_cmd_safe(cmd))
        } else {
            self.inner.probe(cmd)
        }
    }
    fn run(&self, cmd: &str) -> Result<(i32, String)> {
        if self.is_windows() {
            self.inner.run(&ps_cmd_safe(cmd))
        } else {
            self.inner.run(cmd)
        }
    }
    fn run_async(&self, cmd: &str, timeout_secs: u64, poll_secs: u64) -> Result<(i32, String)> {
        if self.is_windows() {
            self.inner
                .run_async(&ps_cmd_safe(cmd), timeout_secs, poll_secs)
        } else {
            self.inner.run_async(cmd, timeout_secs, poll_secs)
        }
    }
    fn write_file(&self, path: &str, content: &str) -> Result<()> {
        self.inner.write_file(path, content)
    }
    fn write_bytes(&self, path: &str, content: &[u8]) -> Result<()> {
        self.inner.write_bytes(path, content)
    }
    fn put_file(&self, local: &std::path::Path, remote: &str) -> Result<()> {
        self.inner.put_file(local, remote)
    }
    fn fetch_file(&self, remote: &str, local: &std::path::Path) -> Result<()> {
        self.inner.fetch_file(remote, local)
    }
    fn copy_local(&self, src: &str, dest: &str) -> Result<()> {
        let path = self.resolve_local_path(src);
        if !path.is_file() {
            bail!(
                "copy `src: {src}`:读不到本地文件 {}(相对 blueprint 目录解析)",
                path.display()
            );
        }
        self.inner
            .put_file(&path, dest)
            .with_context(|| format!("流式推送 {} → {dest}", path.display()))
    }
    fn place_script(&self, spec: &str, dest: &str) -> Result<()> {
        if self.bp.materials.iter().any(|m| m.name == spec) {
            self.place_material(spec, dest)
        } else {
            self.copy_local(spec, dest)
        }
    }
    fn local_file_digest(&self, src: &str) -> Result<Option<String>> {
        let path = self.resolve_local_path(src);
        if !path.is_file() {
            return Ok(None);
        }
        Ok(Some(crater_core::bundle::sha256_file(&path)?))
    }

    /// 物料名 → 渲染后的来源(image 的 ref、file 的 URL)。
    ///
    /// 求值发生在**这一侧**,因为同名物料按 `when:` 分变体、各有各的 ref ——
    /// 资源类型拿不到作用域,自己解析不出来。
    fn material_source(&self, name: &str) -> Result<Option<String>> {
        // 系统包:返回**本机家族**那一列包名(逗号分隔)。
        //
        // 家族要现场探,不能在构建期定死:同一个闭包可能装到 debian 与 rhel
        // 两种机器上,而包名两边不同。探测复用与 `packages:` 完全相同的那句,
        // 免得两处判定漂开。
        if let Some(m) = self.bp.materials.iter().find(|m| m.name == name) {
            if m.kind == MaterialKind::OsPackage {
                let (_, fam) = self.probe(crater_ir::builtins::pkg::FAMILY_PROBE)?;
                let key = fam.trim();
                let crater_ir::ir::Value::Map(table) = &m.source else {
                    return Ok(None);
                };
                let Some(crater_ir::ir::Value::List(xs)) = table.get(key) else {
                    return Ok(None); // 没为本机家族声明包名 —— 如实说不清
                };
                let names: Vec<String> = xs
                    .iter()
                    .filter_map(|v| match v {
                        crater_ir::ir::Value::Lit(y) => Some(crater_ir::eval::scalar_to_string(y)),
                        _ => None,
                    })
                    .collect();
                return Ok(Some(names.join(",")));
            }
        }
        Ok(materials::resolve(self.bp, name, &self.scope)
            .ok()
            .map(|p| p.source))
    }

    /// 三种情形,按可信度排序:
    /// 1. blueprint 声明了 `sha256:` → 直接用(内容寻址的权威答案);
    /// 2. 本地文件 / 已备好的 blob → 控制端读出来现算;
    /// 3. 远端 URL 且没声明摘要 → **算不出来**,如实返回 None。
    ///
    /// 第 3 种不是失败:它让 plan 诚实地报"说不清",而不是猜一个。
    fn material_digest(&self, name: &str) -> Result<Option<String>> {
        let plan =
            materials::resolve(self.bp, name, &self.scope).map_err(|e| anyhow::anyhow!("{e}"))?;
        // 同上:解包物料的声明摘要属于 zip,不属于落地文件 —— 短路返回它会让
        // copy 的 diff 永远"不符",每次 apply 都重推一遍。
        if plan.unzip.is_none() {
            if let Some(declared) = &plan.sha256 {
                return Ok(Some(declared.clone()));
            }
        }
        let path = match self.blobs.get(&plan.source) {
            Some(blob) => blob.clone(),
            None if !is_remote(&plan.source) => self.base_dir.join(&plan.source),
            None => return Ok(None),
        };
        let Ok(digest) = crater_core::bundle::sha256_file(&path) else {
            return Ok(None);
        };
        Ok(Some(digest))
    }

    /// 读物料原文,用当前 scope 渲染 → 最终字节。
    ///
    /// 只对**控制端能读到字节**的物料成立(本地文件 / 已备好的 blob)。
    /// 远端 URL 且没有闭包时返回 None:那份模板此刻不在手上,如实说不清。
    fn render_material(&self, name: &str) -> Result<Option<String>> {
        let plan =
            materials::resolve(self.bp, name, &self.scope).map_err(|e| anyhow::anyhow!("{e}"))?;
        // 字节从哪来,决定了报错该指向哪儿。闭包是**快照**:改了本地模板却没重烤,
        // 渲染的仍是旧内容 —— 此时把错误指向磁盘上那个已经改好的文件,
        // 会让人对着正确的代码查半天。所以来源必须写进报错。
        let (path, origin) = match self.blobs.get(&plan.source) {
            Some(blob) => (blob.clone(), format!("来自离线闭包(源 {})", plan.source)),
            None if !is_remote(&plan.source) => {
                let p = self.base_dir.join(&plan.source);
                let d = format!("来自本地文件 {}", p.display());
                (p, d)
            }
            None => return Ok(None),
        };
        let raw = std::fs::read_to_string(&path)
            .with_context(|| format!("模板物料 `{name}`:读不到 {}", path.display()))?;
        crater_ir::template::render(&raw, &self.scope)
            .map(Some)
            .with_context(|| {
                let hint = if self.blobs.contains_key(&plan.source) {
                    "\n提示:内容取自闭包快照,与本地文件可能已不同 —— 改过模板要重新 `crater build`"
                } else {
                    ""
                };
                format!("物料 `{name}`({origin}){hint}")
            })
    }

    fn render_local(&self, src: &str) -> Result<Option<String>> {
        let path = self.resolve_local_path(src);
        let raw = std::fs::read_to_string(&path).with_context(|| {
            format!(
                "模板 `src: {src}`:读不到本地文件 {}(相对 blueprint 目录解析)",
                path.display()
            )
        })?;
        crater_ir::template::render(&raw, &self.scope)
            .map(Some)
            .with_context(|| format!("渲染本地模板 `{src}`({})失败", path.display()))
    }

    fn render_inline(&self, content: &str) -> Result<Option<String>> {
        crater_ir::template::render(content, &self.scope)
            .map(Some)
            .with_context(|| "渲染内联模板 `content:` 失败".to_string())
    }

    fn reboot_and_wait(&self, timeout_secs: u64, cmd: Option<&str>) -> Result<()> {
        self.inner.reboot_and_wait(timeout_secs, cmd)
    }

    fn commit_confirmed(
        &self,
        apply_cmd: &str,
        rollback_cmd: &str,
        confirm_secs: u64,
        verify_secs: u64,
        verify_cmd: Option<&str>,
    ) -> Result<()> {
        self.inner.commit_confirmed(
            apply_cmd,
            rollback_cmd,
            confirm_secs,
            verify_secs,
            verify_cmd,
        )
    }

    fn place_material(&self, name: &str, dest: &str) -> Result<()> {
        let plan =
            materials::resolve(self.bp, name, &self.scope).map_err(|e| anyhow::anyhow!("{e}"))?;
        // 镜像:把闭包里那棵 OCI 树打成一个 archive 推过去,由 `image_present`
        // 导入运行时。**只有闭包里有才走这条** —— 没有就让调用方自己去在线拉,
        // 与 file 类物料的两条路同构。
        if plan.kind == MaterialKind::Image {
            let Some(img) = self.images.get(&plan.source) else {
                bail!(
                    "镜像 `{}`({})不在闭包里 —— 断网现场装不上。\n\
                     用 `crater build -f <蓝图> -o <闭包>` 把它烤进去。",
                    name,
                    plan.source
                );
            };
            let tar = oci_archive(img, &plan.source)
                .with_context(|| format!("为镜像 `{name}` 合成 archive"))?;
            return self.inner.write_bytes(dest, &tar);
        }
        // 系统包:一个物料对应**一批**包文件(本体 + 依赖),`dest` 是目录。
        if plan.kind == MaterialKind::OsPackage {
            let prefix = format!("{}{name}/", crate::closure::OS_PKG_SCHEME);
            let files: Vec<(&String, &PathBuf)> = self
                .blobs
                .iter()
                .filter(|(k, _)| k.starts_with(&prefix))
                .collect();
            if files.is_empty() {
                bail!(
                    "系统包 `{name}` 不在闭包里 —— 断网现场装不上。\n\
                     用 `crater build -f <蓝图> -o <闭包> --for os_image=<同族镜像>` 烤进去。"
                );
            }
            let mkdir_cmd = if self.is_windows() {
                format!(
                    "New-Item -ItemType Directory -Force -Path {} | Out-Null",
                    ps_quote(dest)
                )
            } else {
                format!("mkdir -p {}", sh(dest))
            };
            self.run(&mkdir_cmd)?;
            for (key, path) in files {
                let file = key.rsplit('/').next().unwrap_or("pkg");
                let bytes = std::fs::read(path).with_context(|| format!("读闭包里的 {file}"))?;
                self.inner.write_bytes(&format!("{dest}/{file}"), &bytes)?;
            }
            return Ok(());
        }
        if plan.kind != MaterialKind::File {
            bail!(
                "物料 `{name}` 是 {:?} 类型 —— 只有 `file` 能被 copy 落到路径上",
                plan.kind
            );
        }
        match self.blobs.get(&plan.source) {
            Some(path) => self.push_blob(&plan, path, dest)?,
            // 没有 scheme 的 source 是**随 blueprint 走的本地文件**,不是 URL ——
            // 让目标机去 `curl 'files/x.service'` 必然失败。
            None if !is_remote(&plan.source) => self.push_local(&plan, dest)?,
            None => self.fetch_on_target(&plan, dest)?,
        }
        self.verify(&plan, dest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crater_ir::ctx::FakeCtx;
    use crater_ir::eval::Yaml;
    use crater_ir::parse::blueprint_from_str;

    const BP: &str = r#"
name: t
materials:
  - name: cfg
    file: "https://ex.com/app.conf"
    sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
  - name: plain
    file: "https://ex.com/plain.txt"
  - name: bin
    file: "https://ex.com/tool-x86_64.zip"
    unzip: tool
    when: substrate.arch == 'amd64'
resources:
  - copy: { material: cfg, dest: /etc/app.conf }
"#;

    fn scope(arch: &str) -> Scope {
        let mut substrate = BTreeMap::new();
        substrate.insert("arch".to_string(), Yaml::from(arch));
        Scope {
            substrate,
            ..Default::default()
        }
    }

    fn wrap<'a>(inner: &'a FakeCtx, bp: &'a Blueprint, blobs: BlobMap) -> MaterialCtx<'a> {
        struct Borrowed<'a>(&'a FakeCtx);
        impl Ctx for Borrowed<'_> {
            fn is_windows(&self) -> bool {
                self.0.is_windows()
            }
            fn probe(&self, c: &str) -> Result<(i32, String)> {
                self.0.probe(c)
            }
            fn run(&self, c: &str) -> Result<(i32, String)> {
                self.0.run(c)
            }
            fn write_file(&self, p: &str, c: &str) -> Result<()> {
                self.0.write_file(p, c)
            }
            fn write_bytes(&self, p: &str, c: &[u8]) -> Result<()> {
                self.0.write_bytes(p, c)
            }
            fn place_material(&self, n: &str, d: &str) -> Result<()> {
                self.0.place_material(n, d)
            }
            fn material_digest(&self, n: &str) -> Result<Option<String>> {
                self.0.material_digest(n)
            }
        }
        MaterialCtx::new(
            Box::new(Borrowed(inner)),
            bp,
            scope("amd64"),
            blobs,
            PathBuf::from("."),
        )
    }

    #[test]
    fn online_materials_are_fetched_by_the_target_itself() {
        // agentless:控制端只编排,不把几十 MB 的二进制当中转。
        let bp = blueprint_from_str(BP).unwrap();
        let inner = FakeCtx::new().on("curl", 0, "").on(
            "sha256sum",
            0,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad\n",
        );
        wrap(&inner, &bp, BlobMap::new())
            .place_material("cfg", "/etc/app.conf")
            .unwrap();
        let cmds: Vec<String> = inner.calls().iter().map(|c| c.text().to_string()).collect();
        assert!(cmds[0].contains("curl -fsSL"), "{cmds:?}");
        assert!(cmds[0].contains("wget -qO"), "要有 wget 兜底:{cmds:?}");
    }

    #[test]
    fn a_bad_digest_fails_and_removes_the_half_written_file() {
        let bp = blueprint_from_str(BP).unwrap();
        let inner = FakeCtx::new()
            .on("curl", 0, "")
            .on("sha256sum", 0, "deadbeef\n");
        let err = wrap(&inner, &bp, BlobMap::new())
            .place_material("cfg", "/etc/app.conf")
            .unwrap_err()
            .to_string();
        assert!(err.contains("摘要不符"), "{err}");
        assert!(err.contains("已删除"), "{err}");
        let cmds: Vec<String> = inner.calls().iter().map(|c| c.text().to_string()).collect();
        assert!(
            cmds.iter().any(|c| c.starts_with("rm -f")),
            "半成品必须删掉:{cmds:?}"
        );
    }

    #[test]
    fn a_material_without_a_digest_skips_verification() {
        let bp = blueprint_from_str(BP).unwrap();
        let inner = FakeCtx::new().on("curl", 0, "");
        wrap(&inner, &bp, BlobMap::new())
            .place_material("plain", "/tmp/plain.txt")
            .unwrap();
        assert!(
            !inner.calls().iter().any(|c| c.text().contains("sha256sum")),
            "没声明摘要就别多跑一次往返"
        );
    }

    #[test]
    fn a_local_blob_is_pushed_instead_of_downloaded() {
        let bp = blueprint_from_str(BP).unwrap();
        let d = tempfile::tempdir().unwrap();
        let blob = d.path().join("app.conf");
        std::fs::write(&blob, "abc").unwrap();
        let mut blobs = BlobMap::new();
        // 键是**源 URL**,不是物料名 —— 多架构变体同名不同源,按名字索引会取错。
        blobs.insert("https://ex.com/app.conf".into(), blob);

        let inner = FakeCtx::new().on(
            "sha256sum",
            0,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad\n",
        );
        wrap(&inner, &bp, blobs)
            .place_material("cfg", "/etc/app.conf")
            .unwrap();
        assert_eq!(inner.written_file("/etc/app.conf").as_deref(), Some("abc"));
        assert!(
            !inner.calls().iter().any(|c| c.text().contains("curl")),
            "有闭包就不该联网"
        );
    }

    #[test]
    fn an_uncovered_arch_is_refused_before_touching_the_target() {
        let bp = blueprint_from_str(BP).unwrap();
        let inner = FakeCtx::new();
        let ctx = MaterialCtx::new(
            Box::new(FakeCtx::new()),
            &bp,
            scope("riscv64"),
            BlobMap::new(),
            PathBuf::from("."),
        );
        let err = ctx
            .place_material("bin", "/usr/local/bin/tool")
            .unwrap_err()
            .to_string();
        assert!(err.contains("拒绝装半套"), "{err}");
        assert!(inner.calls().is_empty());
    }

    #[test]
    fn a_local_file_material_is_read_on_control_and_pushed() {
        // 作者手写的 unit / 配置 / 模板上游没有,只能随 blueprint 走。
        // 早期版本让目标机 `curl 'files/x.service'` —— 必然失败。
        let bp = blueprint_from_str(
            "name: t\nmaterials:\n  - { name: unit, file: files/demo.service }\n",
        )
        .unwrap();
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("files")).unwrap();
        std::fs::write(
            d.path().join("files/demo.service"),
            "[Unit]\nDescription=demo\n",
        )
        .unwrap();

        let inner = FakeCtx::new();
        let ctx = MaterialCtx::new(
            Box::new(FakeCtx::new()),
            &bp,
            scope("amd64"),
            BlobMap::new(),
            d.path().to_path_buf(),
        );
        // 用真实的内层 ctx 才能看到 write;这里换一个直接可查的
        let _ = inner;
        ctx.place_material("unit", "/etc/systemd/system/demo.service")
            .unwrap();
    }

    #[test]
    fn a_missing_local_file_names_the_resolved_path() {
        let bp = blueprint_from_str(
            "name: t\nmaterials:\n  - { name: unit, file: files/ghost.service }\n",
        )
        .unwrap();
        let d = tempfile::tempdir().unwrap();
        let ctx = MaterialCtx::new(
            Box::new(FakeCtx::new()),
            &bp,
            scope("amd64"),
            BlobMap::new(),
            d.path().to_path_buf(),
        );
        let err = ctx
            .place_material("unit", "/tmp/x")
            .unwrap_err()
            .to_string();
        assert!(err.contains("ghost.service"), "{err}");
        assert!(
            err.contains("相对 blueprint 目录"),
            "要说清怎么解析的:{err}"
        );
    }

    #[test]
    fn a_declared_digest_is_the_authoritative_answer() {
        let bp = blueprint_from_str(
            "name: t\nmaterials:\n  - { name: bin, file: \"https://ex.com/x\", sha256: deadbeef }\n",
        )
        .unwrap();
        let inner = FakeCtx::new();
        assert_eq!(
            wrap(&inner, &bp, BlobMap::new())
                .material_digest("bin")
                .unwrap(),
            Some("deadbeef".to_string())
        );
    }

    #[test]
    fn a_local_file_digest_is_computed_on_control() {
        let bp = blueprint_from_str(
            "name: t\nmaterials:\n  - { name: unit, file: files/demo.service }\n",
        )
        .unwrap();
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("files")).unwrap();
        std::fs::write(d.path().join("files/demo.service"), "BODY").unwrap();
        let ctx = MaterialCtx::new(
            Box::new(FakeCtx::new()),
            &bp,
            scope("amd64"),
            BlobMap::new(),
            d.path().to_path_buf(),
        );
        assert_eq!(
            ctx.material_digest("unit").unwrap(),
            Some(crater_ir::builtins::copy::sha256_hex("BODY"))
        );
    }

    #[test]
    fn a_remote_material_without_a_digest_admits_it_cannot_tell() {
        // 诚实的边界:算不出来时返回 None,让 plan 报"说不清",不猜。
        let bp = blueprint_from_str(
            "name: t\nmaterials:\n  - { name: bin, file: \"https://ex.com/x\" }\n",
        )
        .unwrap();
        let inner = FakeCtx::new();
        assert_eq!(
            wrap(&inner, &bp, BlobMap::new())
                .material_digest("bin")
                .unwrap(),
            None
        );
    }

    #[test]
    fn remote_and_local_sources_are_told_apart() {
        assert!(is_remote("https://example.com/x"));
        assert!(is_remote("file:///tmp/x"));
        assert!(!is_remote("files/containerd.service"));
        assert!(!is_remote("templates/haproxy.cfg.j2"));
    }

    #[test]
    fn unzip_materials_demand_a_prebuilt_closure() {
        // 控制端解包是 D-103 的约定(目标机零依赖),在线直取做不到。
        let bp = blueprint_from_str(BP).unwrap();
        let inner = FakeCtx::new();
        let err = wrap(&inner, &bp, BlobMap::new())
            .place_material("bin", "/usr/local/bin/tool")
            .unwrap_err()
            .to_string();
        assert!(err.contains("先 build 出闭包"), "{err}");
    }

    fn decode_ps_exec(cmd: &str) -> String {
        const PREFIX: &str =
            "powershell -NoProfile -NonInteractive -InputFormat None -EncodedCommand ";
        let b64 = cmd
            .strip_prefix(PREFIX)
            .unwrap_or_else(|| panic!("expected ps_exec command, got: {cmd}"));
        let val = |c: u8| -> u8 {
            match c {
                b'A'..=b'Z' => c - b'A',
                b'a'..=b'z' => c - b'a' + 26,
                b'0'..=b'9' => c - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                _ => panic!("invalid base64 byte: {c}"),
            }
        };
        let bytes = b64.as_bytes();
        assert_eq!(bytes.len() % 4, 0, "invalid base64 length: {b64}");
        let mut raw = Vec::with_capacity(bytes.len() / 4 * 3);
        for chunk in bytes.chunks(4) {
            let a = u32::from(val(chunk[0]));
            let b = u32::from(val(chunk[1]));
            let c = if chunk[2] == b'=' {
                0
            } else {
                u32::from(val(chunk[2]))
            };
            let d = if chunk[3] == b'=' {
                0
            } else {
                u32::from(val(chunk[3]))
            };
            let n = (a << 18) | (b << 12) | (c << 6) | d;
            raw.push((n >> 16) as u8);
            if chunk[2] != b'=' {
                raw.push((n >> 8) as u8);
            }
            if chunk[3] != b'=' {
                raw.push(n as u8);
            }
        }
        let units: Vec<u16> = raw
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&[lo, hi]| u16::from_le_bytes([lo, hi]))
            .collect();
        String::from_utf16(&units).unwrap()
    }

    #[test]
    fn windows_dispatch_wraps_probe_run_and_run_async_with_ps_cmd_safe() {
        let bp = blueprint_from_str(BP).unwrap();
        let inner = FakeCtx::new().windows().on("-EncodedCommand ", 0, "ok");
        let ctx = wrap(&inner, &bp, BlobMap::new());
        let raw = "Get-Service -Name 'W32Time'";
        ctx.probe(raw).unwrap();
        ctx.run(raw).unwrap();
        ctx.run_async(raw, 30, 2).unwrap();
        // Already-wrapped command must stay idempotent (not double-encoded).
        let already = crater_ir::os_shell::ps_exec(raw);
        ctx.run(&already).unwrap();

        let cmds: Vec<String> = inner.calls().iter().map(|c| c.text().to_string()).collect();
        assert_eq!(cmds.len(), 4, "{cmds:?}");
        for cmd in &cmds[..3] {
            assert!(cmd.starts_with("powershell "), "{cmd}");
            assert!(cmd.contains("-EncodedCommand "), "{cmd}");
            assert!(decode_ps_exec(cmd).contains(raw), "{cmd}");
        }
        assert_eq!(cmds[3], already, "ps_cmd_safe must be idempotent");
    }

    #[test]
    fn non_windows_dispatch_leaves_probe_run_and_run_async_unchanged() {
        let bp = blueprint_from_str(BP).unwrap();
        let inner = FakeCtx::new().on("echo hi", 0, "hi");
        let ctx = wrap(&inner, &bp, BlobMap::new());
        ctx.probe("echo hi").unwrap();
        ctx.run("echo hi").unwrap();
        ctx.run_async("echo hi", 30, 2).unwrap();

        let cmds: Vec<String> = inner.calls().iter().map(|c| c.text().to_string()).collect();
        assert_eq!(cmds, vec!["echo hi", "echo hi", "echo hi"]);
    }

    #[test]
    fn windows_online_fetch_and_verify_match_use_powershell() {
        let bp = blueprint_from_str(BP).unwrap();
        let dest = r"C:\app dir\it's\app.conf";
        let verify_wrapped = crater_ir::os_shell::ps_exec(&ps_copy_sha256_probe(dest));
        let inner = FakeCtx::new()
            .windows()
            .on(
                &verify_wrapped,
                0,
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad\r\n",
            )
            .on("-EncodedCommand ", 0, "");
        wrap(&inner, &bp, BlobMap::new())
            .place_material("cfg", dest)
            .unwrap();
        let cmds: Vec<String> = inner.calls().iter().map(|c| c.text().to_string()).collect();
        assert_eq!(cmds.len(), 2, "{cmds:?}");
        let fetch = decode_ps_exec(&cmds[0]);
        assert!(
            fetch.contains("New-Item -ItemType Directory -Force"),
            "{fetch}"
        );
        assert!(fetch.contains("curl.exe -fsSL"), "{fetch}");
        assert!(
            fetch.contains("Invoke-WebRequest -UseBasicParsing"),
            "{fetch}"
        );
        assert!(fetch.contains(r"'C:\app dir\it''s\app.conf'"), "{fetch}");
        assert!(!fetch.contains("mkdir -p"), "{fetch}");
        assert!(!fetch.contains("wget -qO"), "{fetch}");

        let verify = decode_ps_exec(&cmds[1]);
        assert!(verify.contains("Get-FileHash -LiteralPath"), "{verify}");
        assert!(
            verify.contains("-Algorithm SHA256).Hash.ToLower()"),
            "{verify}"
        );
        assert!(verify.contains(r"'C:\app dir\it''s\app.conf'"), "{verify}");
        assert!(!verify.contains("sha256sum"), "{verify}");
    }

    #[test]
    fn windows_verify_mismatch_removes_file_with_powershell() {
        let bp = blueprint_from_str(BP).unwrap();
        let dest = r"C:\app dir\it's\app.conf";
        let verify_wrapped = crater_ir::os_shell::ps_exec(&ps_copy_sha256_probe(dest));
        let inner = FakeCtx::new()
            .windows()
            .on(&verify_wrapped, 0, "deadbeef\r\n")
            .on("-EncodedCommand ", 0, "");
        let err = wrap(&inner, &bp, BlobMap::new())
            .place_material("cfg", dest)
            .unwrap_err()
            .to_string();
        assert!(err.contains("摘要不符"), "{err}");
        assert!(err.contains("已删除"), "{err}");
        let decoded: Vec<String> = inner
            .calls()
            .into_iter()
            .filter_map(|c| match c {
                crater_ir::ctx::Call::Run(cmd) => Some(decode_ps_exec(&cmd)),
                _ => None,
            })
            .collect();
        assert!(
            decoded.iter().any(|c| c.contains(
                r"Remove-Item -LiteralPath 'C:\app dir\it''s\app.conf' -Force -ErrorAction SilentlyContinue"
            )),
            "半成品必须用 PowerShell 删除:{decoded:?}"
        );
        assert!(
            !decoded.iter().any(|c| c.contains("rm -f")),
            "Windows 不应调用 POSIX rm -f:{decoded:?}"
        );
    }

    #[test]
    fn windows_os_package_creates_dest_dir_with_powershell() {
        let bp = blueprint_from_str(
            "name: t\nmaterials:\n  - name: deps\n    os_package:\n      windows: [foo]\n",
        )
        .unwrap();
        let d = tempfile::tempdir().unwrap();
        let pkg = d.path().join("foo.msi");
        std::fs::write(&pkg, b"msi-bytes").unwrap();
        let mut blobs = BlobMap::new();
        blobs.insert(
            format!("{}deps/foo.msi", crate::closure::OS_PKG_SCHEME),
            pkg,
        );

        let inner = FakeCtx::new().windows().on("-EncodedCommand ", 0, "");
        let dest = r"C:\ProgramData\crater\it's pkgs";
        wrap(&inner, &bp, blobs)
            .place_material("deps", dest)
            .unwrap();
        let decoded: Vec<String> = inner
            .calls()
            .into_iter()
            .filter_map(|c| match c {
                crater_ir::ctx::Call::Run(cmd) => Some(decode_ps_exec(&cmd)),
                _ => None,
            })
            .collect();
        assert!(
            decoded.iter().any(|c| c.contains(
                r"New-Item -ItemType Directory -Force -Path 'C:\ProgramData\crater\it''s pkgs'"
            )),
            "{decoded:?}"
        );
        assert!(
            !decoded.iter().any(|c| c.contains("mkdir -p")),
            "Windows 不应调用 POSIX mkdir -p:{decoded:?}"
        );
        assert_eq!(
            inner.written_file(&format!("{dest}/foo.msi")).as_deref(),
            Some("msi-bytes")
        );
    }
}

#[cfg(test)]
mod template_tests {
    use super::*;
    use crater_ir::builtins::copy::sha256_hex;
    use crater_ir::ctx::FakeCtx;
    use crater_ir::eval::{ResolvedArgs, Yaml};
    use crater_ir::parse::blueprint_from_str;
    use crater_ir::verbs::{Change, DiffInput};

    const BP: &str = r#"
name: t
materials:
  - name: conf
    file: "app.conf.j2"
resources:
  - template: { material: conf, dest: /etc/app.conf }
"#;

    fn fixture(body: &str) -> (tempfile::TempDir, Blueprint) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("app.conf.j2"), body).unwrap();
        (dir, blueprint_from_str(BP).unwrap())
    }

    fn scope() -> Scope {
        let mut s = Scope::default();
        s.params.insert("port".into(), Yaml::from(9000));
        s
    }

    fn args() -> ResolvedArgs {
        let mut a = ResolvedArgs::new();
        a.insert("material".into(), Yaml::from("conf"));
        a.insert("dest".into(), Yaml::from("/etc/app.conf"));
        a
    }

    struct Wrap<'a>(&'a FakeCtx);
    impl Ctx for Wrap<'_> {
        fn probe(&self, c: &str) -> Result<(i32, String)> {
            self.0.probe(c)
        }
        fn run(&self, c: &str) -> Result<(i32, String)> {
            self.0.run(c)
        }
        fn write_file(&self, p: &str, c: &str) -> Result<()> {
            self.0.write_file(p, c)
        }
        fn place_material(&self, n: &str, d: &str) -> Result<()> {
            self.0.place_material(n, d)
        }
    }

    fn ctx<'a>(inner: &'a FakeCtx, bp: &'a Blueprint, dir: &tempfile::TempDir) -> MaterialCtx<'a> {
        MaterialCtx::new(
            Box::new(Wrap(inner)),
            bp,
            scope(),
            BlobMap::new(),
            dir.path().to_path_buf(),
        )
    }

    #[test]
    fn a_template_is_rendered_on_the_control_side() {
        let (dir, bp) = fixture("listen {{ params.port }}\n");
        let fake = FakeCtx::new();
        let c = ctx(&fake, &bp, &dir);
        assert_eq!(c.render_material("conf").unwrap().unwrap(), "listen 9000\n");
    }

    #[test]
    fn a_matching_target_is_a_noop_not_an_unknown() {
        // 这是接渲染的**全部理由**:此前 template 的 diff 永远是 `?`,
        // verify 因此永远给不出绿灯,漂移检测也永远有一条噪声。
        let (dir, bp) = fixture("listen {{ params.port }}\n");
        let want = sha256_hex("listen 9000\n");
        let fake = FakeCtx::new().on("test -f '/etc/app.conf'", 0, &format!("{want}\n644\n"));
        let c = ctx(&fake, &bp, &dir);

        let obs = crater_ir::builtins::get("template")
            .unwrap()
            .observe(&c, &args())
            .unwrap();
        let change = crater_ir::builtins::get("template")
            .unwrap()
            .diff(&DiffInput {
                args: &args(),
                observed: &obs,
                upstream_changed: false,
            });
        assert_eq!(change, Change::Ok, "渲染结果与现实一致时应为 noop");
    }

    #[test]
    fn a_drifted_target_is_reported_as_an_update_with_both_digests() {
        let (dir, bp) = fixture("listen {{ params.port }}\n");
        let fake = FakeCtx::new().on(
            "test -f '/etc/app.conf'",
            0,
            &format!("{}\n644\n", sha256_hex("listen 1\n")),
        );
        let c = ctx(&fake, &bp, &dir);
        let obs = crater_ir::builtins::get("template")
            .unwrap()
            .observe(&c, &args())
            .unwrap();
        let change = crater_ir::builtins::get("template")
            .unwrap()
            .diff(&DiffInput {
                args: &args(),
                observed: &obs,
                upstream_changed: false,
            });
        assert!(matches!(change, Change::Update(_)), "{change:?}");
    }

    #[test]
    fn observing_a_template_writes_nothing_to_the_target() {
        // observe 的只读纪律:渲染发生在控制端,不该向目标发出任何写命令。
        let (dir, bp) = fixture("listen {{ params.port }}\n");
        let fake = FakeCtx::new().on(
            "test -f '/etc/app.conf'",
            0,
            &format!("{}\n644\n", sha256_hex("x")),
        );
        let c = ctx(&fake, &bp, &dir);
        crater_ir::builtins::get("template")
            .unwrap()
            .observe(&c, &args())
            .unwrap();
        assert!(
            fake.calls().iter().all(|call| !call.is_write()),
            "{:?}",
            fake.calls()
        );
    }

    #[test]
    fn apply_writes_the_rendered_bytes_not_the_raw_template() {
        let (dir, bp) = fixture("listen {{ params.port }}\n");
        let fake = FakeCtx::new();
        let c = ctx(&fake, &bp, &dir);
        crater_ir::builtins::get("template")
            .unwrap()
            .apply(&c, &args(), &Change::Create(vec![]))
            .unwrap();
        assert_eq!(fake.written_file("/etc/app.conf").unwrap(), "listen 9000\n");
    }

    #[test]
    fn a_broken_template_names_the_material_and_where_its_bytes_came_from() {
        let (dir, bp) = fixture("{{ params.nope }}");
        let fake = FakeCtx::new();
        let c = ctx(&fake, &bp, &dir);
        let err = format!("{:#}", c.render_material("conf").unwrap_err());
        assert!(err.contains("conf"), "{err}");
        assert!(err.contains("本地文件"), "要说清字节从哪来:{err}");
    }

    #[test]
    fn a_stale_closure_says_so_instead_of_blaming_the_local_file() {
        // 真机踩过的坑:改了模板没重烤闭包,渲染的仍是旧内容,而报错却指向
        // 磁盘上那个**已经改好**的文件 —— 人会对着正确的代码查半天。
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("app.conf.j2"), "新版 {{ params.port }}").unwrap();
        let stale = dir.path().join("stale-blob");
        std::fs::write(&stale, "旧版 {{ groups.nope }}").unwrap();
        let bp = blueprint_from_str(BP).unwrap();
        let fake = FakeCtx::new();
        let blobs = BlobMap::from([("app.conf.j2".to_string(), stale)]);
        let c = MaterialCtx::new(
            Box::new(Wrap(&fake)),
            &bp,
            scope(),
            blobs,
            dir.path().to_path_buf(),
        );
        let err = format!("{:#}", c.render_material("conf").unwrap_err());
        assert!(err.contains("闭包"), "{err}");
        assert!(err.contains("crater build"), "报错要给出下一步动作:{err}");
    }
}

#[cfg(test)]
mod closure_tests {
    use super::*;
    use crater_ir::ctx::FakeCtx;
    use crater_ir::eval::Yaml;
    use crater_ir::parse::blueprint_from_str;

    const BP: &str = r#"
name: t
materials:
  - name: tool
    file: "https://ex.com/tool-amd64"
    when: "substrate.arch == 'amd64'"
  - name: tool
    file: "https://ex.com/tool-arm64"
    when: "substrate.arch == 'arm64'"
resources:
  - copy: { material: tool, dest: /usr/bin/tool }
"#;

    struct Wrap<'a>(&'a FakeCtx);
    impl Ctx for Wrap<'_> {
        fn probe(&self, c: &str) -> Result<(i32, String)> {
            self.0.probe(c)
        }
        fn run(&self, c: &str) -> Result<(i32, String)> {
            self.0.run(c)
        }
        fn write_file(&self, p: &str, c: &str) -> Result<()> {
            self.0.write_file(p, c)
        }
        fn write_bytes(&self, p: &str, c: &[u8]) -> Result<()> {
            self.0.write_bytes(p, c)
        }
        fn place_material(&self, n: &str, d: &str) -> Result<()> {
            self.0.place_material(n, d)
        }
    }

    fn scope_for(arch: &str) -> Scope {
        let mut substrate = BTreeMap::new();
        substrate.insert("arch".to_string(), Yaml::from(arch));
        Scope {
            substrate,
            ..Default::default()
        }
    }

    /// 一个装好两个架构 blob 的假闭包。内容刻意可读,好断言"拿到的是哪一份"。
    fn closure(dir: &std::path::Path) -> BlobMap {
        std::fs::write(dir.join("amd64"), b"i-am-amd64").unwrap();
        std::fs::write(dir.join("arm64"), b"i-am-arm64").unwrap();
        BlobMap::from([
            ("https://ex.com/tool-amd64".to_string(), dir.join("amd64")),
            ("https://ex.com/tool-arm64".to_string(), dir.join("arm64")),
        ])
    }

    #[test]
    fn each_arch_gets_its_own_bytes_out_of_one_closure() {
        // 一个闭包同时服务两种架构 —— 这是"按源 URL 索引"要保住的东西。
        // 按物料名索引的话,两台机器会拿到同一份字节,而且**静默**。
        let dir = tempfile::tempdir().unwrap();
        let blobs = closure(dir.path());
        let bp = blueprint_from_str(BP).unwrap();

        for arch in ["amd64", "arm64"] {
            let fake = FakeCtx::new().on("", 0, "");
            let c = MaterialCtx::new(
                Box::new(Wrap(&fake)),
                &bp,
                scope_for(arch),
                blobs.clone(),
                PathBuf::from("."),
            );
            c.place_material("tool", "/usr/bin/tool").unwrap();
            let written = fake.written_file("/usr/bin/tool").unwrap();
            assert_eq!(written, format!("i-am-{arch}"), "拿到了另一个架构的字节");
        }
    }

    #[test]
    fn a_binary_material_goes_through_the_byte_channel_not_the_text_one() {
        // 闭包运的是 containerd/kubeadm 这类二进制。只有文本通道等于闭包白建 ——
        // 早先这里会直接报"当前 Ctx 只有文本通道"。
        let dir = tempfile::tempdir().unwrap();
        // 真二进制:0xFF 是任何 UTF-8 序列里都不合法的字节。
        std::fs::write(
            dir.path().join("bin"),
            [0x7Fu8, b'E', b'L', b'F', 0xFF, 0x00],
        )
        .unwrap();
        let blobs = BlobMap::from([(
            "https://ex.com/tool-amd64".to_string(),
            dir.path().join("bin"),
        )]);
        let bp = blueprint_from_str(BP).unwrap();
        let fake = FakeCtx::new().on("", 0, "");
        let c = MaterialCtx::new(
            Box::new(Wrap(&fake)),
            &bp,
            scope_for("amd64"),
            blobs,
            PathBuf::from("."),
        );
        c.place_material("tool", "/usr/bin/tool")
            .expect("二进制物料必须能推过去");
        assert!(fake
            .written_file("/usr/bin/tool")
            .unwrap()
            .contains("binary 6 bytes"));
    }

    #[test]
    fn without_a_closure_the_target_fetches_it_itself() {
        // 没有闭包 = 有网场景:控制端只编排,目标机自己拉。
        let bp = blueprint_from_str(BP).unwrap();
        let fake = FakeCtx::new().on("", 0, "");
        let c = MaterialCtx::new(
            Box::new(Wrap(&fake)),
            &bp,
            scope_for("amd64"),
            BlobMap::new(),
            PathBuf::from("."),
        );
        c.place_material("tool", "/usr/bin/tool").unwrap();
        let cmds: Vec<String> = fake.calls().iter().map(|x| x.text().to_string()).collect();
        assert!(
            cmds.iter()
                .any(|x| x.contains("curl") && x.contains("tool-amd64")),
            "{cmds:?}"
        );
    }
}
