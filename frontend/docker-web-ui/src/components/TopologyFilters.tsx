import type { Network } from '../types';
import { sortNetworks, textOrDash } from '../utils/topology';
import './TopologyFilters.css';

interface TopologyFiltersProps {
  networks: Network[];
  networkId: string;
  publishedOnly: boolean;
  publishedCount: number;
  onChangeNetwork: (networkId: string) => void;
  onChangePublishedOnly: (publishedOnly: boolean) => void;
  onReset: () => void;
}

function TopologyFilters({
  networks,
  networkId,
  publishedOnly,
  publishedCount,
  onChangeNetwork,
  onChangePublishedOnly,
  onReset,
}: TopologyFiltersProps) {
  const sortedNetworks = sortNetworks(networks);
  const hasActiveFilters = Boolean(networkId || publishedOnly);

  return (
    <div
      className="topology-filters"
      role="group"
      aria-label="Topology filters"
      data-testid="topology-filters"
    >
      <label className="filter-field" htmlFor="network-filter">
        <span className="filter-label">Network membership</span>
        <span className="filter-control">
          <select
            id="network-filter"
            className="filter-select"
            value={networkId}
            onChange={(event) => onChangeNetwork(event.target.value)}
            data-testid="network-filter"
            aria-describedby="network-filter-hint"
          >
            <option value="">All networks</option>
            {sortedNetworks.map((network) => (
              <option key={network.id} value={network.id}>
                {textOrDash(network.name || network.id)} — {network.id}
              </option>
            ))}
          </select>
          {networkId && (
            <span
              className="filter-selected-id mono"
              data-testid="network-filter-id"
              title={networkId}
            >
              Stable network ID: {networkId}
            </span>
          )}
        </span>
      </label>

      <label className="published-filter">
        <input
          type="checkbox"
          checked={publishedOnly}
          onChange={(event) => onChangePublishedOnly(event.target.checked)}
          data-testid="published-filter"
          aria-describedby="published-filter-hint"
        />
        <span>Published host ports ({publishedCount})</span>
      </label>

      <details className="published-filter-help">
        <summary aria-label="Help: published host ports">Help</summary>
        <p>
          Counts running or paused containers with at least one Docker-reported
          host port mapping in the current search and network scope. This does
          not prove a service is listening or reachable.
          Networks follow matching containers; explicitly filtered or pinned
          networks may remain visible.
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

      <p className="filter-hint" id="network-filter-hint">
        Filters containers by supplied membership edges. Network IDs are stable
        Docker IDs.
      </p>
      <p className="filter-hint" id="published-filter-hint">
        Preview counts containers with at least one Docker-reported host mapping
        in the current text and network scope, whether or not checked.
      </p>
    </div>
  );
}

export default TopologyFilters;
