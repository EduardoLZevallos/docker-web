//! Sanitized, conservative projection of declared application dependencies.
use crate::{
    config::{ApplicationReferenceSource, Config},
    docker::{ContainerInfo, EngineStatus, NetworkInfo},
    published_bindings::{Lookup, PublishedBindingIndex},
};
use serde::Serialize;
use std::{
    collections::{HashMap, HashSet},
    fs::OpenOptions,
    io::Read,
    net::IpAddr,
    path::Path,
    sync::{Arc, OnceLock},
    time::Duration,
};

const MAX_PER_CONTAINER: usize = 16;
const MAX_PER_TOPOLOGY: usize = 2_000;
const MAX_OPTIONAL_READS: usize = 8;
const MAX_MOUNTED_JSON_BYTES: u64 = 65_536;
static OPTIONAL_REFERENCE_READS: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();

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

/// Inputs shared by the optional providers for one topology snapshot.
pub(crate) struct InferenceContext<'a> {
    pub(crate) docker: &'a crate::docker::DockerClient,
    pub(crate) containers: &'a [ContainerInfo],
    pub(crate) networks: &'a [NetworkInfo],
    pub(crate) engines: &'a [EngineStatus],
    pub(crate) published: &'a PublishedBindingIndex<'a>,
}

/// Add explicitly selected environment and mounted JSON reference providers.
pub(crate) async fn collect_inferred(
    config: &Config,
    context: InferenceContext<'_>,
    records: &mut Vec<ApplicationReference>,
    diagnostics: &mut Vec<ApplicationReferenceDiagnostic>,
) {
    let InferenceContext {
        docker,
        containers,
        networks,
        engines,
        published,
    } = context;
    if config.application_reference_sources.is_empty() {
        return;
    }
    let read_permits = OPTIONAL_REFERENCE_READS
        .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(2)))
        .clone();
    let online: HashSet<_> = engines
        .iter()
        .filter(|e| e.online)
        .map(|e| e.id.as_str())
        .collect();
    let mut selected = Vec::<(&ApplicationReferenceSource, &ContainerInfo)>::new();
    for source in &config.application_reference_sources {
        if !online.contains(source.engine_id.as_str()) {
            if diagnostics.len() < MAX_PER_TOPOLOGY {
                diagnostics.push(diag(
                    &source.engine_id,
                    None,
                    Some(&source.reference_id),
                    "source_unavailable",
                ));
            }
            continue;
        }
        let matches: Vec<_> = containers
            .iter()
            .filter(|container| {
                container.host_id.as_deref().unwrap_or("local") == source.engine_id
                    && container.compose_project.as_deref() == Some(source.project.as_str())
                    && container.compose_service.as_deref() == Some(source.service.as_str())
                    && !container.compose_oneoff
                    && container.state.as_deref() == Some("running")
            })
            .collect();
        if matches.is_empty() && diagnostics.len() < MAX_PER_TOPOLOGY {
            diagnostics.push(diag(
                &source.engine_id,
                None,
                Some(&source.reference_id),
                "source_unavailable",
            ));
        }
        for container in matches {
            selected.push((source, container));
        }
    }
    selected.sort_by_key(|(source, container)| source_work_key(source, container));
    let mut work = Vec::<WorkKey<'_>>::new();
    let mut allowed = HashSet::<WorkKey<'_>>::new();
    for (source, container) in &selected {
        let key = work_key(source, container);
        if allowed.contains(&key) {
            continue;
        }
        if work.len() < MAX_OPTIONAL_READS {
            allowed.insert(key);
            work.push(key);
        }
    }
    for (source, container) in &selected {
        if !allowed.contains(&work_key(source, container)) && diagnostics.len() < MAX_PER_TOPOLOGY {
            diagnostics.push(diag(
                &source.engine_id,
                Some(&container.id),
                Some(&source.reference_id),
                "reference_limit",
            ));
        }
    }
    let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
    let mut files = HashMap::<&str, Option<Result<serde_json::Value, MountReadError>>>::new();
    let mut envs = HashMap::<WorkKey<'_>, Option<HashMap<String, Option<String>>>>::new();
    for key in &work {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        if key.kind == "mounted_json" {
            let Some(permit) = read_permits.clone().try_acquire_owned().ok() else {
                files.insert(key.target, None);
                continue;
            };
            let path = key.target;
            let path_owned = path.to_owned();
            let task = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                Some(read_mounted_json(Path::new(&path_owned)))
            });
            let value = tokio::time::timeout(remaining, task)
                .await
                .ok()
                .and_then(Result::ok)
                .flatten();
            files.insert(path, value);
        } else {
            let engine = key.engine;
            let id = key.target;
            let mut keys: Vec<_> = selected
                .iter()
                .filter(|(source, container)| {
                    source.kind == "environment" && source.engine_id == engine && container.id == id
                })
                .filter_map(|(source, _)| source.key.clone())
                .collect();
            keys.sort();
            keys.dedup();
            let result = if let Ok(permit) = read_permits.clone().try_acquire_owned() {
                let result = tokio::time::timeout(
                    remaining,
                    docker.inspect_application_environment(engine, id, &keys),
                )
                .await
                .ok()
                .flatten();
                drop(permit);
                result
            } else {
                None
            };
            envs.insert(*key, result);
        }
    }
    let networks_by_name = network_index(networks);
    let targets_by_name = target_index(containers);
    for (source, container) in selected {
        if records.len() >= MAX_PER_TOPOLOGY {
            if diagnostics.len() < MAX_PER_TOPOLOGY {
                diagnostics.push(diag(
                    &source.engine_id,
                    Some(&container.id),
                    Some(&source.reference_id),
                    "reference_limit",
                ));
            }
            break;
        }
        let read_key = work_key(source, container);
        if !allowed.contains(&read_key) {
            continue;
        }
        if !online.contains(source.engine_id.as_str()) {
            if diagnostics.len() < MAX_PER_TOPOLOGY {
                diagnostics.push(diag(
                    &source.engine_id,
                    Some(&container.id),
                    Some(&source.reference_id),
                    "source_unavailable",
                ));
            }
            continue;
        }
        let raw = match source.kind.as_str() {
            "mounted_json" => match files.get(source.path.as_deref().unwrap_or_default()) {
                None | Some(None) => Err("source_unavailable"),
                Some(Some(Err(MountReadError::Unavailable))) => Err("source_unavailable"),
                Some(Some(Err(MountReadError::Invalid))) => Err("invalid_source_value"),
                Some(Some(Ok(document))) => document
                    .pointer(source.pointer.as_deref().unwrap_or_default())
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
                    .ok_or("invalid_source_value"),
            },
            "environment" => match envs.get(&read_key) {
                None | Some(None) => Err("source_unavailable"),
                Some(Some(values)) => values
                    .get(source.key.as_deref().unwrap_or_default())
                    .and_then(Clone::clone)
                    .ok_or("invalid_source_value"),
            },
            _ => Err("invalid_source_value"),
        };
        let raw = match raw {
            Ok(raw) => raw,
            Err(code) => {
                if diagnostics.len() < MAX_PER_TOPOLOGY {
                    diagnostics.push(diag(
                        &source.engine_id,
                        Some(&container.id),
                        Some(&source.reference_id),
                        code,
                    ));
                }
                continue;
            }
        };
        let Some((host, port)) = parse_provider_value(&raw) else {
            if diagnostics.len() < MAX_PER_TOPOLOGY {
                diagnostics.push(diag(
                    &source.engine_id,
                    Some(&container.id),
                    Some(&source.reference_id),
                    "invalid_source_value",
                ));
            }
            continue;
        };
        if source.expected_host.is_some() && host.parse::<IpAddr>().is_ok() {
            if diagnostics.len() < MAX_PER_TOPOLOGY {
                diagnostics.push(diag(
                    &source.engine_id,
                    Some(&container.id),
                    Some(&source.reference_id),
                    "invalid_source_value",
                ));
            }
            continue;
        }
        let expected_host_matches = source
            .expected_host
            .as_deref()
            .is_none_or(|expected| normalize_host(expected) == host);
        let mut record = base(
            &source.engine_id,
            &container.id,
            &source.reference_id,
            host.clone(),
            port,
        );
        record.provenance = if source.kind == "environment" {
            "environment"
        } else {
            "mounted_json"
        };
        if host.parse::<IpAddr>().is_ok() {
            if let Some(network) = source.network.as_deref() {
                resolve_network(
                    &mut record,
                    container,
                    containers,
                    &networks_by_name,
                    &source.engine_id,
                    network,
                    &host,
                );
            } else {
                resolve_published(&mut record, published, container);
            }
        } else if expected_host_matches && let Some(target) = source.target_container.as_deref() {
            if let Some(network) = source.network.as_deref() {
                resolve_declared(
                    &mut record,
                    container,
                    &networks_by_name,
                    &targets_by_name,
                    &source.engine_id,
                    network,
                    target,
                );
            } else {
                unresolved(&mut record, "network_unavailable");
            }
        } else {
            unresolved(&mut record, "name_evidence_missing");
        }
        records.push(record);
    }
    records.sort_by(|a, b| {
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
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct WorkKey<'a> {
    kind: &'a str,
    engine: &'a str,
    target: &'a str,
}

fn source_work_key<'a>(
    source: &'a ApplicationReferenceSource,
    container: &'a ContainerInfo,
) -> (&'a str, &'a str, &'a str) {
    (
        source.kind.as_str(),
        source.engine_id.as_str(),
        if source.kind == "mounted_json" {
            source.path.as_deref().unwrap_or_default()
        } else {
            container.id.as_str()
        },
    )
}
fn work_key<'a>(
    source: &'a ApplicationReferenceSource,
    container: &'a ContainerInfo,
) -> WorkKey<'a> {
    WorkKey {
        kind: &source.kind,
        engine: if source.kind == "mounted_json" {
            ""
        } else {
            &source.engine_id
        },
        target: if source.kind == "mounted_json" {
            source.path.as_deref().unwrap_or_default()
        } else {
            &container.id
        },
    }
}
fn network_index(networks: &[NetworkInfo]) -> HashMap<(String, String), Vec<&NetworkInfo>> {
    let mut index = HashMap::new();
    for network in networks {
        index
            .entry((
                network.host_id.as_deref().unwrap_or("local").to_owned(),
                network.name.clone(),
            ))
            .or_insert_with(Vec::new)
            .push(network);
    }
    index
}
fn target_index(containers: &[ContainerInfo]) -> HashMap<(String, String), Vec<&ContainerInfo>> {
    let mut index = HashMap::new();
    for container in containers {
        index
            .entry((
                container.host_id.as_deref().unwrap_or("local").to_owned(),
                container.name.clone(),
            ))
            .or_insert_with(Vec::new)
            .push(container);
    }
    index
}
enum MountReadError {
    Unavailable,
    Invalid,
}
fn read_mounted_json(path: &Path) -> Result<serde_json::Value, MountReadError> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    let mut file = options
        .open(path)
        .map_err(|_| MountReadError::Unavailable)?;
    let metadata = file.metadata().map_err(|_| MountReadError::Unavailable)?;
    if !metadata.is_file() || metadata.len() > MAX_MOUNTED_JSON_BYTES {
        return Err(MountReadError::Invalid);
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    if file
        .by_ref()
        .take(MAX_MOUNTED_JSON_BYTES + 1)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return Err(MountReadError::Unavailable);
    }
    if bytes.len() as u64 > MAX_MOUNTED_JSON_BYTES {
        return Err(MountReadError::Invalid);
    }
    serde_json::from_slice(&bytes).map_err(|_| MountReadError::Invalid)
}
fn parse_provider_value(raw: &str) -> Option<(String, u16)> {
    if let Ok(url) = url::Url::parse(raw)
        && matches!(url.scheme(), "http" | "https" | "postgresql" | "redis")
    {
        let default = match url.scheme() {
            "http" => 80,
            "https" => 443,
            "postgresql" => 5432,
            "redis" => 6379,
            _ => return None,
        };
        let host = match url.host()? {
            url::Host::Domain(host) => normalize_host(host),
            url::Host::Ipv4(host) => host.to_string(),
            url::Host::Ipv6(host) => host.to_string(),
        };
        if !valid_reference_host_local(&host) {
            return None;
        }
        let port = url.port().unwrap_or(default);
        return (port > 0).then_some((host, port));
    }
    if raw.contains("://") {
        return None;
    }
    let (host, port) = if raw.starts_with('[') {
        let close = raw.find(']')?;
        if raw.as_bytes().get(close + 1) != Some(&b':') {
            return None;
        }
        (&raw[1..close], &raw[close + 2..])
    } else {
        raw.rsplit_once(':')?
    };
    if !raw.starts_with('[') && host.contains(':') {
        return None;
    }
    let host = normalize_host(host);
    let port = port.parse::<u16>().ok().filter(|port| *port > 0)?;
    valid_reference_host_local(&host).then_some((host, port))
}
fn normalize_host(host: &str) -> String {
    host.parse::<IpAddr>()
        .map(|ip| ip.to_string())
        .unwrap_or_else(|_| host.trim_end_matches('.').to_ascii_lowercase())
}
fn valid_reference_host_local(host: &str) -> bool {
    if host.parse::<IpAddr>().is_ok() {
        return true;
    }
    !host.is_empty()
        && host.len() <= 253
        && host.is_ascii()
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label.as_bytes()[0].is_ascii_alphanumeric()
                && label.as_bytes()[label.len() - 1].is_ascii_alphanumeric()
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

#[cfg(test)]
mod inference_value_tests {
    use super::*;

    #[test]
    fn provider_value_secret_bearing_supported_url_reduces_to_host_and_port() {
        // GIVEN one supported database URL containing userinfo, path, and query data
        let raw = "postgresql://operator:sensitive@DB.internal:5432/catalog?password=hidden";
        // WHEN the provider value is normalized
        let parsed = parse_provider_value(raw);
        // THEN only a normalized host and TCP port survive
        assert_eq!(parsed, Some(("db.internal".into(), 5432)));
        assert!(!format!("{parsed:?}").contains("sensitive"));
        assert!(!format!("{parsed:?}").contains("hidden"));
    }

    #[test]
    fn provider_value_supported_defaults_and_literal_authorities_parse() {
        // GIVEN supported URLs with omitted ports and a literal bracketed IPv6 authority
        // WHEN values are reduced to endpoint evidence
        // THEN protocol defaults and explicit TCP ports are used
        assert_eq!(
            parse_provider_value("https://cache.example/path"),
            Some(("cache.example".into(), 443))
        );
        assert_eq!(
            parse_provider_value("redis://cache.example/0"),
            Some(("cache.example".into(), 6379))
        );
        assert_eq!(
            parse_provider_value("[2001:db8::1]:7777"),
            Some(("2001:db8::1".into(), 7777))
        );
        assert_eq!(parse_provider_value("mysql://db.example"), None);
    }
}
