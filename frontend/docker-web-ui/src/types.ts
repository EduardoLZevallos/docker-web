export type {
  Container,
  ContainerNetworkEndpoint,
  ContainerPort,
  IpamConfig,
  LogEntry,
  LogsHistory,
  LogStreamEvent,
  Network,
  RuntimeConfig,
  ThemeName,
  Topology,
  TopologyEdge,
} from './apiSchemas';

import type { ContainerPort, Topology } from './apiSchemas';

export type NodeKind = 'container' | 'network';

export interface NodeSelection {
  kind: NodeKind;
  id: string;
}

export interface DisplayTopology {
  topology: Topology;
  active: boolean;
  query: string;
  networkId: string | null;
  publishedOnly: boolean;
  hasMatches: boolean;
  totalContainers: number;
  totalNetworks: number;
  visibleContainers: number;
  visibleNetworks: number;
  containerMatchReasons: Record<string, string[]>;
  networkMatchReasons: Record<string, string[]>;
  containerMatchBindings: Record<string, ContainerPort[]>;
}

export interface LastSuccess {
  timestamp: string;
  receivedAt: number;
}
