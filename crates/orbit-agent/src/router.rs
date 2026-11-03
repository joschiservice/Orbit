//! Intent routing: local built-ins, local adapters, then online peers. Permission is
//! checked on the entry node (see [`orbit_core::PermissionGate`]).

use crate::agent::Core;
use crate::builtins;
use async_trait::async_trait;
use orbit_core::{
    EventDef, IntentCtx, IntentDef, IntentInvoker, OrbitError, Permission, Result, Tier,
};
use serde_json::{json, Value};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

const LLM_STATUS_TTL: Duration = Duration::from_secs(10);

/// The agent's [`IntentInvoker`]. Holds a weak reference to the agent state.
pub struct Router {
    pub(crate) core: Weak<Core>,
}

impl Router {
    fn core(&self) -> Result<Arc<Core>> {
        self.core
            .upgrade()
            .ok_or_else(|| OrbitError::unavailable("agent is shutting down"))
    }
}

#[async_trait]
impl IntentInvoker for Router {
    async fn invoke(&self, ctx: IntentCtx, intent: &str, input: Value) -> Result<Value> {
        self.core()?.invoke_entry(ctx, intent, input).await
    }
    async fn list(&self) -> Vec<IntentDef> {
        self.core().map(|c| c.all_intents()).unwrap_or_default()
    }
    async fn list_events(&self) -> Vec<EventDef> {
        self.core().map(|c| c.all_events()).unwrap_or_default()
    }
}

fn tier_str(t: Tier) -> &'static str {
    match t {
        Tier::Quick => "quick",
        Tier::Work => "work",
    }
}

/// Does an `llm.status` result report `tier` as usable?
pub(crate) fn tier_available(status: &Value, tier: Tier) -> bool {
    let Some(t) = status.get(tier_str(tier)) else {
        return false;
    };
    if let Some(a) = t.get("available").and_then(Value::as_bool) {
        return a;
    }
    if t.get("loaded").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    // The work tier loads on demand: being configured on a reachable node is enough.
    tier == Tier::Work && t.is_object()
}

impl Core {
    /// Intents served by this node (built-ins + local adapters).
    pub(crate) fn local_intents(&self) -> Vec<IntentDef> {
        let mut defs = builtins::defs(&self.node_name);
        for a in self.adapters() {
            for mut d in a.intents() {
                d.node = self.node_name.clone();
                d.adapter = a.id().to_string();
                defs.push(d);
            }
        }
        defs
    }

    pub(crate) fn local_events(&self) -> Vec<EventDef> {
        let mut defs = builtins::event_defs(&self.node_name);
        for a in self.adapters() {
            for mut d in a.events() {
                d.node = self.node_name.clone();
                defs.push(d);
            }
        }
        defs
    }

    /// This node's intents followed by those of online peers (first wins by name).
    pub(crate) fn all_intents(&self) -> Vec<IntentDef> {
        let mut out = self.local_intents();
        for (_, defs, _) in self.mesh.online_intents() {
            for d in defs {
                if !out.iter().any(|o| o.name == d.name) {
                    out.push(d);
                }
            }
        }
        out
    }

    pub(crate) fn all_events(&self) -> Vec<EventDef> {
        let mut out = self.local_events();
        for (_, _, evs) in self.mesh.online_intents() {
            for d in evs {
                if !out.iter().any(|o| o.name == d.name && o.node == d.node) {
                    out.push(d);
                }
            }
        }
        out
    }

    fn find_def(&self, name: &str) -> Option<IntentDef> {
        self.all_intents().into_iter().find(|d| d.name == name)
    }

    /// Entry-node invocation: permission check, route, audit.
    pub(crate) async fn invoke_entry(
        &self,
        ctx: IntentCtx,
        name: &str,
        input: Value,
    ) -> Result<Value> {
        let def = match self.find_def(name) {
            Some(d) => d,
            None => {
                // Peers' adapters may have changed since we cached their intents.
                crate::mesh::refresh_all_intents(self).await;
                if name.starts_with("llm.") && self.find_def(name).is_none() {
                    // No model node online: callers (assistant, fuzzy checks) wait and retry.
                    return Err(OrbitError::unavailable(format!(
                        "no online node serves {name} (is the LM Studio node online?)"
                    )));
                }
                self.find_def(name).ok_or_else(|| {
                    OrbitError::not_found(format!("no reachable node serves intent {name}"))
                })?
            }
        };
        let gate = self.gate();
        if let Err(e) = gate.authorize(&ctx, &def, &input).await {
            let r = Err(e);
            gate.record(&ctx, &def, &input, &r).await;
            return r;
        }
        let r = self.route(&ctx, name, input.clone()).await;
        if ctx.caller.is_automated() || def.permission != Permission::Read {
            gate.record(&ctx, &def, &input, &r).await;
        }
        r
    }

    /// Execute here if possible, else forward to an online peer serving the intent.
    /// No permission check (the entry node did it).
    pub(crate) async fn route(&self, ctx: &IntentCtx, name: &str, input: Value) -> Result<Value> {
        if name == "llm.chat" {
            return self.route_llm(ctx, input).await;
        }
        if let Some(r) = self.invoke_local(ctx, name, input.clone()).await {
            return r;
        }
        for attempt in 0..2 {
            for (node, defs, _) in self.mesh.online_intents() {
                if defs.iter().any(|d| d.name == name) {
                    let conn = self.mesh.conn(&node).await?;
                    return conn
                        .invoke_intent(name, &input, &ctx.caller, ctx.approval_id.as_deref())
                        .await;
                }
            }
            if attempt == 0 {
                crate::mesh::refresh_all_intents(self).await;
            }
        }
        Err(OrbitError::unavailable(format!(
            "no online node serves intent {name}"
        )))
    }

    /// `None` if this node does not serve the intent.
    pub(crate) async fn invoke_local(
        &self,
        ctx: &IntentCtx,
        name: &str,
        input: Value,
    ) -> Option<Result<Value>> {
        if builtins::is_builtin(name) {
            return Some(self.exec_builtin(ctx, name, input).await);
        }
        let adapter = self
            .adapters()
            .into_iter()
            .find(|a| a.intents().iter().any(|d| d.name == name))?;
        Some(adapter.invoke(ctx, name, input).await)
    }

    fn serves_locally(&self, name: &str) -> bool {
        builtins::is_builtin(name)
            || self
                .adapters()
                .iter()
                .any(|a| a.intents().iter().any(|d| d.name == name))
    }

    /// Nodes (local first) serving `name`.
    fn nodes_serving(&self, name: &str) -> Vec<String> {
        let mut out = vec![];
        if self.serves_locally(name) {
            out.push(self.node_name.clone());
        }
        for (node, defs, _) in self.mesh.online_intents() {
            if defs.iter().any(|d| d.name == name) {
                out.push(node);
            }
        }
        out
    }

    async fn invoke_on(
        &self,
        node: &str,
        ctx: &IntentCtx,
        name: &str,
        input: Value,
    ) -> Result<Value> {
        if node == self.node_name {
            return self
                .invoke_local(ctx, name, input)
                .await
                .unwrap_or_else(|| Err(OrbitError::not_found(name.to_string())));
        }
        let conn = self.mesh.conn(node).await?;
        conn.invoke_intent(name, &input, &ctx.caller, ctx.approval_id.as_deref())
            .await
    }

    /// `llm.status` of a node (cached for a few seconds). `None` if it doesn't serve it.
    async fn llm_status(&self, node: &str) -> Option<Value> {
        if let Some((at, v)) = self.llm_cache.lock().unwrap().get(node) {
            if at.elapsed() < LLM_STATUS_TTL {
                return Some(v.clone());
            }
        }
        if !self.nodes_serving("llm.status").iter().any(|n| n == node) {
            return None;
        }
        let r = tokio::time::timeout(
            Duration::from_secs(5),
            self.invoke_on(node, &IntentCtx::system(), "llm.status", json!({})),
        )
        .await;
        let v = match r {
            Ok(Ok(v)) => v,
            _ => json!({}),
        };
        self.llm_cache
            .lock()
            .unwrap()
            .insert(node.to_string(), (Instant::now(), v.clone()));
        Some(v)
    }

    /// First node (local preferred) whose `llm.status` reports `tier` usable.
    pub(crate) async fn pick_llm_node(&self, tier: Option<Tier>) -> Option<(String, Value)> {
        for node in self.nodes_serving("llm.chat") {
            let status = self.llm_status(&node).await;
            match (tier, status) {
                (None, s) => return Some((node, s.unwrap_or_default())),
                // A node serving llm.chat without llm.status: assume it can serve.
                (Some(_), None) => return Some((node, Value::Null)),
                (Some(t), Some(s)) if tier_available(&s, t) => return Some((node, s)),
                _ => {}
            }
        }
        None
    }

    async fn route_llm(&self, ctx: &IntentCtx, input: Value) -> Result<Value> {
        // A forced model runs wherever Local AI runs, whatever its tiers' state.
        let forced = input
            .get("model")
            .and_then(|m| m.as_str())
            .is_some_and(|m| !m.trim().is_empty());
        let tier: Option<Tier> = input
            .get("tier")
            .and_then(|t| serde_json::from_value(t.clone()).ok())
            .filter(|_| !forced);
        let mut picked = self.pick_llm_node(tier).await;
        if picked.is_none() {
            crate::mesh::refresh_all_intents(self).await;
            self.llm_cache.lock().unwrap().clear();
            picked = self.pick_llm_node(tier).await;
        }
        match picked {
            Some((node, _)) => self.invoke_on(&node, ctx, "llm.chat", input).await,
            None => Err(OrbitError::unavailable(match tier {
                Some(t) => format!(
                    "no online node has the {} model tier available",
                    tier_str(t)
                ),
                None => "no online node serves llm.chat".into(),
            })),
        }
    }

    /// `models.status` RPC.
    pub(crate) async fn models_status(&self) -> Value {
        let cfg = self.config.snapshot();
        let mut out = serde_json::Map::new();
        for (tier, tc) in [
            (Tier::Quick, &cfg.models.quick),
            (Tier::Work, &cfg.models.work),
        ] {
            let v = match self.pick_llm_node(Some(tier)).await {
                Some((node, status)) => {
                    let model = status
                        .get(tier_str(tier))
                        .and_then(|t| t.get("model"))
                        .and_then(Value::as_str)
                        .unwrap_or(&tc.model)
                        .to_string();
                    json!({ "available": true, "node": node, "model": model })
                }
                None => json!({ "available": false, "node": "", "model": tc.model }),
            };
            out.insert(tier_str(tier).into(), v);
        }
        Value::Object(out)
    }
}

/// How a network `InvokeIntent` is handled on the receiving node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Entry {
    /// Already authorized upstream: route without the gate.
    Trusted,
    /// This node is the entry point: permission gate, route, audit.
    Gate,
    /// Automated caller entering a non-anchor node: the anchor (which holds approvals,
    /// grants and the audit log) authorizes and routes it.
    ToAnchor,
}

/// Forwarding rules (see ARCHITECTURE.md "Intent routing"):
/// 1. calls forwarded by the anchor are trusted (it gated them);
/// 2. the anchor gates everything else it receives;
/// 3. a non-anchor forwards automated callers from clients/CLI to the anchor;
/// 4. calls forwarded by another node with a non-automated caller or an approval id
///    are trusted; anything else is gated here.
pub(crate) fn entry_policy(
    self_anchor: bool,
    from_anchor: bool,
    from_node: bool,
    automated: bool,
    has_approval: bool,
    anchor_available: bool,
) -> Entry {
    if from_anchor {
        Entry::Trusted
    } else if self_anchor {
        Entry::Gate
    } else if automated && !from_node && anchor_available {
        Entry::ToAnchor
    } else if from_node && (has_approval || !automated) {
        Entry::Trusted
    } else {
        Entry::Gate
    }
}

impl Core {
    /// Handle an intent call that arrived over the network (see [`entry_policy`]).
    pub(crate) async fn invoke_from_peer(
        &self,
        peer: &orbit_net::PeerInfo,
        ctx: IntentCtx,
        name: &str,
        input: Value,
    ) -> Result<Value> {
        let from_node = self.peer_is_node(peer);
        let cfg = self.config.snapshot();
        let from_anchor = from_node
            && cfg
                .anchor()
                .map(|(id, _)| id == &peer.device_id.0)
                .unwrap_or(false);
        let self_anchor = self.is_anchor();
        let automated = ctx.caller.is_automated();
        let anchor_available = !self_anchor
            && self
                .mesh
                .anchor_name()
                .map(|n| self.mesh.is_online(&n))
                .unwrap_or(false);
        match entry_policy(
            self_anchor,
            from_anchor,
            from_node,
            automated,
            ctx.approval_id.is_some(),
            anchor_available,
        ) {
            Entry::Trusted => self.route(&ctx, name, input).await,
            Entry::Gate => self.invoke_entry(ctx, name, input).await,
            Entry::ToAnchor => {
                let conn = self.mesh.anchor_conn().await?;
                conn.invoke_intent(name, &input, &ctx.caller, ctx.approval_id.as_deref())
                    .await
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_rules() {
        use Entry::*;
        // (self_anchor, from_anchor, from_node, automated, approval, anchor_available)
        assert_eq!(entry_policy(false, true, true, true, false, true), Trusted);
        assert_eq!(entry_policy(true, false, true, true, true, false), Gate);
        assert_eq!(entry_policy(true, false, false, false, false, false), Gate);
        assert_eq!(
            entry_policy(false, false, false, true, false, true),
            ToAnchor
        );
        assert_eq!(
            entry_policy(false, false, false, true, true, true),
            ToAnchor
        );
        assert_eq!(entry_policy(false, false, false, true, false, false), Gate);
        assert_eq!(
            entry_policy(false, false, true, false, false, true),
            Trusted
        );
        assert_eq!(entry_policy(false, false, true, true, true, true), Trusted);
        assert_eq!(entry_policy(false, false, true, true, false, true), Gate);
        assert_eq!(entry_policy(false, false, false, false, false, true), Gate);
    }
    #[test]
    fn tiers() {
        let s = json!({"quick": {"loaded": true, "model": "a"}, "work": {"loaded": false}});
        assert!(tier_available(&s, Tier::Quick));
        assert!(tier_available(&s, Tier::Work));
        let s = json!({"quick": {"loaded": false}});
        assert!(!tier_available(&s, Tier::Quick));
        assert!(!tier_available(&s, Tier::Work));
        let s = json!({"work": {"available": false}});
        assert!(!tier_available(&s, Tier::Work));
    }
}
