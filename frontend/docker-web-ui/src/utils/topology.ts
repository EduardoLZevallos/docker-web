import type {
  Container,
  ContainerNetworkEndpoint,
  ContainerPort,
  DisplayTopology,
  IpamConfig,
  Network,
  Topology,
} from '../types';
import ipaddr from 'ipaddr.js';
import { parseIpAddress, stripIpAddressBrackets } from './ipAddress.ts';

export type HostBindingKind = 'unknown' | 'wildcard' | 'loopback' | 'specific';

export function containerHealthLabel(health: Container['health']): string {
  switch (health) {
    case 'starting': return 'Starting';
    case 'healthy': return 'Healthy';
    case 'unhealthy': return 'Unhealthy';
    case 'no_check': return 'No health check';
    case 'none': return 'Health check disabled';
    case 'configured_missing': return 'Health state unavailable';
    case 'stopped': return 'Stopped';
    default: return 'Health status unknown';
  }
}

export interface HostBindingClassification {
  kind: HostBindingKind;
  address: string | null;
  label: string;
}

export interface NetworkMember {
  container: Container;
  endpoint: ContainerNetworkEndpoint | null;
}

export interface ContainerNetworkAttachment {
  name: string;
  endpoint: ContainerNetworkEndpoint;
  network: Network | null;
  isMember: boolean;
}

export function isCurrentBindingState(state: string | null | undefined): boolean {
  return state === 'running' || state === 'paused';
}

export function isEdgeEligibleState(state: string | null | undefined): boolean {
  return state === 'running' || state === 'paused' || state === 'restarting';
}

export function isInactiveState(state: string | null | undefined): boolean {
  return !isEdgeEligibleState(state);
}

export function hasCurrentPublishedBinding(container: Container): boolean {
  return (
    isCurrentBindingState(container.state) &&
    container.ports.some((port) => port.public !== null)
  );
}

export function currentPublishedBindings(
  container: Container,
): ContainerPort[] {
  if (!isCurrentBindingState(container.state)) {
    return [];
  }
  return container.ports.filter((port) => port.public !== null);
}

export function containerIsMemberOfNetwork(
  topology: Topology,
  containerId: string,
  networkId: string,
): boolean {
  return topology.edges.some(
    (edge) =>
      (edge.kind === undefined || edge.kind === 'membership') &&
      ((edge.source === containerId && edge.target === networkId) ||
        (edge.source === networkId && edge.target === containerId)),
  );
}

function composeDependencyEdges(
  topology: Topology,
  containers: Container[],
  plannedServices: Topology['planned_services'],
): Topology['edges'] {
  const representatives = new Map<string, string>();
  for (const container of containers) {
    if (!container.compose_project || !container.compose_service) continue;
    const key = `${container.compose_project}\u0000${container.compose_service}`;
    const current = representatives.get(key);
    if (!current || container.id < current) representatives.set(key, container.id);
  }
  for (const planned of plannedServices) {
    const key = `${planned.project}\u0000${planned.service}`;
    if (!representatives.has(key)) representatives.set(key, planned.id);
  }
  const endpoint = (project: string, service: string): string | undefined =>
    representatives.get(`${project}\u0000${service}`);
  const seen = new Set<string>();
  return topology.compose_dependencies.flatMap((dependency) => {
    const source = endpoint(dependency.project, dependency.source_service);
    const target = endpoint(dependency.project, dependency.target_service);
    if (!source || !target || source === target) return [];
    const key = `${dependency.project}\u0000${dependency.source_service}\u0000${dependency.target_service}`;
    if (seen.has(key)) return [];
    seen.add(key);
    return [{ source, target, kind: 'compose_dependency' as const, condition: dependency.condition ?? null }];
  });
}

function classifyIpv4(
  address: import('ipaddr.js').IPv4,
): HostBindingKind | null {
  if (address.octets.every((octet) => octet === 0)) {
    return 'wildcard';
  }
  if (address.range() === 'loopback') {
    return 'loopback';
  }
  return null;
}

export function classifyHostBinding(
  hostIp: string | null | undefined,
): HostBindingClassification {
  const raw = hostIp?.trim() ?? '';
  if (!raw) {
    return { kind: 'unknown', address: null, label: 'host IP unknown' };
  }

  const parsed = parseIpAddress(raw);
  if (!parsed) {
    return {
      kind: 'specific',
      address: raw,
      label: hostBindingKindLabel('specific'),
    };
  }

  let kind: HostBindingKind | null = null;
  if (parsed instanceof ipaddr.IPv4) {
    kind = classifyIpv4(parsed);
  } else if (parsed.isIPv4MappedAddress()) {
    kind = classifyIpv4(parsed.toIPv4Address());
  } else {
    const bytes = parsed.toByteArray();
    if (bytes.every((byte) => byte === 0)) {
      kind = 'wildcard';
    } else if (parsed.range() === 'loopback') {
      kind = 'loopback';
    }
  }
  kind ??= 'specific';
  return { kind, address: raw, label: hostBindingKindLabel(kind) };
}

export function hostBindingKindLabel(kind: HostBindingKind): string {
  switch (kind) {
    case 'unknown':
      return 'host IP unknown';
    case 'wildcard':
      return 'wildcard';
    case 'loopback':
      return 'loopback';
    case 'specific':
      return 'specific';
  }
}

export function formatHostAddress(hostIp: string | null | undefined): string {
  const raw = hostIp?.trim() ?? '';
  if (!raw) {
    return 'unknown';
  }
  const unwrapped = stripIpAddressBrackets(raw);
  return unwrapped.includes(':') && !unwrapped.includes('/')
    ? `[${unwrapped}]`
    : unwrapped;
}

export function formatPort(port: ContainerPort): string {
  const mapping = port.public === null ? '' : `${port.public}:`;
  return `${mapping}${port.private}/${port.protocol}`;
}

export function formatPortBinding(port: ContainerPort): string {
  if (port.public === null) {
    return `${port.private}/${port.protocol} · not published by Docker`;
  }
  const host = classifyHostBinding(port.host_ip);
  if (host.kind === 'unknown') {
    return `${port.public}:${port.private}/${port.protocol} · host IP unknown`;
  }
  return `${formatHostAddress(port.host_ip)}:${port.public}:${port.private}/${port.protocol} · ${host.label}`;
}

export function filterTopology(
  topology: Topology,
  rawQuery: string,
  options: {
    networkId?: string | null;
    projectName?: string | null;
    publishedOnly?: boolean;
    exposure?: 'all' | 'loopback' | 'lan' | 'public' | 'unknown';
    pinnedNetworkId?: string | null;
    profileState?: 'all' | 'default' | 'active' | 'inactive';
  } = {},
): DisplayTopology {
  const query = rawQuery.trim();
  const networkId = options.networkId ?? null;
  const projectName = options.projectName ?? null;
  const publishedOnly = options.publishedOnly ?? false;
  const exposureFilter = options.exposure ?? 'all';
  const pinnedNetworkId = options.pinnedNetworkId ?? null;
  const profileStateFilter = options.profileState ?? 'all';
  const totalContainers = topology.containers.length;
  const totalNetworks = topology.networks.length;
  const selectedNetworkName = topology.networks.find((network) => network.id === networkId)?.name;
  const scopedExposures = topology.exposures.filter((row) =>
    (!networkId || (row.kind === 'binding' ? row.container_id !== null : row.network_name === selectedNetworkName)) &&
    (row.container_id !== null || (!projectName && !publishedOnly &&
      (!normalizedSearch(query) || `${row.evidence} ${row.source}`.toLowerCase().includes(normalizedSearch(query))))),
  );
  const exposuresByContainer = new Map<string, typeof scopedExposures>();
  for (const exposure of scopedExposures) {
    if (exposure.container_id === null) continue;
    const rows = exposuresByContainer.get(exposure.container_id) ?? [];
    rows.push(exposure);
    exposuresByContainer.set(exposure.container_id, rows);
  }
  const plannedServices = topology.planned_services.filter((service) =>
    (!projectName || service.project === projectName) && !networkId && !publishedOnly && exposureFilter === 'all' &&
    (profileStateFilter === 'all' || service.profile_state === profileStateFilter) &&
    (!normalizedSearch(rawQuery) || `${service.project} ${service.service} ${service.profiles.join(' ')}`.toLowerCase().includes(normalizedSearch(rawQuery))),
  );
  const active = Boolean(query || networkId || projectName || publishedOnly || exposureFilter !== 'all' || profileStateFilter !== 'all');
  const containerMatchReasons: Record<string, string[]> = {};
  const networkMatchReasons: Record<string, string[]> = {};
  const containerMatchBindings: Record<string, ContainerPort[]> = {};

  if (!active) {
    return {
      topology: { ...topology, edges: [...topology.edges, ...composeDependencyEdges(topology, topology.containers, topology.planned_services)] }, active: false, query: '', networkId: null, projectName: null,
      publishedOnly: false, exposureFilter: 'all', hasMatches: totalContainers > 0,
      totalContainers, totalNetworks, visibleContainers: totalContainers,
      visibleNetworks: totalNetworks, containerMatchReasons, networkMatchReasons,
      containerMatchBindings, plannedServices: topology.planned_services,
      visiblePlannedServices: topology.planned_services.length,
      profileStateFilter,
    };
  }

  // Scope containers before text matching. This prevents a shared network name
  // from reintroducing containers excluded by project/network/port filters.
  const eligibleContainers = topology.containers.filter((container) =>
    (!projectName || container.compose_project === projectName) &&
    (!networkId || containerIsMemberOfNetwork(topology, container.id, networkId)) &&
    (!publishedOnly || hasCurrentPublishedBinding(container)) &&
    (exposureFilter === 'all' || exposuresByContainer.get(container.id)?.some((row) => row.classification === exposureFilter) === true),
  );
  const normalizedQuery = query.toLowerCase();
  const directNetworkIds = new Set<string>();
  if (normalizedQuery) {
    for (const network of topology.networks) {
      if (!network.name.toLowerCase().includes(normalizedQuery)) continue;
      if (networkId && network.id !== networkId) continue;
      const hasEligibleMember = eligibleContainers.some((container) =>
        containerIsMemberOfNetwork(topology, container.id, network.id),
      );
      const unrestrictedEmptyNetwork = !projectName && !networkId && !publishedOnly && exposureFilter === 'all';
      if (hasEligibleMember || unrestrictedEmptyNetwork) {
        directNetworkIds.add(network.id);
        networkMatchReasons[network.id] = [`Network name: ${network.name}`];
      }
    }
  }

  const matchedContainers = eligibleContainers.filter((container) => {
    const reasons: string[] = [];
    if (normalizedQuery) {
      if (container.name.toLowerCase().includes(normalizedQuery)) reasons.push(`Name: ${container.name}`);
      if (container.status.toLowerCase().includes(normalizedQuery)) reasons.push(`Status: ${container.status}`);
      if (container.compose_project?.toLowerCase().includes(normalizedQuery)) reasons.push(`Project: ${container.compose_project}`);
      if (container.compose_service?.toLowerCase().includes(normalizedQuery)) reasons.push(`Service: ${container.compose_service}`);
      const attachments = getContainerNetworkAttachments(topology, container);
      for (const attachment of attachments) {
        const addresses = [attachment.endpoint.ipv4_address, attachment.endpoint.ipv6_address, attachment.endpoint.ip_address]
          .filter((address): address is string => Boolean(address));
        for (const address of new Set(addresses)) {
          if ((normalizedQuery.includes('.') || normalizedQuery.includes(':')) && address.toLowerCase() === normalizedQuery) {
            reasons.push(`IP ${address} on ${attachment.network?.name ?? attachment.name}`);
          }
        }
      }
      const numericPort = /^\d+$/.test(query) ? Number(query) : null;
      const matchingBindings = numericPort === null ? [] : currentPublishedBindings(container).filter((port) => port.public === numericPort);
      containerMatchBindings[container.id] = matchingBindings;
      if (matchingBindings.length > 0) reasons.push(`Host port ${numericPort}`);
      const attachedToDirectNetwork = [...directNetworkIds].some((id) => containerIsMemberOfNetwork(topology, container.id, id));
      containerMatchReasons[container.id] = reasons;
      if (reasons.length === 0 && !attachedToDirectNetwork) return false;
    }
    return true;
  });
  const matchedContainerIds = new Set(matchedContainers.map((container) => container.id));
  const visibleDetachedExposures = scopedExposures.filter((row) => row.container_id === null &&
    (exposureFilter === 'all' || row.classification === exposureFilter));
  const allNetworkIds = new Set(topology.networks.map((network) => network.id));
  const connectedNetworkIds = new Set<string>(directNetworkIds);
  for (const edge of topology.edges) {
    if (edge.kind !== undefined && edge.kind !== 'membership') continue;
    if (matchedContainerIds.has(edge.source) && allNetworkIds.has(edge.target)) connectedNetworkIds.add(edge.target);
    if (matchedContainerIds.has(edge.target) && allNetworkIds.has(edge.source)) connectedNetworkIds.add(edge.source);
  }
  if (networkId && allNetworkIds.has(networkId)) connectedNetworkIds.add(networkId);
  if (pinnedNetworkId && allNetworkIds.has(pinnedNetworkId)) connectedNetworkIds.add(pinnedNetworkId);

  const networks = topology.networks.filter((network) => connectedNetworkIds.has(network.id));
  const connectedVolumeIds = new Set(topology.edges.filter((edge) => edge.kind === 'mount' && matchedContainerIds.has(edge.source)).map((edge) => edge.target));
  const attachedVolumeIds = new Set(topology.edges.filter((edge) => edge.kind === 'mount').map((edge) => edge.target));
  const volumes = topology.volumes.filter((volume) => connectedVolumeIds.has(volume.id) || (!networkId && !projectName && !publishedOnly && exposureFilter === 'all' && profileStateFilter === 'all' && (!normalizedQuery || volume.name.toLowerCase().includes(normalizedQuery)) && !attachedVolumeIds.has(volume.id)));
  const visibleNetworkIds = new Set(networks.map((network) => network.id));
  const visibleVolumeIds = new Set(volumes.map((volume) => volume.id));
  const edges = [
    ...topology.edges.filter((edge) => {
      if (edge.kind === 'compose_dependency') return false;
      if (edge.kind === 'mount') return matchedContainerIds.has(edge.source) && visibleVolumeIds.has(edge.target);
      if (edge.kind === 'namespace_share') return matchedContainerIds.has(edge.source) && matchedContainerIds.has(edge.target);
      return edge.kind === undefined || edge.kind === 'membership'
        ? ((matchedContainerIds.has(edge.source) && visibleNetworkIds.has(edge.target)) || (visibleNetworkIds.has(edge.source) && matchedContainerIds.has(edge.target)))
        : false;
    }),
    ...composeDependencyEdges(topology, matchedContainers, plannedServices),
  ];
  return {
    topology: { ...topology, containers: matchedContainers, networks, edges, volumes, planned_services: plannedServices,
      exposures: [
        ...scopedExposures.filter((row) => row.container_id !== null && matchedContainerIds.has(row.container_id)),
        ...visibleDetachedExposures,
      ] },
    active, query, networkId, projectName, publishedOnly,
    exposureFilter,
    hasMatches: matchedContainers.length > 0 || visibleDetachedExposures.length > 0 || volumes.length > 0 || plannedServices.length > 0 || directNetworkIds.size > 0 || Boolean(networkId && allNetworkIds.has(networkId)) || Boolean(pinnedNetworkId && allNetworkIds.has(pinnedNetworkId)),
    totalContainers, totalNetworks, visibleContainers: matchedContainers.length, visibleNetworks: networks.length,
    containerMatchReasons, networkMatchReasons, containerMatchBindings, plannedServices,
    visiblePlannedServices: plannedServices.length,
    profileStateFilter,
  };
}

function normalizedSearch(value: string): string { return value.trim().toLowerCase(); }

export function getNetworkMembersWithAttachments(
  topology: Topology,
  networkId: string,
): NetworkMember[] {
  const network = topology.networks.find(
    (candidate) => candidate.id === networkId,
  );
  const containersById = new Map(
    topology.containers.map((container) => [container.id, container]),
  );
  const memberIds = new Set<string>();

  for (const edge of topology.edges) {
    if (edge.kind !== undefined && edge.kind !== 'membership') continue;
    if (edge.source === networkId) {
      const container = containersById.get(edge.target);
      if (container) {
        memberIds.add(container.id);
      }
    }
    if (edge.target === networkId) {
      const container = containersById.get(edge.source);
      if (container) {
        memberIds.add(container.id);
      }
    }
  }

  return [...memberIds]
    .map((id) => containersById.get(id))
    .filter((container): container is Container => Boolean(container))
    .sort(
      (left, right) =>
        left.name.localeCompare(right.name) ||
        left.id.localeCompare(right.id),
    )
    .map((container) => {
      const endpointEntry = Object.entries(container.networks).find(
        ([name, endpoint]) =>
          (endpoint.network_id !== null && endpoint.network_id === networkId) ||
          (network !== undefined && name === network.name),
      );
      return {
        container,
        endpoint: endpointEntry ? endpointEntry[1] : null,
      };
    });
}

export function getContainerNetworkAttachments(
  topology: Topology,
  container: Container,
): ContainerNetworkAttachment[] {
  return Object.entries(container.networks)
    .sort(([left], [right]) => left.localeCompare(right))
    .map(([name, endpoint]) => {
      const matchingNetworks = topology.networks.filter(
        (network) =>
          (endpoint.network_id !== null &&
            network.id === endpoint.network_id) ||
          network.name === name,
      );
      const network =
        matchingNetworks.find(
          (candidate) =>
            endpoint.network_id !== null &&
            candidate.id === endpoint.network_id,
        ) ??
        (matchingNetworks.length === 1 ? matchingNetworks[0] : null);
      return {
        name,
        endpoint,
        network,
        isMember: network
          ? containerIsMemberOfNetwork(topology, container.id, network.id)
          : false,
      };
    });
}

export function getNetworkIpamConfigs(network: Network): IpamConfig[] {
  if (network.ipam_configs && network.ipam_configs.length > 0) {
    return network.ipam_configs;
  }
  if (network.subnet) {
    return [{ subnet: network.subnet, gateway: null }];
  }
  return [];
}

export function formatUnixSeconds(seconds: number): string {
  if (!Number.isFinite(seconds)) {
    return '—';
  }
  const date = new Date(seconds * 1000);
  if (Number.isNaN(date.getTime())) {
    return '—';
  }
  return date.toLocaleString(undefined, {
    dateStyle: 'medium',
    timeStyle: 'medium',
  });
}

export function formatTimestamp(timestamp: string): string {
  const date = new Date(timestamp);
  if (Number.isNaN(date.getTime())) {
    return timestamp || '—';
  }
  return date.toLocaleString(undefined, {
    dateStyle: 'medium',
    timeStyle: 'medium',
  });
}

export function sortContainers(containers: Container[]): Container[] {
  return [...containers].sort(
    (left, right) =>
      (left.compose_project ?? '').localeCompare(right.compose_project ?? '') ||
      left.name.localeCompare(right.name) ||
      left.id.localeCompare(right.id),
  );
}

export function sortNetworks(networks: Network[]): Network[] {
  return [...networks].sort(
    (left, right) =>
      left.name.localeCompare(right.name) ||
      left.id.localeCompare(right.id),
  );
}

export function textOrDash(value: string | null | undefined): string {
  return value && value.length > 0 ? value : '—';
}
