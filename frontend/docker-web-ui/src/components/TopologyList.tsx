import type { Container, ContainerPort, EngineStatus, Exposure, HostListener, Network, NodeSelection, PlannedService, Topology, Volume } from '../types';
import { composeProjectKey, containerHealthLabel, formatHostAddress, sortContainers, sortNetworks, textOrDash } from '../utils/topology';
import './TopologyList.css';

interface TopologyListProps {
  containers: Container[];
  exposures: Exposure[];
  hostListeners: HostListener[];
  hostListenerSources: Topology['host_listener_sources'];
  plannedServices: PlannedService[];
  networks: Network[];
  volumes: Volume[];
  volumesUnavailable?: boolean;
  hosts: EngineStatus[];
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
  exposures,
  hostListeners,
  hostListenerSources,
  plannedServices,
  networks,
  volumes,
  volumesUnavailable = false,
  hosts,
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
  const projectHosts = new Map<string, Set<string | null>>();
  for (const container of containers) {
    if (!container.compose_project) continue;
    const hostSet = projectHosts.get(container.compose_project) ?? new Set<string | null>();
    hostSet.add(container.host_id ?? null);
    projectHosts.set(container.compose_project, hostSet);
  }

  return (
    <section
      className="topology-list"
      aria-labelledby="topology-list-heading"
      data-testid="topology-list"
    >
      <h2 id="topology-list-heading">Topology nodes</h2>

      <div className="topology-list-group" data-testid="topology-list-planned-services">
        <h3>Planned Compose services</h3>
        {plannedServices.length === 0 ? <p className="list-empty">No planned services.</p> : (
          <ul className="node-list">{plannedServices.map((service) => {
            const selected = selection?.kind === 'planned-service' && selection.id === service.id;
            const hostId = service.host_id ?? 'local';
            const host = hosts.find((item) => item.id === hostId);
            return <li key={service.id}><button type="button" className={`node-list-button ${selected ? 'is-selected' : ''}`}
              onClick={() => onSelect({ kind: 'planned-service', id: service.id, project: service.project, service: service.service, hostId })}
              aria-pressed={selected} aria-label={`Select planned service ${service.project}/${service.service} on ${host?.name ?? hostId}`}
              data-testid={`node-select-planned-${service.id}`}>
              <span className="node-list-name">{service.service}</span>
              <span className="node-list-meta">{host?.name ?? hostId} · Project: {service.project} · {service.profile_state === 'default' ? 'default profile' : `${service.profile_state} profile${service.profiles.length ? `: ${service.profiles.join(', ')}` : ''}`}</span>
            </button></li>;
          })}</ul>
        )}
      </div>

      <div
        className="topology-list-group"
        data-testid="topology-list-containers"
      >
        <h3>
          Containers
        </h3>
        {sortedContainers.length === 0 ? (
          <p className="list-empty" data-testid="container-list-empty">
            {emptyContainerMessage}
          </p>
        ) : (
          <ul className="node-list">
            {sortedContainers.map((container, index) => {
              const selected =
                selection?.kind === 'container' &&
                selection.id === container.id;
              const name = textOrDash(container.name || container.id);
              const duplicateName = (containerNameCounts.get(name) ?? 0) > 1;
              const duplicateQualifier = container.compose_project
                ? `${container.compose_project}${container.compose_service ? `/${container.compose_service}` : ''} · ${container.id.slice(0, 8)}`
                : container.id.slice(0, 8);
              const displayName = duplicateName ? `${name} (${duplicateQualifier})` : name;
              const previous = sortedContainers[index - 1];
              const project = container.compose_project ?? null;
              const groupKey = project ? composeProjectKey(container.host_id, project) : null;
              const previousGroupKey = previous?.compose_project
                ? composeProjectKey(previous.host_id, previous.compose_project)
                : null;
              const host = hosts.find((item) => item.id === container.host_id);
              const disambiguate = project !== null && (projectHosts.get(project)?.size ?? 0) > 1;

              return (
                <li key={container.id}>
                  {(index === 0 || groupKey !== previousGroupKey) && (
                    <h4 className="project-group-heading">
                      {project ? `Compose project: ${project}${disambiguate ? ` · ${host?.name ?? 'Legacy host'} (${container.host_id ?? 'local'})` : ''}` : 'Containers without Compose project'}
                    </h4>
                  )}
                  <button
                    type="button"
                    className={`node-list-button ${selected ? 'is-selected' : ''}`}
                    onClick={() =>
                      onSelect({ kind: 'container', id: container.id })
                    }
                    aria-pressed={selected}
                    aria-label={`Select container ${name}${container.compose_project ? `, project ${container.compose_project}` : ''}${container.compose_service ? `, service ${container.compose_service}` : ''}${duplicateName ? `, ID ${container.id}` : ''}`}
                    data-testid={`node-select-container-${container.id}`}
                    data-node-kind="container"
                    data-node-id={container.id}
                  >
                    <span className="node-list-name">{displayName}</span>
                    {(container.compose_project || container.compose_service) && (
                      <span className="node-list-meta" data-testid={`container-compose-${container.id}`}>
                        {container.compose_project ? `Project: ${container.compose_project}` : 'Compose metadata'}
                        {container.compose_service ? ` · Service: ${container.compose_service}` : ''}
                      </span>
                    )}
                    <span className="node-list-meta">
                      {textOrDash(container.state ?? container.status)}
                    </span>
                    <span className={`node-list-meta${container.health === 'unhealthy' ? ' health-unhealthy' : ''}`} data-testid={`container-health-${container.id}`}>
                      {containerHealthLabel(container.health)}
                    </span>
                    {container.network_mode === 'host' && hostListeners.filter((listener) => listener.container_id === container.id).length > 0 && <span className="node-list-meta" data-testid={`container-host-listeners-${container.id}`}>Host listeners: {hostListeners.filter((listener) => listener.container_id === container.id).map((listener) => `${listener.provenance} ${listener.address ?? 'bind unknown'}:${listener.port}/${listener.protocol}`).join(', ')}</span>}
                    {[...new Set(exposures.filter((row) => row.container_id === container.id).map((row) => row.classification))].map((classification) => (
                      <span className="node-list-meta" key={classification} data-testid={`container-exposure-${container.id}`}>
                        Exposure: {classification}
                      </span>
                    ))}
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

      {(hostListeners.length > 0 || hostListenerSources.length > 0) && <div className="topology-list-group" data-testid="host-listener-exposure-view">
        <h3>Host network listeners</h3>
        {hostListenerSources.map((source) => <p className="list-empty" key={source.engine_id} data-testid={`host-listener-source-${source.engine_id}`}>{source.engine_id} observer: {source.state}{source.sampled_at ? ` · sampled ${source.sampled_at}` : ''}</p>)}
        {hostListeners.length === 0 ? <p className="list-empty">No listener rows are available for the current scope.</p> : <ul className="node-list">{hostListeners.map((listener, index) => <li key={`${listener.engine_id}:${listener.port}:${listener.protocol}:${index}`} data-testid={`host-listener-row-${index}`}><span className="node-list-name">{listener.container_name ?? listener.container_id ?? 'Unknown container'}</span><span className="node-list-meta">{listener.provenance} · {listener.address ?? 'bind unknown'}:{listener.port}/{listener.protocol} · {listener.socket_state ?? listener.attribution}{listener.description ? ` · ${listener.description}` : ''}</span></li>)}</ul>}
      </div>}

      {exposures.some((row) => row.container_id === null) && (
        <div className="topology-list-group" data-testid="unattached-exposures">
          <h3>Unattached ingress evidence</h3>
          <ul className="node-list">{exposures.filter((row) => row.container_id === null).map((row) => (
            <li key={row.id} data-testid={`unattached-exposure-${row.id}`}>
              <div className="node-list-button">
                <span className="node-list-name">{row.classification}</span>
                <span className="node-list-meta">{row.evidence}</span>
              </div>
            </li>
          ))}</ul>
        </div>
      )}

      <div className="topology-list-group" data-testid="topology-list-networks">
        <h3>
          Networks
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

      <div className="topology-list-group" data-testid="topology-list-volumes">
        <h3>Named volumes</h3>
        {volumes.length === 0 ? <p className="list-empty">{volumesUnavailable ? 'Named volume inventory unavailable.' : 'No named volumes.'}</p> : (
          <ul className="node-list">{volumes.map((volume) => {
            const selected = selection?.kind === 'volume' && selection.id === volume.id;
            const host = hosts.find((item) => item.id === volume.host_id);
            return <li key={volume.id}><button type="button" className={`node-list-button ${selected ? 'is-selected' : ''}`} onClick={() => onSelect({ kind: 'volume', id: volume.id })} aria-pressed={selected} aria-label={`Select volume ${volume.name}${host ? ` on ${host.name}` : ''}`} data-testid={`node-select-volume-${volume.id}`} data-node-kind="volume" data-node-id={volume.id}><span className="node-list-name">{volume.name}</span><span className="node-list-meta">{volume.driver}{volume.scope ? ` · ${volume.scope}` : ''}{host ? ` · ${host.name}` : ''}</span></button></li>;
          })}</ul>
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
