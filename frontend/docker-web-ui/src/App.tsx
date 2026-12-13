import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import DetailsPanel from './components/DetailsPanel';
import AlertsPanel from './components/AlertsPanel';
import GraphVisualization from './components/GraphVisualization';
import ProxyRoutesPanel from './components/ProxyRoutesPanel';
import SearchBar from './components/SearchBar';
import ThemeToggle from './components/ThemeToggle';
import TopologyFilters from './components/TopologyFilters';
import TopologyList from './components/TopologyList';
import TopologyTable from './components/TopologyTable';
import { ApiError, fetchAlerts, fetchAuthStatus, fetchRuntimeConfig, fetchTopology, openTopologyEventStream, signIn, signOut } from './services/api';
import type { AuthStatus } from './services/api';
import type {
  AlertItem,
  AlertsSnapshot,
  LastSuccess,
  NodeSelection,
  ProxyRoute,
  RuntimeConfig,
  ThemeName,
  Topology,
} from './types';
import { containerIsMemberOfNetwork, filterTopology, formatTimestamp } from './utils/topology';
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
  const [projectName, setProjectName] = useState('');
  const [publishedOnly, setPublishedOnly] = useState(false);
  const [exposureFilter, setExposureFilter] = useState<'all' | 'loopback' | 'lan' | 'public' | 'unknown'>('all');
  const [profileStateFilter, setProfileStateFilter] = useState<'all' | 'default' | 'active' | 'inactive'>('all');
  const [selection, setSelection] = useState<NodeSelection | null>(null);
  const [topologyView, setTopologyView] = useState<'graph' | 'table'>('graph');
  const [selectionNotice, setSelectionNotice] = useState('');
  const [isRefreshing, setIsRefreshing] = useState(true);
  const [isInitialLoad, setIsInitialLoad] = useState(true);
  const [authStatus, setAuthStatus] = useState<AuthStatus | null>(null);
  const [password, setPassword] = useState('');
  const [authError, setAuthError] = useState<string | null>(null);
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
  const alertsAbortRef = useRef<AbortController | null>(null);

  const currentContainerIds = useMemo(() => {
    if (topologyError || !topology) return null;
    return new Set(topology.containers.map((container) => container.id));
  }, [topology, topologyError]);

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
      } catch {
        if (controller.signal.aborted) return;
        setAlertsError('Please try again shortly.');
      }
      setAlertsLoading(false);
      timer = window.setTimeout(() => void refreshAlerts(), ALERT_REFRESH_INTERVAL_MS);
    };
    setAlertsLoading(true);
    void refreshAlerts();
    return () => {
      controller.abort();
      window.clearTimeout(timer);
      alertsAbortRef.current = null;
    };
  }, [authStatus?.authenticated]);

  const showAlertResource = useCallback((alert: AlertItem) => {
    setQuery('');
    setNetworkId('');
    setProjectName('');
    setPublishedOnly(false);
    setExposureFilter('all');
    setProfileStateFilter('all');
    setSelection({ kind: 'container', id: alert.resource_id });
    setSelectionNotice(`Showing ${alert.resource_name || 'container'} from alert ${alert.id}.`);
  }, []);

  const showRouteBackend = useCallback((route: ProxyRoute) => {
    if (!route.container_id) return;
    setQuery('');
    setPublishedOnly(false);
    setExposureFilter('all');
    setProfileStateFilter('all');
    setSelection({ kind: 'container', id: route.container_id });
    setSelectionNotice(`Showing ${route.container_name ?? 'container'} from the reverse proxy route.`);
  }, []);

  const invalidateSession = useCallback(() => {
    authenticatedRef.current = false;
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
    setLastSuccess(null);
    setAlertsSnapshot(null);
    setAlertsError(null);
    setAlertsLoading(true);
    setQuery('');
    setNetworkId('');
    setPublishedOnly(false);
    setExposureFilter('all');
    setAuthStatus((state) => state ? { ...state, authenticated: false } : state);
  }, []);

  const scheduleAuthExpiry = useCallback((status: AuthStatus) => {
    authenticatedRef.current = status.authenticated;
    if (authExpiryTimerRef.current !== null) window.clearTimeout(authExpiryTimerRef.current);
    authExpiryTimerRef.current = null;
    if (
      status.enabled &&
      status.authenticated &&
      typeof status.expires_in_seconds === 'number' &&
      Number.isFinite(status.expires_in_seconds)
    ) {
      const wakeAfter = Math.min(
        status.expires_in_seconds * 1000 + 250,
        2_147_000_000,
      );
      authExpiryTimerRef.current = window.setTimeout(
        () => window.dispatchEvent(new Event('docker-web-auth-check')),
        wakeAfter,
      );
    }
  }, []);

  const runRefreshCycle = useCallback(async () => {
    if (!mountedRef.current || !authenticatedRef.current) {
      return;
    }
    if (refreshInFlightRef.current) { trailingInvalidationRef.current = true; return; }

    if (timerRef.current !== null) {
      window.clearTimeout(timerRef.current);
      timerRef.current = null;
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
        setTopologyError(describeError(error));
      }
    } finally {
      abortRef.current = null;
      refreshInFlightRef.current = false;

      if (mountedRef.current && !controller.signal.aborted && authenticatedRef.current) {
        setIsInitialLoad(false);
        setIsRefreshing(false);
        intervalRef.current = nextInterval;
      }

      if (trailingInvalidationRef.current && mountedRef.current && authenticatedRef.current) {
        trailingInvalidationRef.current = false;
        if (timerRef.current !== null) window.clearTimeout(timerRef.current);
        timerRef.current = window.setTimeout(() => { timerRef.current = null; void runRefreshCycle(); }, 0);
        return;
      }

      if (mountedRef.current && !controller.signal.aborted && authenticatedRef.current) {
        if (timerRef.current !== null) {
          window.clearTimeout(timerRef.current);
        }
        timerRef.current = window.setTimeout(() => {
          timerRef.current = null;
          void runRefreshCycle();
        }, nextInterval * 1000);
      }
    }
  }, []);

  useEffect(() => {
    if (!authStatus?.authenticated) return;
    return openTopologyEventStream(() => {
      trailingInvalidationRef.current = false;
      void runRefreshCycle();
    });
  }, [authStatus?.authenticated, runRefreshCycle]);

  useEffect(() => {
    mountedRef.current = true;
    window.addEventListener('docker-web-auth-required', invalidateSession);
    const recheckSession = () => {
      void fetchAuthStatus().then((status) => {
        setAuthStatus(status);
        scheduleAuthExpiry(status);
        if (status.enabled && !status.authenticated) invalidateSession();
      }).catch((error: unknown) => {
        invalidateSession();
        setAuthError(describeError(error));
      });
    };
    window.addEventListener('docker-web-auth-check', recheckSession);
    void fetchAuthStatus().then((status) => {
      if (!mountedRef.current) return;
      setAuthStatus(status);
      scheduleAuthExpiry(status);
      if (status.authenticated) void runRefreshCycle();
    }).catch((error: unknown) => setAuthError(describeError(error)));

    return () => {
      mountedRef.current = false;
      if (timerRef.current !== null) {
        window.clearTimeout(timerRef.current);
        timerRef.current = null;
      }
      abortRef.current?.abort();
      if (authExpiryTimerRef.current !== null) window.clearTimeout(authExpiryTimerRef.current);
      window.removeEventListener('docker-web-auth-required', invalidateSession);
      window.removeEventListener('docker-web-auth-check', recheckSession);
    };
  }, [runRefreshCycle, invalidateSession, scheduleAuthExpiry]);

  useEffect(() => {
    document.documentElement.dataset.theme = theme;
    document.documentElement.style.colorScheme = theme;
  }, [theme]);

  const projects = useMemo(() => [...new Set(
    [...(topology?.containers ?? []).map((container) => container.compose_project), ...(topology?.planned_services ?? []).map((service) => service.project)].filter((project): project is string => Boolean(project)),
  )].sort((left, right) => left.localeCompare(right)), [topology]);

  const networkOptions = useMemo(() => {
    if (!topology || !projectName) return topology?.networks ?? [];
    const projectContainers = topology.containers.filter((container) => container.compose_project === projectName);
    return topology.networks.filter((network) => projectContainers.some((container) =>
      containerIsMemberOfNetwork(topology, container.id, network.id),
    ));
  }, [topology, projectName]);

  useEffect(() => {
    if (networkId && !networkOptions.some((network) => network.id === networkId)) {
      setNetworkId('');
    }
  }, [networkId, networkOptions]);

  useEffect(() => {
    if (projectName && !projects.includes(projectName)) setProjectName('');
  }, [projectName, projects]);

  const pinnedNetworkId =
    selection?.kind === 'network' ? selection.id : null;

  const listenerDeadlines = (topology?.host_listener_sources ?? []).flatMap((source) => {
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

  const visibleHealthTopology = useMemo(() => {
    if (!topology || !topologyError) return topology;
    return {
      ...topology,
      containers: topology.containers.map((container) => ({ ...container, health: 'unknown' as const })),
      exposures: topology.exposures.map((row) => ({ ...row, classification: 'unknown' as const, freshness: 'unknown' as const })),
      host_listeners: topology.host_listeners.filter((listener) => listener.provenance !== 'observed'),
      host_listener_sources: topology.host_listener_sources.map((source) => ({ ...source, state: 'unavailable' as const })),
    };
  }, [topology, topologyError]);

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
    () =>
      freshListenerTopology
        ? filterTopology(freshListenerTopology, query, {
            networkId: networkId || null,
            projectName: projectName || null,
            publishedOnly,
            exposure: exposureFilter,
            profileState: profileStateFilter,
            pinnedNetworkId,
          })
        : null,
    [freshListenerTopology, query, networkId, projectName, publishedOnly, exposureFilter, profileStateFilter, pinnedNetworkId],
  );
  const visibleContainerIds = useMemo(
    () => new Set(display?.topology.containers.map((container) => container.id) ?? []),
    [display],
  );
  const visibleHostListeners = useMemo(() => {
    if (!display) return [];
    const restricted = Boolean(networkId || projectName || query.trim() || publishedOnly);
    return display.topology.host_listeners.filter((listener) =>
      (listener.container_id !== null && visibleContainerIds.has(listener.container_id))
      || (!restricted && listener.container_id === null),
    );
  }, [display, networkId, projectName, query, publishedOnly, visibleContainerIds]);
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
            networkId: networkId || null,
            projectName: projectName || null,
            publishedOnly: true,
          }).visibleContainers
        : 0,
    [topology, query, networkId, projectName],
  );
  const exposureCount = display?.topology.exposures.filter((row) => exposureFilter === 'all' || row.classification === exposureFilter).length ?? 0;

  useEffect(() => {
    if (!selection) {
      return;
    }

    if (selection.kind === 'planned-service' && topology) {
      const project = selection.project ?? topology.planned_services.find((service) => service.id === selection.id)?.project;
      const serviceName = selection.service ?? topology.planned_services.find((service) => service.id === selection.id)?.service;
      if (project && serviceName) {
        const replicas = topology.containers.filter((container) =>
          container.compose_project === project && container.compose_service === serviceName,
        ).sort((left, right) => left.id.localeCompare(right.id));
        if (!topology.planned_services.some((service) => service.id === selection.id)) {
          if (replicas.length === 0 && topology.compose_diagnostics.some((diagnostic) => !diagnostic.project || diagnostic.project === project)) {
            setSelectionNotice(`Keeping ${project}/${serviceName} selected: its Compose source is currently unavailable.`);
            return;
          }
          if (replicas.length === 0) {
            setSelection(null);
            setSelectionNotice(`Cleared ${project}/${serviceName}: the service and its containers are no longer present.`);
            return;
          }
        }
      }
    }

    const exists = display
      ? selection.kind === 'container'
        ? display.topology.containers.some(
            (container) => container.id === selection.id,
          )
        : selection.kind === 'planned-service'
          ? Boolean(topology?.planned_services.some((service) => service.id === selection.id)) || Boolean(topology?.containers.some((container) => container.compose_project === selection.project && container.compose_service === selection.service))
          : selection.kind === 'volume'
            ? Boolean(display.topology.volumes.some((volume) => volume.id === selection.id))
            : Boolean(topology?.networks.some((network) => network.id === selection.id))
      : false;

    if (!exists) {
      setSelection(null);
    }
  }, [display, selection, topology]);

  const handleRefresh = useCallback(() => {
    if (refreshInFlightRef.current) {
      trailingInvalidationRef.current = true;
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
      setSelectionNotice('');
      setSelection(nextSelection);
    },
    [],
  );

  const handleClearFilters = useCallback(() => {
    setQuery('');
    setNetworkId('');
    setProjectName('');
    setPublishedOnly(false);
    setExposureFilter('all');
    setProfileStateFilter('all');
  }, []);

  const handleSignIn = async (event: React.FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    setAuthError(null);
    try {
      await signIn(password);
      const status = await fetchAuthStatus();
      setAuthStatus(status);
      scheduleAuthExpiry(status);
      setPassword('');
      if (status.enabled && !status.authenticated) {
        throw new Error(
          'Sign-in did not establish a session. Check that cookies are enabled for this origin.',
        );
      }
      if (status.authenticated) handleRefresh();
    } catch (error) {
      setAuthError(describeError(error));
    }
  };
  const handleSignOut = async () => {
    try {
      await signOut();
      invalidateSession();
    } catch (error) {
      setAuthError(describeError(error));
    }
  };
  const handleAuthRetry = async () => {
    setAuthError(null);
    try {
      const status = await fetchAuthStatus();
      setAuthStatus(status);
      scheduleAuthExpiry(status);
      if (status.authenticated) handleRefresh();
    } catch (error) { setAuthError(describeError(error)); }
  };

  if (authStatus === null) return <main className="app auth-shell" aria-live="polite">{authError ?? 'Loading…'}{authError && <button type="button" onClick={() => void handleAuthRetry()}>Retry</button>}</main>;
  if (authStatus.enabled && !authStatus.authenticated) return (
    <main className={`app auth-shell ${theme === 'dark' ? 'dark-mode' : ''}`}>
      <form className="auth-card" onSubmit={(event) => void handleSignIn(event)}>
        <h1>Docker Web</h1><p>Sign in to view Docker inventory.</p>
        <label htmlFor="auth-password">Password</label>
        <input id="auth-password" type="password" autoComplete="current-password" value={password} onChange={(event) => setPassword(event.target.value)} required autoFocus />
        {authError && <p role="alert">{authError}</p>}
        <button type="submit">Sign in</button>
      </form>
    </main>
  );

  const totalContainers =
    display?.totalContainers ?? topology?.containers.length ?? 0;
  const totalNetworks = display?.totalNetworks ?? topology?.networks.length ?? 0;
  const totalPlannedServices = topology?.planned_services.length ?? 0;
  const totalVolumes = topology?.volumes.length ?? 0;
  const visibleVolumes = display?.topology.volumes.length ?? 0;
  const visiblePlannedServices = display?.visiblePlannedServices ?? 0;
  const visibleProfileCounts = {
    default: display?.topology.planned_services.filter((service) => service.profile_state === 'default').length ?? 0,
    active: display?.topology.planned_services.filter((service) => service.profile_state === 'active').length ?? 0,
    inactive: display?.topology.planned_services.filter((service) => service.profile_state === 'inactive').length ?? 0,
  };
  const visibleContainers = display?.visibleContainers ?? 0;
  const visibleNetworks = display?.visibleNetworks ?? 0;
  const filtersActive = display?.active ?? false;
  const noMatches = Boolean(filtersActive && display && !display.hasMatches);
  const hasAdvancedFilters = Boolean(networkId || projectName || publishedOnly || profileStateFilter !== 'all');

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
          title: 'No containers, networks, or volumes',
          description: 'The backend returned no containers, networks, or volumes.',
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
  const topologySummary = filtersActive
    ? `${visibleContainers} of ${containerTotal} · ${visibleNetworks} of ${networkTotal}${volumeTotal}${totalPlannedServices ? ` · ${visiblePlannedServices} of ${totalPlannedServices} planned (${visibleProfileCounts.default} default, ${visibleProfileCounts.active} active, ${visibleProfileCounts.inactive} inactive)` : ''}`
    : `${containerTotal} · ${networkTotal}${volumeTotal}${totalPlannedServices ? ` · ${totalPlannedServices} planned (${visibleProfileCounts.default} default, ${visibleProfileCounts.active} active, ${visibleProfileCounts.inactive} inactive)` : ''}`;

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
              routes={topology.proxy_routes}
              sources={topology.proxy_route_sources}
              containers={topology.containers}
              projectName={projectName}
              networkName={topology.networks.find((network) => network.id === networkId)?.name ?? ''}
              inventoryAvailable={!topologyError}
              onSelect={showRouteBackend}
            />
          )}

          {selectionNotice && <div className="notice notice-info" role="status" data-testid="selection-reconciled-notice">{selectionNotice}</div>}
          {topology?.volume_inventory_degraded && (
            <div className="notice notice-warning" role="status" data-testid="volume-inventory-warning">
              <strong>Volume inventory is incomplete.</strong> Some named volume metadata or mount relationships may be unavailable.
            </div>
          )}
          {(topology?.compose_diagnostics.length ?? 0) > 0 && (
            <div className="notice notice-warning" role="status" data-testid="compose-source-diagnostics">
              <strong>Some Compose sources could not be read.</strong>
              <ul>{topology?.compose_diagnostics.map((diagnostic, index) => (
                <li key={`${diagnostic.project}-${index}`}>{diagnostic.project || 'Configured source'} ({diagnostic.source || 'path unavailable'}): {diagnostic.error}</li>
              ))}</ul>
              Docker inventory remains available; planned services from failed sources are omitted.
            </div>
          )}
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
          {topology?.health_inventory_degraded && !topologyError && (
            <div className="notice notice-info" role="status" data-testid="health-inventory-warning">
              Some container health checks are unknown because health collection is bounded or unavailable.
            </div>
          )}
        </div>

        <div className="filter-toolbar" data-testid="filter-toolbar">
          <SearchBar value={query} onChange={setQuery} />
          <TopologyFilters
            networks={networkOptions}
            networkId={networkId}
            projects={projects}
            projectName={projectName}
            publishedOnly={publishedOnly}
            exposureFilter={exposureFilter}
            exposureCount={exposureCount}
            profileStateFilter={profileStateFilter}
            publishedCount={publishedCount}
            query={query}
            onChangeNetwork={setNetworkId}
            onChangeProject={setProjectName}
            onChangePublishedOnly={setPublishedOnly}
            onChangeExposure={setExposureFilter}
            onChangeProfileState={setProfileStateFilter}
            onReset={handleClearFilters}
          />
        </div>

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
              layoutKey={`${query.trim().toLowerCase()}|${networkId}|${projectName}|${publishedOnly}`}
            /> : <TopologyTable
              containers={display?.topology.containers ?? []}
              exposures={display?.topology.exposures ?? []}
              hostListeners={visibleHostListeners}
              hostListenerSources={display?.topology.host_listener_sources ?? []}
              networks={display?.topology.networks ?? []}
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
              hostListenerSources={display?.topology.host_listener_sources ?? []}
              plannedServices={display?.topology.planned_services ?? []}
              networks={display?.topology.networks ?? []}
              volumes={display?.topology.volumes ?? []}
              volumesUnavailable={Boolean(topology?.volume_inventory_degraded)}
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
                topology={visibleHealthTopology}
                exposureRows={display?.topology.exposures.filter((row) => row.container_id === selection.id)}
                hostListeners={visibleHostListeners.filter((listener) => listener.container_id === selection.id)}
                hostListenerSources={display?.topology.host_listener_sources ?? []}
                visibleContainerIds={visibleContainerIds}
                selection={selection}
                projectName={projectName || null}
                metricsEnabled={!topologyError}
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
