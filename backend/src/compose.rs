//! Bounded parsing of explicitly configured, pre-resolved Compose service lists.
use std::{collections::HashSet, fs::OpenOptions, io::Read, path::Path};

use serde::Serialize;
use serde::{
    Deserialize, Deserializer,
    de::{IgnoredAny, MapAccess, Visitor},
};
use std::{fmt, marker::PhantomData};
use yaml_rust2::parser::{Event, EventReceiver, Parser};

use crate::{config::ComposeSource, docker::ContainerInfo};

const MAX_SOURCES: usize = 32;
const MAX_SOURCE_BYTES: u64 = 1024 * 1024;
type ServiceDependency = (String, Option<String>);
type ParsedService = (String, Vec<String>, Vec<ServiceDependency>);

/// A Compose service which has no matching Docker container in this snapshot.
#[derive(Debug, Clone, Serialize)]
pub struct PlannedService {
    pub id: String,
    pub project: String,
    pub service: String,
    pub profiles: Vec<String>,
    pub profile_state: &'static str,
    pub source: String,
}

/// A source-specific diagnostic; valid Docker inventory remains available.
#[derive(Debug, Clone, Serialize)]
pub struct ComposeDiagnostic {
    pub project: String,
    pub source: String,
    pub error: String,
}

/// A configured service dependency in one Compose project.
#[derive(Debug, Clone, Serialize)]
pub struct ComposeDependency {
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
) -> (
    Vec<PlannedService>,
    Vec<ComposeDependency>,
    Vec<ComposeDiagnostic>,
) {
    let mut planned = Vec::new();
    let mut diagnostics = Vec::new();
    let mut dependencies = Vec::new();
    let mut configured_projects = HashSet::new();
    let identities: HashSet<(String, String)> = containers
        .iter()
        .filter_map(|container| {
            Some((
                container.compose_project.clone()?,
                container.compose_service.clone()?,
            ))
        })
        .collect();
    if sources.len() > MAX_SOURCES {
        diagnostics.push(ComposeDiagnostic {
            project: String::new(),
            source: String::new(),
            error: format!("too many Compose sources (maximum {MAX_SOURCES})"),
        });
        return (planned, dependencies, diagnostics);
    }
    for source in sources {
        if !configured_projects.insert(source.project.as_str()) {
            diagnostics.push(ComposeDiagnostic {
                project: source.project.clone(),
                source: source.path.clone(),
                error: "duplicate Compose source project".into(),
            });
            continue;
        }
        let result = read_source(source);
        match result {
            Ok(services) => {
                for (service, profiles, service_dependencies) in services {
                    dependencies.extend(service_dependencies.into_iter().map(
                        |(dependency, condition)| ComposeDependency {
                            project: source.project.clone(),
                            source: source.path.clone(),
                            source_service: service.clone(),
                            target_service: dependency,
                            condition,
                        },
                    ));
                    let exists = identities.contains(&(source.project.clone(), service.clone()));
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
                            id: format!("{}:{}", source.project, service),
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
                project: source.project.clone(),
                source: source.path.clone(),
                error,
            }),
        }
    }
    planned.sort_by(|a, b| (&a.project, &a.service).cmp(&(&b.project, &b.service)));
    dependencies.sort_by(|a, b| {
        (&a.project, &a.source_service, &a.target_service).cmp(&(
            &b.project,
            &b.source_service,
            &b.target_service,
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
    let document: ComposeDocument = serde_yaml::from_str(contents)
        .map_err(|error| format!("invalid YAML or unsupported Compose model: {error}"))?;
    if document.has_include {
        return Err("unsupported Compose include; provide a pre-resolved Compose file".into());
    }
    if document.has_merge {
        return Err("unsupported YAML merge; provide a pre-resolved Compose file".into());
    }
    let services = document
        .services
        .ok_or_else(|| "unsupported Compose input: expected a services mapping".to_string())?;
    let mut result = Vec::with_capacity(services.len());
    for (name, definition) in services {
        reject_interpolation(&name)?;
        if name == "<<" || !valid_service_identifier(&name) {
            return Err(format!("unsupported Compose service identifier {name:?}"));
        }
        if definition.extends {
            return Err(format!(
                "unsupported service {name}: extends requires a pre-resolved Compose file"
            ));
        }
        if definition.merge {
            return Err(format!(
                "unsupported service {name}: YAML merge keys require a pre-resolved Compose file"
            ));
        }
        let profiles = definition.profiles.unwrap_or_default();
        for profile in &profiles {
            reject_interpolation(profile)?;
            if !valid_profile_identifier(profile) {
                return Err(format!(
                    "unsupported Compose profile identifier {profile:?}"
                ));
            }
        }
        let mut dependencies = definition.depends_on.unwrap_or_default();
        for (dependency, condition) in &dependencies {
            reject_interpolation(dependency)?;
            if let Some(condition) = condition {
                reject_interpolation(condition)?;
            }
            if !valid_service_identifier(dependency) {
                return Err(format!(
                    "unsupported dependency service identifier {dependency:?}"
                ));
            }
        }
        dependencies.sort_by(|a, b| a.0.cmp(&b.0));
        dependencies.dedup_by(|a, b| a.0 == b.0);
        result.push((name.to_owned(), profiles, dependencies));
    }
    let service_names: HashSet<&str> = result.iter().map(|(name, _, _)| name.as_str()).collect();
    for (service, _, dependencies) in &result {
        if let Some((missing, _)) = dependencies
            .iter()
            .find(|(dependency, _)| !service_names.contains(dependency.as_str()))
        {
            return Err(format!(
                "unsupported dependency in service {service}: service {missing} is not defined"
            ));
        }
    }
    Ok(result)
}

fn reject_interpolation(value: &str) -> Result<(), String> {
    if value.contains('$') {
        Err("unsupported Compose interpolation; provide a pre-resolved file".into())
    } else {
        Ok(())
    }
}

fn valid_service_identifier(value: &str) -> bool {
    !value.is_empty()
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

fn valid_profile_identifier(value: &str) -> bool {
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

struct ComposeDocument {
    services: Option<Vec<(String, ComposeService)>>,
    has_include: bool,
    has_merge: bool,
}

impl<'de> Deserialize<'de> for ComposeDocument {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct DocumentVisitor(PhantomData<()>);
        impl<'de> Visitor<'de> for DocumentVisitor {
            type Value = ComposeDocument;
            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a pre-resolved Compose mapping")
            }
            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let (mut services, mut has_include, mut has_merge) = (None, false, false);
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "services" => {
                            if services.is_some() {
                                return Err(serde::de::Error::custom("duplicate services mapping"));
                            }
                            services = Some(map.next_value::<ComposeServices>()?.0);
                        }
                        "include" => {
                            map.next_value::<IgnoredAny>()?;
                            has_include = true;
                        }
                        "<<" => {
                            map.next_value::<IgnoredAny>()?;
                            has_merge = true;
                        }
                        _ => {
                            map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(ComposeDocument {
                    services,
                    has_include,
                    has_merge,
                })
            }
        }
        deserializer.deserialize_map(DocumentVisitor(PhantomData))
    }
}

struct ComposeServices(Vec<(String, ComposeService)>);

impl<'de> Deserialize<'de> for ComposeServices {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ServicesVisitor(PhantomData<()>);
        impl<'de> Visitor<'de> for ServicesVisitor {
            type Value = ComposeServices;
            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a mapping of service identifiers to service mappings")
            }
            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut names = HashSet::new();
                let mut services = Vec::new();
                while let Some(name) = map.next_key::<String>()? {
                    if !names.insert(name.clone()) {
                        return Err(serde::de::Error::custom(format!(
                            "duplicate service key {name}"
                        )));
                    }
                    services.push((name, map.next_value::<ComposeService>()?));
                }
                Ok(ComposeServices(services))
            }
        }
        deserializer.deserialize_map(ServicesVisitor(PhantomData))
    }
}

struct ComposeService {
    profiles: Option<Vec<String>>,
    depends_on: Option<Vec<ServiceDependency>>,
    extends: bool,
    merge: bool,
}

impl<'de> Deserialize<'de> for ComposeService {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ServiceVisitor(PhantomData<()>);
        impl<'de> Visitor<'de> for ServiceVisitor {
            type Value = ComposeService;
            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a service mapping")
            }
            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let (mut profiles, mut depends_on, mut extends, mut merge) =
                    (None, None, false, false);
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "profiles" => {
                            if profiles.is_some() {
                                return Err(serde::de::Error::custom("duplicate profiles key"));
                            }
                            profiles = Some(map.next_value::<Vec<String>>()?);
                        }
                        "depends_on" => {
                            if depends_on.is_some() {
                                return Err(serde::de::Error::custom("duplicate depends_on key"));
                            }
                            depends_on = Some(map.next_value::<DependsOn>()?.0);
                        }
                        "extends" => {
                            map.next_value::<IgnoredAny>()?;
                            extends = true;
                        }
                        "<<" => {
                            map.next_value::<IgnoredAny>()?;
                            merge = true;
                        }
                        _ => {
                            map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(ComposeService {
                    profiles,
                    depends_on,
                    extends,
                    merge,
                })
            }
        }
        deserializer.deserialize_map(ServiceVisitor(PhantomData))
    }
}

struct DependsOn(Vec<ServiceDependency>);

impl<'de> Deserialize<'de> for DependsOn {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct DependsVisitor(PhantomData<()>);
        impl<'de> Visitor<'de> for DependsVisitor {
            type Value = DependsOn;
            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a dependency list or mapping")
            }
            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::SeqAccess<'de>,
            {
                let mut values = Vec::new();
                while let Some(value) = seq.next_element::<String>()? {
                    values.push((value, None));
                }
                Ok(DependsOn(values))
            }
            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut values = Vec::new();
                let mut seen = HashSet::new();
                while let Some(name) = map.next_key::<String>()? {
                    if !seen.insert(name.clone()) {
                        return Err(serde::de::Error::custom(format!(
                            "duplicate dependency key {name}"
                        )));
                    }
                    let options = map.next_value::<DependencyOptions>()?;
                    values.push((name, options.condition));
                }
                Ok(DependsOn(values))
            }
        }
        deserializer.deserialize_any(DependsVisitor(PhantomData))
    }
}

#[derive(Default)]
struct DependencyOptions {
    condition: Option<String>,
}
impl<'de> Deserialize<'de> for DependencyOptions {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct OptionsVisitor(PhantomData<()>);
        impl<'de> Visitor<'de> for OptionsVisitor {
            type Value = DependencyOptions;
            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("dependency options")
            }
            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut condition = None;
                while let Some(key) = map.next_key::<String>()? {
                    if key == "condition" {
                        if condition.is_some() {
                            return Err(serde::de::Error::custom(
                                "duplicate dependency condition key",
                            ));
                        }
                        condition = Some(map.next_value::<String>()?);
                    } else {
                        map.next_value::<IgnoredAny>()?;
                    }
                }
                if condition.as_deref().is_some_and(|value| {
                    !matches!(
                        value,
                        "service_started" | "service_healthy" | "service_completed_successfully"
                    )
                }) {
                    return Err(serde::de::Error::custom(
                        "unsupported Compose dependency condition",
                    ));
                }
                Ok(DependencyOptions { condition })
            }
        }
        deserializer.deserialize_map(OptionsVisitor(PhantomData))
    }
}
