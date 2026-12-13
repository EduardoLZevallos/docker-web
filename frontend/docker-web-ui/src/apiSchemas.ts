import * as v from 'valibot';

const nullableString = v.nullable(v.string());
const optionalNullableString = v.optional(nullableString, null);
const RECORD_KEY_PREFIX = 'docker-network-key:';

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
  id: v.string(),
  name: v.string(),
  image: v.string(),
  status: v.string(),
  state: optionalNullableString,
  network_mode: v.optional(nullableString),
  created: v.pipe(v.number(), v.finite()),
  ports: v.array(containerPortSchema),
  networks: containerNetworksSchema,
});

const ipamConfigSchema = v.object({
  subnet: optionalNullableString,
  gateway: optionalNullableString,
});

const networkSchema = v.object({
  id: v.string(),
  name: v.string(),
  driver: v.string(),
  scope: v.string(),
  subnet: nullableString,
  ipam_configs: v.optional(v.nullable(v.array(ipamConfigSchema)), null),
  internal: v.boolean(),
  containers: v.array(v.string()),
});

const topologyEdgeSchema = v.object({
  source: v.string(),
  target: v.string(),
  kind: v.optional(v.picklist(['membership', 'namespace_share'])),
});

export const topologySchema = v.object({
  containers: v.array(containerSchema),
  networks: v.array(networkSchema),
  edges: v.array(topologyEdgeSchema),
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

export type ContainerNetworkEndpoint = v.InferOutput<typeof containerNetworkEndpointSchema>;
export type ContainerPort = v.InferOutput<typeof containerPortSchema>;
export type Container = v.InferOutput<typeof containerSchema>;
export type IpamConfig = v.InferOutput<typeof ipamConfigSchema>;
export type Network = v.InferOutput<typeof networkSchema>;
export type TopologyEdge = v.InferOutput<typeof topologyEdgeSchema>;
export type Topology = v.InferOutput<typeof topologySchema>;
export type RuntimeConfig = v.InferOutput<typeof runtimeConfigSchema>;
export type LogEntry = v.InferOutput<typeof logEntrySchema>;
export type LogsHistory = v.InferOutput<typeof logsHistorySchema>;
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
