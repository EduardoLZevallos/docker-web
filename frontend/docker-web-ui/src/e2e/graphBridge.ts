import type cytoscape from 'cytoscape';
import type { NodeKind } from '../types';

type Bounds = { x1: number; y1: number; x2: number; y2: number };

export interface GraphBridgeNodeSnapshot {
  internalId: string;
  rawId: string;
  kind: NodeKind;
  label: string;
  group: string;
  systemNetwork: boolean;
  shape: string;
  borderStyle: string;
  renderedPosition: {
    x: number;
    y: number;
  };
  modelPosition: { x: number; y: number };
  renderedBounds: Bounds;
  renderedLabelBounds: Bounds;
  renderedBodyBounds: Bounds;
  labelFontSize: number;
  classes: string[];
}

export interface GraphBridgeEdgeSnapshot {
  internalId: string;
  rawSourceId: string;
  rawTargetId: string;
  sourceInternalId: string;
  targetInternalId: string;
  kind: string;
  label: string;
  lineStyle: string;
  targetArrowShape: string;
  renderedSourceEndpoint: { x: number; y: number };
  renderedTargetEndpoint: { x: number; y: number };
  renderedBendPoints: Array<{ x: number; y: number }>;
  renderedLabelBounds: Bounds;
}

export interface GraphBridgeSnapshot {
  ready: boolean;
  nodeCount: number;
  edgeCount: number;
  nodes: GraphBridgeNodeSnapshot[];
  edges: GraphBridgeEdgeSnapshot[];
  selectedNodeRawIds: string[];
  selectedNodeInternalIds: string[];
  highlightedNodeRawIds: string[];
  highlightedNodeInternalIds: string[];
  highlightedEdgeInternalIds: string[];
  focusedEdgeInternalIds: string[];
  zoom: number;
  pan: {
    x: number;
    y: number;
  };
  canvas: {
    width: number;
    height: number;
  };
}

export interface GraphBridge {
  readonly version: 1;
  getSnapshot(): GraphBridgeSnapshot;
}

declare global {
  interface Window {
    __DOCKER_WEB_GRAPH__?: GraphBridge;
  }
}

export const isGraphBridgeEnabled = import.meta.env.VITE_E2E === 'true';

function readString(value: unknown): string {
  return typeof value === 'string' ? value : '';
}

function readNodeKind(value: unknown): NodeKind {
  if (value === 'network' || value === 'planned-service') return value;
  return 'container';
}

function readBounds(bounds: Bounds): Bounds {
  const { x1, y1, x2, y2 } = bounds;
  return { x1, y1, x2, y2 };
}

function snapshotGraph(
  cy: cytoscape.Core,
  ready: boolean,
): GraphBridgeSnapshot {
  const nodes = cy.nodes().map(
    (node): GraphBridgeNodeSnapshot => ({
      internalId: node.id(),
      rawId: readString(node.data('rawId')),
      kind: readNodeKind(node.data('kind')),
      label: readString(node.data('label')),
      group: readString(node.data('group')),
      systemNetwork: node.data('systemNetwork') === true,
      shape: readString(node.style('shape')),
      borderStyle: readString(node.style('border-style')),
      renderedPosition: {
        x: node.renderedPosition().x,
        y: node.renderedPosition().y,
      },
      modelPosition: { x: node.position('x'), y: node.position('y') },
      renderedBounds: readBounds(node.renderedBoundingBox({ includeOverlays: false })),
      renderedLabelBounds: readBounds(node.renderedBoundingBox({
        includeNodes: false,
        includeLabels: true,
        includeOverlays: false,
      })),
      renderedBodyBounds: readBounds(node.renderedBoundingBox({
        includeLabels: false,
        includeOverlays: false,
      })),
      labelFontSize: Number.parseFloat(node.style('font-size')),
      classes: node.classes(),
    }),
  );

  const edges = cy.edges().map(
    (edge): GraphBridgeEdgeSnapshot => ({
      internalId: edge.id(),
      rawSourceId: readString(edge.data('rawSource')),
      rawTargetId: readString(edge.data('rawTarget')),
      sourceInternalId: edge.source().id(),
      targetInternalId: edge.target().id(),
      kind: readString(edge.data('kind')),
      label: edge.style('label'),
      lineStyle: edge.style('line-style'),
      targetArrowShape: edge.style('target-arrow-shape'),
      renderedSourceEndpoint: { ...edge.renderedSourceEndpoint() },
      renderedTargetEndpoint: { ...edge.renderedTargetEndpoint() },
      renderedBendPoints: edge.style('curve-style') === 'segments'
        ? edge.renderedSegmentPoints().map(({ x, y }) => ({ x, y }))
        : [],
      renderedLabelBounds: readBounds(edge.renderedBoundingBox({
        includeEdges: false,
        includeLabels: true,
        includeOverlays: false,
        includeUnderlays: false,
      })),
    }),
  );

  const selectedNodes = cy.nodes('.selected');
  const highlightedNodes = cy.nodes('.highlighted');
  const highlightedEdges = cy.edges('.highlighted');
  const focusedEdges = cy.edges('.focused');

  return {
    ready,
    nodeCount: nodes.length,
    edgeCount: edges.length,
    nodes,
    edges,
    selectedNodeRawIds: selectedNodes
      .map((node) => readString(node.data('rawId')))
      .sort(),
    selectedNodeInternalIds: selectedNodes.map((node) => node.id()).sort(),
    highlightedNodeRawIds: highlightedNodes
      .map((node) => readString(node.data('rawId')))
      .sort(),
    highlightedNodeInternalIds: highlightedNodes.map((node) => node.id()).sort(),
    highlightedEdgeInternalIds: highlightedEdges.map((edge) => edge.id()).sort(),
    focusedEdgeInternalIds: focusedEdges.map((edge) => edge.id()).sort(),
    zoom: cy.zoom(),
    pan: {
      x: cy.pan().x,
      y: cy.pan().y,
    },
    canvas: {
      width: cy.width(),
      height: cy.height(),
    },
  };
}

export function installGraphBridge(
  cy: cytoscape.Core,
  isReady: () => boolean,
): () => void {
  if (!isGraphBridgeEnabled) {
    return () => undefined;
  }

  const bridge: GraphBridge = {
    version: 1,
    getSnapshot: () => snapshotGraph(cy, isReady()),
  };

  window.__DOCKER_WEB_GRAPH__ = bridge;

  return () => {
    if (window.__DOCKER_WEB_GRAPH__ === bridge) {
      delete window.__DOCKER_WEB_GRAPH__;
    }
  };
}
