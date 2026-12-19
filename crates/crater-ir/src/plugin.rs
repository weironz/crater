//! L3 external resource-type plugin protocol (pure JSON/NDJSON contract).
//!
//! Keeps `crater-ir` free of `tokio`, networking, and subprocess spawning while
//! letting hosts (`crater-cli`, ZeroRack, WASM runtimes) plug in external
//! implementations of the five-verb [`ResourceType`] contract.

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::eval::ResolvedArgs;
use crate::verbs::{Change, Ctx, DiffInput, FieldDiff, Observed, Outcome, ResourceType};

/// Protocol version spoken by Crater L3 plugins.
pub const PLUGIN_PROTOCOL_VERSION: u32 = 1;

/// Request envelope sent as a single JSON line to a plugin's stdin.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum PluginRequest {
    Describe,
    Observe {
        args: serde_json::Map<String, serde_json::Value>,
    },
    Diff {
        args: serde_json::Map<String, serde_json::Value>,
        observed: PluginObserved,
        upstream_changed: bool,
    },
    Apply {
        args: serde_json::Map<String, serde_json::Value>,
        change: PluginChange,
    },
    Destroy {
        args: serde_json::Map<String, serde_json::Value>,
        observed: PluginObserved,
    },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PluginObserved {
    pub present: bool,
    #[serde(default)]
    pub fields: std::collections::BTreeMap<String, String>,
}

impl From<&Observed> for PluginObserved {
    fn from(o: &Observed) -> Self {
        Self {
            present: o.present,
            fields: o.fields.clone(),
        }
    }
}

impl From<PluginObserved> for Observed {
    fn from(p: PluginObserved) -> Self {
        Self {
            present: p.present,
            fields: p.fields,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PluginChange {
    Ok,
    Create { fields: Vec<PluginFieldDiff> },
    Update { fields: Vec<PluginFieldDiff> },
    Destroy,
    Unknown { reason: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PluginFieldDiff {
    pub field: String,
    pub from: Option<String>,
    pub to: Option<String>,
}

impl From<&Change> for PluginChange {
    fn from(c: &Change) -> Self {
        match c {
            Change::Ok => Self::Ok,
            Change::Create(f) => Self::Create {
                fields: f
                    .iter()
                    .map(|d| PluginFieldDiff {
                        field: d.field.clone(),
                        from: d.from.clone(),
                        to: d.to.clone(),
                    })
                    .collect(),
            },
            Change::Update(f) => Self::Update {
                fields: f
                    .iter()
                    .map(|d| PluginFieldDiff {
                        field: d.field.clone(),
                        from: d.from.clone(),
                        to: d.to.clone(),
                    })
                    .collect(),
            },
            Change::Destroy => Self::Destroy,
            Change::Unknown(r) => Self::Unknown { reason: r.clone() },
        }
    }
}

impl From<PluginChange> for Change {
    fn from(p: PluginChange) -> Self {
        match p {
            PluginChange::Ok => Self::Ok,
            PluginChange::Create { fields } => Self::Create(
                fields
                    .into_iter()
                    .map(|d| FieldDiff {
                        field: d.field,
                        from: d.from,
                        to: d.to,
                    })
                    .collect(),
            ),
            PluginChange::Update { fields } => Self::Update(
                fields
                    .into_iter()
                    .map(|d| FieldDiff {
                        field: d.field,
                        from: d.from,
                        to: d.to,
                    })
                    .collect(),
            ),
            PluginChange::Destroy => Self::Destroy,
            PluginChange::Unknown { reason } => Self::Unknown(reason),
        }
    }
}

/// Response envelope returned as a single JSON line from a plugin's stdout.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PluginResponse {
    Described {
        protocol: u32,
        name: String,
        doc: String,
    },
    Observed {
        observed: PluginObserved,
    },
    Diffed {
        change: PluginChange,
    },
    Applied {
        outcome: String,
    },
    Error {
        message: String,
    },
}

/// Synchronous transport adapter (stdio subprocess, WASM host, in-memory test double).
pub trait PluginTransport: Send + Sync {
    fn call(&self, req: &PluginRequest) -> Result<PluginResponse>;
}

/// Adapts any [`PluginTransport`] into a native [`ResourceType`].
pub struct ExternalResourceType {
    name: &'static str,
    transport: Box<dyn PluginTransport>,
}

impl ExternalResourceType {
    pub fn new(name: impl Into<String>, transport: Box<dyn PluginTransport>) -> Self {
        let leaked: &'static str = Box::leak(name.into().into_boxed_str());
        Self {
            name: leaked,
            transport,
        }
    }
}

/// Process-wide registry of discovered L3 external resource plugins.
fn plugin_registry(
) -> &'static std::sync::RwLock<std::collections::BTreeMap<String, &'static dyn ResourceType>> {
    static REGISTRY: std::sync::OnceLock<
        std::sync::RwLock<std::collections::BTreeMap<String, &'static dyn ResourceType>>,
    > = std::sync::OnceLock::new();
    REGISTRY.get_or_init(|| std::sync::RwLock::new(std::collections::BTreeMap::new()))
}

/// Register an external L3 resource plugin so `plan` / `converge` / `procedure`
/// can resolve it by type name after L1 builtins.
pub fn register_plugin(name: impl Into<String>, transport: Box<dyn PluginTransport>) {
    let name_str = name.into();
    let boxed = Box::new(ExternalResourceType::new(name_str.clone(), transport));
    let leaked: &'static dyn ResourceType = Box::leak(boxed);
    if let Ok(mut guard) = plugin_registry().write() {
        guard.insert(name_str, leaked);
    }
}

/// Look up a registered L3 external plugin by resource type name.
pub fn get_plugin(name: &str) -> Option<&'static dyn ResourceType> {
    plugin_registry().read().ok()?.get(name).copied()
}

/// List all currently registered L3 external plugin type names.
pub fn list_plugins() -> Vec<String> {
    plugin_registry()
        .read()
        .map(|g| g.keys().cloned().collect())
        .unwrap_or_default()
}

fn args_to_json(args: &ResolvedArgs) -> serde_json::Map<String, serde_json::Value> {
    let mut map = serde_json::Map::new();
    for (k, v) in args {
        if let Ok(jv) = serde_json::to_value(v) {
            map.insert(k.clone(), jv);
        }
    }
    map
}

impl ResourceType for ExternalResourceType {
    fn name(&self) -> &'static str {
        self.name
    }

    fn observe(&self, _ctx: &dyn Ctx, args: &ResolvedArgs) -> Result<Observed> {
        let resp = self.transport.call(&PluginRequest::Observe {
            args: args_to_json(args),
        })?;
        match resp {
            PluginResponse::Observed { observed } => Ok(observed.into()),
            PluginResponse::Error { message } => {
                anyhow::bail!("plugin `{}` observe error: {message}", self.name)
            }
            other => anyhow::bail!(
                "plugin `{}` unexpected observe response: {other:?}",
                self.name
            ),
        }
    }

    fn diff(&self, input: &DiffInput) -> Change {
        let req = PluginRequest::Diff {
            args: args_to_json(input.args),
            observed: PluginObserved::from(input.observed),
            upstream_changed: input.upstream_changed,
        };
        match self.transport.call(&req) {
            Ok(PluginResponse::Diffed { change }) => change.into(),
            Ok(PluginResponse::Error { message }) => Change::Unknown(message),
            Ok(other) => Change::Unknown(format!("unexpected plugin diff response: {other:?}")),
            Err(e) => Change::Unknown(format!("plugin diff failed: {e}")),
        }
    }

    fn apply(&self, _ctx: &dyn Ctx, args: &ResolvedArgs, change: &Change) -> Result<Outcome> {
        let resp = self.transport.call(&PluginRequest::Apply {
            args: args_to_json(args),
            change: PluginChange::from(change),
        })?;
        match resp {
            PluginResponse::Applied { outcome } => match outcome.as_str() {
                "ok" => Ok(Outcome::Ok),
                "changed" => Ok(Outcome::Changed),
                other => anyhow::bail!("plugin `{}` invalid outcome `{other}`", self.name),
            },
            PluginResponse::Error { message } => {
                anyhow::bail!("plugin `{}` apply error: {message}", self.name)
            }
            other => anyhow::bail!(
                "plugin `{}` unexpected apply response: {other:?}",
                self.name
            ),
        }
    }

    fn destroy(&self, _ctx: &dyn Ctx, args: &ResolvedArgs, obs: &Observed) -> Result<Outcome> {
        let resp = self.transport.call(&PluginRequest::Destroy {
            args: args_to_json(args),
            observed: PluginObserved::from(obs),
        })?;
        match resp {
            PluginResponse::Applied { outcome } => match outcome.as_str() {
                "ok" => Ok(Outcome::Ok),
                "changed" => Ok(Outcome::Changed),
                other => anyhow::bail!("plugin `{}` invalid destroy outcome `{other}`", self.name),
            },
            PluginResponse::Error { message } => {
                anyhow::bail!("plugin `{}` destroy error: {message}", self.name)
            }
            other => anyhow::bail!(
                "plugin `{}` unexpected destroy response: {other:?}",
                self.name
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ctx::FakeCtx;

    struct EchoPlugin;

    impl PluginTransport for EchoPlugin {
        fn call(&self, req: &PluginRequest) -> Result<PluginResponse> {
            match req {
                PluginRequest::Describe => Ok(PluginResponse::Described {
                    protocol: PLUGIN_PROTOCOL_VERSION,
                    name: "echo_res".into(),
                    doc: "test plugin".into(),
                }),
                PluginRequest::Observe { .. } => Ok(PluginResponse::Observed {
                    observed: PluginObserved {
                        present: false,
                        fields: Default::default(),
                    },
                }),
                PluginRequest::Diff { observed, .. } => Ok(PluginResponse::Diffed {
                    change: if observed.present {
                        PluginChange::Ok
                    } else {
                        PluginChange::Create {
                            fields: vec![PluginFieldDiff {
                                field: "name".into(),
                                from: None,
                                to: Some("demo".into()),
                            }],
                        }
                    },
                }),
                PluginRequest::Apply { .. } | PluginRequest::Destroy { .. } => {
                    Ok(PluginResponse::Applied {
                        outcome: "changed".into(),
                    })
                }
            }
        }
    }

    #[test]
    fn external_resource_type_executes_five_verb_protocol_round_trip() {
        let res = ExternalResourceType::new("echo_res", Box::new(EchoPlugin));
        let ctx = FakeCtx::new();
        let args = ResolvedArgs::new();
        let obs = res.observe(&ctx, &args).unwrap();
        assert!(!obs.present);
        let diff = res.diff(&DiffInput {
            args: &args,
            observed: &obs,
            upstream_changed: false,
        });
        assert!(matches!(diff, Change::Create(_)));
        assert_eq!(res.apply(&ctx, &args, &diff).unwrap(), Outcome::Changed);
        assert_eq!(res.destroy(&ctx, &args, &obs).unwrap(), Outcome::Changed);
    }
}
