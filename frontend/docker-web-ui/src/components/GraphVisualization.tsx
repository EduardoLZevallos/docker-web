import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import cytoscape from 'cytoscape';
import type { NodeSelection, NodeKind, ProxyRoute, ThemeName, Topology } from '../types';
import { composeServiceInstances, ingressRouteKey } from '../utils/topology';
import { installGraphBridge } from '../e2e/graphBridge';
import { MAX_EDGE_WIDTH, MAX_NODE_BORDER_WIDTH, routeTopologyEdges } from './edgeRouting';
import './GraphVisualization.css';

const CONTAINER_NODE_PREFIX = 'container:';
const NETWORK_NODE_PREFIX = 'network:';
const PLANNED_NODE_PREFIX = 'planned-service:';
const VOLUME_NODE_PREFIX = 'volume:';
const MIN_ZOOM = 0.1;
const MAX_ZOOM = 4;
const ZOOM_STEP = 1.2;
const GRAPH_FIT_PADDING = 28;

function ZoomIcon({ direction }: { direction: 'in' | 'out' }) {
  return (
    <svg
      width="18"
      height="18"
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.7"
      strokeLinecap="round"
      aria-hidden="true"
    >
      <circle cx="10.5" cy="10.5" r="6.5" />
      <path d="m15.25 15.25 4.25 4.25M8 10.5h5" />
      {direction === 'in' && <path d="M10.5 8v5" />}
    </svg>
  );
}

interface EmptyState {
  testId: string;
  title: string;
  description: string;
}

interface GraphVisualizationProps {
  topology: Topology | null;
  theme: ThemeName;
  selection: NodeSelection | null;
  onSelect: (selection: NodeSelection | null) => void;
  emptyState: EmptyState;
  layoutKey: string;
  ingressPaths: boolean;
  ingressRoutes: ProxyRoute[];
  onToggleIngress: (enabled: boolean) => void;
  activeIngressKey: string | null;
  onIngressSelect: (routeKey: string) => void;
  referencesStale?: boolean;
}

interface GraphNodeData {
  id: string;
  rawId: string;
  kind: NodeKind | 'ingress-host' | 'proxy-hop';
  label: string;
  group: 'namespace' | 'retained' | 'unreported' | 'none';
  systemNetwork: boolean;
  project?: string | null;
  service?: string | null;
  host_id?: string | null;
  routeKey?: string;
}

interface UnattachedCounts {
  namespace: number;
  retained: number;
  unreported: number;
  total: number;
}

interface GraphEdgeData {
  id: string;
  source: string;
  target: string;
  rawSource: string;
  rawTarget: string;
  kind: 'membership' | 'namespace_share' | 'compose_dependency' | 'mount' | 'application_reference' | 'ingress-host-proxy' | 'ingress-proxy-backend';
  label: string;
  routeKey?: string;
}

type GraphElementDefinition =
  | { group: 'nodes'; data: GraphNodeData }
  | { group: 'edges'; data: GraphEdgeData };

function containerGraphId(rawId: string): string {
  return `${CONTAINER_NODE_PREFIX}${rawId}`;
}

function networkGraphId(rawId: string): string {
  return `${NETWORK_NODE_PREFIX}${rawId}`;
}

function plannedGraphId(rawId: string): string {
  return `${PLANNED_NODE_PREFIX}${rawId}`;
}

function volumeGraphId(rawId: string): string {
  return `${VOLUME_NODE_PREFIX}${rawId}`;
}

const ingressHostId = (host: string, routeKey: string) => `ingress-host:${JSON.stringify([host.toLowerCase(), routeKey])}`;
const ingressProxyId = (routeKey: string) => `ingress-proxy:${routeKey}`;

function membershipIndex(topology: Topology): Map<string, Set<string>> {
  const containers = new Set(topology.containers.map((container) => container.id));
  const networks = new Set(topology.networks.map((network) => network.id));
  const memberships = new Map<string, Set<string>>();
  for (const edge of topology.edges) {
    if (edge.kind !== undefined && edge.kind !== 'membership') continue;
    const pair = networks.has(edge.source) && containers.has(edge.target)
      ? [edge.target, edge.source]
      : networks.has(edge.target) && containers.has(edge.source)
        ? [edge.source, edge.target]
        : null;
    if (!pair) continue;
    const [containerId, networkId] = pair;
    const set = memberships.get(containerId) ?? new Set<string>();
    set.add(networkId);
    memberships.set(containerId, set);
  }
  return memberships;
}

const GRAPH_LABEL_MAX_WIDTH = 92;
const GRAPH_LABEL_FONT_FAMILY = 'ui-monospace, SFMono-Regular, Consolas, monospace';
const GRAPH_LABEL_FONT_SIZE = 14;
const GRAPH_LABEL_FONT_WEIGHT = 500;
const GRAPH_LABEL_FONT = `${GRAPH_LABEL_FONT_WEIGHT} ${GRAPH_LABEL_FONT_SIZE}px ${GRAPH_LABEL_FONT_FAMILY}`;
const GRAPH_LABEL_SEGMENTER = new Intl.Segmenter(undefined, { granularity: 'grapheme' });

type TextWidth = (text: string) => number;

function createTextWidth(): TextWidth {
  const context = document.createElement('canvas').getContext('2d');
  if (context) context.font = GRAPH_LABEL_FONT;
  const widths = new Map<string, number>();
  return (text) => {
    const cached = widths.get(text);
    if (cached !== undefined) return cached;
    const width = context?.measureText(text).width ?? [...text].length * 14;
    widths.set(text, width);
    return width;
  };
}

function splitGraphemes(value: string): string[] {
  return Array.from(
    GRAPH_LABEL_SEGMENTER.segment(value),
    ({ segment }) => segment,
  );
}

function fitGraphemes(value: string, measureText: TextWidth): string[] {
  const replacement = measureText('…') <= GRAPH_LABEL_MAX_WIDTH ? '…' : '#';
  return splitGraphemes(value).map((grapheme) =>
    measureText(grapheme) <= GRAPH_LABEL_MAX_WIDTH ? grapheme : replacement,
  );
}

function lineEnd(
  graphemes: string[],
  start: number,
  measureText: TextWidth,
): number {
  let end = start;
  while (end < graphemes.length) {
    const candidate = graphemes.slice(start, end + 1).join('');
    if (end > start && measureText(candidate) > GRAPH_LABEL_MAX_WIDTH) break;
    end += 1;
  }
  return end;
}

function normalizedGraphName(name: string, id: string): string {
  return name.replace(/\s+/gu, ' ').trim() || id;
}

function compactGraphLabel(name: string, id: string, measureText: TextWidth): string {
  const value = normalizedGraphName(name, id);
  const graphemes = fitGraphemes(value, measureText);
  const safeValue = graphemes.join('');
  if (measureText(safeValue) <= GRAPH_LABEL_MAX_WIDTH) return safeValue;

  const delimiterBreaks = graphemes
    .map((grapheme, index) => ({ grapheme, index }))
    .filter(({ grapheme, index }) =>
      ['-', '_', '.'].includes(grapheme) && index > 0 && index < graphemes.length - 1,
    )
    .map(({ index }) => ({
      index,
      first: graphemes.slice(0, index).join(''),
      second: graphemes.slice(index + 1).join(''),
    }))
    .filter(({ first, second }) =>
      measureText(first) <= GRAPH_LABEL_MAX_WIDTH &&
      measureText(second) <= GRAPH_LABEL_MAX_WIDTH,
    )
    .sort((left, right) =>
      Math.abs(measureText(left.first) - measureText(left.second)) -
      Math.abs(measureText(right.first) - measureText(right.second)),
    );
  const delimiterBreak = delimiterBreaks[0];
  if (delimiterBreak) return `${delimiterBreak.first}\n${delimiterBreak.second}`;

  const firstEnd = lineEnd(graphemes, 0, measureText);
  const first = graphemes.slice(0, firstEnd).join('');
  const secondEnd = lineEnd(graphemes, firstEnd, measureText);
  if (secondEnd === graphemes.length) {
    return `${first}\n${graphemes.slice(firstEnd).join('')}`;
  }

  const center = (firstEnd + graphemes.length) / 2;
  const emojiIndex = graphemes.findIndex((grapheme, index) =>
    index >= firstEnd && /\p{Extended_Pictographic}/u.test(grapheme),
  );
  let bestStart = firstEnd;
  let bestEnd = lineEnd(graphemes, bestStart, measureText);
  let bestDistance = Math.abs((bestStart + bestEnd) / 2 - center);
  let bestIncludesEmoji = emojiIndex >= bestStart && emojiIndex < bestEnd;
  for (let start = firstEnd + 1; start < graphemes.length; start += 1) {
    const end = lineEnd(graphemes, start, measureText);
    const distance = Math.abs((start + end) / 2 - center);
    const includesEmoji = emojiIndex >= start && emojiIndex < end;
    if ((includesEmoji && !bestIncludesEmoji) ||
      (includesEmoji === bestIncludesEmoji &&
        (distance < bestDistance || (distance === bestDistance && end - start > bestEnd - bestStart)))) {
      bestStart = start;
      bestEnd = end;
      bestDistance = distance;
      bestIncludesEmoji = includesEmoji;
    }
  }
  return `${first}\n${graphemes.slice(bestStart, bestEnd).join('')}`;
}

function graphLabels(topology: Topology, measureText: TextWidth): Map<string, string> {
  const scopedName = (hostId: string | null | undefined, name: string) => {
    if (topology.hosts.length < 2 || !hostId) return name;
    const host = topology.hosts.find((candidate) => candidate.id === hostId);
    return host ? `${host.name} · ${name}` : name;
  };
  const entries = [
    ...topology.containers.map((item) => ({
      key: `container:${item.id}`, id: item.id, name: scopedName(item.host_id, item.name),
    })),
    ...topology.networks.map((item) => ({
      key: `network:${item.id}`, id: item.id, name: scopedName(item.host_id, item.name),
    })),
  ].sort((a, b) => a.id.localeCompare(b.id));
  const labels = new Map(entries.map(({ key, id, name }) => [
    key,
    compactGraphLabel(name, id, measureText),
  ]));
  const buckets = new Map<string, typeof entries>();
  for (const entry of entries) {
    const label = labels.get(entry.key) ?? '';
    const bucket = buckets.get(label) ?? [];
    bucket.push(entry);
    buckets.set(label, bucket);
  }
  const collisionBuckets = [...buckets.values()].filter((bucket) => bucket.length > 1);
  const colliding = new Set(
    collisionBuckets.flatMap((bucket) => bucket.map((entry) => entry.key)),
  );
  // Use a name fragment that occurs in only one node in each collision group.
  // Prefer later fragments, which often retain service or replica suffixes.
  const usedLabels = new Set(entries
    .filter((entry) => !colliding.has(entry.key))
    .map((entry) => labels.get(entry.key) ?? ''));
  for (const bucket of collisionBuckets) {
    const fragmentCounts = new Map<string, number>();
    const candidates = bucket.map((entry) => {
      const name = fitGraphemes(normalizedGraphName(entry.name, entry.id), measureText);
      const firstEnd = lineEnd(name, 0, measureText);
      const first = name.slice(0, firstEnd).join('');
      const fragments = new Set<string>();
      for (let start = name.length - 1; start >= firstEnd; start -= 1) {
        const end = lineEnd(name, start, measureText);
        const fragment = name.slice(start, end).join('');
        if (fragment) fragments.add(fragment);
      }
      for (const fragment of fragments) {
        fragmentCounts.set(fragment, (fragmentCounts.get(fragment) ?? 0) + 1);
      }
      return { entry, first, fragments };
    });
    for (const { entry, first, fragments } of candidates) {
      const distinguishingFragment = [...fragments].find((fragment) =>
        fragmentCounts.get(fragment) === 1 && !usedLabels.has(`${first}\n${fragment}`),
      );
      let chosen = `${first}\n${distinguishingFragment ?? `#${entry.id.slice(0, 8)}`}`;
      let ordinal = 1;
      while (usedLabels.has(chosen)) {
        chosen = `${first}\n#${ordinal.toString(36).slice(-8)}`;
        ordinal += 1;
      }
      labels.set(entry.key, chosen);
      usedLabels.add(chosen);
    }
  }
  return labels;
}

type ContainerGroup = 'namespace' | 'retained' | 'unreported' | 'none';

function containerGroups(
  topology: Topology,
  memberships: Map<string, Set<string>>,
): Map<string, ContainerGroup> {
  const namespaceIds = new Set(topology.edges
    .filter((edge) => edge.kind === 'namespace_share')
    .map((edge) => edge.source));
  return new Map(topology.containers.map((container) => {
    const sharesNamespace = namespaceIds.has(container.id) ||
      (container.network_mode ?? '').startsWith('container:') ||
      (container.network_mode ?? '').startsWith('service:');
    const group: ContainerGroup = memberships.has(container.id)
      ? 'none'
      : sharesNamespace
        ? 'namespace'
        : Object.keys(container.networks).length > 0
          ? 'retained'
          : 'unreported';
    return [container.id, group];
  }));
}

function isSystemNetwork(name: string, driver: string): boolean {
  return (name === 'bridge' && driver === 'bridge') ||
    (name === 'host' && driver === 'host') || (name === 'none' && driver === 'null');
}

function buildGraphElements(
  topology: Topology,
  groups: Map<string, ContainerGroup>,
  labels: Map<string, string>,
  ingressRoutes: ProxyRoute[],
  applicationReferences: boolean,
  referencesStale: boolean,
): GraphElementDefinition[] {
  const elements: GraphElementDefinition[] = [];
  const containerIds = new Map<string, string>();
  const networkIds = new Map<string, string>();
  const volumeIds = new Map<string, string>();

  for (const container of topology.containers) {
    const internalId = containerGraphId(container.id);
    containerIds.set(container.id, internalId);
    elements.push({
      group: 'nodes',
      data: {
        id: internalId,
        rawId: container.id,
        kind: 'container',
        label: `${labels.get(`container:${container.id}`) ?? (container.name || container.id)}${container.health === 'unhealthy' ? ' · UNHEALTHY' : ''}`,
        group: groups.get(container.id) ?? 'unreported',
        systemNetwork: false,
        project: container.compose_project,
        service: container.compose_service,
        host_id: container.host_id,
      },
    });
  }

  for (const network of topology.networks) {
    const internalId = networkGraphId(network.id);
    networkIds.set(network.id, internalId);
    elements.push({
      group: 'nodes',
      data: {
        id: internalId,
        rawId: network.id,
        kind: 'network',
        label: labels.get(`network:${network.id}`) ?? (network.name || network.id),
        group: 'none',
        systemNetwork: isSystemNetwork(network.name, network.driver),
      },
    });
  }

  for (const volume of topology.volumes) {
    const internalId = volumeGraphId(volume.id);
    volumeIds.set(volume.id, internalId);
    elements.push({ group: 'nodes', data: { id: internalId, rawId: volume.id, kind: 'volume', label: volume.name, group: 'none', systemNetwork: false, host_id: volume.host_id } });
  }

  for (const service of topology.planned_services) {
    elements.push({
      group: 'nodes',
      data: {
        id: plannedGraphId(service.id), rawId: service.id, kind: 'planned-service',
        label: `${service.project}/${service.service}`, group: 'none', systemNetwork: false,
        project: service.project, service: service.service,
        host_id: service.host_id ?? 'local',
      },
    });
  }

  const plannedIds = new Set(topology.planned_services.map((service) => service.id));
  const resolveNode = (rawId: string): string | undefined =>
    containerIds.get(rawId) ?? networkIds.get(rawId) ??
    (plannedIds.has(rawId) ? plannedGraphId(rawId) : undefined);

  const seenEdges = new Set<string>();
  for (const edge of topology.edges) {
    const source = edge.kind === 'namespace_share' || edge.kind === 'mount'
      ? containerIds.get(edge.source)
      : resolveNode(edge.source);
    const target = edge.kind === 'namespace_share'
      ? containerIds.get(edge.target)
      : edge.kind === 'mount' ? volumeIds.get(edge.target)
      : resolveNode(edge.target);
    if (!source || !target) {
      continue;
    }

    const kind = edge.kind ?? 'membership';
    const id = kind === 'membership'
      ? `edge:${source}->${target}`
      : `edge:${kind}:${source}->${target}${kind === 'mount' ? `:${edge.destination ?? ''}` : ''}`;
    if (seenEdges.has(id)) {
      continue;
    }
    seenEdges.add(id);
    elements.push({
      group: 'edges',
      data: {
        id,
        source,
        target,
        rawSource: edge.source,
        rawTarget: edge.target,
        kind,
        label: kind === 'namespace_share' ? 'Configured to share namespace'
          : kind === 'compose_dependency' ? (edge.condition ? `depends on · ${edge.condition}` : 'depends on') : '',
      },
    });
  }

  if (applicationReferences && !referencesStale) for (const reference of topology.application_references) {
    if (reference.resolution !== 'resolved' || !reference.target_container_id) continue;
    const source = containerIds.get(reference.source_container_id);
    const target = containerIds.get(reference.target_container_id);
    if (!source || !target) continue;
    elements.push({ group: 'edges', data: {
      id: `application-reference:${reference.source_engine_id}:${reference.source_container_id}:${reference.provenance}:${reference.reference_id}`,
      source, target, rawSource: reference.source_container_id, rawTarget: reference.target_container_id,
      kind: 'application_reference', label: `${reference.reference_id} · ${reference.provenance}`,
    } });
  }

  const onlineEngines = new Set(topology.hosts.filter((host) => host.online).map((host) => host.id));
  const runningContainers = new Map(topology.containers
    .filter((container) => container.state === 'running')
    .map((container) => [container.id, container]));
  for (const route of ingressRoutes) {
    const routeKey = ingressRouteKey(route);
    const proxyId = ingressProxyId(routeKey);
    elements.push({ group: 'nodes', data: { id: proxyId, rawId: routeKey, routeKey, kind: 'proxy-hop', label: route.proxy_id, group: 'none', systemNetwork: false } });
    const hostnames = new Set(route.hostnames.map((hostname) => hostname.toLowerCase()));
    for (const hostname of hostnames) {
      const hostId = ingressHostId(hostname, routeKey);
      elements.push({ group: 'nodes', data: { id: hostId, rawId: routeKey, routeKey, kind: 'ingress-host', label: hostname, group: 'none', systemNetwork: false } });
      elements.push({ group: 'edges', data: { id: `ingress-edge:host:${hostId}`, source: hostId, target: proxyId, rawSource: hostname, rawTarget: route.proxy_id, routeKey, kind: 'ingress-host-proxy', label: '' } });
    }

    const backend = route.backend;
    const container = backend && runningContainers.get(backend.container_id);
    if (backend && container && onlineEngines.has(backend.engine_id) &&
        (container.host_id === backend.engine_id || (!container.host_id && topology.hosts.length === 1))) {
      elements.push({ group: 'edges', data: { id: `ingress-edge:backend:${routeKey}`, source: proxyId, target: containerGraphId(backend.container_id), rawSource: route.proxy_id, rawTarget: backend.container_id, routeKey, kind: 'ingress-proxy-backend', label: '' } });
    }
  }

  return elements;
}

function applyGraphElements(
  cy: cytoscape.Core,
  topology: Topology,
  groups: Map<string, ContainerGroup>,
  labels: Map<string, string>,
  ingressRoutes: ProxyRoute[],
  applicationReferences: boolean,
  referencesStale: boolean,
): boolean {
  const definitions = buildGraphElements(topology, groups, labels, ingressRoutes, applicationReferences, referencesStale);
  const nextIds = new Set(definitions.map((definition) => definition.data.id));
  const stale = cy.elements().filter((element) => !nextIds.has(element.id()));
  let structuralChange = stale.length > 0;

  if (stale.length > 0) {
    stale.remove();
  }

  for (const definition of definitions) {
    const existing = cy.getElementById(definition.data.id);
    if (existing.length > 0) {
      if (definition.group === 'edges' &&
          (existing.source().id() !== definition.data.source || existing.target().id() !== definition.data.target)) {
        existing.move({ source: definition.data.source, target: definition.data.target });
        structuralChange = true;
      }
      if (definition.group === 'nodes' && (
        existing.data('group') !== definition.data.group ||
        existing.data('label') !== definition.data.label ||
        existing.data('systemNetwork') !== definition.data.systemNetwork
      )) structuralChange = true;
      existing.data(definition.data);
    } else {
      cy.add(definition as cytoscape.ElementDefinition);
      structuralChange = true;
    }
  }

  return structuralChange;
}

function graphStyle(canvas: HTMLElement): cytoscape.StylesheetJson {
  // Cytoscape draws to canvas, so resolve the same palette the legend uses.
  const tokens = getComputedStyle(canvas);
  const color = (token: string) => tokens.getPropertyValue(token).trim();
  const highlightColor = color('--graph-highlight');

  return [
    {
      selector: 'node',
      style: {
        label: 'data(label)',
        'font-family': GRAPH_LABEL_FONT_FAMILY,
        'font-size': GRAPH_LABEL_FONT_SIZE,
        'font-weight': GRAPH_LABEL_FONT_WEIGHT,
        'text-halign': 'center',
        'text-valign': 'center',
        'text-wrap': 'wrap',
        'text-max-width': `${GRAPH_LABEL_MAX_WIDTH}px`,
        'text-overflow-wrap': 'anywhere',
        width: 112,
        height: 48,
        'corner-radius': '6px',
        'border-width': 1,
        'transition-property': 'border-color, border-width',
        'transition-duration': 150,
      },
    },
    {
      selector: 'node[kind = "ingress-host"]',
      style: { shape: 'round-rectangle', width: 150, height: 42, 'background-color': color('--network-fill'), 'border-color': color('--compose-edge'), color: color('--text'), 'border-width': 2 },
    },
    {
      selector: 'node[kind = "proxy-hop"]',
      style: { shape: 'round-rectangle', width: 130, height: 42, 'background-color': color('--container-fill'), 'border-color': color('--container-key'), color: color('--container-text'), 'border-style': 'dashed', 'border-width': 2 },
    },
    {
      selector: 'node[kind = "container"]',
      style: {
        shape: 'round-rectangle',
        'corner-radius': '24px',
        'background-color': color('--container-fill'),
        'border-color': color('--container-key'),
        color: color('--container-text'),
      },
    },
    {
      selector: 'node[kind = "planned-service"]',
      style: {
        shape: 'round-rectangle',
        'background-color': color('--container-fill'),
        'border-color': color('--container-key'),
        'border-style': 'dashed',
        'border-width': 2,
        color: color('--container-text'),
      },
    },
    {
      selector: 'node[kind = "network"]',
      style: {
        shape: 'round-rectangle',
        height: 44,
        'background-color': color('--network-fill'),
        'border-color': color('--network-key'),
        color: color('--network-text'),
      },
    },
    {
      selector: 'node[kind = "volume"]',
      style: { shape: 'diamond', width: 34, height: 34, 'background-color': color('--network-fill'), 'border-color': color('--network-key'), color: color('--network-text') },
    },
    {
      selector: 'node[kind = "network"][?systemNetwork]',
      style: {
        shape: 'hexagon',
        'border-width': 2,
        'border-style': 'dashed',
      },
    },
    {
      selector: 'node[kind = "container"][group = "namespace"]',
      style: { 'border-style': 'dashed' },
    },
    {
      selector: 'node[kind = "container"][group = "retained"]',
      style: { 'border-style': 'double' },
    },
    {
      selector: 'node[kind = "container"][group = "unreported"]',
      style: { 'border-style': 'dotted' },
    },
    {
      selector: 'edge',
      style: {
        width: 1.5,
        'line-color': color('--graph-edge'),
        'curve-style': 'straight',
        'edge-distances': 'node-position',
        opacity: 0.8,
        'transition-property': 'line-color, width, opacity',
        'transition-duration': 150,
      },
    },
    {
      selector: 'edge[kind = "ingress-host-proxy"]',
      style: { 'line-color': color('--compose-edge'), 'target-arrow-shape': 'triangle', 'target-arrow-color': color('--compose-edge'), width: 2.5 },
    },
    {
      selector: 'edge[kind = "ingress-proxy-backend"]',
      style: { 'line-style': 'dashed', 'line-color': color('--container-key'), 'target-arrow-shape': 'triangle', 'target-arrow-color': color('--container-key'), width: 2.5 },
    },
    {
      selector: 'edge[kind = "namespace_share"]',
      style: {
        'line-style': 'dashed',
        'line-color': color('--namespace-edge'),
        'target-arrow-shape': 'triangle',
        'target-arrow-color': color('--namespace-edge'),
        'arrow-scale': 1.15,
        label: 'data(label)',
        'font-size': 9,
        'text-rotation': 'autorotate',
        'text-background-color': color('--panel-bg'),
        'text-background-opacity': 0.9,
        'text-background-padding': '2px',
        color: color('--text'),
      },
    },
    {
      selector: 'edge[kind = "mount"]',
      style: { 'line-style': 'dashed', 'line-color': color('--network-key'), 'target-arrow-shape': 'triangle', 'target-arrow-color': color('--network-key'), 'arrow-scale': 0.8 },
    },
    {
      selector: 'edge[kind = "compose_dependency"]',
      style: {
        'line-style': 'dotted',
        'line-color': color('--compose-edge'),
        'target-arrow-shape': 'triangle',
        'target-arrow-color': color('--compose-edge'),
        'arrow-scale': 1.15,
        label: 'data(label)',
        'font-size': 9,
        'text-rotation': 'autorotate',
        'text-background-color': color('--panel-bg'),
        'text-background-opacity': 0.9,
        'text-background-padding': '2px',
        color: color('--text'),
      },
    },
    {
      selector: 'edge[kind = "application_reference"]',
      style: {
        'line-style': 'dashed', 'line-color': color('--application-reference-edge'),
        'target-arrow-shape': 'triangle', 'target-arrow-color': color('--application-reference-edge'),
        'arrow-scale': 1.2, label: 'data(label)', 'font-size': 9, 'text-rotation': 'autorotate',
        'text-background-color': color('--panel-bg'), 'text-background-opacity': 0.9,
        'text-background-padding': '2px', color: color('--text'),
      },
    },
    {
      selector: 'node.highlighted',
      style: {
        'border-width': 3,
        'border-color': highlightColor,
      },
    },
    {
      selector: 'node.selected',
      style: {
        'border-width': MAX_NODE_BORDER_WIDTH,
        'border-color': highlightColor,
      },
    },
    {
      selector: 'edge.highlighted',
      style: {
        width: 3,
        'line-color': highlightColor,
        opacity: 1,
      },
    },
    {
      selector: 'edge.dimmed',
      style: { opacity: 0.18 },
    },
    {
      selector: 'edge.focused',
      style: {
        width: MAX_EDGE_WIDTH,
        'line-color': highlightColor,
        'target-arrow-color': highlightColor,
        opacity: 1,
      },
    },
    { selector: 'node.path-active', style: { 'border-width': 3, 'border-color': highlightColor } },
    { selector: 'edge.path-active', style: { 'line-color': highlightColor, 'target-arrow-color': highlightColor, width: 4, opacity: 1 } },
  ];
}

function applySelection(
  cy: cytoscape.Core,
  selection: NodeSelection | null,
  topology: Topology,
): void {
  cy.elements().removeClass('selected highlighted focused dimmed');

  if (!selection) {
    return;
  }

  const internalId =
    selection.kind === 'container'
      ? containerGraphId(selection.id)
      : selection.kind === 'network'
        ? networkGraphId(selection.id)
        : selection.kind === 'volume' ? volumeGraphId(selection.id) : plannedGraphId(selection.id);
  let node: cytoscape.CollectionReturnValue = cy.$id(internalId);
  if (node.length === 0 && selection.kind === 'planned-service' && selection.project && selection.service) {
    const representative = composeServiceInstances(
      topology.containers,
      selection.project,
      selection.service,
      selection.hostId,
    )[0];
    if (representative) node = cy.$id(containerGraphId(representative.id));
  }

  if (node.length === 0) {
    return;
  }

  node.addClass('selected');
  node.component().addClass('highlighted');
  cy.edges().addClass('dimmed');
  node.connectedEdges().removeClass('dimmed');
  node.connectedEdges().addClass('focused');
}

function layoutMembership(
  cy: cytoscape.Core,
  topology: Topology,
  memberships: Map<string, Set<string>>,
  groups: Map<string, ContainerGroup>,
): void {
  if (topology.hosts.length < 2) {
    layoutMembershipSingle(cy, topology, memberships, groups);
    return;
  }

  const hostIds = topology.hosts.map((host) => host.id);
  const knownHostIds = new Set(hostIds);
  const hasUnscopedNodes = topology.containers.some((item) => !item.host_id || !knownHostIds.has(item.host_id)) ||
    topology.networks.some((item) => !item.host_id || !knownHostIds.has(item.host_id)) ||
    topology.volumes.some((item) => !item.host_id || !knownHostIds.has(item.host_id)) ||
    topology.planned_services.some((item) => !knownHostIds.has(item.host_id ?? 'local'));
  const bands: Array<string | null> = [...hostIds, ...(hasUnscopedNodes ? [null] : [])];
  let nextTop = 0;

  for (const hostId of bands) {
    const containers = topology.containers.filter((item) => hostId === null
      ? !item.host_id || !knownHostIds.has(item.host_id)
      : item.host_id === hostId);
    const networks = topology.networks.filter((item) => hostId === null
      ? !item.host_id || !knownHostIds.has(item.host_id)
      : item.host_id === hostId);
    const volumes = topology.volumes.filter((item) => hostId === null
      ? !item.host_id || !knownHostIds.has(item.host_id)
      : item.host_id === hostId);
    const plannedServices = topology.planned_services.filter((item) => hostId === null
      ? !knownHostIds.has(item.host_id ?? 'local')
      : (item.host_id ?? 'local') === hostId);
    if (containers.length === 0 && networks.length === 0 && volumes.length === 0 && plannedServices.length === 0) continue;

    const nodeIds = new Set([
      ...containers.map((item) => containerGraphId(item.id)),
      ...networks.map((item) => networkGraphId(item.id)),
      ...volumes.map((item) => volumeGraphId(item.id)),
      ...plannedServices.map((item) => plannedGraphId(item.id)),
    ]);
    layoutMembershipSingle(cy, { containers, networks, volumes, planned_services: plannedServices }, memberships, groups);

    const bandNodes = cy.nodes().filter((node) => nodeIds.has(node.id()));
    const bounds = bandNodes.boundingBox({ includeLabels: false });
    bandNodes.shift({ x: 0, y: nextTop - bounds.y1 });
    nextTop += bounds.h + 180;
  }
}

function layoutMembershipSingle(
  cy: cytoscape.Core,
  topology: Pick<Topology, 'containers' | 'networks' | 'volumes' | 'planned_services'>,
  memberships: Map<string, Set<string>>,
  groups: Map<string, ContainerGroup>,
): void {
  const networks = [...topology.networks].sort((a, b) => a.id.localeCompare(b.id));
  const containers = [...topology.containers].sort((a, b) => a.id.localeCompare(b.id));

  const memberGroups = new Map(networks.map((network) => [network.id, [] as typeof containers]));
  const unattached = containers.filter((container) => !memberships.has(container.id));
  for (const container of containers) {
    const networkIds = [...(memberships.get(container.id) ?? [])].sort();
    const owner = networkIds[0];
    if (owner) memberGroups.get(owner)?.push(container);
  }

  const tileWidth = 260;
  const slotStepX = 122;
  const slotStepY = 58;
  const maxColumns = Math.max(1, Math.floor(Math.max(cy.width(), 320) / tileWidth));
  const heightsFor = (columns: number) => Array.from(
    { length: Math.ceil(networks.length / columns) },
    (_, row) => Math.max(64, ...networks.slice(row * columns, (row + 1) * columns)
      .map((network) => 64 + Math.ceil((memberGroups.get(network.id)?.length ?? 0) / 2) * slotStepY)),
  );
  const isolatedGroups = new Map<ContainerGroup, typeof containers>([
    ['namespace', []], ['retained', []], ['unreported', []], ['none', []],
  ]);
  for (const container of unattached) {
    isolatedGroups.get(groups.get(container.id) ?? 'unreported')?.push(container);
  }
  const isolatedByGroup = (group: ContainerGroup) => isolatedGroups.get(group) ?? [];
  const isolatedRows = (columns: number) => (['namespace', 'retained', 'unreported'] as const)
    .reduce((sum, group) => sum + (isolatedByGroup(group).length > 0
      ? Math.ceil(isolatedByGroup(group).length / columns) + 1
      : 0), 0);
  const scoreColumns = (columns: number) => {
    const heights = heightsFor(columns);
    const networkHeight = heights.reduce((sum, height) => sum + height, 0);
    const isolatedRowCount = isolatedRows(Math.max(1, Math.floor(cy.width() / slotStepX)));
    const width = columns * tileWidth;
    const height = networkHeight + (isolatedRowCount ? isolatedRowCount * slotStepY + 54 : 0);
    return Math.min(cy.width() / Math.max(width, 1), cy.height() / Math.max(height, 1));
  };
  let columns = 1;
  for (let candidate = 2; candidate <= Math.min(networks.length, maxColumns); candidate += 1) {
    if (scoreColumns(candidate) > scoreColumns(columns)) columns = candidate;
  }

  const rowHeights = heightsFor(columns);
  const rowTop = (row: number) => rowHeights.slice(0, row).reduce((sum, height) => sum + height, 0);
  const originX = -(columns * tileWidth) / 2 + tileWidth / 2;
  networks.forEach((network, index) => {
    const column = index % columns;
    const row = Math.floor(index / columns);
    const x = originX + column * tileWidth;
    const y = rowTop(row);
    cy.getElementById(networkGraphId(network.id)).position({ x, y });
    const members = memberGroups.get(network.id) ?? [];
    members.forEach((container, memberIndex) => {
      const memberRow = Math.floor(memberIndex / 2);
      const memberColumn = memberIndex % 2;
      cy.getElementById(containerGraphId(container.id)).position({
        x: x + (memberColumn ? slotStepX / 2 : -slotStepX / 2),
        y: y + 56 + memberRow * slotStepY,
      });
    });
  });

  let isolatedTop = rowTop(rowHeights.length) + 24;
  const isolatedColumns = Math.max(1, Math.floor(cy.width() / slotStepX));
  const isolatedOrigin = -((isolatedColumns - 1) * slotStepX) / 2;
  for (const group of ['namespace', 'retained', 'unreported'] as const) {
    const groupContainers = isolatedByGroup(group);
    groupContainers.forEach((container, index) => {
      cy.getElementById(containerGraphId(container.id)).position({
        x: isolatedOrigin + (index % isolatedColumns) * slotStepX,
        y: isolatedTop + Math.floor(index / isolatedColumns) * slotStepY,
      });
    });
    if (groupContainers.length > 0) {
      isolatedTop += (Math.ceil(groupContainers.length / isolatedColumns) + 1) * slotStepY;
    }
  }
  topology.planned_services.forEach((service, index) => {
    cy.getElementById(plannedGraphId(service.id)).position({
      x: isolatedOrigin + (index % isolatedColumns) * slotStepX,
      y: isolatedTop + Math.floor(index / isolatedColumns) * slotStepY,
    });
  });
  const volumeTop = isolatedTop + (Math.ceil(topology.planned_services.length / isolatedColumns) + 1) * slotStepY;
  topology.volumes.forEach((volume, index) => {
    cy.getElementById(volumeGraphId(volume.id)).position({
      x: isolatedOrigin + (index % isolatedColumns) * slotStepX,
      y: volumeTop + Math.floor(index / isolatedColumns) * slotStepY,
    });
  });
}

function GraphVisualization({
  topology,
  theme,
  selection,
  onSelect,
  emptyState,
  layoutKey,
  ingressPaths,
  ingressRoutes,
  onToggleIngress,
  activeIngressKey,
  onIngressSelect,
  referencesStale = false,
}: GraphVisualizationProps) {
  const [showApplicationReferences, setShowApplicationReferences] = useState(false);
  const containerRef = useRef<HTMLDivElement | null>(null);
  const cyRef = useRef<cytoscape.Core | null>(null);
  const onSelectRef = useRef(onSelect);
  const onIngressSelectRef = useRef(onIngressSelect);
  const bridgeReadyRef = useRef(false);
  const layoutTopologyRef = useRef<Topology | null>(null);
  const layoutMembershipsRef = useRef<Map<string, Set<string>>>(new Map());
  const layoutGroupsRef = useRef<Map<string, ContainerGroup>>(new Map());
  const needsLayoutRef = useRef(false);
  const autoFitRef = useRef(true);
  const previousLayoutKeyRef = useRef(layoutKey);
  const memberships = useMemo(
    () => topology ? membershipIndex(topology) : new Map<string, Set<string>>(),
    [topology],
  );
  const groups = useMemo(
    () => topology ? containerGroups(topology, memberships) : new Map<string, ContainerGroup>(),
    [topology, memberships],
  );
  const measureText = useMemo(createTextWidth, [topology]);
  const labels = useMemo(
    () => topology ? graphLabels(topology, measureText) : new Map<string, string>(),
    [topology, measureText],
  );

  useEffect(() => {
    onSelectRef.current = onSelect;
  }, [onSelect]);
  useEffect(() => { onIngressSelectRef.current = onIngressSelect; }, [onIngressSelect]);

  const updateViewport = useCallback((cy: cytoscape.Core, resized = false) => {
    // Cytoscape caches its dimensions; the React commit may already have resized
    // the graph header or canvas while ResizeObserver is still waiting to run.
    cy.resize();
    const current = layoutTopologyRef.current;
    if (
      !current || cy.nodes().empty() ||
      cy.width() <= 2 * GRAPH_FIT_PADDING || cy.height() <= 2 * GRAPH_FIT_PADDING
    ) {
      return;
    }

    if (needsLayoutRef.current || (resized && autoFitRef.current)) {
      cy.batch(() => layoutMembership(
        cy,
        current,
        layoutMembershipsRef.current,
        layoutGroupsRef.current,
      ));
      const topologyNodes = cy.nodes().filter((node) => node.data('kind') !== 'ingress-host' && node.data('kind') !== 'proxy-hop');
      const left = topologyNodes.empty() ? 0 : topologyNodes.boundingBox({ includeLabels: false }).x1 - 360;
      const ingressRoutes = [...new Set(cy.nodes('[kind = "proxy-hop"]').map((node) => String(node.data('rawId'))))];
      let ingressTop = 0;
      ingressRoutes.forEach((routeKey) => {
        const proxy = cy.nodes('[kind = "proxy-hop"]').filter((node) => node.data('rawId') === routeKey);
        const hosts = cy.nodes('[kind = "ingress-host"]').filter((node) => node.data('rawId') === routeKey);
        const y = ingressTop + (hosts.length - 1) * 29;
        proxy.position({ x: left + 190, y });
        hosts.forEach((node, index) => { node.position({ x: left, y: ingressTop + index * 58 }); });
        ingressTop += Math.max(hosts.length, 1) * 58 + 24;
      });
      routeTopologyEdges(cy);
      needsLayoutRef.current = false;
    }
    if (autoFitRef.current) cy.fit(cy.elements(), GRAPH_FIT_PADDING);
  }, []);

  useEffect(() => {
    const container = containerRef.current;
    if (!container) {
      return;
    }

    const cy = cytoscape({
      container,
      elements: [],
      style: graphStyle(container),
      minZoom: MIN_ZOOM,
      maxZoom: MAX_ZOOM,
      boxSelectionEnabled: false,
      selectionType: 'single',
      layout: { name: 'preset' },
    });
    cyRef.current = cy;
    cy.resize();

    cy.on('tap', 'node', (event) => {
      const node = event.target;
      const rawId = node.data('rawId');
      const kind = node.data('kind');
      if ((kind === 'ingress-host' || kind === 'proxy-hop') && typeof rawId === 'string') {
        onIngressSelectRef.current(rawId);
        return;
      }
      if (
        typeof rawId === 'string' &&
        (kind === 'container' || kind === 'network' || kind === 'planned-service' || kind === 'volume')
      ) {
        if (kind === 'planned-service') {
          const project = node.data('project');
          const service = node.data('service');
          const hostId = node.data('host_id');
          if (typeof project !== 'string' || typeof service !== 'string' || typeof hostId !== 'string') return;
          onSelectRef.current({ kind, id: rawId, project, service, hostId });
        } else {
          onSelectRef.current({ kind, id: rawId });
        }
      }
    });

    cy.on('tap', (event) => {
      if (event.target === cy) {
        onSelectRef.current(null);
      }
    });

    cy.on('dragfreeon', 'node', () => routeTopologyEdges(cy));

    cy.on('dragpan scrollzoom pinchzoom', () => {
      autoFitRef.current = false;
    });
    const resizeObserver = new ResizeObserver(() => updateViewport(cy, true));
    resizeObserver.observe(container);

    const uninstallBridge = installGraphBridge(
      cy,
      () => bridgeReadyRef.current,
    );

    return () => {
      uninstallBridge();
      resizeObserver.disconnect();
      cy.destroy();
      cyRef.current = null;
    };
  }, [updateViewport]);

  useEffect(() => {
    const cy = cyRef.current;
    const canvas = containerRef.current;
    if (!cy || !canvas) {
      return;
    }

    cy.style().fromJson(graphStyle(canvas)).update();
  }, [theme]);

  useEffect(() => {
    const cy = cyRef.current;
    if (!cy) {
      return;
    }

    layoutTopologyRef.current = topology;
    if (!topology) {
      cy.elements().remove();
      bridgeReadyRef.current = false;
      needsLayoutRef.current = false;
      autoFitRef.current = true;
      layoutMembershipsRef.current = new Map();
      layoutGroupsRef.current = new Map();
      return;
    }
    layoutMembershipsRef.current = memberships;
    layoutGroupsRef.current = groups;
    let structuralChange = false;
    cy.batch(() => {
      structuralChange = applyGraphElements(cy, topology, groups, labels, ingressPaths ? ingressRoutes : [], showApplicationReferences, referencesStale);
    });
    bridgeReadyRef.current = true;
    if (cy.nodes().length === 0) {
      needsLayoutRef.current = false;
      autoFitRef.current = true;
      previousLayoutKeyRef.current = layoutKey;
      return;
    }
    const filtersChanged = layoutKey !== previousLayoutKeyRef.current;
    if (structuralChange || filtersChanged) {
      needsLayoutRef.current = true;
      if (filtersChanged) autoFitRef.current = true;
      applySelection(cy, selection, topology);
      updateViewport(cy);
    }
    previousLayoutKeyRef.current = layoutKey;
  }, [topology, layoutKey, selection, updateViewport, memberships, groups, labels, ingressPaths, ingressRoutes, showApplicationReferences, referencesStale]);

  useEffect(() => {
    const cy = cyRef.current;
    if (cy && topology) applySelection(cy, selection, topology);
  }, [selection, topology]);

  useEffect(() => {
    const cy = cyRef.current;
    if (!cy) return;
    cy.elements().removeClass('path-active');
    if (activeIngressKey) cy.elements().filter((element) => element.data('routeKey') === activeIngressKey).addClass('path-active');
  }, [activeIngressKey, topology, ingressPaths, ingressRoutes]);

  const handleFitGraph = () => {
    const cy = cyRef.current;
    if (cy && cy.elements().length > 0) {
      autoFitRef.current = true;
      updateViewport(cy);
    }
  };

  const handleZoom = (factor: number) => {
    const cy = cyRef.current;
    if (!cy || cy.nodes().length === 0) return;
    autoFitRef.current = false;
    const zoom = Math.min(MAX_ZOOM, Math.max(MIN_ZOOM, cy.zoom() * factor));
    cy.zoom({
      level: zoom,
      renderedPosition: { x: cy.width() / 2, y: cy.height() / 2 },
    });
  };

  const nodeCount = topology
    ? topology.containers.length + topology.networks.length + topology.planned_services.length + topology.volumes.length
    : 0;
  const showEmptyState = nodeCount === 0;
  const noMembershipCount = useMemo(() => {
    if (!topology) return 0;
    return topology.containers.filter((container) => !memberships.has(container.id)).length;
  }, [topology, memberships]);
  const unattachedCounts = useMemo<UnattachedCounts>(() => {
    if (!topology) return { namespace: 0, retained: 0, unreported: 0, total: 0 };
    const counts = { namespace: 0, retained: 0, unreported: 0, total: 0 };
    for (const group of groups.values()) {
      if (group === 'none') continue;
      counts[group] += 1;
      counts.total += 1;
    }
    return counts;
  }, [topology, groups]);

  return (
    <section
      className={`graph-visualization ${theme === 'dark' ? 'dark' : 'light'}`}
      aria-labelledby="graph-heading"
    >
      <header className="graph-header">
        <div>
          <h2 id="graph-heading">Docker network membership</h2>
          <p className="graph-subtitle" data-testid="graph-membership-note">
            Select a container, network, named volume, or planned service to see its details. Compose dependency edges show configured startup ordering and conditions; they do not show runtime health, traffic, or reachability. Namespace edges show Docker's
            saved network configuration. They do not prove current namespace
            identity, traffic, or reachability.
          </p>
          <p className="graph-controls-help" id="graph-controls-help">
            Scroll to zoom · Drag to pan
          </p>
        </div>
        <div className="graph-header-actions">
          <div className="graph-legend" aria-label="Graph legend">
            <span className="legend-item">
              <span className="legend-icon container-icon" aria-hidden="true" />
              Container
            </span>
            <span className="legend-item">
              <span className="legend-icon network-icon" aria-hidden="true" />
              Network
            </span>
            <span className="legend-item">
              <span className="legend-icon volume-icon" aria-hidden="true" />
              Named volume
            </span>
            <span className="legend-item">
              <span className="legend-icon edge-icon" aria-hidden="true" />
              Membership edge
            </span>
            <span className="legend-item">
              <span className="legend-icon mount-edge-icon" aria-hidden="true" />
              Volume mount
            </span>
            <span className="legend-item">
              <span className="legend-icon namespace-edge-icon" aria-hidden="true" />
              Configured to share namespace
            </span>
            <span className="legend-item">
              <span className="legend-icon compose-edge-icon" aria-hidden="true" />
              Configured Compose dependency (not runtime traffic)
            </span>
            {showApplicationReferences && <span className="legend-item">
              <span className="legend-icon application-reference-icon" aria-hidden="true" />
              Application reference
            </span>}
            <span className="legend-item">
              <span className="legend-icon system-network-icon" aria-hidden="true" />
              System network
            </span>
            {unattachedCounts.namespace > 0 && <span className="legend-item">
              <span className="legend-icon namespace-group-icon" aria-hidden="true" />
              Namespace sharing configured ({unattachedCounts.namespace})
            </span>}
            {unattachedCounts.retained > 0 && <span className="legend-item">
              <span className="legend-icon retained-group-icon" aria-hidden="true" />
              Reported attachment ({unattachedCounts.retained})
            </span>}
            {unattachedCounts.unreported > 0 && <span className="legend-item">
              <span className="legend-icon unreported-group-icon" aria-hidden="true" />
              No reported attachment ({unattachedCounts.unreported})
            </span>}
          </div>
          {noMembershipCount > 0 && (
            <div className="graph-no-membership" data-testid="graph-no-membership">
              No current membership shown ({noMembershipCount})
            </div>
          )}
          <div className="graph-view-controls" role="group" aria-label="Graph view">
            {topology?.application_references.length ? <label className="graph-ingress-toggle"><input type="checkbox" checked={showApplicationReferences} onChange={(event) => setShowApplicationReferences(event.currentTarget.checked)} /> Application references</label> : null}
            {topology?.proxy_routes.length ? <label className="graph-ingress-toggle"><input type="checkbox" checked={ingressPaths} onChange={(event) => onToggleIngress(event.currentTarget.checked)} /> Ingress paths</label> : null}
            <button
              type="button"
              className="graph-view-button graph-zoom-button"
              onClick={() => handleZoom(ZOOM_STEP)}
              disabled={showEmptyState}
              data-testid="zoom-in-button"
              aria-label="Zoom in"
              title="Zoom in"
            >
              <ZoomIcon direction="in" />
            </button>
            <button
              type="button"
              className="graph-view-button graph-zoom-button"
              onClick={() => handleZoom(1 / ZOOM_STEP)}
              disabled={showEmptyState}
              data-testid="zoom-out-button"
              aria-label="Zoom out"
              title="Zoom out"
            >
              <ZoomIcon direction="out" />
            </button>
            <button
              type="button"
              className="graph-view-button"
              disabled={showEmptyState}
              onClick={handleFitGraph}
              data-testid="fit-graph-button"
            >
              Fit graph
            </button>
          </div>
        </div>
      </header>

      <div className="graph-canvas-wrapper">
        <div
          ref={containerRef}
          className="cytoscape-container"
          data-testid="topology-graph"
          role="region"
          aria-label="Interactive container and network topology graph"
          aria-describedby="graph-controls-help"
        />
        {showEmptyState && (
          <div
            className="graph-empty-state"
            data-testid={emptyState.testId}
            role="status"
          >
            <h3>{emptyState.title}</h3>
            <p>{emptyState.description}</p>
          </div>
        )}
      </div>
    </section>
  );
}

export default GraphVisualization;
