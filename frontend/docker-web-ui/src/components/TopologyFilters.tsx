import type { EngineStatus, Network } from '../types';
import { sortNetworks, textOrDash } from '../utils/topology';
import './TopologyFilters.css';

interface TopologyFiltersProps {
  hosts: EngineStatus[];
  networks: Network[];
  hostId: string;
  projects: { key: string; label: string }[];
  projectKey: string;
  profileStateFilter: 'all' | 'default' | 'active' | 'inactive';
  networkId: string;
  publishedOnly: boolean;
  exposureFilter: 'all' | 'loopback' | 'lan' | 'public' | 'unknown';
  exposureCount: number;
  publishedCount: number;
  query: string;
  onChangeHost: (hostId: string) => void;
  onChangeProject: (projectKey: string) => void;
  onChangeNetwork: (networkId: string) => void;
  onChangePublishedOnly: (publishedOnly: boolean) => void;
  onChangeExposure: (value: TopologyFiltersProps['exposureFilter']) => void;
  onChangeProfileState: (state: 'all' | 'default' | 'active' | 'inactive') => void;
  onReset: () => void;
}

function TopologyFilters({
  hosts,
  networks,
  hostId,
  projects,
  projectKey,
  profileStateFilter,
  networkId,
  publishedOnly,
  exposureFilter,
  exposureCount,
  publishedCount,
  query,
  onChangeHost,
  onChangeProject,
  onChangeNetwork,
  onChangePublishedOnly,
  onChangeExposure,
  onChangeProfileState,
  onReset,
}: TopologyFiltersProps) {
  const sortedNetworks = sortNetworks(networks);
  const networkNameCounts = new Map<string, number>();
  for (const network of sortedNetworks) {
    const name = network.name.trim();
    if (name) networkNameCounts.set(name, (networkNameCounts.get(name) ?? 0) + 1);
  }
  const hasActiveFilters = Boolean(query.trim() || hostId || networkId || projectKey || publishedOnly || exposureFilter !== 'all' || profileStateFilter !== 'all');

  return (
    <div
      className="topology-filters"
      role="group"
      aria-label="Topology filters"
      data-testid="topology-filters"
    >
      {hosts.length > 1 && (
        <label className="host-filter">
          Docker host
          <select
            aria-label="Filter by Docker host"
            value={hostId}
            onChange={(event) => onChangeHost(event.target.value)}
            data-testid="host-filter"
          >
            <option value="">All hosts</option>
            {hosts.map((host) => (
              <option key={host.id} value={host.id}>
                {host.name}{host.online ? '' : ' (offline)'}
              </option>
            ))}
          </select>
        </label>
      )}

      <label className="filter-field" htmlFor="project-filter">
        <span className="filter-label">Compose project</span>
        <span className="filter-control">
          <select id="project-filter" className="filter-select" value={projectKey} onChange={(event) => onChangeProject(event.target.value)} data-testid="project-filter">
            <option value="">All projects</option>
            {projects.map((project) => <option key={project.key} value={project.key}>{project.label}</option>)}
          </select>
        </span>
      </label>

      <label className="filter-field" htmlFor="profile-state-filter">
        <span className="filter-label">Planned profile services</span>
        <span className="filter-control">
          <select id="profile-state-filter" className="filter-select" value={profileStateFilter}
            onChange={(event) => onChangeProfileState(event.target.value as typeof profileStateFilter)}
            data-testid="profile-state-filter">
            <option value="all">All states</option>
            <option value="default">Default</option>
            <option value="active">Active profile</option>
            <option value="inactive">Inactive profile</option>
          </select>
        </span>
      </label>

      <label className="filter-field" htmlFor="network-filter">
        <span className="filter-label">Network membership</span>
        <span className="filter-control">
          <select
            id="network-filter"
            className="filter-select"
            value={networkId}
            onChange={(event) => onChangeNetwork(event.target.value)}
            data-testid="network-filter"
          >
            <option value="">All networks</option>
            {sortedNetworks.map((network) => {
              const name = network.name.trim();
              const isNameCollision = name && (networkNameCounts.get(name) ?? 0) > 1;
              const label = textOrDash(name || network.id);
              const shortId = network.id.slice(0, 12);
              return (
                <option key={network.id} value={network.id}>
                  {isNameCollision ? `${label} · ${shortId}` : label}
                </option>
              );
            })}
          </select>
        </span>
      </label>

      <label className="published-filter">
        <input
          type="checkbox"
          checked={publishedOnly}
          onChange={(event) => onChangePublishedOnly(event.target.checked)}
          data-testid="published-filter"
        />
        <span>Published host ports ({publishedCount})</span>
      </label>

      <label className="filter-field" htmlFor="exposure-filter">
        <span className="filter-label">Exposure ({exposureCount})</span>
        <span className="filter-control">
          <select id="exposure-filter" className="filter-select" value={exposureFilter} onChange={(event) => onChangeExposure(event.target.value as typeof exposureFilter)} data-testid="exposure-filter">
            <option value="all">All categories</option>
            <option value="loopback">Loopback</option>
            <option value="lan">LAN</option>
            <option value="public">Public ingress</option>
            <option value="unknown">Unknown</option>
          </select>
        </span>
      </label>

      <details className="filter-help">
        <summary aria-label="Help: topology filters">Help</summary>
        <p>
          Network membership filters containers by Docker-reported membership.
          Search matches container names and status, network names, attachment
          IPs, and published host-port values. Published host ports counts
          running or paused containers with at least one Docker-reported
          host-port mapping in the current search and network scope, whether
          checked or not; it does not indicate that a service is listening or
          reachable. Networks connected to matches stay visible, along with
          explicitly filtered or pinned networks.
          Profile state scopes only planned services; active means a service profile matches the configured active-profile list.
        </p>
      </details>

      {hasActiveFilters && (
        <button
          type="button"
          className="filter-reset"
          onClick={onReset}
          data-testid="filter-reset"
        >
          Clear filters
        </button>
      )}
    </div>
  );
}

export default TopologyFilters;
