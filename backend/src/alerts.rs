//! Bounded in-memory alert history maintained by the server-side reconciler.
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use serde::Serialize;
use time::OffsetDateTime;
use tokio::sync::Mutex;

use crate::docker::{ContainerHealth, ContainerInfo};

const HISTORY_LIMIT: usize = 500;
const ACTIVE_LIMIT: usize = 5_000;

fn now() -> String {
    OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

/// Public, sanitized alert representation.
#[derive(Debug, Clone, Serialize)]
pub struct Alert {
    pub id: String,
    #[serde(skip)]
    sequence: u64,
    pub engine_id: String,
    pub condition: String,
    pub resource_kind: String,
    pub resource_id: String,
    pub resource_name: String,
    pub status: String,
    pub first_seen: String,
    pub updated_at: String,
    pub resolved_at: Option<String>,
    pub resolution: Option<String>,
    pub baseline: bool,
    pub stale: bool,
}

/// Snapshot returned by the read-only alerts endpoint.
#[derive(Debug, Serialize)]
pub struct AlertsResponse {
    pub alerts: Vec<Alert>,
    pub engine_id: String,
    pub stale: bool,
    pub observed_at: Option<String>,
}

#[derive(Default)]
struct State {
    history: VecDeque<Alert>,
    active: HashMap<String, Alert>,
    next_id: u64,
    stale: bool,
    observed_at: Option<String>,
    engine_known: bool,
    inventory_known: bool,
    baseline_health_pending: HashSet<String>,
    engine_id: String,
}

/// Shared state owned by the one background reconciler and read by API handlers.
#[derive(Clone, Default)]
pub struct AlertStore(Arc<Mutex<State>>);

impl AlertStore {
    /// Create an alert store scoped to the configured default Engine.
    pub fn for_engine(engine_id: String) -> Self {
        Self(Arc::new(Mutex::new(State {
            engine_id,
            ..State::default()
        })))
    }

    /// Apply one serialized observation. Missing inventory preserves active state as stale.
    pub async fn reconcile(
        &self,
        engine_id: &str,
        ping_ok: bool,
        containers: Option<&[ContainerInfo]>,
    ) {
        let mut state = self.0.lock().await;
        state.engine_id = engine_id.to_owned();
        let timestamp = now();
        if !ping_ok || containers.is_none() {
            state.stale = true;
            for alert in state.active.values_mut() {
                alert.stale = true;
            }
            if !ping_ok {
                let baseline = !state.engine_known;
                state.engine_known = true;
                activate(
                    &mut state,
                    format!("{engine_id}:engine:offline"),
                    engine_id,
                    "engine_unavailable",
                    "engine",
                    engine_id,
                    "Docker Engine",
                    &timestamp,
                    baseline,
                );
                if let Some(alert) = state.active.get_mut(&format!("{engine_id}:engine:offline")) {
                    // A failed ping is current evidence for the engine alert even while
                    // container-level inventory remains stale.
                    alert.stale = false;
                }
            }
            return;
        }
        let containers = containers.unwrap_or_default();
        let baseline = !state.inventory_known;
        state.engine_known = true;
        state.inventory_known = true;
        state.stale = false;
        state.observed_at = Some(timestamp.clone());
        resolve(
            &mut state,
            &format!("{engine_id}:engine:offline"),
            &timestamp,
            "recovered",
        );
        let mut present = HashSet::new();
        for container in containers {
            present.insert(container.id.clone());
            if baseline && matches!(container.health, Some(ContainerHealth::Unknown) | None) {
                state.baseline_health_pending.insert(container.id.clone());
            }
            match container.health {
                Some(ContainerHealth::Unhealthy) => {
                    let was_in_baseline = state.baseline_health_pending.remove(&container.id);
                    let key = format!("{engine_id}:{}:unhealthy", container.id);
                    if let Some(alert) = state.active.get_mut(&key) {
                        alert.stale = false;
                    }
                    activate(
                        &mut state,
                        key,
                        engine_id,
                        "container_unhealthy",
                        "container",
                        &container.id,
                        &container.name,
                        &timestamp,
                        baseline || was_in_baseline,
                    );
                }
                Some(ContainerHealth::Healthy) => {
                    state.baseline_health_pending.remove(&container.id);
                    if let Some(alert) = state
                        .active
                        .get_mut(&format!("{engine_id}:{}:unhealthy", container.id))
                    {
                        alert.stale = false;
                    }
                    resolve(
                        &mut state,
                        &format!("{engine_id}:{}:unhealthy", container.id),
                        &timestamp,
                        "recovered",
                    );
                }
                Some(
                    ContainerHealth::NoCheck
                    | ContainerHealth::None
                    | ContainerHealth::ConfiguredMissing
                    | ContainerHealth::Starting
                    | ContainerHealth::Stopped,
                ) => {
                    state.baseline_health_pending.remove(&container.id);
                    mark_stale(&mut state, engine_id, &container.id);
                }
                Some(ContainerHealth::Unknown) | None => {
                    mark_stale(&mut state, engine_id, &container.id);
                }
            }
        }
        state
            .baseline_health_pending
            .retain(|container_id| present.contains(container_id));
        let removed: Vec<String> = state
            .active
            .values()
            .filter(|alert| {
                alert.resource_kind == "container" && !present.contains(&alert.resource_id)
            })
            .map(|alert| alert.resource_id.clone())
            .collect();
        for id in removed {
            state.baseline_health_pending.remove(&id);
            resolve(
                &mut state,
                &format!("{engine_id}:{id}:unhealthy"),
                &timestamp,
                "resource_removed",
            );
        }
        trim(&mut state);
    }

    /// Return recent alerts newest first.
    pub async fn snapshot(&self) -> AlertsResponse {
        let state = self.0.lock().await;
        let mut alerts: Vec<_> = state
            .history
            .iter()
            .cloned()
            .chain(state.active.values().cloned())
            .collect();
        // Alert IDs are assigned monotonically by the reconciler, so they retain
        // observation order even when RFC3339 timestamps use different fractional
        // second widths or several conditions are observed in one pass.
        alerts.sort_by(|left, right| right.sequence.cmp(&left.sequence));
        AlertsResponse {
            alerts,
            engine_id: state.engine_id.clone(),
            stale: state.stale || state.observed_at.is_none(),
            observed_at: state.observed_at.clone(),
        }
    }
}

/// Start the sole ordered background observation loop. Browser reads never mutate state.
pub fn start_reconciler(
    client: crate::docker::DockerClient,
    store: AlertStore,
    shutdown: tokio::sync::watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        let mut shutdown = shutdown;
        let mut events = client.subscribe_events();
        let engine_id = client.default_engine_id().to_owned();
        let mut events_open = true;
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(3));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = shutdown.changed() => break,
                _ = interval.tick() => {},
                event = events.recv(), if events_open => {
                    match event {
                        Ok(event) if event.engine_id == engine_id && (event.reconcile || event.kind == "health_status" || event.kind == "container") => {
                            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                            for _ in 0..32 {
                                if events.try_recv().is_err() { break; }
                            }
                        }
                        Ok(_) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {},
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            // Continue periodic reconciliation if the event producer shuts down.
                            events_open = false;
                            continue;
                        }
                    }
                }
            }
            let engine_id = client.default_engine_id().to_owned();
            let ping_ok = client.default_engine_ping().await.is_ok();
            let observation = if ping_ok {
                client.default_engine_containers().await.ok()
            } else {
                None
            };
            store
                .reconcile(&engine_id, ping_ok, observation.as_deref())
                .await;
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn activate(
    state: &mut State,
    key: String,
    engine_id: &str,
    condition: &str,
    kind: &str,
    resource_id: &str,
    name: &str,
    timestamp: &str,
    baseline: bool,
) {
    if state.active.contains_key(&key) {
        return;
    }
    let capacity = if kind == "engine" {
        ACTIVE_LIMIT
    } else {
        ACTIVE_LIMIT - 1
    };
    if state.active.len() >= capacity {
        return;
    }
    state.next_id += 1;
    let sequence = state.next_id;
    let alert = Alert {
        id: format!("alert-{sequence}"),
        sequence,
        engine_id: engine_id.to_owned(),
        condition: condition.to_owned(),
        resource_kind: kind.to_owned(),
        resource_id: resource_id.to_owned(),
        resource_name: name.to_owned(),
        status: "active".into(),
        first_seen: timestamp.to_owned(),
        updated_at: timestamp.to_owned(),
        resolved_at: None,
        resolution: None,
        baseline,
        stale: false,
    };
    state.active.insert(key, alert);
}

fn resolve(state: &mut State, key: &str, timestamp: &str, reason: &str) {
    if let Some(mut alert) = state.active.remove(key) {
        alert.status = "resolved".into();
        alert.updated_at = timestamp.to_owned();
        alert.resolved_at = Some(timestamp.to_owned());
        alert.resolution = Some(reason.to_owned());
        alert.stale = false;
        state.history.push_back(alert);
    }
}

fn mark_stale(state: &mut State, engine_id: &str, container_id: &str) {
    if let Some(alert) = state
        .active
        .get_mut(&format!("{engine_id}:{container_id}:unhealthy"))
    {
        alert.stale = true;
    }
}

fn trim(state: &mut State) {
    while state.history.len() > HISTORY_LIMIT {
        state.history.pop_front();
    }
}
