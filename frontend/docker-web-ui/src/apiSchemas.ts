import * as v from 'valibot';

const nullableString = v.nullable(v.string());
const optionalNullableString = v.optional(nullableString, null);
const RECORD_KEY_PREFIX = 'docker-network-key:';

export const authStatusSchema = v.object({
  enabled: v.boolean(),
  authenticated: v.boolean(),
  expires_in_seconds: v.optional(v.nullable(v.number())),
});

const containerNetworkEndpointSchema = v.object({
  network_id: optionalNullableString,
  ipv4_address: optionalNullableString,
  ipv6_address: optionalNullableString,
  ip_address: nullableString,
  mac_address: nullableString,
});

function isObjectRecord(input: unknown): input is Record<string, unknown> {
  return typeof input === 'object' && input !== null && !Array.isArray(input);
}

const containerNetworksSchema = v.pipe(
  v.custom<Record<string, unknown>>(isObjectRecord, 'expected an object'),
  // Prefix keys because Valibot omits constructor, prototype, and __proto__ from records.
  v.transform((networks) => Object.fromEntries(
    Object.entries(networks).map(([name, endpoint]) => [`${RECORD_KEY_PREFIX}${name}`, endpoint]),
  )),
  v.record(v.string(), containerNetworkEndpointSchema),
  v.transform((networks) => Object.fromEntries(
    Object.entries(networks).map(([name, endpoint]) => [name.slice(RECORD_KEY_PREFIX.length), endpoint]),
  )),
);

const containerPortSchema = v.object({
  private: v.pipe(
    v.number('expected a port number between 0 and 65535'),
    v.integer('expected a port number between 0 and 65535'),
    v.minValue(0, 'expected a port number between 0 and 65535'),
    v.maxValue(65_535, 'expected a port number between 0 and 65535'),
  ),
  public: v.nullable(v.pipe(
    v.number('expected a port number or null'),
    v.integer('expected a port number or null'),
    v.minValue(0, 'expected a port number or null'),
    v.maxValue(65_535, 'expected a port number or null'),
  )),
  protocol: v.string(),
  host_ip: optionalNullableString,
});

const containerSchema = v.object({
  host_id: v.optional(nullableString, null),
  id: v.string(),
  name: v.string(),
  image: v.string(),
  compose_project: optionalNullableString,
  compose_service: optionalNullableString,
  compose_oneoff: v.optional(v.boolean(), false),
  status: v.string(),
  state: optionalNullableString,
  health: v.optional(v.picklist(['starting', 'healthy', 'unhealthy', 'no_check', 'none', 'configured_missing', 'unknown', 'stopped']), 'unknown'),
  network_mode: v.optional(nullableString),
  created: v.pipe(v.number(), v.finite()),
  ports: v.array(containerPortSchema),
  networks: containerNetworksSchema,
  mounts: v.optional(v.array(v.object({ kind: v.string(), name: optionalNullableString, destination: v.string(), read_only: v.optional(v.nullable(v.boolean())) })), []),
});

const volumeSchema = v.object({ host_id: v.optional(nullableString, null), id: v.string(), name: v.string(), driver: v.string(), scope: optionalNullableString });

const ipamConfigSchema = v.object({
  subnet: optionalNullableString,
  gateway: optionalNullableString,
});

const networkSchema = v.object({
  host_id: v.optional(nullableString, null),
  id: v.string(),
  name: v.string(),
  driver: v.string(),
  scope: v.string(),
  subnet: nullableString,
  ipam_configs: v.optional(v.nullable(v.array(ipamConfigSchema)), null),
  internal: v.boolean(),
  containers: v.array(v.string()),
});

const alertSchema = v.object({
  id: v.string(),
  engine_id: v.string(),
  condition: v.picklist(['engine_unavailable', 'container_unhealthy']),
  resource_kind: v.picklist(['engine', 'container']),
  resource_id: v.string(),
  resource_name: v.string(),
  status: v.picklist(['active', 'resolved']),
  first_seen: v.string(),
  updated_at: v.string(),
  resolved_at: nullableString,
  resolution: nullableString,
  baseline: v.boolean(),
  stale: v.boolean(),
});
export const alertsSchema = v.object({
  alerts: v.array(alertSchema),
  engine_id: v.string(),
  stale: v.boolean(),
  observed_at: nullableString,
});

export const containerMetricsSchema = v.object({
  engine_id: v.string(),
  container_id: v.string(),
  status: v.picklist(['available', 'stopped', 'unavailable', 'stale']),
  sampled_at: nullableString,
  age_ms: v.nullable(v.pipe(v.number(), v.integer(), v.minValue(0), v.finite())),
  cpu_percent: v.optional(v.nullable(v.pipe(v.number(), v.minValue(0), v.finite())), null),
  memory_used_bytes: v.optional(v.nullable(v.pipe(v.number(), v.integer(), v.minValue(0), v.finite())), null),
  memory_limit_bytes: v.optional(v.nullable(v.pipe(v.number(), v.integer(), v.minValue(0), v.finite())), null),
  network_rx_bytes: v.optional(v.nullable(v.pipe(v.number(), v.integer(), v.minValue(0), v.finite())), null),
  network_tx_bytes: v.optional(v.nullable(v.pipe(v.number(), v.integer(), v.minValue(0), v.finite())), null),
});

export type AlertItem = v.InferOutput<typeof alertSchema>;
export type AlertsSnapshot = v.InferOutput<typeof alertsSchema>;
export type ContainerMetrics = v.InferOutput<typeof containerMetricsSchema>;

const proxyProviderSchema = v.picklist(['traefik', 'nginx_proxy_manager']);
const proxyVisibilitySchema = v.picklist(['lan_only', 'public']);
const proxyRouteSchema = v.object({
  engine_id: v.string(),
  id: v.string(),
  provider: proxyProviderSchema,
  proxy_id: v.string(),
  hostnames: v.array(v.string()),
  upstream: v.object({ scheme: v.string(), host: v.string(), port: v.pipe(v.number(), v.integer(), v.minValue(0), v.maxValue(65_535)) }),
  source: v.string(),
  freshness: v.picklist(['fresh', 'stale']),
  enabled: v.boolean(),
  resolution: v.picklist(['resolved', 'external', 'unresolved', 'ambiguous']),
  container_id: nullableString,
  container_name: nullableString,
  network_name: nullableString,
  backend: v.optional(v.nullable(v.object({
    engine_id: v.string(), container_id: v.string(), container_name: v.string(),
    network_id: nullableString,
    match_kind: v.picklist(['docker_network_address', 'published_host_binding']),
    binding: v.nullable(v.object({ host_ip: v.string(), published_port: v.number(), private_port: v.number(), bind_kind: v.picklist(['exact', 'wildcard']) })),
  }))),
  diagnostic: optionalNullableString,
  visibility: v.optional(v.nullable(proxyVisibilitySchema), null),
});
const proxyRouteSourceSchema = v.object({
  engine_id: v.string(),
  provider: v.union([proxyProviderSchema, v.literal('configured')]),
  proxy_id: v.optional(nullableString),
  source: v.string(),
  state: v.picklist(['disabled', 'empty', 'fresh', 'stale', 'unavailable', 'invalid']),
  observed_at: nullableString,
  diagnostic: optionalNullableString,
  files_seen: v.optional(v.nullable(v.pipe(v.number(), v.integer(), v.minValue(0))), null),
  files_skipped: v.optional(v.nullable(v.pipe(v.number(), v.integer(), v.minValue(0))), null),
});
const proxyRouteVisibilitySchema = v.object({
  engine_id: v.string(), provider: proxyProviderSchema, proxy_id: v.string(),
  route_id: v.string(), visibility: proxyVisibilitySchema,
});

const exposureSchema = v.object({
  id: v.string(),
  engine_id: v.string(),
  container_id: nullableString,
  container_name: nullableString,
  network_name: optionalNullableString,
  kind: v.picklist(['binding', 'ingress']),
  classification: v.picklist(['loopback', 'lan', 'public', 'unknown']),
  evidence: v.string(),
  source: v.string(),
  freshness: v.picklist(['current', 'metadata', 'unknown']),
  binding: v.nullable(v.object({
    host_ip: nullableString,
    published_port: v.number(),
    private_port: v.number(),
    protocol: v.string(),
    lan_cidr: nullableString,
  })),
  ingress: v.nullable(v.object({
    provider: v.string(),
    proxy_id: v.string(),
    route_id: v.string(),
    hostnames: v.array(v.string()),
    upstream_scheme: v.string(),
    upstream_host: v.string(),
    upstream_port: v.number(),
    network_name: nullableString,
    diagnostic: nullableString,
    route_freshness: v.string(),
    source: v.string(),
    backend: v.optional(v.nullable(v.object({
      engine_id: v.string(), container_id: v.string(), container_name: v.string(), network_id: nullableString,
      match_kind: v.picklist(['docker_network_address', 'published_host_binding']),
      binding: v.nullable(v.object({ host_ip: v.string(), published_port: v.number(), private_port: v.number(), bind_kind: v.picklist(['exact', 'wildcard']) })),
    }))),
  })),
});
export type Exposure = v.InferOutput<typeof exposureSchema>;

const hostListenerSchema = v.object({
  engine_id: v.string(),
  container_id: nullableString,
  container_name: nullableString,
  protocol: v.picklist(['tcp', 'udp']),
  socket_state: optionalNullableString,
  address: nullableString,
  address_family: nullableString,
  port: v.number(),
  provenance: v.picklist(['observed', 'configured', 'estimated']),
  attribution: v.picklist(['attributed', 'unknown']),
  sampled_at: nullableString,
  description: nullableString,
});
export type HostListener = v.InferOutput<typeof hostListenerSchema>;
const hostListenerSourceSchema = v.object({
  engine_id: v.string(),
  state: v.picklist(['unavailable', 'unknown', 'observed']),
  provenance: v.string(),
  sampled_at: nullableString,
});

export type ProxyRoute = v.InferOutput<typeof proxyRouteSchema>;
export type ProxyRouteSource = v.InferOutput<typeof proxyRouteSourceSchema>;

const topologyEdgeSchema = v.object({
  source: v.string(),
  target: v.string(),
  kind: v.optional(v.picklist(['membership', 'namespace_share', 'compose_dependency', 'mount'])),
  condition: v.optional(v.nullable(v.string())),
  destination: v.optional(v.string()),
  read_only: v.optional(v.nullable(v.boolean())),
});

const engineSchema = v.object({
  id: v.string(),
  name: v.string(),
  online: v.boolean(),
  lan_address: optionalNullableString,
  lan_subnets: v.array(v.string()),
  last_successful_refresh: optionalNullableString,
});

export const topologySchema = v.object({
  containers: v.array(containerSchema),
  planned_services: v.optional(v.array(v.object({
    id: v.string(), host_id: optionalNullableString, project: v.string(), service: v.string(), profiles: v.array(v.string()),
    profile_state: v.picklist(['default', 'active', 'inactive']), source: v.string(),
  })), []),
  compose_diagnostics: v.optional(v.array(v.object({ host_id: optionalNullableString, project: v.string(), source: v.string(), error: v.string() })), []),
  compose_dependencies: v.optional(v.array(v.object({
    host_id: optionalNullableString, project: v.string(), source: v.string(),
    source_service: v.string(), target_service: v.string(), condition: v.optional(v.nullable(v.string())),
  })), []),
  application_references: v.optional(v.array(v.object({
    source_engine_id: v.string(), source_container_id: v.string(), reference_id: v.string(),
    provenance: v.picklist(['label', 'environment', 'mounted_json']), host: v.string(), port: v.pipe(v.number(), v.integer(), v.minValue(1), v.maxValue(65535)),
    resolution: v.picklist(['resolved', 'unresolved', 'ambiguous']), reason: v.nullable(v.string()), match_kind: v.nullable(v.string()),
    target_engine_id: v.nullable(v.string()), target_container_id: v.nullable(v.string()), network_id: v.nullable(v.string()),
  })), []),
  application_reference_diagnostics: v.optional(v.array(v.object({ source_engine_id: v.string(), source_container_id: v.nullable(v.string()), reference_id: v.nullable(v.string()), code: v.picklist(['invalid_reference', 'source_unavailable', 'invalid_source_value', 'reference_limit']) })), []),
  networks: v.array(networkSchema),
  volumes: v.optional(v.array(volumeSchema), []),
  volume_inventory_degraded: v.optional(v.boolean(), false),
  health_inventory_degraded: v.optional(v.boolean(), false),
  proxy_routes: v.optional(v.array(proxyRouteSchema), []),
  proxy_route_sources: v.optional(v.array(proxyRouteSourceSchema), []),
  proxy_route_visibility: v.optional(v.array(proxyRouteVisibilitySchema), []),
  exposures: v.optional(v.array(exposureSchema), []),
  host_listeners: v.optional(v.array(hostListenerSchema), []),
  host_listener_sources: v.optional(v.array(hostListenerSourceSchema), []),
  edges: v.array(topologyEdgeSchema),
  hosts: v.optional(v.array(engineSchema), []),
  timestamp: v.string(),
});

export type ThemeName = 'light' | 'dark';

const themeSchema = v.pipe(
  v.string(),
  v.transform((theme): ThemeName => theme.toLowerCase() === 'dark' ? 'dark' : 'light'),
);

export const runtimeConfigSchema = v.pipe(
  v.object({
    theme: themeSchema,
    demo_mode: v.boolean(),
    discovery_interval: v.optional(v.nullable(v.pipe(
      v.number(),
      v.finite(),
      v.gtValue(0, 'expected a positive number'),
    ))),
  }),
  v.transform((config) => ({
    ...config,
    discovery_interval: config.discovery_interval ?? undefined,
  })),
);

export const logEntrySchema = v.object({
  timestamp: nullableString,
  stream: v.string(),
  line: v.string(),
  truncated: v.boolean(),
});

export const logsHistorySchema = v.object({
  container_id: v.string(),
  entries: v.array(logEntrySchema),
  truncated: v.boolean(),
  fetched_at: v.string(),
});

export const projectLogSourceSchema = v.object({
  container_id: v.string(),
  container_name: v.string(),
  service: v.string(),
  state: v.picklist(['ok', 'truncated', 'unavailable', 'unsupported', 'timeout', 'rate_limited']),
});

export const projectLogEntrySchema = v.object({
  container_id: v.string(),
  sequence: v.number(),
  timestamp: nullableString,
  stream: v.picklist(['stdout', 'stderr', 'stdin', 'console']),
  line: v.string(),
  truncated: v.boolean(),
});

export const projectLogsHistorySchema = v.object({
  engine_id: v.string(),
  project: v.string(),
  fetched_at: v.string(),
  complete: v.boolean(),
  truncated: v.boolean(),
  sources: v.array(projectLogSourceSchema),
  entries: v.array(projectLogEntrySchema),
  undated_entries: v.array(projectLogEntrySchema),
});

export const projectFollowSourceSchema = v.object({
  container_id: v.string(), container_name: v.string(), service: v.string(),
});
const projectFollowStartSchema = v.object({ type: v.literal('start'), engine_id: v.string(), project: v.string(), sources: v.array(projectFollowSourceSchema) });
const projectFollowLineSchema = v.object({
  type: v.literal('line'), container_id: v.string(), sequence: v.number(), timestamp: nullableString,
  stream: v.picklist(['stdout', 'stderr', 'stdin', 'console']), line: v.string(), truncated: v.boolean(), late: v.boolean(),
});
const projectFollowStatusSchema = v.object({
  type: v.literal('source_status'), container_id: v.string(),
  state: v.picklist(['following', 'closed', 'unavailable', 'unsupported', 'timeout', 'rate_limited']),
  code: v.nullable(v.picklist(['logs_unsupported', 'too_many_requests', 'docker_unavailable', 'docker_timeout'])),
});
const projectFollowHeartbeatSchema = v.object({ type: v.literal('heartbeat'), at: v.string() });
const projectFollowEndSchema = v.object({ type: v.literal('end'), reason: v.picklist(['all_sources_closed', 'duration_limit', 'server_shutdown', 'client_too_slow']) });
export const projectFollowEventSchema = v.variant('type', [projectFollowStartSchema, projectFollowLineSchema, projectFollowStatusSchema, projectFollowHeartbeatSchema, projectFollowEndSchema]);

const logStreamLineEventSchema = v.object({
  type: v.literal('line'),
  timestamp: nullableString,
  stream: v.string(),
  line: v.string(),
  truncated: v.boolean(),
});

const logStreamHeartbeatEventSchema = v.object({
  type: v.literal('heartbeat'),
  at: v.string(),
});

const logStreamEndEventSchema = v.object({
  type: v.literal('end'),
  reason: v.picklist(['stream_closed', 'duration_limit', 'server_shutdown']),
});

const logStreamErrorEventSchema = v.object({
  type: v.literal('error'),
  code: v.string(),
  message: v.string(),
});

export const logStreamEventSchema = v.variant('type', [
  logStreamLineEventSchema,
  logStreamHeartbeatEventSchema,
  logStreamEndEventSchema,
  logStreamErrorEventSchema,
]);

export type AuthStatus = v.InferOutput<typeof authStatusSchema>;
export type ContainerNetworkEndpoint = v.InferOutput<typeof containerNetworkEndpointSchema>;
export type ContainerPort = v.InferOutput<typeof containerPortSchema>;
export type Container = v.InferOutput<typeof containerSchema>;
export type ContainerHealth = Container['health'];
export type IpamConfig = v.InferOutput<typeof ipamConfigSchema>;
export type Network = v.InferOutput<typeof networkSchema>;
export type Volume = v.InferOutput<typeof volumeSchema>;
export type TopologyEdge = v.InferOutput<typeof topologyEdgeSchema>;
export type EngineStatus = v.InferOutput<typeof engineSchema>;
export type Topology = v.InferOutput<typeof topologySchema>;
export type PlannedService = Topology['planned_services'][number];
export type ComposeDiagnostic = Topology['compose_diagnostics'][number];
export type RuntimeConfig = v.InferOutput<typeof runtimeConfigSchema>;
export type LogEntry = v.InferOutput<typeof logEntrySchema>;
export type LogsHistory = v.InferOutput<typeof logsHistorySchema>;
export type ProjectLogsHistory = v.InferOutput<typeof projectLogsHistorySchema>;
export type ProjectFollowEvent = v.InferOutput<typeof projectFollowEventSchema>;
export type LogStreamEvent = v.InferOutput<typeof logStreamEventSchema>;

export function validationMessage(issue: v.BaseIssue<unknown>, context: string): string {
  const path = issue.path?.map((item) => item.key).reduce<string>((result, key) => {
    if (typeof key === 'number') {
      return `${result}[${key}]`;
    }
    const property = String(key).startsWith(RECORD_KEY_PREFIX)
      ? String(key).slice(RECORD_KEY_PREFIX.length)
      : String(key);
    return `${result}${result ? '.' : ''}${property}`;
  }, '');
  return `Invalid ${context}${path ? `.${path}` : ''}: ${issue.message}.`;
}
