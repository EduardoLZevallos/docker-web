export type {
  AlertItem,
  AlertsSnapshot,
  AuthStatus,
  Container,
  ContainerMetrics,
  ContainerNetworkEndpoint,
  ContainerPort,
  EngineStatus,
  Exposure,
  HostListener,
  IpamConfig,
  LogEntry,
  LogsHistory,
  LogStreamEvent,
  ProjectLogsHistory,
  ProjectFollowEvent,
  Network,
  PlannedService,
  ProxyRoute,
  ProxyRouteSource,
  ComposeDiagnostic,
  RuntimeConfig,
  ThemeName,
  Topology,
  TopologyEdge,
  Volume,
} from './apiSchemas';

import type { ContainerPort, PlannedService, Topology } from './apiSchemas';

export type NodeKind = 'container' | 'network' | 'planned-service' | 'volume';

export interface NodeSelection {
  kind: NodeKind;
  id: string;
  project?: string;
  service?: string;
  hostId?: string;
}

export interface DisplayTopology {
  topology: Topology;
  active: boolean;
  query: string;
  hostId: string | null;
  networkId: string | null;
  publishedOnly: boolean;
  exposureFilter: 'all' | 'loopback' | 'lan' | 'public' | 'unknown';
  hasMatches: boolean;
  totalContainers: number;
  totalNetworks: number;
  visibleContainers: number;
  visibleNetworks: number;
  visiblePlannedServices: number;
  containerMatchReasons: Record<string, string[]>;
  networkMatchReasons: Record<string, string[]>;
  containerMatchBindings: Record<string, ContainerPort[]>;
  plannedServices: PlannedService[];
  profileStateFilter: 'all' | 'default' | 'active' | 'inactive';
}

export interface LastSuccess {
  timestamp: string;
  receivedAt: number;
}
