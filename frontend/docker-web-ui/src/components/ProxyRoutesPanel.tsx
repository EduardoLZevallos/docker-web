import { useMemo } from 'react';
import type { Container, ProxyRoute, ProxyRouteSource } from '../types';
import { composeProjectKey } from '../utils/topology';
import './ProxyRoutesPanel.css';

interface Props {
  routes: ProxyRoute[];
  sources: ProxyRouteSource[];
  containers: Container[];
  hostId: string;
  projectKey: string;
  networkName: string;
  networkHostId: string | null;
  inventoryAvailable: boolean;
  onSelect: (route: ProxyRoute) => void;
}

const providerLabels: Record<ProxyRouteSource['provider'], string> = {
  traefik: 'Traefik',
  nginx_proxy_manager: 'Nginx Proxy Manager',
  configured: 'Configured sources',
};
const routeStates: Record<ProxyRoute['resolution'], string> = {
  resolved: 'Matched container',
  external: 'External upstream',
  unresolved: 'Unresolved upstream',
  ambiguous: 'Ambiguous upstream',
};
const sourceStates: Record<ProxyRouteSource['state'], string> = {
  disabled: 'Disabled',
  empty: 'No routes',
  fresh: 'Current',
  stale: 'Stale',
  unavailable: 'Unavailable',
  invalid: 'Invalid',
};

function formatUpstream({ scheme, host, port }: ProxyRoute['upstream']): string {
  if (!host) return port ? `Port ${port}, address unavailable` : 'Upstream unavailable';
  const address = host.includes(':') && !host.startsWith('[') ? `[${host}]` : host;
  return `${scheme}://${address}${port ? `:${port}` : ''}`;
}

export default function ProxyRoutesPanel({ routes, sources, containers, hostId, projectKey, networkName, networkHostId, inventoryAvailable, onSelect }: Props) {
  const inventory = useMemo(() => new Map(containers.map((container) => [container.id, container])), [containers]);
  const filtered = Boolean(hostId || projectKey || networkName);
  const visibleRoutes = filtered ? routes.filter((route) => {
    const container = route.container_id ? inventory.get(route.container_id) : undefined;
    return (!hostId || route.engine_id === hostId) &&
      (!projectKey || (container?.compose_project && composeProjectKey(container.host_id ?? null, container.compose_project) === projectKey)) &&
      (!networkName || (!networkHostId || route.engine_id === networkHostId) && Boolean(
        container && route.network_name === networkName && container.networks[networkName],
      ));
  }) : routes;

  return (
    <section className="proxy-routes-panel" aria-labelledby="proxy-routes-heading">
      <h2 id="proxy-routes-heading">Reverse proxy routes</h2>
      {!inventoryAvailable && <p role="status">Docker topology is unavailable. The last route snapshot is shown.</p>}
      {sources.length > 0 && (
        <ul className="proxy-route-sources" aria-label="Route sources">
          {sources.map((source, index) => (
            <li key={`${source.provider}:${source.source}:${index}`}>
              <strong>{source.source}</strong> · {sourceStates[source.state]}
              {source.observed_at && <span> · Exported <time dateTime={source.observed_at}>
                {new Date(source.observed_at).toLocaleString()}
              </time></span>}
              {source.diagnostic && <div>{source.diagnostic}</div>}
            </li>
          ))}
        </ul>
      )}
      {visibleRoutes.length === 0 ? (
        <p>{filtered ? 'No proxy routes match the current filters.' : 'No proxy routes to display.'}</p>
      ) : (
        <div className="proxy-routes-scroll" tabIndex={0} role="region" aria-label="Route inventory table">
          <table>
            <thead>
              <tr><th scope="col">Hostname</th><th scope="col">Proxy</th><th scope="col">Upstream</th><th scope="col">Docker backend</th></tr>
            </thead>
            <tbody>
              {visibleRoutes.map((route, index) => {
                const container = route.container_id ? inventory.get(route.container_id) : undefined;
                const selectable = inventoryAvailable && route.enabled && route.freshness === 'fresh' && route.resolution === 'resolved' && container && (container.state === 'running' || container.state === 'paused');
                const routeKey = JSON.stringify([route.provider, route.proxy_id, route.id]);
                const rowKey = `${routeKey}:${index}`;
                return (
                  <tr key={rowKey}>
                    <td>
                      {route.hostnames.length > 0 ? route.hostnames.map((hostname) => (
                        <div key={hostname}>{hostname}</div>
                      )) : 'Hostname unavailable'}
                      {route.diagnostic && <p className="proxy-route-note">{route.diagnostic}</p>}
                    </td>
                    <td>
                      {providerLabels[route.provider]} · {route.proxy_id}
                      <div className="proxy-route-note">{route.source}</div>
                      {route.freshness === 'stale' && <div className="proxy-route-note">Stale route configuration</div>}
                    </td>
                    <td><code>{formatUpstream(route.upstream)}</code></td>
                    <td>
                      {!route.enabled ? 'Disabled' : routeStates[route.resolution]}
                      {route.network_name && <div className="proxy-route-note">Network {route.network_name}</div>}
                      {selectable && <button type="button" onClick={() => onSelect(route)}>
                        Show {container.name}
                      </button>}
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
      )}
    </section>
  );
}
