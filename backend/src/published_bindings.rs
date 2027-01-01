//! Conservative lookup of external ingress targets in Docker published ports.
use std::{collections::HashMap, net::IpAddr};

use crate::{
    docker::{ContainerInfo, EngineStatus},
    proxy_routes::{ProxyRouteBackend, PublishedBindingEvidence},
};

pub(crate) enum Lookup {
    NotFound,
    Unavailable,
    Ambiguous,
    Resolved(ProxyRouteBackend),
}

pub(crate) struct PublishedBindingIndex<'a> {
    engines_by_address: HashMap<IpAddr, Vec<&'a EngineStatus>>,
    containers_by_engine: HashMap<&'a str, Vec<&'a ContainerInfo>>,
    single_engine: bool,
}

impl<'a> PublishedBindingIndex<'a> {
    pub(crate) fn new(engines: &'a [EngineStatus], containers: &'a [ContainerInfo]) -> Self {
        let mut engines_by_address: HashMap<IpAddr, Vec<&EngineStatus>> = HashMap::new();
        for engine in engines {
            if let Some(address) = engine.lan_address.as_deref().and_then(parse_usable) {
                engines_by_address.entry(address).or_default().push(engine);
            }
        }
        let mut containers_by_engine: HashMap<&str, Vec<&ContainerInfo>> = HashMap::new();
        for container in containers {
            containers_by_engine
                .entry(container.host_id.as_deref().unwrap_or(""))
                .or_default()
                .push(container);
        }
        Self {
            engines_by_address,
            containers_by_engine,
            single_engine: engines.len() == 1,
        }
    }

    pub(crate) fn lookup(&self, host: &str, port: u16) -> Lookup {
        let Some(target) = parse_usable(host) else {
            return Lookup::NotFound;
        };
        let matching = self
            .engines_by_address
            .get(&target)
            .map(Vec::as_slice)
            .unwrap_or_default();
        if matching.len() > 1 {
            return Lookup::Ambiguous;
        }
        let Some(engine) = matching.first() else {
            return Lookup::NotFound;
        };
        if !engine.online {
            return Lookup::Unavailable;
        }
        let mut owners: Vec<_> = self
            .containers_by_engine
            .get(engine.id.as_str())
            .into_iter()
            .flatten()
            .copied()
            .collect();
        if self.single_engine {
            owners.extend(
                self.containers_by_engine
                    .get("")
                    .into_iter()
                    .flatten()
                    .copied(),
            );
        }
        owners.retain(|container| {
            matches!(container.state.as_deref(), Some("running" | "paused"))
                && container.ports.iter().any(|binding| {
                    binding.public == Some(port)
                        && binding.protocol.eq_ignore_ascii_case("tcp")
                        && binding_matches(binding.host_ip.as_deref(), target)
                })
        });
        let Some(container) = owners.first() else {
            return Lookup::NotFound;
        };
        if owners.iter().any(|owner| owner.id != container.id) {
            return Lookup::Ambiguous;
        }
        let bindings: Vec<_> = owners
            .iter()
            .flat_map(|owner| &owner.ports)
            .filter(|binding| {
                binding.public == Some(port)
                    && binding.protocol.eq_ignore_ascii_case("tcp")
                    && binding_matches(binding.host_ip.as_deref(), target)
            })
            .collect();
        let private_ports: std::collections::HashSet<_> =
            bindings.iter().map(|binding| binding.private).collect();
        if private_ports.len() != 1 {
            return Lookup::Ambiguous;
        }
        if owners
            .iter()
            .any(|owner| owner.state.as_deref() != Some("running"))
        {
            return Lookup::Unavailable;
        }
        let private_port = *private_ports.iter().next().unwrap_or(&0);
        let exact = bindings
            .iter()
            .any(|binding| binding.host_ip.as_deref().and_then(parse_usable) == Some(target));
        let host_ip = if exact {
            target.to_string()
        } else if target.is_ipv4() {
            "0.0.0.0".into()
        } else {
            "::".into()
        };
        Lookup::Resolved(ProxyRouteBackend {
            engine_id: engine.id.clone(),
            container_id: container.id.clone(),
            container_name: container.name.clone(),
            network_id: None,
            match_kind: "published_host_binding".into(),
            binding: Some(PublishedBindingEvidence {
                host_ip,
                published_port: port,
                private_port,
                bind_kind: if exact { "exact" } else { "wildcard" }.into(),
            }),
        })
    }
}

/// Match an external literal upstream to one configured Engine and one TCP binding.
fn parse_usable(value: &str) -> Option<IpAddr> {
    if value.contains('%') {
        return None;
    }
    let address = value.parse::<IpAddr>().ok()?;
    let address = match address {
        IpAddr::V6(ip) => ip
            .to_ipv4_mapped()
            .map(IpAddr::V4)
            .unwrap_or(IpAddr::V6(ip)),
        other => other,
    };
    match address {
        IpAddr::V4(ip)
            if ip.is_unspecified()
                || ip.is_loopback()
                || ip.is_link_local()
                || ip.is_multicast() =>
        {
            None
        }
        IpAddr::V6(ip)
            if ip.is_unspecified()
                || ip.is_loopback()
                || ip.is_multicast()
                || (ip.segments()[0] & 0xffc0) == 0xfe80 =>
        {
            None
        }
        _ => Some(address),
    }
}

fn binding_matches(host: Option<&str>, target: IpAddr) -> bool {
    let Some(host) = host else {
        return false;
    };
    if host.contains('%') {
        return false;
    }
    if host == "0.0.0.0" {
        return target.is_ipv4();
    }
    if host == "::" {
        return target.is_ipv6();
    }
    parse_usable(host) == Some(target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::docker::{ContainerInfo, PortInfo};

    fn engine(online: bool, address: &str) -> EngineStatus {
        EngineStatus {
            id: "remote".into(),
            name: "Remote".into(),
            online,
            lan_address: Some(address.into()),
            lan_subnets: Vec::new(),
            last_successful_refresh: None,
        }
    }

    fn container(bindings: Vec<(&str, u16, u16, &str)>, state: &str) -> ContainerInfo {
        ContainerInfo {
            host_id: Some("remote".into()),
            id: "remote:abc".into(),
            name: "service".into(),
            image: "image".into(),
            compose_project: Some("same-project".into()),
            compose_service: Some("same-service".into()),
            proxy_labels: HashMap::new(),
            application_references: Vec::new(),
            application_reference_errors: Vec::new(),
            application_reference_limit: false,
            compose_oneoff: false,
            status: state.into(),
            state: Some(state.into()),
            health: None,
            network_mode: None,
            created: 0,
            ports: bindings
                .into_iter()
                .map(|(host_ip, published, private, protocol)| PortInfo {
                    private,
                    public: Some(published),
                    protocol: protocol.into(),
                    host_ip: Some(host_ip.into()),
                })
                .collect(),
            networks: HashMap::new(),
            mounts: Vec::new(),
        }
    }

    #[test]
    fn lookup_published_binding_exact_and_wildcard_resolve_private_port() {
        // GIVEN one current Engine and one running container with a TCP publish
        let engines = [engine(true, "192.0.2.9")];
        let containers = [container(vec![("0.0.0.0", 18096, 80, "tcp")], "running")];
        let index = PublishedBindingIndex::new(&engines, &containers);
        // WHEN its configured address and published port are looked up
        let Lookup::Resolved(backend) = index.lookup("192.0.2.9", 18096) else {
            panic!("expected unique published binding");
        };
        // THEN wildcard evidence points to the distinct private port
        assert_eq!(backend.container_id, "remote:abc");
        assert_eq!(
            backend.binding.as_ref().map(|binding| binding.private_port),
            Some(80)
        );
        assert_eq!(
            backend
                .binding
                .as_ref()
                .map(|binding| binding.bind_kind.as_str()),
            Some("wildcard")
        );
    }

    #[test]
    fn lookup_published_binding_wrong_family_and_udp_do_not_resolve() {
        // GIVEN a target with only UDP metadata and an IPv4 wildcard bind
        let engines = [engine(true, "192.0.2.9")];
        let containers = [container(vec![("0.0.0.0", 18096, 80, "udp")], "running")];
        let index = PublishedBindingIndex::new(&engines, &containers);
        // WHEN the published port is looked up
        let result = index.lookup("192.0.2.9", 18096);
        // THEN no TCP backend evidence is returned
        assert!(matches!(result, Lookup::NotFound));
    }

    #[test]
    fn lookup_published_binding_ipv6_exact_precedes_equivalent_wildcard() {
        // GIVEN one IPv6 Engine and equivalent exact and wildcard TCP rows
        let engines = [engine(true, "2001:db8::9")];
        let containers = [container(
            vec![
                ("::", 18443, 443, "tcp"),
                ("2001:db8::9", 18443, 443, "tcp"),
            ],
            "running",
        )];
        let index = PublishedBindingIndex::new(&engines, &containers);
        // WHEN its configured address and port are looked up
        let Lookup::Resolved(backend) = index.lookup("2001:db8::9", 18443) else {
            panic!("expected exact IPv6 binding");
        };
        // THEN exact evidence takes precedence over an equivalent wildcard
        assert_eq!(
            backend
                .binding
                .as_ref()
                .map(|binding| binding.bind_kind.as_str()),
            Some("exact")
        );
        assert_eq!(
            backend
                .binding
                .as_ref()
                .map(|binding| binding.host_ip.as_str()),
            Some("2001:db8::9")
        );
    }

    #[test]
    fn lookup_published_binding_mismatched_interface_does_not_resolve() {
        // GIVEN a running owner bound to a different specific host address
        let engines = [engine(true, "192.0.2.9")];
        let containers = [container(
            vec![("192.0.2.10", 18443, 443, "tcp")],
            "running",
        )];
        let index = PublishedBindingIndex::new(&engines, &containers);
        // WHEN the configured Engine address is looked up
        let result = index.lookup("192.0.2.9", 18443);
        // THEN the interface mismatch supplies no evidence
        assert!(matches!(result, Lookup::NotFound));
    }

    #[test]
    fn lookup_published_binding_running_and_paused_owners_are_ambiguous() {
        // GIVEN two distinct owners, including a paused owner
        let engines = [engine(true, "192.0.2.9")];
        let containers = [
            container(vec![("0.0.0.0", 18443, 443, "tcp")], "running"),
            ContainerInfo {
                id: "remote:def".into(),
                name: "other".into(),
                ..container(vec![("0.0.0.0", 18443, 8443, "tcp")], "paused")
            },
        ];
        let index = PublishedBindingIndex::new(&engines, &containers);
        // WHEN the shared published address and port are looked up
        let result = index.lookup("192.0.2.9", 18443);
        // THEN paused ownership still contributes to ambiguity
        assert!(matches!(result, Lookup::Ambiguous));
    }

    #[test]
    fn lookup_published_binding_conflicting_rows_for_one_owner_are_ambiguous() {
        // GIVEN two records for one container with conflicting private ports
        let engines = [engine(true, "192.0.2.9")];
        let containers = [
            container(vec![("0.0.0.0", 18443, 443, "tcp")], "running"),
            container(vec![("192.0.2.9", 18443, 8443, "tcp")], "running"),
        ];
        let index = PublishedBindingIndex::new(&engines, &containers);

        // WHEN both bindings match the upstream
        let result = index.lookup("192.0.2.9", 18443);

        // THEN the exact bind cannot override conflicting port metadata
        assert!(matches!(result, Lookup::Ambiguous));
    }

    #[test]
    fn lookup_published_binding_offline_duplicate_engine_address_is_ambiguous() {
        // GIVEN an online Engine and an offline peer with the same normalized address
        let engines = [
            engine(true, "192.0.2.9"),
            EngineStatus {
                id: "offline".into(),
                ..engine(false, "::ffff:192.0.2.9")
            },
        ];
        let containers = [container(vec![("0.0.0.0", 18443, 443, "tcp")], "running")];
        let index = PublishedBindingIndex::new(&engines, &containers);

        // WHEN the shared address is looked up
        let result = index.lookup("192.0.2.9", 18443);

        // THEN the offline peer still makes Engine ownership ambiguous
        assert!(matches!(result, Lookup::Ambiguous));
    }
}
