//! Sanitized, conservative projection of declared application dependencies.
use crate::{
    docker::{ContainerInfo, EngineStatus, NetworkInfo},
    published_bindings::{Lookup, PublishedBindingIndex},
};
use serde::Serialize;
use std::{collections::HashSet, net::IpAddr};

const MAX_PER_CONTAINER: usize = 16;
const MAX_PER_TOPOLOGY: usize = 2_000;

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ApplicationReference {
    source_engine_id: String,
    source_container_id: String,
    reference_id: String,
    provenance: &'static str,
    host: String,
    port: u16,
    resolution: &'static str,
    reason: Option<&'static str>,
    match_kind: Option<String>,
    target_engine_id: Option<String>,
    target_container_id: Option<String>,
    network_id: Option<String>,
}
#[derive(Debug, Clone, Serialize)]
pub(crate) struct ApplicationReferenceDiagnostic {
    source_engine_id: String,
    source_container_id: Option<String>,
    reference_id: Option<String>,
    code: &'static str,
}

pub(crate) fn collect(
    containers: &[ContainerInfo],
    networks: &[NetworkInfo],
    engines: &[EngineStatus],
    published: &PublishedBindingIndex<'_>,
) -> (
    Vec<ApplicationReference>,
    Vec<ApplicationReferenceDiagnostic>,
) {
    let mut network_index: std::collections::HashMap<(String, String), Vec<&NetworkInfo>> =
        std::collections::HashMap::new();
    let mut target_index: std::collections::HashMap<(String, String), Vec<&ContainerInfo>> =
        std::collections::HashMap::new();
    for network in networks {
        network_index
            .entry((
                network.host_id.as_deref().unwrap_or("local").to_owned(),
                network.name.clone(),
            ))
            .or_default()
            .push(network);
    }
    for container in containers {
        target_index
            .entry((
                container.host_id.as_deref().unwrap_or("local").to_owned(),
                container.name.clone(),
            ))
            .or_default()
            .push(container);
    }
    let online: HashSet<_> = engines
        .iter()
        .filter(|e| e.online)
        .map(|e| e.id.as_str())
        .collect();
    let mut diagnostics = Vec::new();
    let mut refs = Vec::new();
    let mut ordered: Vec<_> = containers.iter().collect();
    ordered.sort_by_key(|c| (c.host_id.as_deref().unwrap_or(""), c.id.as_str()));
    for source in ordered {
        let engine = source.host_id.as_deref().unwrap_or("local");
        if !online.contains(engine) {
            if (!source.application_references.is_empty()
                || !source.application_reference_errors.is_empty())
                && diagnostics.len() < MAX_PER_TOPOLOGY
            {
                diagnostics.push(diag(engine, Some(&source.id), None, "source_unavailable"));
            }
            continue;
        }
        if source.state.as_deref() != Some("running") {
            continue;
        }
        for id in &source.application_reference_errors {
            if diagnostics.len() < MAX_PER_TOPOLOGY {
                diagnostics.push(diag(
                    engine,
                    Some(&source.id),
                    id.as_deref(),
                    "invalid_reference",
                ));
            }
        }
        if source.application_reference_limit && diagnostics.len() < MAX_PER_TOPOLOGY {
            diagnostics.push(diag(engine, Some(&source.id), None, "reference_limit"));
        }
        let mut accepted = 0;
        for (id, d) in &source.application_references {
            if accepted >= MAX_PER_CONTAINER || refs.len() >= MAX_PER_TOPOLOGY {
                if diagnostics.len() < MAX_PER_TOPOLOGY {
                    diagnostics.push(diag(engine, Some(&source.id), Some(id), "reference_limit"));
                }
                break;
            }
            if d.port == 0
                || !valid_host(&d.host)
                || d.network.as_ref().is_some_and(|n| n.is_empty())
                || d.target_container.as_ref().is_some_and(|n| n.is_empty())
            {
                diagnostics.push(diag(
                    engine,
                    Some(&source.id),
                    Some(id),
                    "invalid_reference",
                ));
                continue;
            }
            if d.host.parse::<IpAddr>().is_ok() && d.target_container.is_some()
                || d.host.parse::<IpAddr>().is_err() && d.network.is_none()
            {
                diagnostics.push(diag(
                    engine,
                    Some(&source.id),
                    Some(id),
                    "invalid_reference",
                ));
                continue;
            }
            accepted += 1;
            let mut record = base(engine, &source.id, id, d.host.clone(), d.port);
            if d.host.parse::<IpAddr>().is_ok() {
                if let Some(network_name) = d.network.as_deref() {
                    resolve_network(
                        &mut record,
                        source,
                        containers,
                        &network_index,
                        engine,
                        network_name,
                        &d.host,
                    );
                } else if d.target_container.is_some() {
                    unresolved(&mut record, "network_unavailable");
                } else {
                    resolve_published(&mut record, published, source);
                }
            } else if let (Some(network_name), Some(target_name)) =
                (d.network.as_deref(), d.target_container.as_deref())
            {
                resolve_declared(
                    &mut record,
                    source,
                    &network_index,
                    &target_index,
                    engine,
                    network_name,
                    target_name,
                );
            } else {
                unresolved(&mut record, "name_evidence_missing");
            }
            refs.push(record);
        }
    }
    refs.sort_by(|a, b| {
        (
            &a.source_engine_id,
            &a.source_container_id,
            &a.provenance,
            &a.reference_id,
        )
            .cmp(&(
                &b.source_engine_id,
                &b.source_container_id,
                &b.provenance,
                &b.reference_id,
            ))
    });
    (refs, diagnostics)
}
fn diag(
    engine: &str,
    source: Option<&str>,
    id: Option<&str>,
    code: &'static str,
) -> ApplicationReferenceDiagnostic {
    ApplicationReferenceDiagnostic {
        source_engine_id: engine.into(),
        source_container_id: source.map(str::to_owned),
        reference_id: id.map(str::to_owned),
        code,
    }
}
fn valid_host(s: &str) -> bool {
    if s.len() > 253 || s.is_empty() {
        return false;
    }
    if s.parse::<IpAddr>().is_ok() {
        return true;
    }
    s.is_ascii()
        && s.split('.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && l.as_bytes()[0].is_ascii_alphanumeric()
                && l.as_bytes()[l.len() - 1].is_ascii_alphanumeric()
        })
}
fn base(e: &str, c: &str, id: &str, h: String, p: u16) -> ApplicationReference {
    ApplicationReference {
        source_engine_id: e.into(),
        source_container_id: c.into(),
        reference_id: id.into(),
        provenance: "label",
        host: h,
        port: p,
        resolution: "unresolved",
        reason: None,
        match_kind: None,
        target_engine_id: None,
        target_container_id: None,
        network_id: None,
    }
}
fn unresolved(r: &mut ApplicationReference, reason: &'static str) {
    r.reason = Some(reason);
}
fn resolve_network(
    r: &mut ApplicationReference,
    source: &ContainerInfo,
    containers: &[ContainerInfo],
    network_index: &std::collections::HashMap<(String, String), Vec<&NetworkInfo>>,
    engine: &str,
    name: &str,
    host: &str,
) {
    let matches = network_index
        .get(&(engine.to_owned(), name.to_owned()))
        .map(Vec::as_slice)
        .unwrap_or_default();
    let Some(net) = matches.first().filter(|_| matches.len() == 1) else {
        unresolved(r, "network_unavailable");
        return;
    };
    if net.driver != "bridge"
        || net.name == "bridge"
        || !full_scoped_id(&net.id, engine)
        || source
            .network_mode
            .as_deref()
            .is_some_and(|m| m.starts_with("container:") || matches!(m, "host" | "none"))
    {
        unresolved(r, "network_unavailable");
        return;
    }
    if !source
        .networks
        .values()
        .any(|a| a.network_id.as_deref() == Some(net.id.as_str()))
    {
        unresolved(r, "network_unavailable");
        return;
    }
    let ip = match host.parse::<IpAddr>() {
        Ok(i) => i,
        Err(_) => return,
    };
    let mut owners = Vec::new();
    for c in containers.iter().filter(|c| {
        c.host_id.as_deref().unwrap_or("local") == engine
            && matches!(c.state.as_deref(), Some("running" | "paused"))
            && !non_bridge_mode(c.network_mode.as_deref())
    }) {
        if let Some(a) = c
            .networks
            .values()
            .find(|a| a.network_id.as_deref() == Some(net.id.as_str()))
            && [
                a.ip_address.as_deref(),
                a.ipv4_address.as_deref(),
                a.ipv6_address.as_deref(),
            ]
            .iter()
            .flatten()
            .any(|v| v.split('/').next().and_then(|x| x.parse::<IpAddr>().ok()) == Some(ip))
        {
            owners.push(c);
        }
    }
    if owners.is_empty() {
        unresolved(r, "target_unavailable");
        return;
    }
    if owners.len() != 1 {
        r.resolution = "ambiguous";
        r.reason = Some("ambiguous_target");
        return;
    }
    let target = owners[0];
    if target.id == source.id {
        unresolved(r, "self_reference");
        return;
    }
    if target.state.as_deref() != Some("running") {
        unresolved(r, "target_unavailable");
        return;
    }
    resolved(r, engine, target, &net.id, "network_address");
}
fn resolve_declared(
    r: &mut ApplicationReference,
    source: &ContainerInfo,
    network_index: &std::collections::HashMap<(String, String), Vec<&NetworkInfo>>,
    target_index: &std::collections::HashMap<(String, String), Vec<&ContainerInfo>>,
    engine: &str,
    network: &str,
    target_name: &str,
) {
    let matches = target_index
        .get(&(engine.to_owned(), target_name.to_owned()))
        .map(Vec::as_slice)
        .unwrap_or_default();
    if matches.len() != 1 {
        unresolved(
            r,
            if matches.is_empty() {
                "target_unavailable"
            } else {
                "ambiguous_target"
            },
        );
        return;
    }
    let target = matches[0];
    let nets = network_index
        .get(&(engine.to_owned(), network.to_owned()))
        .map(Vec::as_slice)
        .unwrap_or_default();
    if nets.len() != 1 {
        unresolved(r, "network_unavailable");
        return;
    }
    let net = nets[0];
    if net.driver != "bridge" || net.name == "bridge" || !full_scoped_id(&net.id, engine) {
        unresolved(r, "network_unavailable");
        return;
    }
    let attached = |c: &ContainerInfo| {
        !non_bridge_mode(c.network_mode.as_deref())
            && c.networks
                .values()
                .any(|a| a.network_id.as_deref() == Some(net.id.as_str()))
    };
    if !attached(source) || !attached(target) {
        unresolved(r, "network_unavailable");
        return;
    }
    if target.id == source.id {
        unresolved(r, "self_reference");
        return;
    }
    if target.state.as_deref() != Some("running") {
        unresolved(r, "target_unavailable");
        return;
    }
    resolved(r, engine, target, &net.id, "declared_container");
}
fn resolve_published(
    r: &mut ApplicationReference,
    index: &PublishedBindingIndex<'_>,
    source: &ContainerInfo,
) {
    match index.lookup(&r.host, r.port) {
        Lookup::Resolved(target) => {
            if target.container_id == source.id
                && target.engine_id == source.host_id.as_deref().unwrap_or("local")
            {
                unresolved(r, "self_reference");
                return;
            }
            r.resolution = "resolved";
            r.match_kind = Some("published_host_binding".into());
            r.target_engine_id = Some(target.engine_id);
            r.target_container_id = Some(target.container_id);
        }
        Lookup::Ambiguous => {
            r.resolution = "ambiguous";
            r.reason = Some("ambiguous_target");
        }
        Lookup::Unavailable | Lookup::NotFound => unresolved(r, "published_binding_unavailable"),
    }
}
fn resolved(r: &mut ApplicationReference, e: &str, c: &ContainerInfo, n: &str, k: &str) {
    r.resolution = "resolved";
    r.reason = None;
    r.match_kind = Some(k.into());
    r.target_engine_id = Some(e.into());
    r.target_container_id = Some(c.id.clone());
    r.network_id = Some(n.into());
}
fn non_bridge_mode(mode: Option<&str>) -> bool {
    mode.is_some_and(|m| m.starts_with("container:") || matches!(m, "host" | "none"))
}
fn full_scoped_id(id: &str, engine: &str) -> bool {
    let raw = id.strip_prefix(&format!("{engine}:")).unwrap_or(id);
    raw.len() == 64 && raw.bytes().all(|b| b.is_ascii_hexdigit())
}
