//! Bounded contract for externally produced host listener observations.

use std::{
    collections::{HashMap, HashSet},
    fs::OpenOptions,
    io::Read,
    net::IpAddr,
    path::Path,
};

use serde::{Deserialize, Serialize};

pub const SNAPSHOT_LIMIT: u64 = 256 * 1024;
const MAX_AGE_SECONDS: i64 = 120;
const MAX_FUTURE_SECONDS: i64 = 30;

#[derive(Debug, Clone, Serialize)]
pub struct ListenerSourceStatus {
    pub engine_id: String,
    pub state: &'static str,
    pub provenance: &'static str,
    pub sampled_at: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct HostListener {
    pub engine_id: String,
    pub container_id: Option<String>,
    pub container_name: Option<String>,
    pub protocol: String,
    pub socket_state: Option<String>,
    pub address: Option<String>,
    pub address_family: Option<String>,
    pub port: u16,
    pub provenance: &'static str,
    pub attribution: &'static str,
    pub sampled_at: Option<String>,
    pub description: Option<String>,
    #[serde(skip)]
    pub(crate) observed_container_started_at: Option<String>,
    #[serde(skip)]
    pub(crate) observer_process_identity: Option<(u32, String, i128, Option<String>)>,
}

#[derive(Debug, Deserialize)]
struct Snapshot {
    schema_version: u32,
    engine_id: String,
    generated_at: String,
    status: String,
    listeners: Vec<SnapshotListener>,
}

#[derive(Debug, Deserialize)]
struct SnapshotListener {
    container_id: Option<String>,
    container_started_at: Option<String>,
    pid: u32,
    process_started_at: String,
    namespace_id: String,
    protocol: String,
    address: String,
    address_family: String,
    port: u16,
    socket_state: String,
}

fn valid_timestamp(value: &str) -> Option<time::OffsetDateTime> {
    time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339).ok()
}

fn unavailable(engine_id: &str) -> (ListenerSourceStatus, Vec<HostListener>) {
    (
        ListenerSourceStatus {
            engine_id: engine_id.to_owned(),
            state: "unavailable",
            provenance: "observer",
            sampled_at: None,
        },
        Vec::new(),
    )
}

/// Read and validate one atomic snapshot. Oversized, stale, malformed, or mismatched files are unavailable.
pub fn collect(path: &Path, engine_id: &str) -> (ListenerSourceStatus, Vec<HostListener>) {
    collect_for_engines(path, engine_id, &[engine_id])
}

/// Read a snapshot whose source may use a compatibility alias for the actual Engine ID.
pub fn collect_for_engines(
    path: &Path,
    engine_id: &str,
    accepted_engine_ids: &[&str],
) -> (ListenerSourceStatus, Vec<HostListener>) {
    let Ok(path_metadata) = std::fs::symlink_metadata(path) else {
        return unavailable(engine_id);
    };
    if !path_metadata.file_type().is_file() {
        return unavailable(engine_id);
    }
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open(path)
    };
    #[cfg(not(unix))]
    let file = OpenOptions::new().read(true).open(path);
    let Ok(file) = file else {
        return unavailable(engine_id);
    };
    let Ok(metadata) = file.metadata() else {
        return unavailable(engine_id);
    };
    if !metadata.is_file() || metadata.len() == 0 || metadata.len() > SNAPSHOT_LIMIT {
        return unavailable(engine_id);
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    if file
        .take(SNAPSHOT_LIMIT + 1)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() as u64 > SNAPSHOT_LIMIT
    {
        return unavailable(engine_id);
    }
    let Ok(snapshot) = serde_json::from_slice::<Snapshot>(&bytes) else {
        return unavailable(engine_id);
    };
    if snapshot.schema_version != 1
        || !accepted_engine_ids.contains(&snapshot.engine_id.as_str())
        || snapshot.listeners.len() > 1024
    {
        return unavailable(engine_id);
    }
    let Some(generated) = valid_timestamp(&snapshot.generated_at) else {
        return unavailable(engine_id);
    };
    let age = time::OffsetDateTime::now_utc() - generated;
    if age > time::Duration::seconds(MAX_AGE_SECONDS)
        || age < time::Duration::seconds(-MAX_FUTURE_SECONDS)
    {
        return unavailable(engine_id);
    }
    if !matches!(snapshot.status.as_str(), "available" | "unavailable") {
        return unavailable(engine_id);
    }
    let sampled_at = generated
        .format(&time::format_description::well_known::Rfc3339)
        .ok();
    if snapshot.status == "unavailable" {
        return (
            ListenerSourceStatus {
                engine_id: engine_id.into(),
                state: "unavailable",
                provenance: "observer",
                sampled_at,
            },
            Vec::new(),
        );
    }
    let mut records = Vec::with_capacity(snapshot.listeners.len());
    for item in snapshot.listeners {
        let Ok(address) = item.address.parse::<IpAddr>() else {
            return unavailable(engine_id);
        };
        let family_matches = matches!(
            (address, item.address_family.as_str()),
            (IpAddr::V4(_), "ipv4") | (IpAddr::V6(_), "ipv6")
        );
        let process_started = valid_timestamp(&item.process_started_at);
        let timestamp = process_started
            .as_ref()
            .is_some_and(|started| *started <= generated);
        let valid_owner_id = item.container_id.as_deref().is_none_or(|id| {
            id.len() == 64
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        });
        let claimed_owner = item.container_id.as_deref().filter(|_| valid_owner_id);
        let container_started = item
            .container_started_at
            .as_deref()
            .and_then(valid_timestamp);
        let lifecycle = if claimed_owner.is_some() {
            container_started.is_some_and(|started| started <= generated)
        } else {
            item.container_started_at.is_none()
        };
        let process_started_after_container = match (
            claimed_owner,
            container_started.as_ref(),
            process_started.as_ref(),
        ) {
            (Some(_), Some(container_started), Some(process_started)) => {
                *process_started >= *container_started - time::Duration::seconds(1)
            }
            (None, None, Some(_)) => true,
            _ => false,
        };
        let owner = claimed_owner.filter(|_| process_started_after_container);
        let valid = item.pid > 0
            && !item.namespace_id.is_empty()
            && item.namespace_id.len() <= 128
            && family_matches
            && timestamp
            && lifecycle
            && valid_owner_id
            && matches!(
                (item.protocol.as_str(), item.socket_state.as_str()),
                ("tcp", "tcp_listen") | ("udp", "udp_bound")
            )
            && item.port > 0;
        if !valid {
            return unavailable(engine_id);
        }
        records.push(HostListener {
            engine_id: engine_id.into(),
            container_id: owner.map(str::to_owned),
            container_name: None,
            protocol: item.protocol,
            address: Some(address.to_string()),
            address_family: Some(item.address_family),
            socket_state: Some(item.socket_state),
            port: item.port,
            provenance: "observed",
            attribution: "unknown",
            sampled_at: sampled_at.clone(),
            description: None,
            observed_container_started_at: item.container_started_at,
            observer_process_identity: Some((
                item.pid,
                item.namespace_id,
                process_started.map_or(0, |started| started.unix_timestamp_nanos()),
                owner.map(str::to_owned),
            )),
        });
    }
    let mut duplicate_tuple_owners = HashSet::new();
    let mut duplicate_records = HashSet::new();
    let mut tuples = HashMap::new();
    let mut process_owners = HashMap::new();
    let mut conflicting_processes = HashSet::new();
    for (index, record) in records.iter().enumerate() {
        let key = (record.protocol.clone(), record.address.clone(), record.port);
        if let Some(previous) = tuples.insert(key, index) {
            let previous_identity = records[previous].observer_process_identity.as_ref();
            let current_identity = record.observer_process_identity.as_ref();
            if previous_identity == current_identity
                && current_identity.is_some_and(|(_, _, _, owner)| owner.is_some())
            {
                duplicate_records.insert(index);
            } else {
                duplicate_tuple_owners.insert(previous);
                duplicate_tuple_owners.insert(index);
            }
        }
        if let Some((pid, namespace, started, owner)) = &record.observer_process_identity {
            let key = (*pid, namespace.clone());
            let identity = (*started, owner.clone());
            if let Some(previous_identity) = process_owners.get(&key) {
                if previous_identity != &identity {
                    conflicting_processes.insert(key);
                }
            } else {
                process_owners.insert(key, identity);
            }
        }
    }
    for (index, record) in records.iter().enumerate() {
        if record
            .observer_process_identity
            .as_ref()
            .is_some_and(|(pid, namespace, _, _)| {
                conflicting_processes.contains(&(*pid, namespace.clone()))
            })
        {
            duplicate_tuple_owners.insert(index);
        }
    }
    for index in duplicate_tuple_owners {
        records[index].container_id = None;
        records[index].attribution = "unknown";
    }
    records = records
        .into_iter()
        .enumerate()
        .filter_map(|(index, record)| (!duplicate_records.contains(&index)).then_some(record))
        .collect();
    let state = if records.iter().any(|record| record.container_id.is_none()) {
        "unknown"
    } else {
        "observed"
    };
    (
        ListenerSourceStatus {
            engine_id: engine_id.into(),
            state,
            provenance: "observer",
            sampled_at,
        },
        records,
    )
}
