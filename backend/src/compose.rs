//! Bounded parsing of explicitly configured, pre-resolved Compose service lists.
use std::{collections::HashSet, fs::OpenOptions, io::Read, path::Path};

use serde::Serialize;
use yaml_rust2::parser::{Event, EventReceiver, Parser};

use crate::{config::ComposeSource, docker::ContainerInfo};

const MAX_SOURCES: usize = 32;
const MAX_SOURCE_BYTES: u64 = 1024 * 1024;
type ServiceDependency = (String, Option<String>, bool);
type ParsedService = (String, Vec<String>, Vec<ServiceDependency>);

/// A Compose service which has no matching Docker container in this snapshot.
#[derive(Debug, Clone, Serialize)]
pub struct PlannedService {
    pub id: String,
    pub host_id: String,
    pub project: String,
    pub service: String,
    pub profiles: Vec<String>,
    pub profile_state: &'static str,
    pub source: String,
}

/// A source-specific diagnostic; valid Docker inventory remains available.
#[derive(Debug, Clone, Serialize)]
pub struct ComposeDiagnostic {
    pub host_id: Option<String>,
    pub project: String,
    pub source: String,
    pub error: String,
}

/// A configured service dependency scoped to one Docker Engine and Compose project.
#[derive(Debug, Clone, Serialize)]
pub struct ComposeDependency {
    pub host_id: String,
    pub project: String,
    pub source: String,
    pub source_service: String,
    pub target_service: String,
    pub condition: Option<String>,
}

/// Parse and reconcile configured files against a complete Docker container inventory.
pub fn planned_services(
    sources: &[ComposeSource],
    containers: &[ContainerInfo],
    online_host_ids: &HashSet<String>,
) -> (
    Vec<PlannedService>,
    Vec<ComposeDependency>,
    Vec<ComposeDiagnostic>,
) {
    let mut planned = Vec::new();
    let mut dependencies = Vec::new();
    let mut diagnostics = Vec::new();
    let mut configured_projects = HashSet::new();
    let identities: HashSet<(&str, &str, &str)> = containers
        .iter()
        .filter_map(|container| {
            if container.compose_oneoff {
                return None;
            }
            Some((
                container.host_id.as_deref()?,
                container.compose_project.as_deref()?,
                container.compose_service.as_deref()?,
            ))
        })
        .collect();
    if sources.len() > MAX_SOURCES {
        diagnostics.push(ComposeDiagnostic {
            project: String::new(),
            host_id: None,
            source: String::new(),
            error: format!("too many Compose sources (maximum {MAX_SOURCES})"),
        });
        return (planned, dependencies, diagnostics);
    }
    for source in sources {
        let host_id = source.host_id.as_deref().unwrap_or("local");
        if !configured_projects.insert((host_id, source.project.as_str())) {
            diagnostics.push(ComposeDiagnostic {
                host_id: Some(host_id.to_owned()),
                project: source.project.clone(),
                source: source.path.clone(),
                error: "duplicate Compose source project".into(),
            });
            continue;
        }
        if !online_host_ids.contains(host_id) {
            diagnostics.push(ComposeDiagnostic {
                host_id: Some(host_id.to_owned()),
                project: source.project.clone(),
                source: source.path.clone(),
                error: "Docker Engine is offline; planned services are withheld until its inventory is available".into(),
            });
            continue;
        }
        let result = read_source(source);
        match result {
            Ok(services) => {
                for (service, profiles, service_dependencies) in services {
                    dependencies.extend(service_dependencies.into_iter().map(
                        |(dependency, condition, _required)| ComposeDependency {
                            host_id: host_id.to_owned(),
                            project: source.project.clone(),
                            source: source.path.clone(),
                            source_service: service.clone(),
                            target_service: dependency,
                            condition,
                        },
                    ));
                    let exists =
                        identities.contains(&(host_id, source.project.as_str(), service.as_str()));
                    if !exists {
                        let active = profiles.iter().any(|profile| {
                            source.active_profiles.contains(profile)
                                || source.active_profiles.iter().any(|value| value == "*")
                        });
                        let profile_state = if profiles.is_empty() {
                            "default"
                        } else if active {
                            "active"
                        } else {
                            "inactive"
                        };
                        planned.push(PlannedService {
                            id: serde_json::json!([host_id, source.project, service]).to_string(),
                            host_id: host_id.to_owned(),
                            project: source.project.clone(),
                            service,
                            profiles,
                            profile_state,
                            source: source.path.clone(),
                        });
                    }
                }
            }
            Err(error) => diagnostics.push(ComposeDiagnostic {
                host_id: Some(host_id.to_owned()),
                project: source.project.clone(),
                source: source.path.clone(),
                error,
            }),
        }
    }
    planned.sort_by(|a, b| {
        (&a.host_id, &a.project, &a.service).cmp(&(&b.host_id, &b.project, &b.service))
    });
    dependencies.sort_by(|left, right| {
        (
            &left.host_id,
            &left.project,
            &left.source_service,
            &left.target_service,
        )
            .cmp(&(
                &right.host_id,
                &right.project,
                &right.source_service,
                &right.target_service,
            ))
    });
    (planned, dependencies, diagnostics)
}

fn read_source(source: &ComposeSource) -> Result<Vec<ParsedService>, String> {
    let path = Path::new(&source.path);
    let mut contents = Vec::new();
    open_regular_file(path)
        .map_err(|error| format!("cannot read source: {error}"))?
        .take(MAX_SOURCE_BYTES + 1)
        .read_to_end(&mut contents)
        .map_err(|error| format!("cannot read source: {error}"))?;
    if contents.len() as u64 > MAX_SOURCE_BYTES {
        return Err(format!("source exceeds {MAX_SOURCE_BYTES} byte limit"));
    }
    let contents =
        std::str::from_utf8(&contents).map_err(|error| format!("source is not UTF-8: {error}"))?;
    if yaml_has_anchors_or_aliases(contents)? {
        return Err(
            "unsupported YAML anchors or aliases; provide a pre-resolved Compose file".into(),
        );
    }
    let mut document: serde_yaml::Mapping = serde_yaml::from_str(contents)
        .map_err(|error| format!("invalid YAML or unsupported Compose model: {error}"))?;
    if document.contains_key("include") {
        return Err("unsupported Compose include; provide a pre-resolved Compose file".into());
    }
    if document.contains_key("<<") {
        return Err("unsupported YAML merge; provide a pre-resolved Compose file".into());
    }
    let services = document
        .remove("services")
        .ok_or_else(|| "unsupported Compose input: expected a services mapping".to_string())?;
    let serde_yaml::Value::Mapping(services) = services else {
        return Err("unsupported Compose input: expected a services mapping".into());
    };
    let mut result = Vec::with_capacity(services.len());
    for (name, definition) in services {
        let name = name.as_str().ok_or_else(|| {
            "unsupported Compose input: service names must be strings".to_string()
        })?;
        reject_interpolation(name)?;
        if name == "<<" || !valid_compose_identifier(name) {
            return Err(format!("unsupported Compose service identifier {name:?}"));
        }
        let serde_yaml::Value::Mapping(mut definition) = definition else {
            return Err(format!("unsupported service {name}: expected a mapping"));
        };
        if definition.remove("extends").is_some() {
            return Err(format!(
                "unsupported service {name}: extends requires a pre-resolved Compose file"
            ));
        }
        if definition.remove("<<").is_some() {
            return Err(format!(
                "unsupported service {name}: YAML merge keys require a pre-resolved Compose file"
            ));
        }
        let profiles = definition
            .remove("profiles")
            .map(serde_yaml::from_value::<Vec<String>>)
            .transpose()
            .map_err(|error| format!("unsupported service {name}: invalid profiles: {error}"))?
            .unwrap_or_default();
        let dependencies = definition
            .remove("depends_on")
            .map(parse_dependencies)
            .transpose()
            .map_err(|error| format!("unsupported service {name}: invalid depends_on: {error}"))?
            .unwrap_or_default();
        let mut dependencies = dependencies;
        for (dependency, condition, _) in &dependencies {
            reject_interpolation(dependency)?;
            if !valid_compose_identifier(dependency) {
                return Err(format!(
                    "unsupported dependency service identifier {dependency:?}"
                ));
            }
            if let Some(condition) = condition {
                reject_interpolation(condition)?;
            }
        }
        dependencies.sort_by(|left, right| left.0.cmp(&right.0));
        dependencies.dedup_by(|left, right| left.0 == right.0);
        for profile in &profiles {
            reject_interpolation(profile)?;
            if !valid_compose_identifier(profile) {
                return Err(format!(
                    "unsupported Compose profile identifier {profile:?}"
                ));
            }
        }
        result.push((name.to_owned(), profiles, dependencies));
    }
    let service_names: HashSet<&str> = result.iter().map(|(name, _, _)| name.as_str()).collect();
    for (service, _, dependencies) in &result {
        if let Some((missing, _, _)) = dependencies.iter().find(|(dependency, _, required)| {
            *required && !service_names.contains(dependency.as_str())
        }) {
            return Err(format!(
                "unsupported dependency in service {service}: service {missing} is not defined"
            ));
        }
    }
    Ok(result)
}

fn parse_dependencies(value: serde_yaml::Value) -> Result<Vec<ServiceDependency>, String> {
    match value {
        serde_yaml::Value::Sequence(names) => names
            .into_iter()
            .map(|name| {
                let name = name
                    .as_str()
                    .ok_or_else(|| "short-form dependencies must be service names".to_string())?;
                Ok((name.to_owned(), None, true))
            })
            .collect(),
        serde_yaml::Value::Mapping(entries) => entries
            .into_iter()
            .map(|(name, options)| {
                let name = name
                    .as_str()
                    .ok_or_else(|| "dependency names must be strings".to_string())?
                    .to_owned();
                let options = match options {
                    serde_yaml::Value::Mapping(options) => options,
                    _ => return Err(format!("options for dependency {name} must be a mapping")),
                };
                let condition = options
                    .get("condition")
                    .map(|value| serde_yaml::from_value::<String>(value.clone()))
                    .transpose()
                    .map_err(|error| format!("invalid condition for {name}: {error}"))?;
                if condition.as_deref().is_some_and(|condition| {
                    !matches!(
                        condition,
                        "service_started" | "service_healthy" | "service_completed_successfully"
                    )
                }) {
                    return Err(format!(
                        "unsupported Compose dependency condition for {name}"
                    ));
                }
                let required = options
                    .get("required")
                    .map(|value| serde_yaml::from_value::<bool>(value.clone()))
                    .transpose()
                    .map_err(|error| format!("invalid required flag for {name}: {error}"))?
                    .unwrap_or(true);
                Ok((name, condition, required))
            })
            .collect(),
        _ => Err("depends_on must be a list or mapping".into()),
    }
}

fn reject_interpolation(value: &str) -> Result<(), String> {
    if value.contains('$') {
        Err("unsupported Compose interpolation; provide a pre-resolved file".into())
    } else {
        Ok(())
    }
}

fn valid_compose_identifier(value: &str) -> bool {
    !value.is_empty()
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

#[cfg(unix)]
fn open_regular_file(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "source is not a regular file",
        ));
    }
    Ok(file)
}

#[cfg(not(unix))]
fn open_regular_file(path: &Path) -> std::io::Result<std::fs::File> {
    let file = OpenOptions::new().read(true).open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "source is not a regular file",
        ));
    }
    Ok(file)
}

fn yaml_has_anchors_or_aliases(input: &str) -> Result<bool, String> {
    struct AnchorDetector(bool);
    impl EventReceiver for AnchorDetector {
        fn on_event(&mut self, event: Event) {
            match event {
                Event::Alias(_) => self.0 = true,
                Event::Scalar(_, _, anchor, _)
                | Event::SequenceStart(anchor, _)
                | Event::MappingStart(anchor, _)
                    if anchor != 0 =>
                {
                    self.0 = true
                }
                _ => {}
            }
        }
    }
    let mut parser = Parser::new_from_str(input);
    let mut detector = AnchorDetector(false);
    parser
        .load(&mut detector, false)
        .map_err(|error| format!("invalid YAML: {error}"))?;
    Ok(detector.0)
}
