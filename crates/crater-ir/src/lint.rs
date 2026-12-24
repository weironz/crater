//! Lint —— **部署前**把能静态发现的错全找出来。
//!
//! 这是"YAML 是数据、表达式非图灵完备"换来的直接收益:CEL 可以在不连目标机的情况下
//! 做作用域检查,`substrate.famliy` 拼错在这里就报,而不是 Ansible 那样连上机器、跑到
//! 那一行才炸。`x lint` 应能把整个仓库扫一遍。

use crate::expr::CelExpr;
use crate::ir::*;
use crate::selector::Selector;
use std::collections::BTreeSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    /// 一定跑不对,拒绝部署。
    Error,
    /// 可疑,放行但要看见。
    Warn,
}

#[derive(Debug, Clone)]
pub struct Diagnostic {
    pub severity: Severity,
    /// 语义位置,如 `resources.copy1` —— 稳定、可搜索,与行号互补。
    pub at: String,
    /// 源码行号(1-based)。没有时说明这条诊断不绑定某一行(如 facts 产销失衡)。
    pub line: Option<usize>,
    pub msg: String,
}

impl Diagnostic {
    pub fn is_error(&self) -> bool {
        self.severity == Severity::Error
    }
}

impl std::fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let tag = match self.severity {
            Severity::Error => "error",
            Severity::Warn => "warn ",
        };
        match self.line {
            Some(l) => write!(f, "{tag} {}:{}: {}", self.at, l, self.msg),
            None => write!(f, "{tag} {}: {}", self.at, self.msg),
        }
    }
}

/// CEL 作用域白名单(ir-draft §4-3)。超出这些根变量 = 写错了。
const ROOT_SCOPES: &[&str] = &["params", "env", "substrate", "item", "facts", "observed"];

/// 只读探针函数白名单(裁定 A)。CEL 本身不允许用户定义函数;这里再把**宿主提供**的
/// 函数集也钉成封闭集合 —— 否则"非图灵完备"会被一个万能的 `exec()` 悄悄破坏。
/// CEL 里可调的函数 —— **封闭集合**(D-117/A),全部只读,实现见
/// `eval.rs::add_probes`。
const PROBE_FUNCS: &[&str] = &[
    "port_owner", // 谁在监听这个端口(空串 = 没人)
    "path_exists",
    "cmd_ok", // 只读命令退出码为 0
    "service_state",
    "iface_in", // 持有该网段地址的网卡名(D-136)
    "has",      // CEL 标准宏
    "size",
];

/// **E310:值位置只许名词**(D-117/A4)。
///
/// `when:` 可以写完整 CEL;但 `${}` 插值里出现三元/算术/函数/下标/字面量,
/// 就是把逻辑塞进了字符串 —— 这正是我们自己在 k8s blueprint 里犯过的错:
/// `cmd: kubeadm init ${params.ha ? "--upload-certs" : ""}`。
///
/// 报错不止说"不许",还给出结构化改写方向 —— 否则作者只会换个花样绕过去。
fn check_pure_ref(
    e: &CelExpr,
    at: &str,
    line: Option<usize>,
    push: &mut impl FnMut(Severity, String, Option<usize>, String),
) {
    if e.is_pure_ref() {
        return;
    }
    let src = e.src();
    // 按形态给针对性的改写建议 —— 泛泛的"请用结构化写法"帮不上忙。
    let hint = if src.contains('?') && src.contains(':') {
        "条件属于 `when:`,不属于值。命令行 flag 用 `flags: [{name: --x, when: <条件>}]`"
    } else if src.contains("==") || src.contains("!=") || src.contains("&&") || src.contains("||") {
        "比较与布尔运算属于 `when:`,值位置只放引用"
    } else if src.contains('(') {
        "函数调用属于 `when:`(如 `has(params.x)`);值位置只放引用"
    } else if src.contains('[') {
        "下标不可用;要遍历列表请用 `each:`"
    } else {
        "值位置只允许纯引用(`${params.x}` / `${item}`),不允许任何运算"
    };
    push(
        Severity::Error,
        at.into(),
        line,
        format!("E310 `${{{src}}}`:值位置只许名词 —— {hint}"),
    );
}

/// 物料来源是不是远端 URL(而不是随蓝图走的本地文件)。
///
/// 只看字面量:带 `${}` 的模板要到部署期才知道渲染成什么,构建期判不了 ——
/// 那时宁可不报,也不要报一条可能是错的 warning。
fn remote_source(v: &Value) -> bool {
    match v {
        Value::Lit(y) => y
            .as_str()
            .map(|s| {
                ["http://", "https://", "ftp://"]
                    .iter()
                    .any(|p| s.starts_with(p))
            })
            .unwrap_or(false),
        _ => false,
    }
}

fn check_funcs(
    e: &CelExpr,
    at: &str,
    line: Option<usize>,
    push: &mut impl FnMut(Severity, String, Option<usize>, String),
) {
    for f in e.funcs() {
        if !PROBE_FUNCS.contains(&f.as_str()) {
            push(
                Severity::Error,
                at.into(),
                line,
                format!("未知探针函数 `{f}()`(可用:{})", PROBE_FUNCS.join(", ")),
            );
        }
    }
}

pub fn lint(bp: &Blueprint) -> Vec<Diagnostic> {
    let mut d = Vec::new();
    // 所有诊断都经这一个出口,保证 at/line 成对出现。
    let mut push = |severity, at: String, line: Option<usize>, msg: String| {
        d.push(Diagnostic {
            severity,
            at,
            line,
            msg,
        })
    };

    let material_names: BTreeSet<&str> = bp.materials.iter().map(|m| m.name.as_str()).collect();
    let custom_types: BTreeSet<&str> = bp.types.iter().map(|t| t.name.as_str()).collect();
    let param_names: BTreeSet<&str> = bp.params.keys().map(|s| s.as_str()).collect();

    // ---- params:default 必须符合声明的 type ----
    for (name, p) in &bp.params {
        if let Some(def) = &p.default {
            if let Err(e) = p.ty.check(def) {
                push(
                    Severity::Error,
                    format!("params.{name}"),
                    None,
                    format!("default {e}"),
                );
            }
        }
        if p.required && p.default.is_some() {
            push(
                Severity::Warn,
                format!("params.{name}"),
                None,
                "同时声明了 required 和 default —— default 会让 required 永不触发".into(),
            );
        }
    }

    // ---- 资源 ----
    let resource_ids: BTreeSet<&str> = bp.resources.iter().map(|r| r.id.as_str()).collect();
    for r in &bp.resources {
        let at = format!("resources.{}", r.id);
        lint_type_and_args(
            &r.ty,
            &r.args,
            &custom_types,
            &material_names,
            &at,
            r.line,
            &mut push,
        );
        lint_scope_of(
            Scoped {
                args: &r.args,
                when: r.when.as_ref(),
                on: &r.on,
                has_each: r.each.is_some(),
            },
            &at,
            r.line,
            &param_names,
            &mut push,
        );
        for dep in &r.deps {
            if dep == &r.id {
                push(
                    Severity::Error,
                    at.clone(),
                    r.line,
                    format!("`deps:` 不能依赖自身 `{dep}`"),
                );
            } else if !resource_ids.contains(dep.as_str()) {
                push(
                    Severity::Error,
                    at.clone(),
                    r.line,
                    format!("`deps:` 引用了不存在的资源 id `{dep}`"),
                );
            }
        }
    }
    // 检查 `deps:` 循环依赖
    {
        let dep_map: std::collections::BTreeMap<&str, &[String]> = bp
            .resources
            .iter()
            .map(|r| (r.id.as_str(), r.deps.as_slice()))
            .collect();
        let mut color: std::collections::BTreeMap<&str, u8> = std::collections::BTreeMap::new();
        fn has_cycle<'a>(
            u: &'a str,
            dep_map: &std::collections::BTreeMap<&'a str, &'a [String]>,
            color: &mut std::collections::BTreeMap<&'a str, u8>,
        ) -> bool {
            color.insert(u, 1);
            if let Some(deps) = dep_map.get(u) {
                for d in *deps {
                    match color.get(d.as_str()).copied().unwrap_or(0) {
                        1 => return true,
                        0 if dep_map.contains_key(d.as_str())
                            && has_cycle(d.as_str(), dep_map, color) =>
                        {
                            return true;
                        }
                        _ => {}
                    }
                }
            }
            color.insert(u, 2);
            false
        }
        for r in &bp.resources {
            if color.get(r.id.as_str()).copied().unwrap_or(0) == 0
                && has_cycle(r.id.as_str(), &dep_map, &mut color)
            {
                push(
                    Severity::Error,
                    format!("resources.{}", r.id),
                    r.line,
                    format!("`deps:` 存在循环依赖(涉及 `{}`)", r.id),
                );
            }
        }
    }

    // ---- 自定义类型:apply/destroy/upgrade 必须指向真实存在的 procedure ----
    for t in &bp.types {
        let at = format!("types.{}", t.name);
        if crate::types::is_builtin(&t.name) {
            push(
                Severity::Error,
                at.clone(),
                None,
                format!("`{}` 与内建类型重名", t.name),
            );
        }
        for (field, target) in [
            ("apply", Some(&t.apply)),
            ("destroy", t.destroy.as_ref()),
            ("upgrade", t.upgrade.as_ref()),
        ] {
            if let Some(p) = target {
                if !bp
                    .procedures
                    .contains_key(p.trim_start_matches("procedure ").trim())
                {
                    push(
                        Severity::Error,
                        at.clone(),
                        None,
                        format!("`{field}: {p}` 指向不存在的 procedure"),
                    );
                }
            }
        }
    }

    // ---- procedure:步骤 + 跨主机 fact 的产销平衡(k8s 裁定 B)----
    let mut exported: BTreeSet<String> = BTreeSet::new();
    let mut consumed: BTreeSet<String> = BTreeSet::new();
    for (pname, p) in &bp.procedures {
        // procedure 有**自己的** params(`upgrade` 的 `to:`)。不并进作用域的话,
        // 每个带参数的 procedure 都会被误报成"引用了未声明的参数"。
        let mut proc_params = param_names.clone();
        proc_params.extend(p.params.keys().map(|s| s.as_str()));
        for s in &p.steps {
            let at = format!("procedures.{pname}.{}", s.id);
            lint_type_and_args(
                &s.ty,
                &s.args,
                &custom_types,
                &material_names,
                &at,
                s.line,
                &mut push,
            );
            lint_scope_of(
                Scoped {
                    args: &s.args,
                    when: s.when.as_ref(),
                    on: &s.on,
                    has_each: s.each.is_some(),
                },
                &at,
                s.line,
                &proc_params,
                &mut push,
            );
            exported.extend(s.exports.keys().cloned());
            collect_fact_refs(&s.args, &mut consumed);
            if let Some(w) = &s.when {
                collect_fact_names_from_expr(w, &mut consumed);
            }
            if s.ty == "shell" && !s.args.contains_key("check") {
                push(
                    Severity::Warn,
                    at.clone(),
                    s.line,
                    "裸 shell 没有 `check:` —— plan 里只能显示 `?unknown`,并计入模型化欠债".into(),
                );
            }
        }
    }
    for c in consumed.difference(&exported) {
        push(
            Severity::Error,
            "facts".into(),
            None,
            format!("`${{facts.{c}}}` 无人导出 —— 需要某一步 `exports: {{{c}: …}}`"),
        );
    }
    for e in exported.difference(&consumed) {
        push(
            Severity::Warn,
            "facts".into(),
            None,
            format!("fact `{e}` 被导出但无人消费"),
        );
    }

    // ---- 物料 ----
    for m in &bp.materials {
        if m.unzip.is_some() && m.kind != MaterialKind::File {
            push(
                Severity::Error,
                format!("materials.{}", m.name),
                m.line,
                "`unzip:` 只对 `file:` 物料有意义".into(),
            );
        }
    }
    for m in &bp.materials {
        // 远端 file 物料没声明摘要 → crater **判不出**目标机上那份是不是它
        // (D-135)。不是 error:上游不发布 checksum 是常有的事,而且第一次
        // 安装完全正常 —— 只有换版本时才会撞上"判不出"。
        //
        // **只对字面量 URL 报。** URL 里插值了 `${params.version}` 时,写死一个
        // sha256 反而是错的:换个版本参数,校验必然失败。那种物料的答案是
        // `--closure`(烘焙期按当时的参数取字节并记摘要),不是"补一行"。
        // 对它们报警等于给出会把人带沟里的建议,而且库里几乎每份蓝图都会中 ——
        // 一条几乎总在响的警告,很快就没人看了。
        let literal_url = matches!(&m.source, Value::Lit(_));
        if m.kind == MaterialKind::File
            && m.sha256.is_none()
            && literal_url
            && remote_source(&m.source)
        {
            push(
                Severity::Warn,
                format!("materials.{}", m.name),
                m.line,
                "远端物料没声明 `sha256:` —— crater 判不出目标上那份是不是它,\n\
                 plan 会显示 `?` 而不是 `~`。这条 URL 是字面量,补一行 `sha256:` 即可。"
                    .into(),
            );
        }
    }
    let mut seen = BTreeSet::new();
    for m in &bp.materials {
        // 同名多条 = 多架构/多 flavor 变体,必须靠 `when:` 区分,否则解析期就有歧义。
        if !seen.insert(&m.name) && m.when.is_none() {
            push(
                Severity::Error,
                format!("materials.{}", m.name),
                m.line,
                "同名物料重复且没有 `when:` 区分 —— 变体必须可判定".into(),
            );
        }
    }

    // ---- 派生事实(D-136)----
    for (name, e) in &bp.facts {
        // 作用域:可以引用 params / substrate / env,**不能引用 facts 自己**。
        // 允许 facts 互相引用就要定义求值顺序,而顺序一旦可见,作者迟早会
        // 依赖它 —— 那是一条不该开的口子。要串联就写成一个表达式。
        check_scope(
            e,
            &format!("facts.{name}"),
            None,
            &param_names,
            false,
            &mut push,
        );
        if e.roots().contains("facts") {
            push(
                Severity::Error,
                format!("facts.{name}"),
                None,
                "派生事实不能引用 `facts.*` —— 那要求一个可见的求值顺序,\n\
                 而顺序一旦可见就会被依赖。要串联就写成一个表达式。"
                    .into(),
            );
        }
        // 与探测事实撞名:`${facts.arch}` 与 `${substrate.arch}` 会长得很像,
        // 而它们是两个东西。不禁止,但要说出来。
        if crate::facts::Facts::names().contains(&name.as_str()) {
            push(
                Severity::Warn,
                format!("facts.{name}"),
                None,
                format!(
                    "`facts.{name}` 与探测事实 `substrate.{name}` 同名 —— \
                     两者是不同的东西,读的人容易搞混。换个名字更清楚。"
                ),
            );
        }
    }

    // ---- 断言与健康探针 ----
    for (i, a) in bp.preflight.iter().enumerate() {
        check_scope(
            &a.expr,
            &format!("preflight[{i}]"),
            a.line,
            &param_names,
            false,
            &mut push,
        );
    }
    for h in &bp.health {
        let at = format!("health.{}", h.ty);
        lint_type_and_args(
            &h.ty,
            &h.args,
            &custom_types,
            &material_names,
            &at,
            h.line,
            &mut push,
        );
    }

    d.sort_by_key(|x| (x.severity, x.line.unwrap_or(usize::MAX)));
    d
}

/// 类型名是否已知 + 参数拼写/必填/互斥。
fn lint_type_and_args(
    ty: &str,
    args: &Args,
    custom: &BTreeSet<&str>,
    materials: &BTreeSet<&str>,
    at: &str,
    line: Option<usize>,
    push: &mut impl FnMut(Severity, String, Option<usize>, String),
) {
    if custom.contains(ty) || crate::plugin::get_plugin(ty).is_some() {
        return; // 自定义类型(L2)/外部插件(L3)的参数由自身契约管,交给 plan 期
    }
    let Some(b) = crate::types::builtin(ty) else {
        let hint = crate::types::suggest(ty)
            .map(|s| format!(",是不是想写 `{s}`?"))
            .unwrap_or_default();
        push(
            Severity::Error,
            at.into(),
            line,
            format!("未知资源类型 `{ty}`{hint}"),
        );
        return;
    };
    for req in b.required() {
        if !args.contains_key(req) {
            push(
                Severity::Error,
                at.into(),
                line,
                format!("缺少必填参数 `{req}`"),
            );
        }
    }
    // 互斥组逐组判定 —— 一个类型可以有多组(如 cmd 的"形态"组)。
    for (group, members) in b.one_of_groups() {
        let hits: Vec<&str> = members
            .iter()
            .copied()
            .filter(|k| args.contains_key(*k))
            .collect();
        match hits.len() {
            1 => {}
            0 => push(
                Severity::Error,
                at.into(),
                line,
                format!("`{group}` 需要其中之一:{}", members.join(" / ")),
            ),
            _ => push(
                Severity::Error,
                at.into(),
                line,
                format!("`{}` 互斥,只能给一个", hits.join("` 与 `")),
            ),
        }
    }
    let allowed: BTreeSet<&str> = b.field_names().into_iter().collect();
    for k in args.keys() {
        if !allowed.contains(k.as_str()) {
            // 拼写建议来自同一张注册表 —— 报错与 `crater types` 永不打架。
            let hint = crate::types::suggest_field(ty, k)
                .map(|s| format!(",是不是想写 `{s}`?"))
                .unwrap_or_default();
            push(
                Severity::Error,
                at.into(),
                line,
                format!("`{ty}` 没有参数 `{k}`{hint}(可用:{})", {
                    let mut v: Vec<&str> = allowed.iter().copied().collect();
                    v.sort_unstable();
                    v.join(", ")
                }),
            );
        }
    }
    // 引用的物料必须已声明(旧模型要等 apply 才报 unknown material)。
    for key in ["material", "from_material"] {
        if let Some(Value::Lit(serde_yaml::Value::String(name))) = args.get(key) {
            if !materials.contains(name.as_str()) {
                push(
                    Severity::Error,
                    at.into(),
                    line,
                    format!("引用了未声明的物料 `{name}`"),
                );
            }
        }
    }
    if let Some(Value::List(items)) = args.get("materials") {
        for it in items {
            if let Value::Lit(serde_yaml::Value::String(name)) = it {
                if !materials.contains(name.as_str()) {
                    push(
                        Severity::Error,
                        at.into(),
                        line,
                        format!("引用了未声明的物料 `{name}`"),
                    );
                }
            }
        }
    }
}

/// 一条**被作用域检查的声明** —— 资源与 procedure 的步骤各有一份同形状的字段。
///
/// 抽出来不是为了让 clippy 闭嘴:这四项本就来自同一个声明,而且两个调用点
/// 各自把它们拆开传了一遍。散着传的代价是**位置耦合** —— `on` 与 `when` 都是
/// 引用、`has_each` 是个裸 `bool`,顺序写反了编译器未必拦得住。
struct Scoped<'a> {
    args: &'a Args,
    when: Option<&'a CelExpr>,
    on: &'a Selector,
    has_each: bool,
}

/// CEL 作用域检查:根变量必须在白名单内;`item` 只在 `each:` 下合法。
fn lint_scope_of(
    d: Scoped<'_>,
    at: &str,
    line: Option<usize>,
    params: &BTreeSet<&str>,
    push: &mut impl FnMut(Severity, String, Option<usize>, String),
) {
    let Scoped {
        args,
        when,
        on,
        has_each,
    } = d;
    let mut roots = BTreeSet::new();
    for v in args.values() {
        v.roots(&mut roots);
    }
    if let Some(w) = when {
        roots.extend(w.roots().iter().cloned());
    }
    for e in on.exprs() {
        roots.extend(e.roots().iter().cloned());
    }
    for r in &roots {
        if !ROOT_SCOPES.contains(&r.as_str()) {
            push(
                Severity::Error,
                at.into(),
                line,
                format!(
                    "表达式引用了作用域外的 `{r}`(可用:{})",
                    ROOT_SCOPES.join(", ")
                ),
            );
        }
        if r == "item" && !has_each {
            push(
                Severity::Error,
                at.into(),
                line,
                "用了 `item` 但这一条没有 `each:`".into(),
            );
        }
    }
    // params.X 里的 X 必须被声明过 —— 这条最能救命(改了参数名,用处忘了改)。
    for v in args.values() {
        check_param_refs(v, at, line, params, push);
    }
    if let Some(w) = when {
        check_param_names(w.src(), at, line, params, push);
        check_funcs(w, at, line, push);
    }
    for e in on.exprs() {
        check_funcs(e, at, line, push);
    }
}

fn check_scope(
    e: &CelExpr,
    at: &str,
    line: Option<usize>,
    params: &BTreeSet<&str>,
    has_each: bool,
    push: &mut impl FnMut(Severity, String, Option<usize>, String),
) {
    for r in e.roots() {
        if !ROOT_SCOPES.contains(&r.as_str()) {
            push(
                Severity::Error,
                at.into(),
                line,
                format!("表达式引用了作用域外的 `{r}`"),
            );
        }
        if r == "item" && !has_each {
            push(
                Severity::Error,
                at.into(),
                line,
                "用了 `item` 但这一条没有 `each:`".into(),
            );
        }
    }
    check_param_names(e.src(), at, line, params, push);
    check_funcs(e, at, line, push);
}

fn check_param_refs(
    v: &Value,
    at: &str,
    line: Option<usize>,
    params: &BTreeSet<&str>,
    push: &mut impl FnMut(Severity, String, Option<usize>, String),
) {
    match v {
        Value::Tmpl(t) => {
            for p in t.parts() {
                if let crate::expr::Part::Expr(e) = p {
                    check_param_names(e.src(), at, line, params, push);
                    check_pure_ref(e, at, line, push);
                }
            }
        }
        Value::List(items) => items
            .iter()
            .for_each(|i| check_param_refs(i, at, line, params, push)),
        Value::Map(m) => m
            .values()
            .for_each(|i| check_param_refs(i, at, line, params, push)),
        Value::Lit(_) => {}
    }
}

/// 从表达式源码里抓 `params.<name>`(CEL 只给根变量,字段名要自己扫)。
fn check_param_names(
    src: &str,
    at: &str,
    line: Option<usize>,
    params: &BTreeSet<&str>,
    push: &mut impl FnMut(Severity, String, Option<usize>, String),
) {
    for name in field_refs(src, "params.") {
        if !params.contains(name.as_str()) {
            let hint = closest_param(&name, params)
                .map(|s| format!(",是不是 `{s}`?"))
                .unwrap_or_default();
            push(
                Severity::Error,
                at.into(),
                line,
                format!("引用了未声明的参数 `params.{name}`{hint}"),
            );
        }
    }
}

fn collect_fact_refs(args: &Args, out: &mut BTreeSet<String>) {
    for v in args.values() {
        collect_fact_refs_value(v, out);
    }
}

fn collect_fact_refs_value(v: &Value, out: &mut BTreeSet<String>) {
    match v {
        Value::Tmpl(t) => {
            for p in t.parts() {
                if let crate::expr::Part::Expr(e) = p {
                    out.extend(field_refs(e.src(), "facts."));
                }
            }
        }
        Value::List(items) => items.iter().for_each(|i| collect_fact_refs_value(i, out)),
        Value::Map(m) => m.values().for_each(|i| collect_fact_refs_value(i, out)),
        Value::Lit(_) => {}
    }
}

fn collect_fact_names_from_expr(e: &CelExpr, out: &mut BTreeSet<String>) {
    out.extend(field_refs(e.src(), "facts."));
}

/// 扫源码里 `<prefix><ident>` 的 ident 部分。
fn field_refs(src: &str, prefix: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = src;
    while let Some(i) = rest.find(prefix) {
        let after = &rest[i + prefix.len()..];
        let name: String = after
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        if !name.is_empty() {
            out.push(name);
        }
        rest = &rest[i + prefix.len()..];
    }
    out
}

fn closest_param<'a>(name: &str, pool: &BTreeSet<&'a str>) -> Option<&'a str> {
    pool.iter()
        .map(|c| (*c, lev(name, c)))
        .filter(|&(_, d)| d <= 2)
        .min_by_key(|&(_, d)| d)
        .map(|(c, _)| c)
}

fn lev(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0usize; b.len() + 1];
    for i in 1..=a.len() {
        cur[0] = i;
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            cur[j] = (prev[j] + 1).min(cur[j - 1] + 1).min(prev[j - 1] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

/// 便捷:只要 error 就返回 Err。
pub fn errors(diags: &[Diagnostic]) -> Vec<&Diagnostic> {
    diags.iter().filter(|d| d.is_error()).collect()
}
