//! `config.*` Rpc methods over any `ConfigStore`.

use async_trait::async_trait;
use orbit_core::{ConfigEdit, ConfigStore, EditOp, OrbitError, RpcCtx, RpcHandler};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;

pub struct ConfigRpc {
    store: Arc<dyn ConfigStore>,
}

impl ConfigRpc {
    pub fn new(store: Arc<dyn ConfigStore>) -> Self {
        ConfigRpc { store }
    }
}

#[derive(Deserialize)]
struct ResolveParams {
    path: Vec<String>,
    value: Value,
}

#[derive(Deserialize)]
struct HistoryParams {
    #[serde(default = "default_limit")]
    limit: usize,
}

fn default_limit() -> usize {
    50
}

fn params<T: serde::de::DeserializeOwned>(v: Value) -> orbit_core::Result<T> {
    let v = if v.is_null() { json!({}) } else { v };
    serde_json::from_value(v).map_err(|e| OrbitError::invalid(format!("bad params: {e}")))
}

#[async_trait]
impl RpcHandler for ConfigRpc {
    fn methods(&self) -> Vec<String> {
        [
            "config.get",
            "config.edit",
            "config.conflicts",
            "config.resolve",
            "config.history",
        ]
        .into_iter()
        .map(String::from)
        .collect()
    }

    async fn call(&self, ctx: &RpcCtx, method: &str, p: Value) -> orbit_core::Result<Value> {
        if !ctx.enrolled {
            return Err(OrbitError::denied(
                "config methods require an enrolled device",
            ));
        }
        match method {
            "config.get" => Ok(serde_json::to_value(&*self.store.snapshot())?),
            "config.edit" => {
                let edit: ConfigEdit = params(p)?;
                self.store.edit(edit)?;
                Ok(json!({}))
            }
            "config.conflicts" => Ok(serde_json::to_value(self.store.conflicts())?),
            "config.resolve" => {
                let r: ResolveParams = params(p)?;
                let message = format!("resolve conflict at {}", r.path.join("."));
                self.store.edit(ConfigEdit {
                    ops: vec![EditOp::Set {
                        path: r.path,
                        value: r.value,
                    }],
                    message,
                })?;
                Ok(json!({}))
            }
            "config.history" => {
                let h: HistoryParams = params(p)?;
                Ok(serde_json::to_value(self.store.history(h.limit))?)
            }
            _ => Err(OrbitError::not_found(format!("unknown method {method}"))),
        }
    }
}
