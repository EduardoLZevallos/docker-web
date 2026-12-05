import type { Container, ContainerPort, Network, NodeSelection } from '../types';
import { formatHostAddress, sortContainers, sortNetworks, textOrDash } from '../utils/topology';
import './TopologyList.css';

interface TopologyListProps {
  containers: Container[];
  networks: Network[];
  selection: NodeSelection | null;
  onSelect: (selection: NodeSelection) => void;
  emptyContainerMessage: string;
  emptyNetworkMessage: string;
  containerMatchReasons?: Record<string, string[]>;
  networkMatchReasons?: Record<string, string[]>;
  containerMatchBindings?: Record<string, ContainerPort[]>;
}

function TopologyList({
  containers,
  networks,
  selection,
  onSelect,
  emptyContainerMessage,
  emptyNetworkMessage,
  containerMatchReasons = {},
  networkMatchReasons = {},
  containerMatchBindings = {},
}: TopologyListProps) {
  const sortedContainers = sortContainers(containers);
  const sortedNetworks = sortNetworks(networks);
  const containerNameCounts = countNames(containers.map((container) => textOrDash(container.name || container.id)));
  const networkNameCounts = countNames(networks.map((network) => textOrDash(network.name || network.id)));

  return (
    <section
      className="topology-list"
      aria-labelledby="topology-list-heading"
      data-testid="topology-list"
    >
      <h2 id="topology-list-heading">Topology nodes</h2>

      <div
        className="topology-list-group"
        data-testid="topology-list-containers"
      >
        <h3>
          Containers <span className="count-badge">{containers.length}</span>
        </h3>
        {sortedContainers.length === 0 ? (
          <p className="list-empty" data-testid="container-list-empty">
            {emptyContainerMessage}
          </p>
        ) : (
          <ul className="node-list">
            {sortedContainers.map((container) => {
              const selected =
                selection?.kind === 'container' &&
                selection.id === container.id;
              const name = textOrDash(container.name || container.id);
              const duplicateName = (containerNameCounts.get(name) ?? 0) > 1;
              const displayName = duplicateName ? `${name} (${container.id.slice(0, 8)})` : name;

              return (
                <li key={container.id}>
                  <button
                    type="button"
                    className={`node-list-button ${selected ? 'is-selected' : ''}`}
                    onClick={() =>
                      onSelect({ kind: 'container', id: container.id })
                    }
                    aria-pressed={selected}
                    aria-label={`Select container ${name}${duplicateName ? `, ID ${container.id}` : ''}`}
                    data-testid={`node-select-container-${container.id}`}
                    data-node-kind="container"
                    data-node-id={container.id}
                  >
                    <span className="node-list-name">{displayName}</span>
                    <span className="node-list-meta">
                      {textOrDash(container.state ?? container.status)}
                    </span>
                    {(containerMatchReasons[container.id] ?? []).map((reason, index) => (
                      <span className="node-list-meta match-evidence" key={`${reason}-${index}`} data-testid={`match-reason-${container.id}`}>
                        {reason}
                      </span>
                    ))}
                    {(containerMatchBindings[container.id] ?? []).map((port, index) => (
                      <span className="node-list-meta match-evidence" key={`binding-${index}`} data-testid={`match-binding-${container.id}`}>
                        {port.host_ip ? formatHostAddress(port.host_ip) : 'unknown'}:{port.public} → {name}:{port.private}/{port.protocol}
                      </span>
                    ))}
                  </button>
                </li>
              );
            })}
          </ul>
        )}
      </div>

      <div className="topology-list-group" data-testid="topology-list-networks">
        <h3>
          Networks <span className="count-badge">{networks.length}</span>
        </h3>
        {sortedNetworks.length === 0 ? (
          <p className="list-empty" data-testid="network-list-empty">
            {emptyNetworkMessage}
          </p>
        ) : (
          <ul className="node-list">
            {sortedNetworks.map((network) => {
              const selected =
                selection?.kind === 'network' && selection.id === network.id;
              const name = textOrDash(network.name || network.id);
              const duplicateName = (networkNameCounts.get(name) ?? 0) > 1;
              const displayName = duplicateName ? `${name} (${network.id.slice(0, 8)})` : name;

              return (
                <li key={network.id}>
                  <button
                    type="button"
                    className={`node-list-button ${selected ? 'is-selected' : ''}`}
                    onClick={() =>
                      onSelect({ kind: 'network', id: network.id })
                    }
                    aria-pressed={selected}
                    aria-label={`Select network ${name}${duplicateName ? `, ID ${network.id}` : ''}`}
                    data-testid={`node-select-network-${network.id}`}
                    data-node-kind="network"
                    data-node-id={network.id}
                  >
                    <span className="node-list-name">{displayName}</span>
                    {(networkMatchReasons[network.id] ?? []).map((reason) => (
                      <span className="node-list-meta match-evidence" key={reason}>{reason}</span>
                    ))}
                    <span className="node-list-meta network-summary">
                      {textOrDash(
                        network.subnet ||
                          network.ipam_configs?.find((config) => config.subnet)?.subnet ||
                          network.driver,
                      )}
                    </span>
                  </button>
                </li>
              );
            })}
          </ul>
        )}
      </div>
    </section>
  );
}

function countNames(names: string[]): Map<string, number> {
  return names.reduce((counts, name) => {
    counts.set(name, (counts.get(name) ?? 0) + 1);
    return counts;
  }, new Map<string, number>());
}

export default TopologyList;
