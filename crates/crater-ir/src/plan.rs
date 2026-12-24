//! plan / converge / destroy —— **不是三个功能,是五动词契约的三个推论**。
//!
//! - `plan`    = ∀resource: observe + diff,**一次写入都不发生**;
//! - `converge`= plan 之后对非 noop 项调 apply;
//! - `destroy` = 逆序调用每个资源的 destroy(所以 IR 里没有 `teardown:`)。
//!
//! 旧模型里这三件事各写一遍(actions / teardown / plan 探针分头维护,还会不同步);
//! 这里它们共用同一个 observe,不可能不一致。

use anyhow::Result;

pub use crate::eval::Scope;
use crate::eval::{ResolvedArgs, Yaml};
use crate::ir::{Blueprint, ResourceDecl};
use crate::verbs::{Change, Ctx, DiffInput, FieldDiff, Observed, Outcome, ResourceType};

/// plan 里的一行。
#[derive(Debug, Clone)]
pub struct PlanItem {
    /// 资源 id;`each` 展开后带下标(`file[1]`)。
    pub id: String,
    pub ty: String,
    pub args: ResolvedArgs,
    pub observed: Observed,
    pub change: Change,
    /// 显式声明的依赖 id(空 = 沿用传统顺序传播)。
    pub deps: Vec<String>,
    /// 资源标签。
    pub tags: Vec<String>,
    /// apply 失败重试次数。
    pub retries: u32,
    /// 重试间隔秒数。
    pub retry_delay: u64,
    /// 为 true 时脱敏标签、差异字段与错误输出。
    pub no_log: bool,
}

impl PlanItem {
    /// 人类一眼能认出的标识:类型 + 它作用的**那个东西**。
    ///
    /// 自动 id(`file` / `file1` / `file2`)对机器够用,对人没用 ——
    /// 一屏 `+ file1` 看不出改的是哪个文件。这里挑该类型的"主键"参数补上;
    /// 声明 `no_log: true` 时不回显具体参数值。
    pub fn label(&self) -> String {
        if self.no_log {
            return format!("{} {} (no_log)", self.ty, self.id);
        }
        const KEYS: &[&str] = &["path", "dest", "name", "to", "url", "run", "cmd", "script"];
        match KEYS
            .iter()
            .find_map(|k| self.args.get(*k).and_then(|v| v.as_str()))
        {
            Some(v) => format!("{} {}", self.ty, elide(v)),
            None => self.id.clone(),
        }
    }
}

fn redact_change(change: Change) -> Change {
    match change {
        Change::Create(_) => Change::Create(vec![FieldDiff::set("no_log", "输出已脱敏")]),
        Change::Update(_) => Change::Update(vec![FieldDiff::set("no_log", "输出已脱敏")]),
        Change::Unknown(_) => Change::Unknown("输出已按 no_log 脱敏".into()),
        other => other,
    }
}

/// 长值居中省略:保留头尾(路径的辨识度在两端)。
fn elide(s: &str) -> String {
    const MAX: usize = 46;
    let n = s.chars().count();
    if n <= MAX {
        return s.to_string();
    }
    let head: String = s.chars().take(MAX / 2 - 1).collect();
    let tail: String = s.chars().skip(n - MAX / 2).collect();
    format!("{head}…{tail}")
}

#[derive(Debug, Clone, Default)]
pub struct Plan {
    pub items: Vec<PlanItem>,
}

impl Plan {
    pub fn changing(&self) -> impl Iterator<Item = &PlanItem> {
        self.items.iter().filter(|i| !i.change.is_noop())
    }
    pub fn has_changes(&self) -> bool {
        self.changing().next().is_some()
    }
    /// (create, update, destroy, ok, unknown)
    pub fn tally(&self) -> (usize, usize, usize, usize, usize) {
        let mut t = (0, 0, 0, 0, 0);
        for i in &self.items {
            match i.change {
                Change::Create(_) => t.0 += 1,
                Change::Update(_) => t.1 += 1,
                Change::Destroy => t.2 += 1,
                Change::Ok => t.3 += 1,
                Change::Unknown(_) => t.4 += 1,
            }
        }
        t
    }
    /// "模型化欠债":plan 说不清的项数。可见,但不阻断(ir-draft §4-4)。
    pub fn debt(&self) -> usize {
        self.tally().4
    }
    pub fn summary(&self) -> String {
        let (c, u, d, ok, unk) = self.tally();
        let mut s = format!("+{c} ~{u} -{d} ✓{ok}");
        if unk > 0 {
            s.push_str(&format!(" ?{unk}"));
        }
        s
    }
}

/// 一次执行的结果。
#[derive(Debug, Clone, Default)]
pub struct RunReport {
    pub steps: Vec<(String, Outcome)>,
    /// 自定义类型(L2)要跳的舞。**收敛不了它们** —— procedure 是机群级的,
    /// 不能在"逐台"循环里跑 N 遍。调用方收齐去重后在机群层跑一次。
    pub procedures_needed: std::collections::BTreeSet<String>,
}

impl RunReport {
    pub fn changed(&self) -> usize {
        self.steps
            .iter()
            .filter(|(_, o)| *o == Outcome::Changed)
            .count()
    }
    pub fn ok(&self) -> usize {
        self.steps.iter().filter(|(_, o)| *o == Outcome::Ok).count()
    }
    pub fn summary(&self) -> String {
        format!("changed={} ok={}", self.changed(), self.ok())
    }
}

/// 展开后的一条待办(资源 × each 项),`when` 已判定为真。
struct Unit {
    id: String,
    base_id: String,
    ty: String,
    args: ResolvedArgs,
    deps: Vec<String>,
    tags: Vec<String>,
    retries: u32,
    retry_delay: u64,
    no_log: bool,
}

fn tag_selected(tags: &[String], include: &[String], exclude: &[String]) -> bool {
    if !include.is_empty() && !tags.iter().any(|t| include.iter().any(|inc| inc == t)) {
        return false;
    }
    if !exclude.is_empty() && tags.iter().any(|t| exclude.iter().any(|exc| exc == t)) {
        return false;
    }
    true
}

/// 保持声明顺序为默认次序的拓扑排序:仅当存在显式 `deps` 时重排。
fn topo_sort_units(units: Vec<Unit>) -> Vec<Unit> {
    if !units.iter().any(|u| !u.deps.is_empty()) {
        return units;
    }
    let n = units.len();
    let mut id_indices: std::collections::BTreeMap<&str, Vec<usize>> =
        std::collections::BTreeMap::new();
    for (i, u) in units.iter().enumerate() {
        id_indices.entry(u.id.as_str()).or_default().push(i);
        if u.base_id != u.id {
            id_indices.entry(u.base_id.as_str()).or_default().push(i);
        }
    }
    let mut indeg = vec![0usize; n];
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (i, u) in units.iter().enumerate() {
        let mut seen = std::collections::BTreeSet::new();
        for dep in &u.deps {
            if let Some(parents) = id_indices.get(dep.as_str()) {
                for &p in parents {
                    if p != i && seen.insert(p) {
                        adj[p].push(i);
                        indeg[i] += 1;
                    }
                }
            }
        }
    }
    // 最小堆按原始声明下标出队,保证无依赖关系时严格维持声明顺序。
    let mut ready: std::collections::BinaryHeap<std::cmp::Reverse<usize>> =
        std::collections::BinaryHeap::new();
    for (i, &deg) in indeg.iter().enumerate() {
        if deg == 0 {
            ready.push(std::cmp::Reverse(i));
        }
    }
    let mut order = Vec::with_capacity(n);
    while let Some(std::cmp::Reverse(u)) = ready.pop() {
        order.push(u);
        for &v in &adj[u] {
            indeg[v] -= 1;
            if indeg[v] == 0 {
                ready.push(std::cmp::Reverse(v));
            }
        }
    }
    if order.len() < n {
        // 环已由 lint 拦截;运行时兜底保留剩余项避免静默丢步。
        for i in 0..n {
            if !order.contains(&i) {
                order.push(i);
            }
        }
    }
    let mut slots: Vec<Option<Unit>> = units.into_iter().map(Some).collect();
    order.into_iter().filter_map(|i| slots[i].take()).collect()
}

/// 展开 `on` / `when` / `each` / `tags`,并按 `deps:` 拓扑排序。
fn expand(bp: &Blueprint, scope: &Scope) -> Result<Vec<Unit>> {
    let fleet = scope.fleet.clone().unwrap_or_default();
    let host = scope.host.clone().unwrap_or_default();
    let mut out = Vec::new();
    for r in &bp.resources {
        if !tag_selected(&r.tags, &scope.include_tags, &scope.exclude_tags) {
            continue;
        }
        // `on:` 先判:不选中这台就连 plan 都不该出现它。
        if !fleet
            .matches(&r.on, &host, scope)
            .map_err(|e| anyhow::anyhow!("{} 的 `on: {}`:{e}", r.id, r.on))?
        {
            continue;
        }
        if let Some(w) = &r.when {
            if !scope
                .eval_bool(w)
                .map_err(|e| anyhow::anyhow!("{}:{e}", r.id))?
            {
                continue; // 条件不成立 —— 连 plan 都不该出现它
            }
        }
        match &r.each {
            None => out.push(unit(r, scope, &r.id)?),
            Some(each) => {
                let items = scope
                    .expand_each(each)
                    .map_err(|e| anyhow::anyhow!("{}:{e}", r.id))?;
                for (i, item) in items.into_iter().enumerate() {
                    let s = scope.with_item(item);
                    out.push(unit(r, &s, &format!("{}[{i}]", r.id))?);
                }
            }
        }
    }
    Ok(topo_sort_units(out))
}

fn unit(r: &ResourceDecl, scope: &Scope, id: &str) -> Result<Unit> {
    Ok(Unit {
        id: id.to_string(),
        base_id: r.id.clone(),
        ty: r.ty.clone(),
        args: scope.resolve_args(&r.args).map_err(|e| {
            if r.no_log {
                anyhow::anyhow!("{id}:参数求值失败(输出已按 no_log 脱敏)")
            } else {
                anyhow::anyhow!("{id}:{e}")
            }
        })?,
        deps: r.deps.clone(),
        tags: r.tags.clone(),
        retries: r.retries,
        retry_delay: r.retry_delay,
        no_log: r.no_log,
    })
}

/// 求计划的**语境** —— 同一份 observe,两种读法。
///
/// 这个区分是真机跑出来的:一处 unit 被手改,verify 却把后面 6 个物料型资源
/// 全染成漂移,归因被淹没。原因是 `upstream_changed` 这条保守规则 ——
/// 它服务于"宁可多重启一次,不要漏重启",那是**收敛**的取舍;
/// 而审计要回答的是"**哪里**漂了",传播只会制造假阳性。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Intent {
    /// 为了收敛:上游变更向下传播,该重启的一定重启。
    #[default]
    Converge,
    /// 为了审计(verify / drift):只报**自己**确实不符的项,不做因果传播。
    Audit,
}

/// **零写入**地问出"会发生什么"(收敛语境)。
pub fn plan(bp: &Blueprint, scope: &Scope, ctx: &dyn Ctx) -> Result<Plan> {
    plan_with(bp, scope, ctx, Intent::Converge)
}

/// 同上,但可指定语境。
pub fn plan_with(bp: &Blueprint, scope: &Scope, ctx: &dyn Ctx, intent: Intent) -> Result<Plan> {
    let units = expand(bp, scope)?;
    let mut items = Vec::new();
    // 显式声明 `deps:` 时按精确依赖集合传播 `upstream_changed`;
    // 未声明 `deps:` 时沿用原有保守传播规则(前序任一变更向下传播),保持 100% 向后兼容。
    let mut any_changed = false;
    let mut changed_ids: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();

    for u in units {
        let item_upstream = if u.deps.is_empty() {
            any_changed
        } else {
            u.deps.iter().any(|d| changed_ids.contains(d))
        };
        // L2:blueprint 自定义类型 —— 现实靠作者的探针读,动作是一支舞。
        if let Some(def) = bp.custom_type(&u.ty) {
            let (observed, change) = plan_custom(def, ctx, scope, &u.args).map_err(|e| {
                if u.no_log {
                    anyhow::anyhow!("{}:观察失败(输出已按 no_log 脱敏)", u.id)
                } else {
                    e
                }
            })?;
            if intent == Intent::Converge && !change.is_noop() {
                any_changed = true;
                changed_ids.insert(u.id.clone());
                changed_ids.insert(u.base_id.clone());
            }
            let change = if u.no_log {
                redact_change(change)
            } else {
                change
            };
            items.push(PlanItem {
                id: u.id,
                ty: u.ty,
                args: u.args,
                observed,
                change,
                deps: u.deps,
                tags: u.tags,
                retries: u.retries,
                retry_delay: u.retry_delay,
                no_log: u.no_log,
            });
            continue;
        }
        let Some(rt) = resolve_type(bp, &u.ty) else {
            items.push(PlanItem {
                id: u.id,
                ty: u.ty.clone(),
                args: u.args,
                observed: Observed::default(),
                change: Change::Unknown(format!("类型 `{}` 尚无五动词实现", u.ty)),
                deps: u.deps,
                tags: u.tags,
                retries: u.retries,
                retry_delay: u.retry_delay,
                no_log: u.no_log,
            });
            continue;
        };
        let observed = rt.observe(ctx, &u.args).map_err(|e| {
            if u.no_log {
                anyhow::anyhow!("{}:观察失败(输出已按 no_log 脱敏)", u.id)
            } else {
                e
            }
        })?;
        let change = rt.diff(&DiffInput {
            args: &u.args,
            observed: &observed,
            upstream_changed: item_upstream,
        });
        // 审计语境下不传播:一处漂移不该把后面所有资源染红。
        if intent == Intent::Converge && !change.is_noop() && !matches!(change, Change::Unknown(_))
        {
            any_changed = true;
            changed_ids.insert(u.id.clone());
            changed_ids.insert(u.base_id.clone());
        }
        let change = if u.no_log {
            redact_change(change)
        } else {
            change
        };
        items.push(PlanItem {
            id: u.id,
            ty: u.ty,
            args: u.args,
            observed,
            change,
            deps: u.deps,
            tags: u.tags,
            retries: u.retries,
            retry_delay: u.retry_delay,
            no_log: u.no_log,
        });
    }
    Ok(Plan { items })
}

/// plan → 对非 noop 项 apply。幂等契约保证:立即重跑得到全 `ok`。
fn push_step(r: &mut RunReport, obs: &dyn Fn(&str, Outcome), id: &str, oc: Outcome) {
    obs(id, oc);
    r.steps.push((id.to_string(), oc));
}

pub fn converge(bp: &Blueprint, scope: &Scope, ctx: &dyn Ctx) -> Result<RunReport> {
    converge_with(bp, scope, ctx, &|_, _| {})
}

/// 每定案一步就回调一次的 `converge` —— 执行呈现(UI 矩阵)的供血口。
/// 回调拿到的是**已执行**的结果,不是预测;顺序即执行顺序。
pub fn converge_with(
    bp: &Blueprint,
    scope: &Scope,
    ctx: &dyn Ctx,
    on_step: &dyn Fn(&str, Outcome),
) -> Result<RunReport> {
    let p = plan(bp, scope, ctx)?;
    let mut report = RunReport::default();

    // 上游是否**真的**动过 —— 按执行结果算,不是按计划猜。
    //
    // plan 期也算过一次传导,但它只能基于预测,而预测可能是 `Unknown`
    // (典型:配置文件由同一轮里更早的 package 装出来,预测时还不存在)。
    // Unknown 不参与 plan 期传导,于是"配置改了却没重启服务"这种最经典的
    // 故障会静默发生:redis.conf 已是 bind 0.0.0.0,而进程仍监听 127.0.0.1。
    //
    // 这里按**实际结果**补一次传导:上游真动过、而某项在计划里是 Ok 的,
    // 就重新观察一次再判 —— 现实可能已经不是计划时那个样子了。
    let mut any_changed = false;
    let mut changed_ids: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();

    for item in &p.items {
        let item_upstream = if item.deps.is_empty() {
            any_changed
        } else {
            item.deps.iter().any(|d| changed_ids.contains(d))
        };
        let (outcome, changed) = converge_item(bp, ctx, item, item_upstream)?;
        if changed {
            any_changed = true;
            changed_ids.insert(item.id.clone());
            if let Some((base, _)) = item.id.split_once('[') {
                changed_ids.insert(base.to_string());
            }
        }
        if let Some(def) = bp.custom_type(&item.ty) {
            if !matches!(item.change, Change::Ok) {
                report.procedures_needed.insert(def.apply.clone());
            }
        }
        push_step(&mut report, on_step, &item.id, outcome);
    }
    Ok(report)
}

/// 收敛**单个**资源项。返回 (结果, 这一项是否真的动过)。
///
/// 从 `converge_with` 的循环体里抽出来,是为了让调用方能按**别的顺序**驱动
/// 收敛 —— 比如 task-major:一个资源在全机群跑完,再下一个。逐项的语义
/// (Unknown 要重新观察、上游动过要复查预测)必须只有一份实现,否则两种
/// 顺序会在最微妙的地方分家。
///
/// `upstream_changed`:同一台机器上、这一项之前有没有东西真的改过。
pub fn converge_item(
    bp: &Blueprint,
    ctx: &dyn Ctx,
    item: &PlanItem,
    upstream_changed: bool,
) -> Result<(Outcome, bool)> {
    // 上游真动过之后,**这一项的预测就可能过时** —— 不限于"计划说 Ok"。
    //
    // 反例正是 redis:plan 时包还没装,service 因此被判为 Create;
    // 而包在安装时自己就把服务起起来了,`systemctl start` 对已在跑的服务
    // 是空操作 —— 于是刚被 lineinfile 改过的 bind 配置永远不生效,
    // 进程一直监听 127.0.0.1,而 crater 报的是成功。
    //
    // 代价是首次变更之后的每一项多一次探针。这个代价换的是"配置改了服务
    // 一定重启" —— 那是本工具最基本的承诺之一。
    let planned;
    let map_err = |e: anyhow::Error| {
        if item.no_log {
            anyhow::anyhow!("{}: 执行失败(输出已按 no_log 脱敏)", item.id)
        } else {
            anyhow::anyhow!("{}: {e}", item.id)
        }
    };
    let change = if upstream_changed && bp.custom_type(&item.ty).is_none() {
        let rt = resolve_type(bp, &item.ty)
            .ok_or_else(|| anyhow::anyhow!("类型 `{}` 无实现", item.ty))?;
        let fresh = rt.observe(ctx, &item.args).map_err(&map_err)?;
        planned = rt.diff(&DiffInput {
            args: &item.args,
            observed: &fresh,
            upstream_changed: true,
        });
        &planned
    } else {
        &item.change
    };
    match change {
        Change::Ok => Ok((Outcome::Ok, false)),

        Change::Unknown(_) if bp.custom_type(&item.ty).is_none() => {
            let rt = resolve_type(bp, &item.ty)
                .ok_or_else(|| anyhow::anyhow!("类型 `{}` 无实现", item.ty))?;
            let fresh = rt.observe(ctx, &item.args).map_err(&map_err)?;
            let again = rt.diff(&DiffInput {
                args: &item.args,
                observed: &fresh,
                upstream_changed: false,
            });
            match again {
                Change::Ok => Ok((Outcome::Ok, true)),
                Change::Unknown(_) => {
                    let blind = !fresh.present && fresh.fields.is_empty();
                    if !blind {
                        return Ok((Outcome::Warn, false));
                    }
                    rt.apply(ctx, &item.args, &again).map_err(&map_err)?;
                    Ok((Outcome::Warn, true))
                }
                determinate => {
                    let outcome = rt.apply(ctx, &item.args, &determinate).map_err(&map_err)?;
                    Ok((outcome, true))
                }
            }
        }
        Change::Unknown(_) => Ok((Outcome::Warn, false)),
        // 自定义类型的弥合是机群级的舞 —— 记下来交给调用方,不在这里跑。
        _ if bp.custom_type(&item.ty).is_some() => Ok((Outcome::Warn, false)),
        change => {
            let rt = resolve_type(bp, &item.ty)
                .ok_or_else(|| anyhow::anyhow!("类型 `{}` 无实现", item.ty))?;
            let mut attempt = 0u32;
            let outcome = loop {
                match rt.apply(ctx, &item.args, change) {
                    Ok(oc) => break oc,
                    Err(_e) if attempt < item.retries => {
                        attempt += 1;
                        if item.retry_delay > 0 {
                            std::thread::sleep(std::time::Duration::from_secs(item.retry_delay));
                        }
                    }
                    Err(e) => return Err(map_err(e)),
                }
            };
            Ok((outcome, outcome == Outcome::Changed))
        }
    }
}

/// 退役:**逆序** destroy。没有 `teardown:` 段可写错、可与安装步骤不同步。
/// **退役计划** —— 零写入地回答"会拆掉什么"。
///
/// 与 `plan` 同源(同一个 observe),但语义反过来:存在的东西将被删除。
/// 破坏性动作必须先能被"看"—— 一个不能预演的 destroy,人只能靠勇气去按。
///
/// 顺序即声明序的**逆序**:后建的先拆(服务先停,配置后删,目录最后)。
pub fn plan_destroy(bp: &Blueprint, scope: &Scope, ctx: &dyn Ctx) -> Result<Plan> {
    plan_destroy_inner(bp, scope, ctx)
}

/// 本次退役需要跳的舞(按声明序去重)。
///
/// **顺序与 apply 相反,这不是对称的美学**:apply 是"资源就位 → 跳舞"
/// (kubeadm 得先有 containerd);destroy 必须"先跳舞退出集群 → 再拆资源",
/// 否则 containerd/kubelet 先被卸掉,etcd 里那个成员就成了永远清不掉的孤儿。
pub fn destroy_dances(bp: &Blueprint, scope: &Scope, ctx: &dyn Ctx) -> Result<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    for u in expand(bp, scope)? {
        let Some(def) = bp.custom_type(&u.ty) else {
            continue;
        };
        let Some(dance) = &def.destroy else { continue };
        if crate::procedure::observe_custom(def, ctx, scope)?.present && !out.contains(dance) {
            out.push(dance.clone());
        }
    }
    Ok(out)
}

fn plan_destroy_inner(bp: &Blueprint, scope: &Scope, ctx: &dyn Ctx) -> Result<Plan> {
    let mut units = expand(bp, scope)?;
    units.reverse();
    let mut items = Vec::new();
    for u in units {
        // L2 自定义类型:现实照样用作者的探针读,但**拆**要靠作者声明的舞。
        // 声明了 `destroy:` 就说得出"靠哪支舞退役";没声明才是真的说不清。
        if let Some(def) = bp.custom_type(&u.ty) {
            let observed = crate::procedure::observe_custom(def, ctx, scope)?;
            let change = match (&observed.present, &def.destroy) {
                (false, _) => Change::Ok,
                (true, Some(_)) => Change::Destroy,
                (true, None) => Change::Unknown(format!(
                    "自定义类型 `{}` 没声明 `destroy:`,引擎不知道怎么拆它",
                    u.ty
                )),
            };
            items.push(PlanItem {
                id: u.id,
                ty: u.ty,
                args: u.args,
                observed,
                change,
                deps: u.deps,
                tags: u.tags,
                retries: u.retries,
                retry_delay: u.retry_delay,
                no_log: u.no_log,
            });
            continue;
        }
        let Some(rt) = resolve_type(bp, &u.ty) else {
            items.push(PlanItem {
                id: u.id,
                ty: u.ty.clone(),
                args: u.args,
                observed: Observed::default(),
                change: Change::Unknown(format!("类型 `{}` 尚无五动词实现", u.ty)),
                deps: u.deps,
                tags: u.tags,
                retries: u.retries,
                retry_delay: u.retry_delay,
                no_log: u.no_log,
            });
            continue;
        };
        let observed = rt.observe(ctx, &u.args)?;
        let change = match rt.retire_note() {
            // 刻意不退役的类型:**照实说保留**。计划承诺删除、apply 时悄悄跳过,
            // 比一开始就说清楚糟得多 —— 那会让人以为机器被清干净了。
            Some(why) if observed.present => Change::Unknown(format!("保留:{why}")),
            Some(_) => Change::Ok,
            // 其余交给类型自己判:`present` 服务的是收敛,退役要问的是
            // "还留着什么痕迹"。见 ResourceType::destroy_change。
            None => rt.destroy_change(&observed),
        };
        items.push(PlanItem {
            id: u.id,
            ty: u.ty,
            args: u.args,
            observed,
            change,
            deps: u.deps,
            tags: u.tags,
            retries: u.retries,
            retry_delay: u.retry_delay,
            no_log: u.no_log,
        });
    }
    Ok(Plan { items })
}

pub fn destroy(bp: &Blueprint, scope: &Scope, ctx: &dyn Ctx) -> Result<RunReport> {
    let mut units = expand(bp, scope)?;
    units.reverse();
    let mut report = RunReport::default();
    for u in units {
        let Some(rt) = resolve_type(bp, &u.ty) else {
            report.steps.push((u.id, Outcome::Warn));
            continue;
        };
        let observed = rt.observe(ctx, &u.args)?;
        let outcome = rt
            .destroy(ctx, &u.args, &observed)
            .map_err(|e| anyhow::anyhow!("{}: {e}", u.id))?;
        report.steps.push((u.id, outcome));
    }
    Ok(report)
}

/// 类型解析:先内建(L1),再已注册外部插件(L3)。
/// L2 的五动词由 `plan_custom` + procedure 执行。
fn resolve_type(bp: &Blueprint, name: &str) -> Option<&'static dyn ResourceType> {
    let _ = bp;
    crate::builtins::get(name).or_else(|| crate::plugin::get_plugin(name))
}

/// 自定义类型(L2)的 observe + diff。
///
/// 引擎不懂 kubeadm(D-017):现实由作者声明的只读探针读出,
/// 弥合差异的**动作**则是一支舞 —— 由机群层执行,不在这里。
fn plan_custom(
    def: &crate::ir::TypeDef,
    ctx: &dyn Ctx,
    scope: &Scope,
    args: &ResolvedArgs,
) -> Result<(Observed, Change)> {
    let observed = crate::procedure::observe_custom(def, ctx, scope)?;
    let change = if observed.present {
        Change::Ok
    } else {
        Change::Create(vec![crate::verbs::FieldDiff::set(
            "via",
            format!("procedure {}", def.apply),
        )])
    };
    let _ = args;
    Ok((observed, change))
}

/// 便捷:把 params 的默认值装进 Scope(真实取值优先级见 ir-draft §4-1)。
pub fn scope_from_defaults(bp: &Blueprint) -> Scope {
    let params = bp
        .params
        .iter()
        .filter_map(|(k, p)| p.default.clone().map(|d| (k.clone(), d)))
        .collect();
    Scope {
        params,
        ..Default::default()
    }
}

/// 便捷:覆盖若干参数(`--set k=v`)。
pub fn with_overrides(mut scope: Scope, overrides: &[(String, Yaml)]) -> Scope {
    for (k, v) in overrides {
        scope.params.insert(k.clone(), v.clone());
    }
    scope
}

#[cfg(test)]
mod no_log_tests {
    use super::*;
    use crate::ctx::FakeCtx;
    use crate::parse::blueprint_from_str;

    #[test]
    fn no_log_redacts_plan_label_diff_and_failure_output() {
        let bp = blueprint_from_str(
            r#"
name: secret-demo
resources:
  - id: run-secret
    no_log: true
    shell:
      cmd: "echo TopSecretToken999 && exit 1"
      check: "test -f /never"
"#,
        )
        .unwrap();
        let ctx = FakeCtx::new().on("test -f /never", 1, "").on(
            "TopSecretToken999",
            1,
            "leaked stdout TopSecretToken999",
        );

        let p = plan(&bp, &scope_from_defaults(&bp), &ctx).unwrap();
        assert_eq!(p.items.len(), 1);
        let item = &p.items[0];
        assert!(item.no_log);
        assert!(
            !item.label().contains("TopSecretToken999"),
            "label 不得泄漏秘密: {}",
            item.label()
        );
        for f in item.change.fields() {
            assert!(
                !f.to_string().contains("TopSecretToken999"),
                "diff 不得泄漏秘密: {f}"
            );
        }

        let err = converge(&bp, &scope_from_defaults(&bp), &ctx)
            .unwrap_err()
            .to_string();
        assert!(
            !err.contains("TopSecretToken999"),
            "报错不得泄漏秘密: {err}"
        );
        assert!(err.contains("no_log"), "{err}");
    }

    #[test]
    fn failing_async_no_log_cmd_aborts_deps_and_redacts_secrets() {
        let bp = blueprint_from_str(
            r#"
name: async-no-log-abort
resources:
  - id: async-step
    no_log: true
    cmd:
      argv: [python3, /opt/secret_job.py, "--token=ARG_SECRET_777"]
      env:
        API_SECRET: "ENV_SECRET_888"
      async: 600
      poll: 5
  - id: after-step
    deps: [async-step]
    copy:
      content: "downstream-executed"
      dest: /tmp/downstream.marker
"#,
        )
        .unwrap();

        let ctx = FakeCtx::new().on("secret_job.py", 2, "STDOUT_SECRET_999\n");

        // 1) plan 阶段不得执行异步 cmd，且标签/差异不得泄漏敏感参数或环境变量。
        let p = plan(&bp, &scope_from_defaults(&bp), &ctx).unwrap();
        assert_eq!(p.items.len(), 2);
        assert!(
            !ctx.calls()
                .iter()
                .any(|c| matches!(c, crate::ctx::Call::RunAsync(_, _, _))),
            "plan 期不得执行 async cmd: {:?}",
            ctx.calls()
        );
        let item0 = &p.items[0];
        assert!(!item0.label().contains("ARG_SECRET_777"));
        assert!(!item0.label().contains("ENV_SECRET_888"));
        assert!(!item0.label().contains("secret_job.py"));

        // 2) converge 阶段 async cmd 返回非 0 退出码：立即中止后续 deps 步骤，且报错不泄漏敏感信息。
        ctx.reset_log();
        let err = converge(&bp, &scope_from_defaults(&bp), &ctx)
            .unwrap_err()
            .to_string();
        assert!(err.contains("async-step"), "{err}");
        assert!(err.contains("no_log"), "{err}");
        for secret in [
            "ARG_SECRET_777",
            "ENV_SECRET_888",
            "STDOUT_SECRET_999",
            "secret_job.py",
        ] {
            assert!(!err.contains(secret), "报错泄漏了 `{secret}`: {err}");
        }
        let calls = ctx.calls();
        let run_idx = calls
            .iter()
            .position(|c| matches!(c, crate::ctx::Call::RunAsync(_, 600, 5)))
            .unwrap_or_else(|| panic!("async-step 必须走 run_async: {calls:?}"));
        assert_eq!(
            ctx.written_file("/tmp/downstream.marker"),
            None,
            "失败后绝不能执行后续 deps 步骤: {calls:?}"
        );
        assert!(
            !calls.iter().any(|c| {
                !matches!(c, crate::ctx::Call::Probe(_))
                    && c.text().contains("/tmp/downstream.marker")
            }),
            "后续 deps 步骤不得发生写/执行操作: {calls:?}"
        );
        assert_eq!(
            calls.len(),
            run_idx + 1,
            "async-step 失败后必须立即中止，不得继续执行任何后续操作: {calls:?}"
        );
    }

    #[test]
    fn explicit_deps_isolate_upstream_changed_and_reorder_topologically() {
        let bp = blueprint_from_str(
            r#"
name: deps-demo
resources:
  - id: unrelated
    copy: { content: "hi\n", dest: /tmp/unrelated.txt }
  - id: svc
    deps: [cfg]
    service: { name: nginx, state: started }
  - id: cfg
    copy: { content: "same\n", dest: /etc/nginx/nginx.conf }
"#,
        )
        .unwrap();
        assert!(crate::lint::errors(&crate::lint::lint(&bp)).is_empty());

        let cfg_sha = crate::builtins::copy::sha256_hex("same\n");
        let ctx = FakeCtx::new()
            .on(
                "test -f '/etc/nginx/nginx.conf'",
                0,
                &format!("{cfg_sha}\n644\nroot\nroot\n"),
            )
            .on(
                "systemctl is-active 'nginx'",
                0,
                "active\u{1}enabled\u{1}nginx.service enabled",
            );

        let p = plan(&bp, &scope_from_defaults(&bp), &ctx).unwrap();
        // `cfg` must be ordered before `svc` because `svc` declares `deps: [cfg]`.
        let cfg_pos = p.items.iter().position(|i| i.id == "cfg").unwrap();
        let svc_pos = p.items.iter().position(|i| i.id == "svc").unwrap();
        assert!(
            cfg_pos < svc_pos,
            "expected cfg before svc: {:?}",
            p.items.iter().map(|i| &i.id).collect::<Vec<_>>()
        );
        // `unrelated` changes, `cfg` is Ok -> `svc` depends ONLY on `cfg`, so `svc` MUST stay Ok!
        assert_eq!(p.items[svc_pos].change, Change::Ok);
    }

    #[test]
    fn lint_catches_unknown_and_cyclic_deps() {
        let bad_ref = blueprint_from_str(
            "name: bad\nresources:\n  - id: a\n    deps: [ghost]\n    file: { path: /tmp/a, state: directory }\n",
        )
        .unwrap();
        let bad_diags = crate::lint::lint(&bad_ref);
        let errs = crate::lint::errors(&bad_diags);
        assert!(errs.iter().any(|d| d.msg.contains("ghost")), "{errs:?}");

        let cycle = blueprint_from_str(
            "name: cyc\nresources:\n  - id: a\n    deps: [b]\n    file: { path: /tmp/a, state: directory }\n  - id: b\n    deps: [a]\n    file: { path: /tmp/b, state: directory }\n",
        )
        .unwrap();
        let cyc_diags = crate::lint::lint(&cycle);
        let cyc_errs = crate::lint::errors(&cyc_diags);
        assert!(
            cyc_errs.iter().any(|d| d.msg.contains("循环依赖")),
            "{cyc_errs:?}"
        );
    }

    #[test]
    fn scope_tags_filter_resources_and_validate_guards_write() {
        let bp = blueprint_from_str(
            r#"
name: tags-val
resources:
  - id: r1
    tags: [ntp]
    copy: { content: "bad", dest: /etc/ssh/sshd_config, validate: "sshd -t -f %s", backup: true }
  - id: r2
    tags: [grub]
    file: { path: /tmp/g, state: directory }
"#,
        )
        .unwrap();
        let mut scope = scope_from_defaults(&bp);
        scope.include_tags = vec!["ntp".into()];
        let ctx = FakeCtx::new().on("sshd -t -f", 1, "syntax error");
        let p = plan(&bp, &scope, &ctx).unwrap();
        assert_eq!(p.items.len(), 1);
        assert_eq!(p.items[0].id, "r1");

        let err = converge(&bp, &scope, &ctx).unwrap_err().to_string();
        assert!(err.contains("validate 校验失败"), "{err}");
        assert!(
            ctx.written_file("/etc/ssh/sshd_config").is_none(),
            "failed validate must never overwrite destination"
        );
    }

    #[test]
    fn template_src_and_content_render_and_detect_drift() {
        let bp = blueprint_from_str(
            r#"
name: tpl-src
resources:
  - id: t1
    template: { src: conf.j2, dest: /etc/app.conf }
"#,
        )
        .unwrap();
        let ctx = FakeCtx::new().with_template("conf.j2", "listen=8080\n");
        let report = converge(&bp, &scope_from_defaults(&bp), &ctx).unwrap();
        assert_eq!(report.changed(), 1);
        assert_eq!(
            ctx.written_file("/etc/app.conf").as_deref(),
            Some("listen=8080\n")
        );
    }

    #[test]
    fn shell_with_rollback_cmd_routes_through_commit_confirmed() {
        let bp = blueprint_from_str(
            r#"
name: cc-demo
resources:
  - id: net
    shell:
      cmd: "netplan apply"
      check: "false"
      rollback_cmd: "netplan apply --rollback"
      confirm_timeout: 45
"#,
        )
        .unwrap();
        let ctx = FakeCtx::new().on("commit_confirmed", 0, "");
        converge(&bp, &scope_from_defaults(&bp), &ctx).unwrap();
        assert!(ctx
            .calls()
            .iter()
            .any(|c| c.text().contains("commit_confirmed confirm=45")));
    }
}
