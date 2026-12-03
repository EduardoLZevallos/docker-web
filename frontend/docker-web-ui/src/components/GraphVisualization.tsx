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

export function compactGraphLabel(name: string, id: string): string {
  const value = name || id;
  if (value.length <= 16) {
    return value;
  }
  return `${value.slice(0, 7)}…\n${value.slice(-8)}`;
}

function graphNodeLabel(name: string, id: string): string {
  return compactGraphLabel(name, id);
}

function buildGraphElements(topology: Topology): GraphElementDefinition[] {
  const elements: GraphElementDefinition[] = [];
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
        label: graphNodeLabel(container.name, container.id),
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
        label: graphNodeLabel(network.name, network.id),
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
): boolean {
  const definitions = buildGraphElements(topology);
  const nextIds = new Set(definitions.map((definition) => definition.data.id));
  const stale = cy.elements().filter((element) => !nextIds.has(element.id()));
  let structuralChange = stale.length > 0;

  if (stale.length > 0) {
    stale.remove();
  }

  for (const definition of definitions) {
    const existing = cy.getElementById(definition.data.id);
    if (existing.length > 0) {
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
  ];
}

function applySelection(
  cy: cytoscape.Core,
  selection: NodeSelection | null,
): void {
  cy.elements().removeClass('selected highlighted');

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
}

function layoutMembership(cy: cytoscape.Core, topology: Topology): void {
  const networks = [...topology.networks].sort((a, b) => a.id.localeCompare(b.id));
  const containers = [...topology.containers].sort((a, b) => a.id.localeCompare(b.id));
  const memberships = membershipIndex(topology);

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
  const scoreColumns = (columns: number) => {
    const heights = heightsFor(columns);
    const networkHeight = heights.reduce((sum, height) => sum + height, 0);
    const isolatedRows = Math.ceil(unattached.length / Math.max(1, Math.floor(cy.width() / slotStepX)));
    const width = columns * tileWidth;
    const height = networkHeight + (isolatedRows ? isolatedRows * slotStepY + 54 : 0);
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

  const isolatedTop = rowTop(rowHeights.length) + 24;
  const isolatedColumns = Math.max(1, Math.floor(cy.width() / slotStepX));
  const isolatedOrigin = -((isolatedColumns - 1) * slotStepX) / 2;
  unattached.forEach((container, index) => {
    cy.getElementById(containerGraphId(container.id)).position({
      x: isolatedOrigin + (index % isolatedColumns) * slotStepX,
      y: isolatedTop + Math.floor(index / isolatedColumns) * slotStepY,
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
}: GraphVisualizationProps) {
  const containerRef = useRef<HTMLDivElement | null>(null);
  const cyRef = useRef<cytoscape.Core | null>(null);
  const onSelectRef = useRef(onSelect);
  const bridgeReadyRef = useRef(false);
  const layoutTopologyRef = useRef<Topology | null>(null);
  const needsLayoutRef = useRef(false);
  const autoFitRef = useRef(true);
  const previousLayoutKeyRef = useRef(layoutKey);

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
      cy.batch(() => layoutMembership(cy, current));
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
      return;
    }
    let structuralChange = false;
    cy.batch(() => {
      structuralChange = applyGraphElements(cy, topology);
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
  }, [topology, layoutKey, selection, updateViewport]);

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
    const memberships = membershipIndex(topology);
    return topology.containers.filter((container) => !memberships.has(container.id)).length;
  }, [topology]);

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
