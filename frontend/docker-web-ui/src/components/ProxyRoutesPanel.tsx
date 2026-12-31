import { useMemo, useState } from 'react';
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
  activeIngressKey: string | null;
  onShowPath: (route: ProxyRoute) => void;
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

export default function ProxyRoutesPanel({ routes, sources, containers, hostId, projectKey, networkName, networkHostId, inventoryAvailable, activeIngressKey, onShowPath, onSelect }: Props) {
  const [hostnameSearch, setHostnameSearch] = useState('');
  const inventory = useMemo(() => new Map(containers.map((container) => [container.id, container])), [containers]);
  const filtered = Boolean(hostId || projectKey || networkName);
  const visibleRoutes = filtered ? routes.filter((route) => {
    const targetId = route.backend?.container_id ?? (route.backend === undefined && route.resolution === 'resolved' ? route.container_id : null);
    const targetEngine = route.backend?.engine_id ?? route.engine_id;
    const container = targetId ? inventory.get(targetId) : undefined;
    const networkMatches = !networkName || Boolean(
      route.backend?.match_kind === 'docker_network_address' &&
      route.backend.engine_id === networkHostId && route.network_name === networkName &&
      route.backend.network_id && container && container.networks[networkName],
    );
    return (!hostId || targetEngine === hostId) &&
      (!projectKey || (container?.compose_project && composeProjectKey(container.host_id ?? null, container.compose_project) === projectKey)) &&
      networkMatches;
  }) : routes;
  const searchedRoutes = hostnameSearch.trim() ? visibleRoutes.filter((route) => route.hostnames.some((hostname) => hostname.toLowerCase().includes(hostnameSearch.trim().toLowerCase()))) : visibleRoutes;

  return (
    <section className="proxy-routes-panel" aria-labelledby="proxy-routes-heading">
      <h2 id="proxy-routes-heading">Reverse proxy routes</h2>
      {!inventoryAvailable && <p role="status">Docker topology is unavailable. The last route snapshot is shown.</p>}
      {sources.length > 0 && (
        <ul className="proxy-route-sources" aria-label="Route sources">
          {sources.map((source, index) => (
            <li key={`${source.provider}:${source.source}:${index}`}>
              <strong>{source.source}</strong> · {sourceStates[source.state]}
              {source.observed_at && <span> · Scanned <time dateTime={source.observed_at}>
                {new Date(source.observed_at).toLocaleString()}
              </time></span>}
              {source.files_seen !== null && source.files_seen !== undefined && <span> · {source.files_seen} candidate files, {source.files_skipped ?? 0} skipped</span>}
              {source.diagnostic && <div>{source.diagnostic}</div>}
            </li>
          ))}
        </ul>
      )}
      <label className="proxy-route-search">Search hostname <input type="search" value={hostnameSearch} onChange={(event) => setHostnameSearch(event.currentTarget.value)} /></label>
      {searchedRoutes.length === 0 ? (
        <p>{filtered ? 'No proxy routes match the current filters.' : 'No proxy routes to display.'}</p>
      ) : (
        <div className="proxy-routes-scroll" tabIndex={0} role="region" aria-label="Route inventory table">
          <table>
            <thead>
              <tr><th scope="col">Hostname</th><th scope="col">Proxy</th><th scope="col">Upstream</th><th scope="col">Docker backend</th></tr>
            </thead>
            <tbody>
              {searchedRoutes.map((route, index) => {
                const backendId = route.backend?.container_id ?? (route.backend === undefined && route.resolution === 'resolved' && route.freshness === 'fresh' ? route.container_id : null);
                const container = backendId ? inventory.get(backendId) : undefined;
                const selectable = inventoryAvailable && route.enabled && route.freshness === 'fresh' && route.resolution === 'resolved' && container && container.state === 'running';
                const routeKey = JSON.stringify([route.engine_id, route.provider, route.proxy_id, route.id]);
                const pathAvailable = inventoryAvailable && route.enabled && route.freshness === 'fresh'
                  && route.hostnames.length > 0 && sources.some((source) => source.engine_id === route.engine_id
                    && source.provider === route.provider && source.proxy_id === route.proxy_id && source.state === 'fresh');
                const rowKey = `${routeKey}:${index}`;
                return (
                  <tr key={rowKey}>
                    <td>
                      {route.hostnames.length > 0 ? route.hostnames.map((hostname) => (
                        <div key={hostname}>{hostname}</div>
                      )) : 'Hostname unavailable'}
                      {route.diagnostic && <p className="proxy-route-note">{route.diagnostic}</p>}
                      {pathAvailable && <button type="button" aria-pressed={activeIngressKey === routeKey} onClick={() => onShowPath(route)}>Show ingress path</button>}
                    </td>
                    <td>
                      {providerLabels[route.provider]} · {route.proxy_id}
                      <div className="proxy-route-note">{route.source}</div>
                      {route.freshness === 'stale' && <div className="proxy-route-note">Stale route configuration</div>}
                    </td>
                    <td><code>{formatUpstream(route.upstream)}</code></td>
                    <td>
                      {!route.enabled ? 'Disabled' : routeStates[route.resolution]}
                      {route.backend && <div className="proxy-route-note">{route.backend.container_name} on {route.backend.engine_id} · {route.backend.match_kind === 'published_host_binding' ? `${route.backend.binding?.host_ip}:${route.backend.binding?.published_port} → ${route.backend.binding?.private_port}/tcp` : `Docker network ${route.backend.network_id ?? 'unknown'}`}</div>}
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
