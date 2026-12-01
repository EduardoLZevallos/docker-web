import { useCallback, useEffect, useMemo, useRef } from 'react';
import cytoscape from 'cytoscape';
import type { NodeSelection, NodeKind, ThemeName, Topology } from '../types';
import { installGraphBridge } from '../e2e/graphBridge';
import './GraphVisualization.css';

const CONTAINER_NODE_PREFIX = 'container:';
const NETWORK_NODE_PREFIX = 'network:';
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
}

interface GraphNodeData {
  id: string;
  rawId: string;
  kind: NodeKind;
  label: string;
  group: 'namespace' | 'retained' | 'unreported' | 'none';
  systemNetwork: boolean;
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
  kind: 'membership' | 'namespace_share';
  label: string;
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

function membershipIndex(topology: Topology): Map<string, Set<string>> {
  const containers = new Set(topology.containers.map((container) => container.id));
  const networks = new Set(topology.networks.map((network) => network.id));
  const memberships = new Map<string, Set<string>>();
  for (const edge of topology.edges) {
    if (edge.kind === 'namespace_share') continue;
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

const LABEL_LINE_LENGTH = 10;

export function compactGraphLabel(name: string, id: string): string {
  const value = name || id;
  if (value.length <= LABEL_LINE_LENGTH) return value;
  if (value.length <= LABEL_LINE_LENGTH * 2) {
    const breaks = [...value.matchAll(/[-_.]/g)]
      .map((match) => match.index ?? -1)
      .filter((index) => index > 0 && index < value.length - 1 &&
        index <= LABEL_LINE_LENGTH && value.length - index - 1 <= LABEL_LINE_LENGTH)
      .sort((left, right) =>
        Math.abs(left - value.length / 2) - Math.abs(right - value.length / 2),
      );
    const breakAt = breaks[0];
    if (breakAt !== undefined) {
      return `${value.slice(0, breakAt)}\n${value.slice(breakAt + 1)}`;
    }
    return `${value.slice(0, LABEL_LINE_LENGTH)}\n${value.slice(LABEL_LINE_LENGTH)}`;
  }
  const first = value.slice(0, LABEL_LINE_LENGTH);
  const middleStart = Math.max(
    LABEL_LINE_LENGTH,
    Math.floor((value.length - LABEL_LINE_LENGTH) / 2),
  );
  return `${first}\n${value.slice(middleStart, middleStart + LABEL_LINE_LENGTH)}`;
}

function graphLabels(topology: Topology): Map<string, string> {
  const entries = [
    ...topology.containers.map((item) => ({
      key: `container:${item.id}`, id: item.id, name: item.name,
    })),
    ...topology.networks.map((item) => ({
      key: `network:${item.id}`, id: item.id, name: item.name,
    })),
  ].sort((a, b) => a.id.localeCompare(b.id));
  const labels = new Map(entries.map(({ key, id, name }) => [key, compactGraphLabel(name, id)]));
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
  // For collisions, preserve the first line and slide the second line through
  // the original name until the visible labels are unique. Exact duplicate
  // names fall back to a stable suffix from their Docker ID.
  const usedLabels = new Set(entries
    .filter((entry) => !colliding.has(entry.key))
    .map((entry) => labels.get(entry.key) ?? ''));
  for (const bucket of collisionBuckets) {
    const values = new Map(bucket.map((entry) => [entry.key, entry.name || entry.id]));
    for (const entry of bucket) {
      const value = values.get(entry.key) ?? entry.id;
      const peers = bucket.filter((candidate) => candidate.key !== entry.key);
      let differingIndex = value.length;
      for (let index = LABEL_LINE_LENGTH; index < value.length; index += 1) {
        if (peers.some((peer) => (values.get(peer.key) ?? peer.id)[index] !== value[index])) {
          differingIndex = index;
          break;
        }
      }
      const starts = Array.from(
        { length: Math.max(1, value.length - LABEL_LINE_LENGTH + 1) },
        (_, index) => index,
      ).sort((left, right) =>
        Math.abs(left + Math.floor(LABEL_LINE_LENGTH / 2) - differingIndex) -
        Math.abs(right + Math.floor(LABEL_LINE_LENGTH / 2) - differingIndex) || left - right,
      );
      const first = value.slice(0, LABEL_LINE_LENGTH);
      let chosen: string | null = null;
      for (const start of starts) {
        const candidate = `${first}\n${value.slice(start, start + LABEL_LINE_LENGTH)}`;
        if (!usedLabels.has(candidate)) {
          chosen = candidate;
          break;
        }
      }
      if (chosen === null) {
        chosen = `${first}\n#${entry.id.slice(0, 8)}`;
        let ordinal = 1;
        while (usedLabels.has(chosen)) {
          chosen = `${first}\n#${entry.id.slice(0, 6)}${ordinal.toString(36).slice(-3)}`;
          ordinal += 1;
        }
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
): GraphElementDefinition[] {
  const elements: GraphElementDefinition[] = [];
  const labels = graphLabels(topology);
  const containerIds = new Map<string, string>();
  const networkIds = new Map<string, string>();

  for (const container of topology.containers) {
    const internalId = containerGraphId(container.id);
    containerIds.set(container.id, internalId);
    elements.push({
      group: 'nodes',
      data: {
        id: internalId,
        rawId: container.id,
        kind: 'container',
        label: labels.get(`container:${container.id}`) ??
          compactGraphLabel(container.name, container.id),
        group: groups.get(container.id) ?? 'unreported',
        systemNetwork: false,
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
        label: labels.get(`network:${network.id}`) ??
          compactGraphLabel(network.name, network.id),
        group: 'none',
        systemNetwork: isSystemNetwork(network.name, network.driver),
      },
    });
  }

  const resolveNode = (rawId: string): string | undefined =>
    containerIds.get(rawId) ?? networkIds.get(rawId);

  const seenEdges = new Set<string>();
  for (const edge of topology.edges) {
    const source = edge.kind === 'namespace_share'
      ? containerIds.get(edge.source)
      : resolveNode(edge.source);
    const target = edge.kind === 'namespace_share'
      ? containerIds.get(edge.target)
      : resolveNode(edge.target);
    if (!source || !target) {
      continue;
    }

    const kind = edge.kind ?? 'membership';
    const id = kind === 'namespace_share'
      ? `edge:namespace_share:${source}->${target}`
      : `edge:${source}->${target}`;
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
        label: kind === 'namespace_share' ? 'Configured to share namespace' : '',
      },
    });
  }

  return elements;
}

function applyGraphElements(
  cy: cytoscape.Core,
  topology: Topology,
  groups: Map<string, ContainerGroup>,
): boolean {
  const definitions = buildGraphElements(topology, groups);
  const nextIds = new Set(definitions.map((definition) => definition.data.id));
  const stale = cy.elements().filter((element) => !nextIds.has(element.id()));
  let structuralChange = stale.length > 0;

  if (stale.length > 0) {
    stale.remove();
  }

  for (const definition of definitions) {
    const existing = cy.getElementById(definition.data.id);
    if (existing.length > 0) {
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
        'font-family': 'ui-monospace, SFMono-Regular, Consolas, monospace',
        'font-size': 14,
        'font-weight': 500,
        'text-halign': 'center',
        'text-valign': 'center',
        'text-wrap': 'wrap',
        'text-max-width': '92px',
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
        'curve-style': 'bezier',
        opacity: 0.8,
        'transition-property': 'line-color, width, opacity',
        'transition-duration': 150,
      },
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
      selector: 'node.highlighted',
      style: {
        'border-width': 3,
        'border-color': highlightColor,
      },
    },
    {
      selector: 'node.selected',
      style: {
        'border-width': 5,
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
        width: 4,
        'line-color': highlightColor,
        'target-arrow-color': highlightColor,
        opacity: 1,
      },
    },
  ];
}

function applySelection(
  cy: cytoscape.Core,
  selection: NodeSelection | null,
): void {
  cy.elements().removeClass('selected highlighted focused dimmed');

  if (!selection) {
    return;
  }

  const internalId =
    selection.kind === 'container'
      ? containerGraphId(selection.id)
      : networkGraphId(selection.id);
  const node = cy.getElementById(internalId);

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
}

function GraphVisualization({
  topology,
  theme,
  selection,
  onSelect,
  emptyState,
  layoutKey,
}: GraphVisualizationProps) {
  const containerRef = useRef<HTMLDivElement | null>(null);
  const cyRef = useRef<cytoscape.Core | null>(null);
  const onSelectRef = useRef(onSelect);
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

  useEffect(() => {
    onSelectRef.current = onSelect;
  }, [onSelect]);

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
      if (
        typeof rawId === 'string' &&
        (kind === 'container' || kind === 'network')
      ) {
        onSelectRef.current({ kind, id: rawId });
      }
    });

    cy.on('tap', (event) => {
      if (event.target === cy) {
        onSelectRef.current(null);
      }
    });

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
      structuralChange = applyGraphElements(cy, topology, groups);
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
      applySelection(cy, selection);
      updateViewport(cy);
    }
    previousLayoutKeyRef.current = layoutKey;
  }, [topology, layoutKey, selection, updateViewport, memberships, groups]);

  useEffect(() => {
    const cy = cyRef.current;
    if (cy) applySelection(cy, selection);
  }, [selection]);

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
    ? topology.containers.length + topology.networks.length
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
            Select a node to trace connections. Namespace edges show Docker's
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
              <span className="legend-icon edge-icon" aria-hidden="true" />
              Membership edge
            </span>
            <span className="legend-item">
              <span className="legend-icon namespace-edge-icon" aria-hidden="true" />
              Configured to share namespace
            </span>
            <span className="legend-item">
              <span className="legend-icon system-network-icon" aria-hidden="true" />
              System network
            </span>
            {unattachedCounts.namespace > 0 && <span className="legend-item">
              <span className="legend-icon namespace-group-icon" aria-hidden="true" />
              Shares network namespace ({unattachedCounts.namespace})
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
