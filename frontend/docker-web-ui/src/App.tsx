import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import DetailsPanel from './components/DetailsPanel';
import GraphVisualization from './components/GraphVisualization';
import SearchBar from './components/SearchBar';
import ThemeToggle from './components/ThemeToggle';
import TopologyFilters from './components/TopologyFilters';
import TopologyList from './components/TopologyList';
import { ApiError, fetchRuntimeConfig, fetchTopology } from './services/api';
import type {
  LastSuccess,
  NodeSelection,
  RuntimeConfig,
  ThemeName,
  Topology,
} from './types';
import { filterTopology, formatTimestamp } from './utils/topology';
import './App.css';

const THEME_STORAGE_KEY = 'docker-web-theme';
const FALLBACK_INTERVAL_SECONDS = 30;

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
  const [lastSuccess, setLastSuccess] = useState<LastSuccess | null>(null);
  const [query, setQuery] = useState('');
  const [networkId, setNetworkId] = useState('');
  const [publishedOnly, setPublishedOnly] = useState(false);
  const [hostId, setHostId] = useState('');
  const [selection, setSelection] = useState<NodeSelection | null>(null);
  const [isRefreshing, setIsRefreshing] = useState(true);
  const [isInitialLoad, setIsInitialLoad] = useState(true);

  const configRef = useRef<RuntimeConfig | null>(null);
  const intervalRef = useRef(FALLBACK_INTERVAL_SECONDS);
  const timerRef = useRef<number | null>(null);
  const abortRef = useRef<AbortController | null>(null);
  const refreshInFlightRef = useRef(false);
  const mountedRef = useRef(false);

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
        setTopology(nextTopology);
        setTopologyError(null);
        setLastSuccess({
          timestamp: nextTopology.timestamp,
          receivedAt: Date.now(),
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

      if (mountedRef.current) {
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
    }
  }, []);

  useEffect(() => {
    mountedRef.current = true;
    void runRefreshCycle();

    return () => {
      mountedRef.current = false;
      if (timerRef.current !== null) {
        window.clearTimeout(timerRef.current);
        timerRef.current = null;
      }
      abortRef.current?.abort();
    };
  }, [runRefreshCycle]);

  useEffect(() => {
    document.documentElement.dataset.theme = theme;
    document.documentElement.style.colorScheme = theme;
  }, [theme]);

  useEffect(() => {
    if (!networkId || !topology) {
      return;
    }
    if (!topology.networks.some((network) => network.id === networkId)) {
      setNetworkId('');
    }
  }, [networkId, topology]);

  const pinnedNetworkId =
    selection?.kind === 'network' ? selection.id : null;

  const hostTopology = useMemo(() => {
    if (!topology || !hostId) return topology;
    const containers = topology.containers.filter((item) => item.host_id === hostId);
    const networks = topology.networks.filter((item) => item.host_id === hostId);
    const ids = new Set([...containers.map((item) => item.id), ...networks.map((item) => item.id)]);
    return { ...topology, containers, networks, edges: topology.edges.filter((edge) => ids.has(edge.source) && ids.has(edge.target)) };
  }, [topology, hostId]);

  const display = useMemo(
    () => {
      if (!hostTopology) return null;
      const filtered = filterTopology(hostTopology, query, {
            networkId: networkId || null,
            publishedOnly,
            pinnedNetworkId,
      });
      return hostId ? { ...filtered, active: true } : filtered;
    },
    [hostTopology, hostId, query, networkId, publishedOnly, pinnedNetworkId],
  );

  const publishedCount = useMemo(
    () =>
      hostTopology
        ? filterTopology(hostTopology, query, {
            networkId: networkId || null,
            publishedOnly: true,
          }).visibleContainers
        : 0,
    [hostTopology, query, networkId],
  );

  useEffect(() => {
    if (!selection) {
      return;
    }

    const exists = display
      ? selection.kind === 'container'
        ? display.topology.containers.some(
            (container) => container.id === selection.id,
          )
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
    },
    [],
  );

  const handleClearFilters = useCallback(() => {
    setQuery('');
    setNetworkId('');
    setPublishedOnly(false);
    setHostId('');
  }, []);

  const totalContainers =
    display?.totalContainers ?? topology?.containers.length ?? 0;
  const totalNetworks = display?.totalNetworks ?? topology?.networks.length ?? 0;
  const visibleContainers = display?.visibleContainers ?? 0;
  const visibleNetworks = display?.visibleNetworks ?? 0;
  const filtersActive = display?.active ?? false;
  const noMatches = Boolean(filtersActive && display && !display.hasMatches);
  const hasAdvancedFilters = Boolean(hostId || networkId || publishedOnly);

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
          title: 'No containers or networks',
          description: 'The backend returned an empty topology response.',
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
  const topologySummary = filtersActive
    ? `${visibleContainers} of ${containerTotal} · ${visibleNetworks} of ${networkTotal}`
    : `${containerTotal} · ${networkTotal}`;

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
        </div>
      </header>

      <main className="app-main">
        <div className="notice-stack">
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
        </div>

        <div className="filter-toolbar" data-testid="filter-toolbar">
          <SearchBar value={query} onChange={setQuery} />
          {topology && topology.hosts.length > 1 && (
            <label className="host-filter">
              Docker host
              <select aria-label="Filter by Docker host" value={hostId} onChange={(event) => { setHostId(event.target.value); setNetworkId(''); }} data-testid="host-filter">
                <option value="">All hosts</option>
                {topology.hosts.map((host) => <option key={host.id} value={host.id}>{host.name}{host.online ? '' : ' (offline)'}</option>)}
              </select>
            </label>
          )}
          <TopologyFilters
            networks={hostTopology?.networks ?? []}
            networkId={networkId}
            publishedOnly={publishedOnly}
            publishedCount={publishedCount}
            query={query}
            onChangeNetwork={setNetworkId}
            onChangePublishedOnly={setPublishedOnly}
            onReset={handleClearFilters}
          />
        </div>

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
            <GraphVisualization
              topology={display?.topology ?? null}
              theme={theme}
              selection={selection}
              onSelect={handleSelect}
              emptyState={graphEmptyState}
              layoutKey={`${query.trim().toLowerCase()}|${networkId}|${publishedOnly}`}
            />
          </div>

          <aside className="sidebar" aria-label="Topology browser">
            <TopologyList
              containers={display?.topology.containers ?? []}
              networks={display?.topology.networks ?? []}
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
                topology={topology}
                selection={selection}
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
