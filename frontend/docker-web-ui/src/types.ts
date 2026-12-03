export type {
  Container,
  ContainerNetworkEndpoint,
  ContainerPort,
  IpamConfig,
  Network,
  RuntimeConfig,
  ThemeName,
  Topology,
  TopologyEdge,
} from './apiSchemas';

import type { Topology } from './apiSchemas';

export type NodeKind = 'container' | 'network';

export interface NodeSelection {
  kind: NodeKind;
  id: string;
}

export interface TopologyFilters {
  query: string;
  networkId: string | null;
  publishedOnly: boolean;
  pinnedNetworkId: string | null;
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
}

export interface LastSuccess {
  timestamp: string;
  receivedAt: number;
}
