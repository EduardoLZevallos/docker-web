import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import AlertsPanel from './components/AlertsPanel';
import DetailsPanel from './components/DetailsPanel';
import ProxyRoutesPanel from './components/ProxyRoutesPanel';
import GraphVisualization from './components/GraphVisualization';
import SearchBar from './components/SearchBar';
import ThemeToggle from './components/ThemeToggle';
import TopologyFilters from './components/TopologyFilters';
import TopologyList from './components/TopologyList';
import TopologyTable from './components/TopologyTable';
import ProjectLogs from './components/ProjectLogs';
import { ApiError, fetchAlerts, fetchAuthStatus, fetchRuntimeConfig, fetchTopology, openTopologyEventStream, signIn, signOut } from './services/api';
import type {
  AlertItem,
  AlertsSnapshot,
  AuthStatus,
  LastSuccess,
  NodeSelection,
  ProxyRoute,
  RuntimeConfig,
  ThemeName,
  Topology,
} from './types';
import { composeProjectKey, composeServiceInstances, currentIngressRoutes, filterTopology, formatTimestamp, ingressRouteKey } from './utils/topology';
import './App.css';

const THEME_STORAGE_KEY = 'docker-web-theme';
const FALLBACK_INTERVAL_SECONDS = 30;
const ALERT_REFRESH_INTERVAL_MS = 15_000;
const HOST_LISTENER_TTL_MS = 120_000;

function readStoredTheme(): ThemeName | null {
  try {
    const value = window.localStorage.getItem(THEME_STORAGE_KEY);
    return value === 'light' || value === 'dark' ? value : null;
  } catch {
    return null;
  }
}

function persistTheme(theme: ThemeName): void {
  try {
    window.localStorage.setItem(THEME_STORAGE_KEY, theme);
  } catch {
    return;
  }
}

function normalizeDiscoveryInterval(config: RuntimeConfig | null): number {
  const interval = config?.discovery_interval;
  return typeof interval === 'number' &&
    Number.isFinite(interval) &&
    interval > 0
    ? interval
    : FALLBACK_INTERVAL_SECONDS;
}

function describeError(error: unknown): string {
  if (error instanceof ApiError) {
    return error.message;
  }
  if (error instanceof Error) {
    return error.message;
  }
  return String(error);
}

function App() {
  const storedThemeRef = useRef<ThemeName | null>(readStoredTheme());
  const [theme, setTheme] = useState<ThemeName>(
    storedThemeRef.current ?? 'light',
  );
  const [config, setConfig] = useState<RuntimeConfig | null>(null);
  const [configError, setConfigError] = useState<string | null>(null);
  const [topology, setTopology] = useState<Topology | null>(null);
  const [topologyError, setTopologyError] = useState<string | null>(null);
  const [listenerExpiryTick, setListenerExpiryTick] = useState(0);
  const [lastSuccess, setLastSuccess] = useState<LastSuccess | null>(null);
  const [query, setQuery] = useState('');
  const [networkId, setNetworkId] = useState('');
  const [publishedOnly, setPublishedOnly] = useState(false);
  const [exposureFilter, setExposureFilter] = useState<'all' | 'loopback' | 'lan' | 'public' | 'unknown'>('all');
  const [profileStateFilter, setProfileStateFilter] = useState<'all' | 'default' | 'active' | 'inactive'>('all');
  const [hostId, setHostId] = useState('');
  const [projectKey, setProjectKey] = useState('');
  const [projectLogsScope, setProjectLogsScope] = useState<{ engineId: string; project: string } | null>(null);
  const [selection, setSelection] = useState<NodeSelection | null>(null);
  const [activeIngressRouteKey, setActiveIngressRouteKey] = useState<string | null>(null);
  const [ingressPaths, setIngressPaths] = useState(false);
  const [selectionNotice, setSelectionNotice] = useState('');
  const [topologyView, setTopologyView] = useState<'graph' | 'table'>('graph');
  const [isRefreshing, setIsRefreshing] = useState(true);
  const [isInitialLoad, setIsInitialLoad] = useState(true);
  const [authStatus, setAuthStatus] = useState<AuthStatus | null>(null);
  const [password, setPassword] = useState('');
  const [authError, setAuthError] = useState<string | null>(null);
  const [isSigningOut, setIsSigningOut] = useState(false);
  const [alertsSnapshot, setAlertsSnapshot] = useState<AlertsSnapshot | null>(null);
  const [alertsLoading, setAlertsLoading] = useState(true);
  const [alertsError, setAlertsError] = useState<string | null>(null);

  const configRef = useRef<RuntimeConfig | null>(null);
  const intervalRef = useRef(FALLBACK_INTERVAL_SECONDS);
  const timerRef = useRef<number | null>(null);
  const abortRef = useRef<AbortController | null>(null);
  const refreshInFlightRef = useRef(false);
  const trailingInvalidationRef = useRef(false);
  const hostListenerExpiryRef = useRef(new Map<string, number>());
  const mountedRef = useRef(false);
  const authenticatedRef = useRef(false);
  const authExpiryTimerRef = useRef<number | null>(null);
  const authStatusRequestRef = useRef(0);
  const alertsAbortRef = useRef<AbortController | null>(null);

  const currentContainerIds = useMemo(() => {
    const engineId = alertsSnapshot?.engine_id;
    if (!engineId || topologyError || !topology) return null;
    const engine = topology.hosts.find((host) => host.id === engineId);
    if (!engine?.online) return null;
    return new Set(topology.containers
      .filter((container) => container.host_id === engineId)
      .map((container) => container.id));
  }, [alertsSnapshot?.engine_id, topology, topologyError]);

  const showAlertResource = useCallback((alert: AlertItem) => {
    setQuery('');
    setHostId(alert.engine_id);
    setNetworkId('');
    setProjectKey('');
    setPublishedOnly(false);
    setExposureFilter('all');
    setProfileStateFilter('all');
    setSelection({ kind: 'container', id: alert.resource_id, hostId: alert.engine_id });
  }, []);

  const showIngressPath = useCallback((route: ProxyRoute) => {
    setActiveIngressRouteKey(ingressRouteKey(route));
    setTopologyView('graph');
    setIngressPaths(true);
  }, []);

  const showRouteBackend = useCallback((route: ProxyRoute) => {
    const legacyFallback = route.backend === undefined && route.resolution === 'resolved' && route.freshness === 'fresh';
    const backendId = route.backend?.container_id ?? (legacyFallback ? route.container_id : null);
    const backendEngine = route.backend?.engine_id ?? route.engine_id;
    if (!backendId) return;
    const container = topology?.containers.find((item) => item.id === backendId);
    setQuery('');
    setHostId(backendEngine);
    setNetworkId('');
    setProjectKey(container?.compose_project
      ? composeProjectKey(container.host_id ?? null, container.compose_project)
      : '');
    setPublishedOnly(false);
    setExposureFilter('all');
    setProfileStateFilter('all');
    setSelection({ kind: 'container', id: backendId, hostId: backendEngine });
    setSelectionNotice(`Showing ${container?.name ?? route.container_name ?? 'container'} from the reverse proxy route.`);
  }, [topology]);

  const invalidateSession = useCallback(() => {
    authStatusRequestRef.current += 1;
    authenticatedRef.current = false;
    trailingInvalidationRef.current = false;
    if (timerRef.current !== null) window.clearTimeout(timerRef.current);
    if (authExpiryTimerRef.current !== null) window.clearTimeout(authExpiryTimerRef.current);
    timerRef.current = null;
    authExpiryTimerRef.current = null;
    abortRef.current?.abort();
    alertsAbortRef.current?.abort();
    configRef.current = null;
    intervalRef.current = FALLBACK_INTERVAL_SECONDS;
    setConfig(null);
    setTopology(null);
    setSelection(null);
    setActiveIngressRouteKey(null);
    setProjectLogsScope(null);
    setIngressPaths(false);
    setSelectionNotice('');
    setLastSuccess(null);
    setAlertsSnapshot(null);
    setAlertsError(null);
    setAlertsLoading(true);
    setQuery('');
    setProfileStateFilter('all');
    setHostId('');
    setNetworkId('');
    setPublishedOnly(false);
    setExposureFilter('all');
    setAuthStatus((state) => state ? { ...state, authenticated: false } : state);
  }, []);

  useEffect(() => {
    if (!authStatus?.authenticated) return;
    const controller = new AbortController();
    alertsAbortRef.current = controller;
    let timer: number | undefined;
    const refreshAlerts = async () => {
      if (controller.signal.aborted) return;
      try {
        const snapshot = await fetchAlerts(controller.signal);
        if (controller.signal.aborted) return;
        setAlertsSnapshot(snapshot);
        setAlertsError(null);
      } catch (error) {
        if (controller.signal.aborted) return;
        if (error instanceof ApiError && error.status === 401) {
          invalidateSession();
          return;
        }
        setAlertsError('Please try again shortly.');
      }
      setAlertsLoading(false);
      if (!controller.signal.aborted) timer = window.setTimeout(() => void refreshAlerts(), ALERT_REFRESH_INTERVAL_MS);
    };
    setAlertsLoading(true);
    void refreshAlerts();
    return () => {
      controller.abort();
      window.clearTimeout(timer);
      alertsAbortRef.current = null;
    };
  }, [authStatus?.authenticated, invalidateSession]);

  const runRefreshCycle = useCallback(async () => {
    if (refreshInFlightRef.current || !mountedRef.current) {
      return;
    }

    refreshInFlightRef.current = true;
    setIsRefreshing(true);

    const controller = new AbortController();
    abortRef.current = controller;
    let nextInterval = intervalRef.current;

    try {
      let nextConfig: RuntimeConfig | null = null;

      try {
        nextConfig = await fetchRuntimeConfig(controller.signal);
      } catch (error) {
        if (controller.signal.aborted) {
          return;
        }
        if (error instanceof ApiError && error.status === 401) {
          invalidateSession();
          return;
        }
        nextInterval = normalizeDiscoveryInterval(configRef.current);
        setConfigError(describeError(error));
      }

      if (controller.signal.aborted) {
        return;
      }

      if (nextConfig) {
        configRef.current = nextConfig;
        nextInterval = normalizeDiscoveryInterval(nextConfig);
        setConfig(nextConfig);
        setConfigError(null);
        if (!storedThemeRef.current) {
          setTheme(nextConfig.theme);
        }
      }

      try {
        const nextTopology = await fetchTopology(controller.signal);
        if (controller.signal.aborted) {
          return;
        }
        const receivedAt = Date.now();
        const monotonicReceivedAt = performance.now();
        const serverTimestamp = Date.parse(nextTopology.timestamp);
        for (const source of nextTopology.host_listener_sources) {
          if (!source.sampled_at) continue;
          const sampledAt = Date.parse(source.sampled_at);
          const key = `${source.engine_id}:${source.sampled_at}`;
          const deadline = monotonicReceivedAt + Math.max(0, sampledAt + HOST_LISTENER_TTL_MS - serverTimestamp);
          const previousDeadline = hostListenerExpiryRef.current.get(key);
          hostListenerExpiryRef.current.set(key, previousDeadline === undefined ? deadline : Math.min(previousDeadline, deadline));
        }
        while (hostListenerExpiryRef.current.size > 128) {
          const oldestKey = hostListenerExpiryRef.current.keys().next().value;
          if (oldestKey === undefined) break;
          hostListenerExpiryRef.current.delete(oldestKey);
        }
        setTopology(nextTopology);
        setTopologyError(null);
        setLastSuccess({
          timestamp: nextTopology.timestamp,
          receivedAt,
        });
      } catch (error) {
        if (controller.signal.aborted) {
          return;
        }
        if (error instanceof ApiError && error.status === 401) {
          invalidateSession();
          return;
        }
        setTopologyError(describeError(error));
      }
    } finally {
      abortRef.current = null;
      refreshInFlightRef.current = false;

      if (mountedRef.current && !controller.signal.aborted && authenticatedRef.current) {
        setIsInitialLoad(false);
        setIsRefreshing(false);
        intervalRef.current = nextInterval;

        if (timerRef.current !== null) {
          window.clearTimeout(timerRef.current);
        }
        timerRef.current = window.setTimeout(() => {
          timerRef.current = null;
          void runRefreshCycle();
        }, nextInterval * 1000);
      }

      if (trailingInvalidationRef.current) {
        trailingInvalidationRef.current = false;
        if (mountedRef.current && authenticatedRef.current && !controller.signal.aborted) {
          if (timerRef.current !== null) window.clearTimeout(timerRef.current);
          timerRef.current = window.setTimeout(() => {
            timerRef.current = null;
            void runRefreshCycle();
          }, 0);
        }
      }
    }
  }, [invalidateSession]);

  const refreshAfterInvalidation = useCallback(() => {
    if (refreshInFlightRef.current) {
      trailingInvalidationRef.current = true;
      return;
    }
    void runRefreshCycle();
  }, [runRefreshCycle]);

  const checkAuthStatus = useCallback(async () => {
    const request = ++authStatusRequestRef.current;
    try {
      const status = await fetchAuthStatus();
      if (!mountedRef.current || authStatusRequestRef.current !== request) return null;
      setAuthStatus(status);
      authenticatedRef.current = status.authenticated;
      if (status.enabled && !status.authenticated) invalidateSession();
      return status;
    } catch (error) {
      if (!mountedRef.current || authStatusRequestRef.current !== request) return null;
      invalidateSession();
      setAuthError(describeError(error));
      throw error;
    }
  }, [invalidateSession]);

  useEffect(() => {
    if (authExpiryTimerRef.current !== null) window.clearTimeout(authExpiryTimerRef.current);
    authExpiryTimerRef.current = null;
    const expiry = authStatus?.expires_in_seconds;
    if (authStatus?.enabled && authStatus.authenticated && typeof expiry === 'number' && Number.isFinite(expiry)) {
      const wakeAfter = Math.min(expiry * 1000 + 250, 2_147_000_000);
      authExpiryTimerRef.current = window.setTimeout(() => {
        void checkAuthStatus().catch(() => {});
      }, wakeAfter);
    }
    return () => {
      if (authExpiryTimerRef.current !== null) window.clearTimeout(authExpiryTimerRef.current);
      authExpiryTimerRef.current = null;
    };
  }, [authStatus, checkAuthStatus]);

  useEffect(() => {
    mountedRef.current = true;
    void checkAuthStatus().then((status) => {
      if (status?.authenticated) void runRefreshCycle();
    }).catch(() => {});

    return () => {
      mountedRef.current = false;
      trailingInvalidationRef.current = false;
      if (timerRef.current !== null) {
        window.clearTimeout(timerRef.current);
        timerRef.current = null;
      }
      abortRef.current?.abort();
      authStatusRequestRef.current += 1;
    };
  }, [checkAuthStatus, runRefreshCycle]);

  useEffect(() => {
    document.documentElement.dataset.theme = theme;
    document.documentElement.style.colorScheme = theme;
  }, [theme]);

  useEffect(() => {
    if (!authStatus?.authenticated) return;
    return openTopologyEventStream(refreshAfterInvalidation);
  }, [authStatus?.authenticated, refreshAfterInvalidation]);

  useEffect(() => {
    if (hostId && topology && !topology.hosts.some((host) => host.id === hostId)) {
      setHostId('');
      setNetworkId('');
    }
  }, [hostId, topology]);

  const projects = useMemo(() => {
    const namesByProject = new Map<string, { name: string; hostId: string | null }>();
    const hostsByName = new Map<string, Set<string | null>>();
    const projectSources = [
      ...(topology?.containers ?? []).map((container) => ({ hostId: container.host_id ?? null, name: container.compose_project })),
      ...(topology?.planned_services ?? []).map((service) => ({ hostId: service.host_id, name: service.project })),
    ];
    for (const source of projectSources) {
      const name = source.name;
      if (!name || !name.trim() || (hostId && source.hostId !== hostId)) continue;
      const key = composeProjectKey(source.hostId, name);
      namesByProject.set(key, { name, hostId: source.hostId });
      const hosts = hostsByName.get(name) ?? new Set<string | null>();
      hosts.add(source.hostId);
      hostsByName.set(name, hosts);
    }
    return [...namesByProject].map(([key, { name, hostId: projectHostId }]) => {
      const host = topology?.hosts.find((item) => item.id === projectHostId);
      const duplicate = (hostsByName.get(name)?.size ?? 0) > 1;
      return { key, label: duplicate ? `${name} · ${host?.name ?? 'Legacy host'} (${projectHostId ?? 'local'})` : name };
    }).sort((left, right) => left.label.localeCompare(right.label));
  }, [topology, hostId]);

  const selectedProjectScope = useMemo(() => {
    if (!projectKey) return null;
    try {
      const value: unknown = JSON.parse(projectKey);
      if (!Array.isArray(value) || value.length !== 2 || typeof value[0] !== 'string' || typeof value[1] !== 'string') return null;
      return { engineId: value[0], project: value[1] };
    } catch {
      return null;
    }
  }, [projectKey]);

  const networkOptions = useMemo(() => {
    if (!topology) return [];
    return filterTopology(topology, '', { hostId, projectKey, profileState: profileStateFilter }).topology.networks;
  }, [topology, hostId, projectKey, profileStateFilter]);
  useEffect(() => {
    if (networkId && !networkOptions.some((network) => network.id === networkId)) setNetworkId('');
  }, [networkId, networkOptions]);
  useEffect(() => {
    if (projectKey && !projects.some((project) => project.key === projectKey)) setProjectKey('');
  }, [projectKey, projects]);

  const pinnedNetworkId =
    selection?.kind === 'network' ? selection.id : null;

  const visibleHealthTopology = useMemo(() => {
    if (!topology || !topologyError) return topology;
    return {
      ...topology,
      health_inventory_degraded: true,
      containers: topology.containers.map((container) => ({ ...container, health: 'unknown' as const })),
      exposures: topology.exposures.map((row) => ({ ...row, classification: 'unknown' as const, freshness: 'unknown' as const })),
      host_listeners: topology.host_listeners.filter((listener) => listener.provenance !== 'observed'),
      host_listener_sources: topology.host_listener_sources.map((source) => ({ ...source, state: 'unavailable' as const })),
    };
  }, [topology, topologyError]);

  const listenerDeadlines = (visibleHealthTopology?.host_listener_sources ?? []).flatMap((source) => {
    if (!source.sampled_at) return [];
    const deadline = hostListenerExpiryRef.current.get(`${source.engine_id}:${source.sampled_at}`);
    return deadline !== undefined && deadline > performance.now() ? [deadline] : [];
  });
  const nextListenerDeadline = Math.min(...listenerDeadlines);
  useEffect(() => {
    if (!Number.isFinite(nextListenerDeadline)) return undefined;
    const delay = Math.max(0, Math.ceil(nextListenerDeadline - performance.now()));
    const timer = window.setTimeout(() => setListenerExpiryTick((value) => value + 1), delay);
    return () => window.clearTimeout(timer);
  }, [nextListenerDeadline]);

  const freshListenerTopology = useMemo(() => {
    if (!visibleHealthTopology) return visibleHealthTopology;
    const isFresh = (engineId: string, sampledAt: string | null) => sampledAt !== null
      && (hostListenerExpiryRef.current.get(`${engineId}:${sampledAt}`) ?? 0) > performance.now();
    const freshSources = visibleHealthTopology.host_listener_sources.map((source) => {
      return isFresh(source.engine_id, source.sampled_at) ? source : { ...source, state: 'unavailable' as const };
    });
    const activeEngines = new Set(freshSources.filter((source) => source.state !== 'unavailable').map((source) => source.engine_id));
    return {
      ...visibleHealthTopology,
      host_listener_sources: freshSources,
      host_listeners: visibleHealthTopology.host_listeners.filter((listener) => listener.provenance !== 'observed' || (activeEngines.has(listener.engine_id) && isFresh(listener.engine_id, listener.sampled_at))),
    };
  }, [visibleHealthTopology, listenerExpiryTick]);

  const display = useMemo(
    () => freshListenerTopology ? filterTopology(freshListenerTopology, query, {
      hostId,
      projectKey: projectKey || null,
      networkId: networkId || null,
      publishedOnly,
      exposure: exposureFilter,
      profileState: profileStateFilter,
      pinnedNetworkId,
    }) : null,
    [freshListenerTopology, hostId, query, networkId, projectKey, publishedOnly, exposureFilter, profileStateFilter, pinnedNetworkId],
  );
  const ingressRoutes = useMemo(
    () => display && !topologyError ? currentIngressRoutes(display.topology) : [],
    [display, topologyError],
  );
  const availableIngressKeys = useMemo(() => new Set(ingressRoutes.map(ingressRouteKey)), [ingressRoutes]);
  const visibleContainerIds = useMemo(
    () => new Set(display?.topology.containers.map((container) => container.id) ?? []),
    [display],
  );
  const visibleHostListenerSources = display?.topology.host_listener_sources.filter((source) =>
    !hostId || source.engine_id === hostId,
  ) ?? [];
  const visibleHostListeners = useMemo(() => {
    if (!display) return [];
    const restricted = Boolean(
      networkId || projectKey || query.trim() || publishedOnly
      || exposureFilter !== 'all' || profileStateFilter !== 'all',
    );
    return display.topology.host_listeners.filter((listener) =>
      (listener.container_id !== null && visibleContainerIds.has(listener.container_id))
      || (!restricted && listener.container_id === null && (!hostId || listener.engine_id === hostId)),
    );
  }, [display, hostId, networkId, projectKey, query, publishedOnly, exposureFilter, profileStateFilter, visibleContainerIds]);
  const exposureCount = display?.topology.exposures.filter((row) =>
    exposureFilter === 'all' || row.classification === exposureFilter,
  ).length ?? 0;
  const visibleNetworkMemberCounts = useMemo(() => {
    const counts: Record<string, number> = {};
    for (const edge of display?.topology.edges ?? []) {
      if (edge.kind !== undefined && edge.kind !== 'membership') continue;
      const networkId = display?.topology.networks.some((network) => network.id === edge.source) ? edge.source : display?.topology.networks.some((network) => network.id === edge.target) ? edge.target : null;
      if (networkId) counts[networkId] = (counts[networkId] ?? 0) + 1;
    }
    return counts;
  }, [display]);

  const publishedCount = useMemo(
    () =>
      topology
        ? filterTopology(topology, query, {
            hostId,
            projectKey: projectKey || null,
            networkId: networkId || null,
            publishedOnly: true,
          }).visibleContainers
        : 0,
    [topology, hostId, query, networkId, projectKey],
  );

  useEffect(() => {
    if (!selection) {
      return;
    }

    if (selection.kind === 'planned-service' && topology) {
      const service = topology.planned_services.find((item) => item.id === selection.id);
      const project = selection.project ?? service?.project;
      const serviceName = selection.service ?? service?.service;
      const selectedHostId = selection.hostId ?? service?.host_id;
      if (project && serviceName && selectedHostId) {
        const instances = composeServiceInstances(topology.containers, project, serviceName, selectedHostId);
        if (!service && instances.length === 0) {
          const unavailable = topology.compose_diagnostics.some((diagnostic) =>
            diagnostic.project === '' ||
            (diagnostic.project === project && (!diagnostic.host_id || diagnostic.host_id === selectedHostId)),
          );
          if (unavailable) return;
          setSelection(null);
          return;
        }
      }
    }

    const exists = display
      ? selection.kind === 'container'
        ? display.topology.containers.some(
            (container) => container.id === selection.id,
          )
        : selection.kind === 'planned-service'
          ? Boolean(topology?.planned_services.some((service) => service.id === selection.id)) ||
            Boolean(topology && selection.project && selection.service && selection.hostId && composeServiceInstances(topology.containers, selection.project, selection.service, selection.hostId).length > 0)
        : selection.kind === 'volume'
          ? Boolean(topology?.volumes.some((volume) => volume.id === selection.id))
        : Boolean(
            display.topology.networks.some((network) => network.id === selection.id),
          )
      : false;

    if (!exists) {
      setSelection(null);
    }
  }, [display, selection, topology]);

  const handleRefresh = useCallback(() => {
    if (refreshInFlightRef.current) {
      return;
    }
    if (timerRef.current !== null) {
      window.clearTimeout(timerRef.current);
      timerRef.current = null;
    }
    void runRefreshCycle();
  }, [runRefreshCycle]);

  const handleThemeToggle = useCallback(() => {
    const nextTheme: ThemeName = theme === 'dark' ? 'light' : 'dark';
    storedThemeRef.current = nextTheme;
    persistTheme(nextTheme);
    setTheme(nextTheme);
  }, [theme]);

  const handleSelect = useCallback(
    (nextSelection: NodeSelection | null) => {
      setSelection(nextSelection);
      if (nextSelection === null) setSelectionNotice('');
    },
    [],
  );

  const handleClearFilters = useCallback(() => {
    setQuery('');
    setNetworkId('');
    setPublishedOnly(false);
    setExposureFilter('all');
    setProfileStateFilter('all');
    setHostId('');
    setProjectKey('');
  }, []);

  const handleSignIn = async (event: React.FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    setAuthError(null);
    invalidateSession();
    try {
      await signIn(password);
      const status = await checkAuthStatus();
      setPassword('');
      if (!status?.authenticated) {
        throw new Error(
          'Sign-in did not establish a session. Check that cookies are enabled for this origin.',
        );
      }
      handleRefresh();
    } catch (error) {
      setAuthError(describeError(error));
    }
  };
  const handleSignOut = async () => {
    setIsSigningOut(true);
    invalidateSession();
    try {
      await signOut();
    } catch (error) {
      setAuthError(describeError(error));
      try {
        const status = await checkAuthStatus();
        if (status?.authenticated) handleRefresh();
      } catch {
        // The status check keeps the session invalidated and displays its own error.
      }
    } finally {
      setIsSigningOut(false);
    }
  };
  const handleAuthRetry = async () => {
    setAuthError(null);
    try {
      const status = await checkAuthStatus();
      if (status?.authenticated) handleRefresh();
    } catch (error) { setAuthError(describeError(error)); }
  };

  if (authStatus === null) return <main className="app auth-shell" aria-live="polite">{authError ?? 'Loading…'}{authError && <button type="button" onClick={() => void handleAuthRetry()}>Retry</button>}</main>;
  if (authStatus.enabled && !authStatus.authenticated) return (
    <main className={`app auth-shell ${theme === 'dark' ? 'dark-mode' : ''}`}>
      <form className="auth-card" onSubmit={(event) => void handleSignIn(event)}>
        <h1>Docker Web</h1><p>Sign in to view Docker inventory.</p>
        <label htmlFor="auth-password">Password</label>
        <input id="auth-password" type="password" autoComplete="current-password" value={password} onChange={(event) => setPassword(event.target.value)} required autoFocus disabled={isSigningOut} />
        {authError && <p role="alert">{authError}</p>}
        <button type="submit" disabled={isSigningOut}>{isSigningOut ? 'Signing out…' : 'Sign in'}</button>
      </form>
    </main>
  );

  const totalContainers =
    display?.totalContainers ?? topology?.containers.length ?? 0;
  const totalNetworks = display?.totalNetworks ?? topology?.networks.length ?? 0;
  const totalVolumes = topology?.volumes.length ?? 0;
  const visibleVolumes = display?.topology.volumes.length ?? 0;
  const totalPlannedServices = topology?.planned_services.length ?? 0;
  const visiblePlannedServices = display?.visiblePlannedServices ?? 0;
  const visibleProfileCounts = {
    default: display?.plannedServices.filter((item) => item.profile_state === 'default').length ?? 0,
    active: display?.plannedServices.filter((item) => item.profile_state === 'active').length ?? 0,
    inactive: display?.plannedServices.filter((item) => item.profile_state === 'inactive').length ?? 0,
  };
  const visibleContainers = display?.visibleContainers ?? 0;
  const visibleNetworks = display?.visibleNetworks ?? 0;
  const filtersActive = display?.active ?? false;
  const noMatches = Boolean(filtersActive && display && !display.hasMatches);
  const hasAdvancedFilters = Boolean(hostId || networkId || projectKey || publishedOnly || exposureFilter !== 'all' || profileStateFilter !== 'all');

  const emptyContainerMessage = display?.active
    ? hasAdvancedFilters
      ? 'No containers match the current filters.'
      : 'No containers match the current search.'
    : topology
      ? 'No containers returned by the backend.'
      : 'Waiting for topology data.';
  const emptyNetworkMessage = display?.active
    ? hasAdvancedFilters
      ? 'No networks are connected to containers matching the current filters.'
      : 'No networks are connected to the matching containers.'
    : topology
      ? 'No networks returned by the backend.'
      : 'Waiting for topology data.';

  const graphEmptyState = noMatches
    ? {
        testId: 'search-no-results',
        title: 'No matches',
        description: 'Try a different search or clear the filters.',
      }
    : topology
      ? {
          testId: 'topology-graph-empty',
        title: 'No topology nodes',
        description: 'The backend returned no containers, networks, named volumes, or planned Compose services.',
        }
      : topologyError
        ? {
            testId: 'topology-graph-empty',
            title: 'No live topology available',
            description:
              'The last topology request failed. Automatic retry remains active.',
          }
        : {
            testId: 'topology-graph-loading',
            title: 'Loading live topology',
            description: 'Connecting to /api/config and /api/topology.',
          };

  const containerTotal = `${totalContainers} ${totalContainers === 1 ? 'container' : 'containers'}`;
  const networkTotal = `${totalNetworks} ${totalNetworks === 1 ? 'network' : 'networks'}`;
  const volumeTotal = totalVolumes ? ` · ${filtersActive ? `${visibleVolumes} of ` : ''}${totalVolumes} ${totalVolumes === 1 ? 'volume' : 'volumes'}` : '';
  const plannedSummary = totalPlannedServices
    ? ` · ${visiblePlannedServices} of ${totalPlannedServices} planned (${visibleProfileCounts.default} default, ${visibleProfileCounts.active} active, ${visibleProfileCounts.inactive} inactive)`
    : '';
  const topologySummary = filtersActive
    ? `${visibleContainers} of ${containerTotal} · ${visibleNetworks} of ${networkTotal}${volumeTotal}${plannedSummary}`
    : `${containerTotal} · ${networkTotal}${volumeTotal}${plannedSummary}`;
  const routeInventoryAvailable = Boolean(
    !topologyError && topology?.proxy_route_sources.some((source) => topology.hosts.some((host) => host.id === source.engine_id && host.online)),
  );

  return (
    <div
      className={`app ${theme === 'dark' ? 'dark-mode' : 'light-mode'}`}
      data-testid="app-root"
      data-theme={theme}
    >
      <header className="app-header">
        <div className="app-title-block">
          <h1>docker-web</h1>
        </div>
        <div className="header-controls">
          <ThemeToggle
            isDarkMode={theme === 'dark'}
            onToggle={handleThemeToggle}
          />
          {authStatus.enabled && <button type="button" className="refresh-button" onClick={() => void handleSignOut()}>Sign out</button>}
        </div>
      </header>

      <main className="app-main">
        <div className="notice-stack">
          <AlertsPanel
            alerts={alertsSnapshot?.alerts ?? []}
            stale={alertsSnapshot?.stale ?? false}
            loading={alertsLoading}
            error={alertsError}
            currentContainerIds={currentContainerIds}
            onSelect={showAlertResource}
          />
          {topology && (topology.proxy_routes.length > 0 || topology.proxy_route_sources.length > 0) && (
            <ProxyRoutesPanel
              routes={display?.topology.proxy_routes ?? []}
              sources={topology.proxy_route_sources}
              containers={topology.containers}
              hostId={hostId}
              projectKey={projectKey}
              networkId={networkId}
              availableIngressKeys={availableIngressKeys}
              inventoryAvailable={routeInventoryAvailable}
              activeIngressKey={ingressPaths ? activeIngressRouteKey : null}
              onShowPath={showIngressPath}
              onSelect={showRouteBackend}
            />
          )}
          {selectionNotice && <div className="notice notice-info" role="status" data-testid="selection-reconciled-notice">{selectionNotice}</div>}
          {authError && <div className="notice notice-error" role="alert">{authError}</div>}
          {isInitialLoad && (
            <div
              className="notice notice-info"
              role="status"
              data-testid="loading-indicator"
            >
              Loading live topology...
            </div>
          )}

          {configError && (
            <div
              className="notice notice-warning config-warning"
              role="alert"
              data-testid="config-warning"
            >
              <div>
                <strong>Backend configuration unavailable.</strong>{' '}
                {config
                  ? 'Using the last known configuration and retrying automatically.'
                  : storedThemeRef.current
                    ? `Using your saved theme preference and a ${FALLBACK_INTERVAL_SECONDS}-second fallback interval.`
                    : `Using the light theme and a ${FALLBACK_INTERVAL_SECONDS}-second fallback interval.`}{' '}
                <span className="notice-detail">{configError}</span>
              </div>
              <button
                type="button"
                className="notice-action"
                onClick={handleRefresh}
                disabled={isRefreshing}
                data-testid="config-retry-button"
              >
                Retry configuration
              </button>
            </div>
          )}
          {topology?.volume_inventory_degraded && <div className="notice notice-warning" role="status" data-testid="volume-inventory-warning"><strong>Volume inventory is incomplete.</strong> Some named volume metadata or mount relationships may be unavailable.</div>}
          {topology?.health_inventory_degraded && <div className="notice notice-info" role="status" data-testid="health-inventory-warning">Some container health checks are unknown because health collection is unavailable or bounded.</div>}

          {config?.demo_mode && (
            <div
              className="notice notice-info"
              role="status"
              data-testid="demo-mode-notice"
            >
              Backend demo mode is enabled. This UI still renders only live API
              responses and never substitutes mock topology data.
            </div>
          )}

          {topologyError && (
            <div
              className="notice notice-error"
              role="alert"
              data-testid="topology-error"
            >
              <strong>Topology refresh failed.</strong>{' '}
              {topology
                ? 'The last successful topology remains visible.'
                : 'No topology data is available yet.'}{' '}
              <span className="notice-detail">{topologyError}</span>
            </div>
          )}
          {(topology?.compose_diagnostics.length ?? 0) > 0 && (
            <div className="notice notice-warning" role="status" data-testid="compose-source-diagnostics">
              <strong>Some Compose sources could not be read.</strong>
              <ul>{topology?.compose_diagnostics.map((diagnostic, index) => {
                const host = topology.hosts.find((item) => item.id === diagnostic.host_id);
                return <li key={`${diagnostic.host_id}-${diagnostic.project}-${index}`}>
                  {host ? `${host.name} · ` : ''}{diagnostic.project || 'Configured source'} ({diagnostic.source || 'path unavailable'}): {diagnostic.error}
                </li>;
              })}</ul>
              Docker inventory remains available; planned services from failed or offline sources are omitted.
            </div>
          )}
        </div>

        <div className="filter-toolbar" data-testid="filter-toolbar">
          <SearchBar value={query} onChange={setQuery} />
          <TopologyFilters
            hosts={topology?.hosts ?? []}
            networks={networkOptions}
            hostId={hostId}
            projects={projects}
            projectKey={projectKey}
            profileStateFilter={profileStateFilter}
            networkId={networkId}
            publishedOnly={publishedOnly}
            exposureFilter={exposureFilter}
            exposureCount={exposureCount}
            publishedCount={publishedCount}
            query={query}
            onChangeHost={(nextHostId) => { setHostId(nextHostId); setNetworkId(''); setProjectKey(''); }}
            onChangeNetwork={setNetworkId}
            onChangeProject={setProjectKey}
            onChangePublishedOnly={setPublishedOnly}
            onChangeExposure={setExposureFilter}
            onChangeProfileState={setProfileStateFilter}
            onReset={handleClearFilters}
          />
        </div>

        {selectedProjectScope && <div className="project-logs-launch">
          <button type="button" onClick={() => setProjectLogsScope(selectedProjectScope)}>Project logs for {selectedProjectScope.project} · {selectedProjectScope.engineId}</button>
        </div>}
        {projectLogsScope && <ProjectLogs
          key={`${projectLogsScope.engineId}:${projectLogsScope.project}`}
          engineId={projectLogsScope.engineId}
          project={projectLogsScope.project}
          availableServices={[...new Set((topology?.containers ?? [])
            .filter((container) => container.host_id === projectLogsScope.engineId
              && container.compose_project === projectLogsScope.project
              && !container.compose_oneoff)
            .map((container) => container.compose_service)
            .filter((service): service is string => Boolean(service)))].sort()}
          onClose={() => setProjectLogsScope(null)}
        />}

        {topology && topology.hosts.length > 0 && (
          <section className="engine-statuses" aria-label="Docker engine status" data-testid="engine-statuses">
            {topology.hosts.map((host) => (
              <div key={host.id} className="engine-status" data-testid={`engine-status-${host.id}`}>
                <strong>{host.name}</strong>
                <span>{host.online ? 'Online' : 'Offline'}</span>
                {host.lan_address && <span>LAN address: {host.lan_address}</span>}
                {host.lan_subnets.length > 0 && <span>LAN subnets: {host.lan_subnets.join(', ')}</span>}
                {host.last_successful_refresh && <time dateTime={host.last_successful_refresh}>Last successful refresh: {formatTimestamp(host.last_successful_refresh)}</time>}
                {!host.online && <span>Published ports are Docker metadata; reachability depends on routing and firewall rules.</span>}
              </div>
            ))}
          </section>
        )}

        <div className="workspace">
          <div className="graph-panel">
            <div className="view-switch" role="group" aria-label="Topology view">
              <button type="button" aria-pressed={topologyView === 'graph'} onClick={() => setTopologyView('graph')}>Graph</button>
              <button type="button" aria-pressed={topologyView === 'table'} onClick={() => setTopologyView('table')}>Table</button>
            </div>
            {topologyView === 'graph' ? <GraphVisualization
              topology={display?.topology ?? null}
              theme={theme}
              selection={selection}
              onSelect={handleSelect}
              emptyState={graphEmptyState}
              layoutKey={`${hostId}|${projectKey}|${query.trim().toLowerCase()}|${networkId}|${publishedOnly}|${exposureFilter}|${profileStateFilter}`}
              ingressPaths={ingressPaths && !topologyError}
              ingressRoutes={ingressRoutes}
              onToggleIngress={setIngressPaths}
              activeIngressKey={activeIngressRouteKey}
              onIngressSelect={setActiveIngressRouteKey}
              referencesStale={Boolean(topologyError)}
            /> : <TopologyTable
              containers={display?.topology.containers ?? []}
              exposures={display?.topology.exposures ?? []}
              hostListeners={visibleHostListeners}
              hostListenerSources={visibleHostListenerSources}
              networks={display?.topology.networks ?? []}
              hosts={topology?.hosts ?? []}
              selection={selection}
              onSelect={handleSelect}
              emptyContainerMessage={emptyContainerMessage}
              emptyNetworkMessage={emptyNetworkMessage}
              networkMemberCounts={visibleNetworkMemberCounts}
            />}
          </div>

          <aside className="sidebar" aria-label="Topology browser">
            <TopologyList
              containers={display?.topology.containers ?? []}
              exposures={display?.topology.exposures ?? []}
              hostListeners={visibleHostListeners}
              hostListenerSources={visibleHostListenerSources}
              plannedServices={display?.topology.planned_services ?? []}
              networks={display?.topology.networks ?? []}
              volumes={display?.topology.volumes ?? []}
              volumesUnavailable={Boolean(topology?.volume_inventory_degraded)}
              hosts={topology?.hosts ?? []}
              selection={selection}
              onSelect={handleSelect}
              emptyContainerMessage={emptyContainerMessage}
              emptyNetworkMessage={emptyNetworkMessage}
              containerMatchReasons={display?.containerMatchReasons}
              networkMatchReasons={display?.networkMatchReasons}
              containerMatchBindings={display?.containerMatchBindings}
            />
            {selection && (
              <DetailsPanel
                topology={freshListenerTopology}
                exposureRows={display?.topology.exposures ?? []}
                hostListeners={visibleHostListeners.filter((listener) => listener.container_id === selection.id)}
                hostListenerSources={visibleHostListenerSources}
                visibleContainers={display?.topology.containers ?? []}
                selection={selection}
                projectKey={projectKey || null}
                metricsEnabled={!topologyError}
                stale={Boolean(topologyError)}
                onSelectNetwork={(id) => setSelection({ kind: 'network', id })}
              />
            )}
          </aside>
        </div>

        <footer className="status-bar">
          <div className="status-meta">
            <span data-testid="topology-summary" aria-live="polite">
              {topologySummary}
            </span>
            <span data-testid="last-success-timestamp">
              Last successful update:{' '}
              {lastSuccess ? (
                <time
                  dateTime={lastSuccess.timestamp}
                  title={`Response received ${new Date(lastSuccess.receivedAt).toLocaleTimeString()}`}
                >
                  {formatTimestamp(lastSuccess.timestamp)}
                </time>
              ) : (
                'Never'
              )}
            </span>
            {isRefreshing && !isInitialLoad && (
              <span role="status" data-testid="refreshing-indicator">
                Refreshing...
              </span>
            )}
          </div>

          <div className="status-actions">
            <button
              type="button"
              className="refresh-button"
              onClick={handleRefresh}
              disabled={isRefreshing}
              aria-busy={isRefreshing}
              data-testid="refresh-button"
            >
              {isRefreshing ? 'Refreshing...' : 'Refresh'}
            </button>
          </div>
        </footer>
      </main>
    </div>
  );
}

export default App;
