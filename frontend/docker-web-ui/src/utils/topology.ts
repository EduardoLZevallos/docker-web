import type {
  Container,
  ContainerNetworkEndpoint,
  ContainerPort,
  DisplayTopology,
  Exposure,
  IpamConfig,
  Network,
  ProxyRoute,
  Topology,
} from '../types';
import ipaddr from 'ipaddr.js';
import { parseIpAddress, stripIpAddressBrackets } from './ipAddress.ts';

export function containerHealthLabel(health: Container['health']): string {
  switch (health) {
    case 'starting': return 'Starting';
    case 'healthy': return 'Healthy';
    case 'unhealthy': return 'Unhealthy';
    case 'no_check': return 'No health check';
    case 'none': return 'Health check disabled';
    case 'configured_missing': return 'Waiting for health status';
    case 'stopped': return 'Stopped';
    default: return 'Unknown';
  }
}

export type HostBindingKind = 'unknown' | 'wildcard' | 'loopback' | 'specific';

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

export function ingressRouteKey(route: Pick<ProxyRoute, 'engine_id' | 'provider' | 'proxy_id' | 'id'>): string {
  return JSON.stringify([route.engine_id, route.provider, route.proxy_id, route.id]);
}

export function exposureContainerId(row: Exposure): string | null {
  return row.ingress?.backend?.container_id ?? row.container_id;
}

export function currentIngressRoutes(topology: Topology): ProxyRoute[] {
  const onlineEngines = new Set(topology.hosts.filter((host) => host.online).map((host) => host.id));
  const freshSources = new Set(topology.proxy_route_sources
    .filter((source) => source.state === 'fresh' && onlineEngines.has(source.engine_id))
    .map((source) => JSON.stringify([source.engine_id, source.provider, source.proxy_id])));
  return topology.proxy_routes.filter((route) =>
    route.enabled && route.freshness === 'fresh' && route.hostnames.length > 0
    && freshSources.has(JSON.stringify([route.engine_id, route.provider, route.proxy_id])),
  );
}

/** Stable Compose project identity scoped to one Docker engine. */
export function composeProjectKey(hostId: string | null | undefined, projectName: string): string {
  return JSON.stringify([hostId ?? null, projectName]);
}

function resolveAttachmentNetwork(
  topology: Topology,
  container: Container,
  name: string,
  endpoint: ContainerNetworkEndpoint,
): Network | null {
  const explicitId = endpoint.network_id?.trim() || null;
  const hostId = container.host_id ?? null;
  const matchingNetworks = topology.networks.filter(
    (network) =>
      (network.host_id ?? null) === hostId &&
      (explicitId === null ? network.name === name : network.id === explicitId),
  );
  return matchingNetworks.length === 1 ? matchingNetworks[0] : null;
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
    if (container.compose_oneoff || !container.compose_project || !container.compose_service) continue;
    const key = JSON.stringify([
      container.host_id ?? 'local',
      container.compose_project,
      container.compose_service,
    ]);
    const current = representatives.get(key);
    if (!current || container.id < current) representatives.set(key, container.id);
  }
  for (const planned of plannedServices) {
    const key = JSON.stringify([planned.host_id ?? 'local', planned.project, planned.service]);
    if (!representatives.has(key)) representatives.set(key, planned.id);
  }
  const endpoint = (hostId: string | null | undefined, project: string, service: string): string | undefined =>
    representatives.get(JSON.stringify([hostId, project, service]));
  const seen = new Set<string>();
  return topology.compose_dependencies.flatMap((dependency) => {
    const hostId = dependency.host_id ?? 'local';
    const source = endpoint(hostId, dependency.project, dependency.source_service);
    const target = endpoint(hostId, dependency.project, dependency.target_service);
    if (!source || !target || source === target) return [];
    const key = JSON.stringify([
      hostId,
      dependency.project,
      dependency.source_service,
      dependency.target_service,
    ]);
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
    hostId?: string | null;
    networkId?: string | null;
    projectKey?: string | null;
    publishedOnly?: boolean;
    exposure?: DisplayTopology['exposureFilter'];
    pinnedNetworkId?: string | null;
    profileState?: 'all' | 'default' | 'active' | 'inactive';
  } = {},
): DisplayTopology {
  const query = rawQuery.trim();
  const hostId = options.hostId ?? null;
  const networkId = options.networkId ?? null;
  const projectKey = options.projectKey ?? null;
  const publishedOnly = options.publishedOnly ?? false;
  const exposureFilter = options.exposure ?? 'all';
  const pinnedNetworkId = options.pinnedNetworkId ?? null;
  const profileStateFilter = options.profileState ?? 'all';
  const scopedTopology = hostId
    ? (() => {
        const containers = topology.containers.filter((item) => (item.host_id ?? 'local') === hostId);
        const networks = topology.networks.filter((item) => (item.host_id ?? 'local') === hostId);
        const volumes = topology.volumes.filter((item) => (item.host_id ?? 'local') === hostId);
        const nodeIds = new Set([...containers.map((item) => item.id), ...networks.map((item) => item.id), ...volumes.map((item) => item.id)]);
        return {
          ...topology,
          containers,
          networks,
          volumes,
          edges: topology.edges.filter((edge) => nodeIds.has(edge.source) && nodeIds.has(edge.target)),
          planned_services: topology.planned_services.filter((service) => (service.host_id ?? 'local') === hostId),
          compose_diagnostics: topology.compose_diagnostics.filter((item) => !item.host_id || item.host_id === hostId),
          compose_dependencies: topology.compose_dependencies.filter((item) => (item.host_id ?? 'local') === hostId),
          application_references: topology.application_references.filter((item) => item.source_engine_id === hostId),
        };
      })()
    : topology;
  const totalContainers = scopedTopology.containers.length;
  const totalNetworks = scopedTopology.networks.length;
  const normalizedQuery = query.toLowerCase();
  const containerById = new Map(scopedTopology.containers.map((container) => [container.id, container]));
  const selectedNetwork = networkId ? scopedTopology.networks.find((network) => network.id === networkId) : null;
  const networksByHostAndName = new Map<string, Network[]>();
  for (const network of scopedTopology.networks) {
    const key = JSON.stringify([network.host_id ?? 'local', network.name]);
    const matches = networksByHostAndName.get(key) ?? [];
    matches.push(network);
    networksByHostAndName.set(key, matches);
  }
  const scopedExposures = scopedTopology.exposures.filter((row) => {
    const backend = row.ingress?.backend;
    const rowContainerId = exposureContainerId(row);
    const rowContainer = rowContainerId ? containerById.get(rowContainerId) : undefined;
    const rowEngineId = backend?.engine_id ?? row.engine_id;
    if (rowEngineId !== (hostId || rowEngineId)) return false;
    if (rowContainerId && !rowContainer) return false;
    if (projectKey && (!rowContainer || composeProjectKey(rowContainer.host_id, rowContainer.compose_project ?? '') !== projectKey)) return false;
    if (publishedOnly && (!rowContainer || !hasCurrentPublishedBinding(rowContainer))) return false;
    if (selectedNetwork) {
      if (row.kind === 'ingress') {
        if (backend?.match_kind !== 'docker_network_address' || backend.engine_id !== (selectedNetwork.host_id ?? 'local') || backend.network_id !== selectedNetwork.id) return false;
        return true;
      }
      if (row.engine_id !== (selectedNetwork.host_id ?? 'local')) return false;
      if (rowContainer) {
        if (!containerIsMemberOfNetwork(scopedTopology, rowContainer.id, selectedNetwork.id)) return false;
      } else {
        const sameEngineNetworks = networksByHostAndName.get(JSON.stringify([row.engine_id, row.network_name])) ?? [];
        if (sameEngineNetworks.length !== 1 || sameEngineNetworks[0].id !== selectedNetwork.id) return false;
      }
    }
    if (normalizedQuery && !rowContainer && !`${row.evidence} ${row.source}`.toLowerCase().includes(normalizedQuery)) return false;
    return true;
  });
  const visibleRouteContainers = new Map(scopedExposures.flatMap((row) => row.ingress ? [[JSON.stringify([
    row.engine_id, row.ingress.provider, row.ingress.proxy_id, row.ingress.route_id,
  ]), row.ingress.backend?.container_id ?? (row.ingress.backend === undefined ? row.container_id : null)] as const] : []));
  const requiresResolvedBackend = Boolean(hostId || projectKey || publishedOnly || networkId || exposureFilter !== 'all');
  const visibleRoutes = scopedTopology.proxy_routes.filter((route) => {
    const containerId = visibleRouteContainers.get(ingressRouteKey(route));
    return containerId !== undefined && (containerId !== null || !requiresResolvedBackend);
  });
  const exposuresByContainer = new Map<string, Set<string>>();
  for (const exposure of scopedExposures) {
    const targetId = exposureContainerId(exposure);
    if (!targetId) continue;
    const classifications = exposuresByContainer.get(targetId) ?? new Set<string>();
    classifications.add(exposure.classification);
    exposuresByContainer.set(targetId, classifications);
  }
  const plannedServices = scopedTopology.planned_services.filter((service) =>
    (!projectKey || composeProjectKey(service.host_id, service.project) === projectKey) &&
    !networkId && !publishedOnly && exposureFilter === 'all' &&
    (profileStateFilter === 'all' || service.profile_state === profileStateFilter) &&
    (!normalizedQuery || `${service.project} ${service.service} ${service.profiles.join(' ')}`.toLowerCase().includes(normalizedQuery)),
  );
  const active = Boolean(query || hostId || networkId || projectKey || publishedOnly || exposureFilter !== 'all' || profileStateFilter !== 'all');
  const containerMatchReasons: Record<string, string[]> = {};
  const networkMatchReasons: Record<string, string[]> = {};
  const containerMatchBindings: Record<string, ContainerPort[]> = {};
  const projectContainers = scopedTopology.containers.filter((container) =>
    !projectKey || composeProjectKey(container.host_id, container.compose_project ?? '') === projectKey,
  );
  if (!query && !networkId && !projectKey && !publishedOnly && exposureFilter === 'all' && profileStateFilter === 'all') {
    return {
      topology: {
        ...scopedTopology,
        exposures: scopedExposures,
        proxy_routes: visibleRoutes,
        edges: [...scopedTopology.edges, ...composeDependencyEdges(scopedTopology, scopedTopology.containers, scopedTopology.planned_services)],
      },
      active,
      query,
      hostId,
      networkId,
      publishedOnly,
      exposureFilter,
      hasMatches: totalContainers > 0 || totalNetworks > 0 || scopedTopology.volumes.length > 0 || plannedServices.length > 0,
      totalContainers,
      totalNetworks,
      visibleContainers: totalContainers,
      visibleNetworks: totalNetworks,
      visiblePlannedServices: plannedServices.length,
      containerMatchReasons,
      networkMatchReasons,
      containerMatchBindings,
      plannedServices,
      profileStateFilter,
    };
  }

  const eligibleContainers = projectContainers.filter((container) =>
    (!networkId || containerIsMemberOfNetwork(scopedTopology, container.id, networkId)) &&
    (!publishedOnly || hasCurrentPublishedBinding(container)) &&
    (exposureFilter === 'all' || exposuresByContainer.get(container.id)?.has(exposureFilter)),
  );
  const visibleDetachedExposures = scopedExposures.filter((row) =>
    exposureContainerId(row) === null && (exposureFilter === 'all' || row.classification === exposureFilter),
  );
  const mountedContainersByVolume = new Map<string, Set<string>>();
  const mountedVolumesByContainer = new Map<string, Set<string>>();
  for (const edge of scopedTopology.edges) {
    if (edge.kind !== 'mount') continue;
    const containerIds = mountedContainersByVolume.get(edge.target) ?? new Set<string>();
    containerIds.add(edge.source);
    mountedContainersByVolume.set(edge.target, containerIds);
    const volumeIds = mountedVolumesByContainer.get(edge.source) ?? new Set<string>();
    volumeIds.add(edge.target);
    mountedVolumesByContainer.set(edge.source, volumeIds);
  }
  const directNetworkIds = new Set<string>();
  const directVolumeIds = new Set<string>();
  if (normalizedQuery) {
    for (const network of scopedTopology.networks) {
      if (
        network.name.toLowerCase().includes(normalizedQuery) &&
        (!networkId || network.id === networkId) &&
        (!projectKey && !publishedOnly && !networkId || eligibleContainers.some((container) =>
          containerIsMemberOfNetwork(scopedTopology, container.id, network.id),
        ))
      ) {
        directNetworkIds.add(network.id);
        networkMatchReasons[network.id] = [`Network name: ${network.name}`];
      }
    }
  }
  if (normalizedQuery) {
    const eligibleContainerIds = new Set(eligibleContainers.map((container) => container.id));
    const eligibleMountedVolumeIds = new Set<string>();
    for (const containerId of eligibleContainerIds) {
      for (const volumeId of mountedVolumesByContainer.get(containerId) ?? []) eligibleMountedVolumeIds.add(volumeId);
    }
    for (const volume of scopedTopology.volumes) {
      if (!volume.name.toLowerCase().includes(normalizedQuery)) continue;
      const unrestricted = !networkId && !projectKey && !publishedOnly;
      if (unrestricted || eligibleMountedVolumeIds.has(volume.id)) directVolumeIds.add(volume.id);
    }
  }
  const directMountedContainerIds = new Set<string>();
  for (const volumeId of directVolumeIds) {
    for (const containerId of mountedContainersByVolume.get(volumeId) ?? []) directMountedContainerIds.add(containerId);
  }
  const matchedContainers = eligibleContainers.filter((container) => {
    const reasons: string[] = [];
    if (normalizedQuery) {
      if (container.name.toLowerCase().includes(normalizedQuery)) reasons.push(`Name: ${container.name}`);
      if (container.status.toLowerCase().includes(normalizedQuery)) reasons.push(`Status: ${container.status}`);
      if (container.compose_project?.toLowerCase().includes(normalizedQuery)) reasons.push(`Project: ${container.compose_project}`);
      if (container.compose_service?.toLowerCase().includes(normalizedQuery)) reasons.push(`Service: ${container.compose_service}`);
      const attachments = getContainerNetworkAttachments(scopedTopology, container);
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
      const mountedToDirectVolume = directMountedContainerIds.has(container.id);
      if (mountedToDirectVolume) reasons.push('Mounted volume');
      containerMatchReasons[container.id] = reasons;
      const attachedToDirectNetwork = [...directNetworkIds].some((id) => containerIsMemberOfNetwork(scopedTopology, container.id, id));
      if (reasons.length === 0 && !attachedToDirectNetwork && !mountedToDirectVolume) return false;
    }
    return true;
  });
  const matchedContainerIds = new Set(matchedContainers.map((container) => container.id));
  const allNetworkIds = new Set(scopedTopology.networks.map((network) => network.id));
  const connectedNetworkIds = new Set<string>(directNetworkIds);
  for (const edge of scopedTopology.edges) {
    if (edge.kind !== undefined && edge.kind !== 'membership') continue;
    if (matchedContainerIds.has(edge.source) && allNetworkIds.has(edge.target)) connectedNetworkIds.add(edge.target);
    if (matchedContainerIds.has(edge.target) && allNetworkIds.has(edge.source)) connectedNetworkIds.add(edge.source);
  }
  if (networkId && allNetworkIds.has(networkId)) connectedNetworkIds.add(networkId);
  if (pinnedNetworkId && allNetworkIds.has(pinnedNetworkId)) connectedNetworkIds.add(pinnedNetworkId);
  const networks = scopedTopology.networks.filter((network) => connectedNetworkIds.has(network.id));
  const connectedVolumeIds = new Set<string>();
  for (const id of matchedContainerIds) {
    for (const volumeId of mountedVolumesByContainer.get(id) ?? []) connectedVolumeIds.add(volumeId);
  }
  const attachedVolumeIds = new Set(mountedContainersByVolume.keys());
  const showAllVolumes = !normalizedQuery && !networkId && !projectKey && !publishedOnly && exposureFilter === 'all' && profileStateFilter === 'all';
  const volumes = scopedTopology.volumes.filter((volume) =>
    directVolumeIds.has(volume.id) || connectedVolumeIds.has(volume.id) || (showAllVolumes && !attachedVolumeIds.has(volume.id)),
  );
  const visibleNetworkIds = new Set(networks.map((network) => network.id));
  const visibleVolumeIds = new Set(volumes.map((volume) => volume.id));
  const edges = [
    ...scopedTopology.edges.filter((edge) => {
      if (edge.kind === 'compose_dependency') return false;
      if (edge.kind === 'mount') return matchedContainerIds.has(edge.source) && visibleVolumeIds.has(edge.target);
      if (edge.kind === 'namespace_share') return matchedContainerIds.has(edge.source) && matchedContainerIds.has(edge.target);
      return edge.kind === undefined || edge.kind === 'membership'
        ? ((matchedContainerIds.has(edge.source) && visibleNetworkIds.has(edge.target)) || (visibleNetworkIds.has(edge.source) && matchedContainerIds.has(edge.target)))
        : false;
    }),
    ...composeDependencyEdges(scopedTopology, matchedContainers, plannedServices),
  ];
  return {
    topology: {
      ...scopedTopology,
      containers: matchedContainers,
      networks,
      volumes,
      edges,
      application_references: scopedTopology.application_references.filter((reference) => matchedContainerIds.has(reference.source_container_id)),
      planned_services: plannedServices,
      exposures: [
        ...scopedExposures.filter((row) => {
          const containerId = exposureContainerId(row);
          return containerId !== null && matchedContainerIds.has(containerId);
        }),
        ...visibleDetachedExposures,
      ],
      proxy_routes: visibleRoutes.filter((route) => {
        const containerId = visibleRouteContainers.get(ingressRouteKey(route));
        return !containerId || matchedContainerIds.has(containerId);
      }),
    },
    active,
    query,
    hostId,
    networkId,
    publishedOnly,
    exposureFilter,
    hasMatches: matchedContainers.length > 0 || visibleDetachedExposures.length > 0 || volumes.length > 0 || plannedServices.length > 0 || directNetworkIds.size > 0 || Boolean(networkId && allNetworkIds.has(networkId)) || Boolean(pinnedNetworkId && allNetworkIds.has(pinnedNetworkId)),
    totalContainers,
    totalNetworks,
    visibleContainers: matchedContainers.length,
    visibleNetworks: networks.length,
    visiblePlannedServices: plannedServices.length,
    containerMatchReasons,
    networkMatchReasons,
    containerMatchBindings,
    plannedServices,
    profileStateFilter,
  };
}

export function getNetworkMembersWithAttachments(
  topology: Topology,
  networkId: string,
): NetworkMember[] {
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
          resolveAttachmentNetwork(topology, container, name, endpoint)?.id === networkId,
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
      const network = resolveAttachmentNetwork(topology, container, name, endpoint);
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
      (left.host_id ?? '').localeCompare(right.host_id ?? '') ||
      (left.compose_project ?? '').localeCompare(right.compose_project ?? '') ||
      left.name.localeCompare(right.name) ||
      left.id.localeCompare(right.id),
  );
}

export function composeServiceInstances(
  containers: Container[],
  project: string,
  service: string,
  hostId?: string | null,
): Container[] {
  return containers
    .filter((container) =>
      !container.compose_oneoff &&
      container.compose_project === project &&
      container.compose_service === service &&
      (hostId === undefined || (container.host_id ?? 'local') === (hostId ?? 'local')),
    )
    .sort((left, right) => left.id.localeCompare(right.id));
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
