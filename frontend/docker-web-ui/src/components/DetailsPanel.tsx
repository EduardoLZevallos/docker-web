import { useEffect, useState } from 'react';
import { ApiError, fetchContainerMetrics } from '../services/api';
import type { ContainerMetrics } from '../apiSchemas';
import type { HostListener, NodeSelection, Topology } from '../types';
import { analyzeSubnetOverlaps, formatCidr } from '../utils/subnetOverlap';
import {
  classifyHostBinding,
  currentPublishedBindings,
  formatPort,
  formatPortBinding,
  formatUnixSeconds,
  getContainerNetworkAttachments,
  getNetworkIpamConfigs,
  getNetworkMembersWithAttachments,
  isCurrentBindingState,
  isInactiveState,
  containerHealthLabel,
  textOrDash,
} from '../utils/topology';
import './DetailsPanel.css';

const METRICS_REFRESH_MS = 5_000;
const METRICS_STALE_TTL_MS = 30_000;

interface ReceivedMetrics {
  value: ContainerMetrics;
  receivedAt: number;
  expired: boolean;
}

function formatByteCount(value: number | null | undefined): string {
  return value === null || value === undefined ? 'Unavailable' : `${new Intl.NumberFormat().format(value)} bytes`;
}

function ContainerMetricsPanel({ containerId, state, enabled }: { containerId: string; state: string | null | undefined; enabled: boolean }) {
  const [metrics, setMetrics] = useState<ReceivedMetrics | null>(null);
  const [error, setError] = useState<string | null>(null);
  const running = state === 'running' && enabled;

  useEffect(() => {
    setMetrics(null);
    setError(null);
    if (!running) return undefined;

    const controller = new AbortController();
    let timer: number | null = null;
    let active = true;
    const sample = async () => {
      try {
        const next = await fetchContainerMetrics('default', containerId, controller.signal);
        if (!active || controller.signal.aborted || next.container_id !== containerId) return;
        setMetrics({ value: next, receivedAt: performance.now(), expired: false });
        setError(null);
      } catch (requestError) {
        if (!active || controller.signal.aborted) return;
        setError(requestError instanceof ApiError ? requestError.message : 'Metrics are unavailable.');
      } finally {
        if (active && !controller.signal.aborted) timer = window.setTimeout(() => { void sample(); }, METRICS_REFRESH_MS);
      }
    };
    void sample();
    return () => {
      active = false;
      controller.abort();
      if (timer !== null) window.clearTimeout(timer);
    };
  }, [containerId, running]);

  useEffect(() => {
    if (!metrics || metrics.expired || metrics.value.age_ms === null) return;
    const expiresAt = metrics.receivedAt + METRICS_STALE_TTL_MS - metrics.value.age_ms;
    const timer = window.setTimeout(() => {
      setMetrics((current) => current === metrics ? { ...current, expired: true } : current);
    }, Math.max(0, Math.ceil(expiresAt - performance.now())));
    return () => window.clearTimeout(timer);
  }, [metrics]);

  const selectedMetrics = metrics?.value.container_id === containerId ? metrics.value : null;
  const knownStopped = state !== null && state !== undefined && ['created', 'exited', 'dead', 'removing'].includes(state);
  const status = !enabled ? 'unavailable' : !running ? (knownStopped ? 'stopped' : 'unavailable') : selectedMetrics?.status ?? (error ? 'unavailable' : 'loading');
  const sampledAt = selectedMetrics?.sampled_at;
  const sampleDate = sampledAt ? new Date(sampledAt) : null;
  const parsedSampleTime = sampleDate && !Number.isNaN(sampleDate.getTime()) ? sampleDate : null;
  const currentAgeMs = selectedMetrics?.age_ms === null || selectedMetrics?.age_ms === undefined || !metrics
    ? null
    : selectedMetrics.age_ms + Math.max(0, performance.now() - metrics.receivedAt);
  const sampleWithinTtl = !metrics?.expired && currentAgeMs !== null && currentAgeMs < METRICS_STALE_TTL_MS;
  const hasSample = running && (selectedMetrics?.status === 'available' || selectedMetrics?.status === 'stale');
  let effectiveStatus = status;
  if (hasSample && !sampleWithinTtl) effectiveStatus = 'unavailable';
  else if (hasSample && error) effectiveStatus = 'stale';
  const visibleMetrics = hasSample && sampleWithinTtl ? selectedMetrics : null;

  return <section className="details-grid-wide container-metrics" data-testid="container-metrics" aria-labelledby="container-metrics-heading">
    <h3 id="container-metrics-heading">Resource metrics</h3>
    <p role="status" data-testid="container-metrics-status">{effectiveStatus === 'loading' ? 'Loading metrics…' : effectiveStatus === 'available' ? 'Available' : effectiveStatus === 'stale' ? 'Stale sample' : effectiveStatus === 'stopped' ? 'Unavailable while stopped' : !enabled ? 'Metrics paused while Docker topology is unavailable' : running ? 'Metrics are unavailable right now' : 'Metrics are collected while running only'}</p>
    {error && running && <p className="details-note">{error}</p>}
    {effectiveStatus === 'stale' && <p className="details-note">The last sample is shown because a fresh sample could not be collected.</p>}
    <dl className="details-grid metrics-grid">
      <div><dt>CPU</dt><dd data-testid="container-metrics-cpu">{visibleMetrics?.cpu_percent == null ? 'Unavailable' : `${visibleMetrics.cpu_percent.toFixed(2)}%`}</dd></div>
      <div><dt>Memory used</dt><dd data-testid="container-metrics-memory-used">{formatByteCount(visibleMetrics?.memory_used_bytes)}</dd></div>
      <div><dt>Memory limit</dt><dd data-testid="container-metrics-memory-limit">{formatByteCount(visibleMetrics?.memory_limit_bytes)}</dd></div>
      <div><dt>Network received</dt><dd data-testid="container-metrics-network-rx">{formatByteCount(visibleMetrics?.network_rx_bytes)}</dd></div>
      <div><dt>Network sent</dt><dd data-testid="container-metrics-network-tx">{formatByteCount(visibleMetrics?.network_tx_bytes)}</dd></div>
      <div><dt>Sampled</dt><dd>{parsedSampleTime && visibleMetrics ? <time dateTime={parsedSampleTime.toISOString()} data-testid="container-metrics-sampled-at">{parsedSampleTime.toLocaleString()} ({Math.floor((currentAgeMs ?? 0) / 1000)} seconds old)</time> : <span data-testid="container-metrics-sampled-at">Unavailable</span>}</dd></div>
    </dl>
  </section>;
}

function configuredNamespaceParent(
  topology: Topology,
  containerId: string,
  networkMode: string | null | undefined,
) {
  const configuredReference = networkMode?.startsWith('container:')
    ? networkMode.slice('container:'.length)
    : null;
  const namespaceEdge = topology.edges.find(
    (edge) => edge.kind === 'namespace_share' && edge.source === containerId,
  );
  const reference = namespaceEdge?.target ?? configuredReference;
  if (reference === null) return null;

  const parent = reference && reference !== containerId
    ? topology.containers.find((candidate) => candidate.id === reference)
    : undefined;
  return { reference, parent };
}

function composeDependencies(topology: Topology, project?: string | null, service?: string | null) {
  if (!project || !service) return [];
  return topology.compose_dependencies.filter((dependency) =>
    dependency.project === project && dependency.source_service === service,
  ).map((dependency) => ({ service: dependency.target_service, condition: dependency.condition ?? null, source: dependency.source }))
    .sort((left, right) => left.service.localeCompare(right.service));
}

interface DetailsPanelProps {
  topology: Topology | null;
  exposureRows?: Topology['exposures'];
  hostListeners: HostListener[];
  hostListenerSources: Topology['host_listener_sources'];
  visibleContainerIds: Set<string>;
  selection: NodeSelection | null;
  projectName: string | null;
  metricsEnabled: boolean;
  onSelectNetwork: (networkId: string) => void;
}

function DetailsPanel({ topology, exposureRows, hostListeners, hostListenerSources, visibleContainerIds, selection, projectName, metricsEnabled, onSelectNetwork }: DetailsPanelProps) {
  if (!topology || !selection) return null;

  if (selection.kind === 'planned-service') {
    const service = topology.planned_services.find((candidate) => candidate.id === selection.id);
    const instances = topology.containers.filter((container) =>
      container.compose_project === selection.project && container.compose_service === selection.service,
    ).sort((left, right) => left.id.localeCompare(right.id));
    const visibleInstance = instances.find((container) => visibleContainerIds.has(container.id));
    const representative = visibleInstance ?? instances[0];
    const dependencies = composeDependencies(topology, service?.project ?? selection.project, service?.service ?? selection.service);
    return <section className="details-panel" aria-labelledby="details-heading" data-testid="details-panel">
      <p className="details-kind">{instances.length ? 'Compose service instance' : 'Planned Compose service'}</p>
      <h2 id="details-heading">{service?.service ?? selection.service ?? 'Service no longer present'}</h2>
      {(service || instances.length > 0) && <dl className="details-grid"><div><dt>Project</dt><dd>{service?.project ?? selection.project}</dd></div>
        {service && <><div><dt>Profile state</dt><dd>{service.profile_state}</dd></div>
          <div><dt>Profiles</dt><dd>{service.profiles.join(', ') || 'Default'}</dd></div>
          <div><dt>Compose source</dt><dd className="mono">{service.source}</dd></div></>}
        {instances.length > 0 && representative ? <><div><dt>Selected container</dt><dd className="mono">{representative.id}</dd></div>
          <div><dt>Docker state</dt><dd>{representative.state ?? representative.status}</dd></div>
          <div><dt>Replicas</dt><dd>{instances.length}</dd></div></>
          : <div><dt>Runtime data</dt><dd>No container, network, IP address, or published port exists yet.</dd></div>}
        {dependencies.length > 0 && <div className="details-grid-wide"><dt>Depends on</dt><dd data-testid="details-compose-dependencies">
          <ul className="network-attachment-list">{dependencies.map((dependency) => <li key={`${dependency.service}:${dependency.condition ?? ''}`}>
            <strong>{dependency.service}</strong>
            <span>{dependency.condition ?? 'condition unspecified'}</span>
            <span className="mono">{dependency.source}</span>
          </li>)}</ul>
        </dd></div>}</dl>}
      {instances.length > 0 && !visibleInstance && <p role="status" data-testid="planned-selection-filtered">
        The deterministic representative is hidden by current filters. The logical service selection is retained.
      </p>}
    </section>;
  }

  if (selection.kind === 'container') {
    const container = topology.containers.find(
      (candidate) => candidate.id === selection.id,
    );

    if (!container) {
      return (
        <section
          className="details-panel"
          aria-labelledby="details-heading"
          data-testid="details-panel"
        >
          <h2 id="details-heading">Details</h2>
          <p className="details-empty" data-testid="details-empty">
            The selected container is no longer present.
          </p>
        </section>
      );
    }

    const attachments = getContainerNetworkAttachments(topology, container);
    const namespaceParent = configuredNamespaceParent(
      topology,
      container.id,
      container.network_mode,
    );
    const currentBindings = currentPublishedBindings(container);
    const activeRuntime = isCurrentBindingState(container.state);
    const inactive = isInactiveState(container.state);
    const dependencies = composeDependencies(topology, container.compose_project, container.compose_service);
    const createdDate = new Date(container.created * 1000);
    const createdIso = Number.isNaN(createdDate.getTime())
      ? undefined
      : createdDate.toISOString();

    return (
      <section
        className="details-panel"
        aria-labelledby="details-heading"
        aria-live="polite"
        data-testid="details-panel"
      >
        <div className="details-heading-row">
          <div>
            <p className="details-kind">Container</p>
            <h2 id="details-heading">
              {textOrDash(container.name || container.id)}
            </h2>
          </div>
        </div>
        <dl className="details-grid" data-testid="details-container">
          <div>
            <dt>Compose project</dt>
            <dd data-testid="details-container-compose-project">{textOrDash(container.compose_project)}</dd>
          </div>
          <div>
            <dt>Compose service</dt>
            <dd data-testid="details-container-compose-service">{textOrDash(container.compose_service)}</dd>
          </div>
          <div>
            <dt>Full container ID</dt>
            <dd className="mono" data-testid="details-container-id">
              {textOrDash(container.id)}
            </dd>
          </div>
          <div>
            <dt>Image</dt>
            <dd className="mono" data-testid="details-container-image">
              {textOrDash(container.image)}
            </dd>
          </div>
          <div>
            <dt>Docker state</dt>
            <dd data-testid="details-container-state">
              {textOrDash(container.state)}
            </dd>
          </div>
          <div>
            <dt>Health check</dt>
            <dd data-testid="details-container-health" className={container.health === 'unhealthy' ? 'health-unhealthy' : undefined}>
              {containerHealthLabel(container.health)}
            </dd>
          </div>
          <div>
            <dt>Raw Docker status</dt>
            <dd data-testid="details-container-status">
              {textOrDash(container.status)}
            </dd>
          </div>
          <div>
            <dt>Created</dt>
            <dd data-testid="details-container-created">
              <time dateTime={createdIso} title={`${container.created} Unix seconds`}>
                {formatUnixSeconds(container.created)}
              </time>
            </dd>
          </div>
          {namespaceParent && (
            <div className="details-grid-wide">
              <dt>Configured namespace parent</dt>
              <dd data-testid="details-container-namespace-parent">
                {namespaceParent.parent ? (
                  <>
                    <span>{textOrDash(namespaceParent.parent.name || namespaceParent.parent.id)}</span>{' '}
                    <span className="mono">{namespaceParent.parent.id}</span>
                  </>
                ) : (
                  <span>
                    Absent from current snapshot
                    {namespaceParent.reference && (
                      <>
                        {' '}(reported reference{' '}
                        <span className="mono">{namespaceParent.reference}</span>)
                      </>
                    )}
                  </span>
                )}
              </dd>
            </div>
          )}
          <div className="details-grid-wide">
            <dt>Mounts</dt>
            <dd data-testid="details-container-mounts">
              {container.mounts.length === 0 ? 'None' : (
                <ul className="compact-list">
                  {container.mounts.map((mount, index) => (
                    <li key={`${mount.destination}-${index}`} data-testid={`details-container-mount-${index}`}>
                      <span>{mount.kind}{mount.name ? ` · ${mount.name}` : ''}</span>{' '}
                      <span className="mono">{mount.destination}</span>{' '}
                      <span>{mount.read_only === null || mount.read_only === undefined ? 'Access unknown' : mount.read_only ? 'Read-only' : 'Read-write'}</span>{' '}
                      <span>{container.state === 'running' || container.state === 'paused' ? 'Current, inferred from state' : 'Configured'}</span>
                    </li>
                  ))}
                </ul>
              )}
            </dd>
          </div>
          <div className="details-grid-wide">
            <dt>Docker-reported port mappings</dt>
            <dd data-testid="details-container-ports">
              {container.ports.length === 0 ? (
                'None'
              ) : (
                <ul className="compact-list port-list">
                  {container.ports.map((port, index) => {
                    const host = classifyHostBinding(port.host_ip);
                    return (
                      <li
                        key={`${port.protocol}-${port.private}-${port.public}-${index}`}
                        data-testid={`details-container-port-${index}`}
                        data-binding-kind={
                          port.public === null ? 'not-published' : host.kind
                        }
                      >
                        <span className="mono port-mapping">
                          {formatPort(port)}
                        </span>
                        <span className="port-binding">
                          {formatPortBinding(port)}
                        </span>
                      </li>
                    );
                  })}
                </ul>
              )}
              <p
                className="details-note"
                data-testid="details-container-binding-count"
              >
                Current host port bindings: {currentBindings.length}{' '}
                (Docker-reported, not a listening or reachability check)
              </p>
              <p
                className="details-note"
                data-testid="details-container-binding-state"
              >
                {activeRuntime
                  ? 'Running or paused: Docker-reported host mappings are shown as current bindings.'
                  : 'Not running or paused: all port rows are retained Docker metadata only and are not counted as current bindings.'}
              </p>
            </dd>
          </div>
          <div className="details-grid-wide">
            <dt>Service exposure evidence</dt>
            <dd data-testid="details-container-exposures">
              {(exposureRows ?? topology.exposures).filter((row) => row.container_id === container.id).length === 0 ? 'No exposure rows reported.' : (
                <ul className="compact-list">
                  {(exposureRows ?? topology.exposures).filter((row) => row.container_id === container.id).map((row) => (
                    <li key={row.id} data-testid={`details-exposure-${row.id}`}>
                      <strong>{row.classification}</strong> · {row.evidence} · {row.source} · {row.freshness}
                    </li>
                  ))}
                </ul>
              )}
              {topology.proxy_route_sources.some((source) => ['unavailable', 'stale', 'invalid'].includes(source.state)) && (
                <p className="details-note" role="status">Some configured ingress evidence is unavailable or stale; Docker rows are retained independently.</p>
              )}
              <p className="details-note">These categories describe Docker bindings or explicit ingress configuration. Firewalls, routing, listening state, and external reachability are not probed.</p>
            </dd>
          </div>
          {container.network_mode === 'host' && <div className="details-grid-wide">
            <dt>Host network listeners</dt>
            <dd data-testid="details-host-listeners">
              {hostListenerSources.map((source) => <span className="listener-source-state" key={source.engine_id} data-testid={`host-listener-source-${source.engine_id}`}>{source.engine_id}: {source.state}{source.sampled_at ? ` · sampled ${source.sampled_at}` : ''}</span>)}
              {hostListeners.length === 0 ? <p>No host listener records for this container.</p> : <ul className="compact-list">{hostListeners.map((listener, index) => <li key={`${listener.engine_id}:${listener.port}:${listener.protocol}:${index}`} data-testid={`details-host-listener-${listener.provenance}-${index}`}>
                <strong>{listener.provenance}</strong> · {listener.address ?? 'bind address unknown'}:{listener.port}/{listener.protocol}{listener.socket_state ? ` · ${listener.socket_state === 'tcp_listen' ? 'TCP LISTEN' : 'UDP bound'}` : ''} · attribution {listener.attribution}{listener.description ? ` · ${listener.description}` : ''}
              </li>)}</ul>}
              <p className="details-note">Host listeners are separate from Docker published port mappings. A bind address does not prove public reachability.</p>
            </dd>
          </div>}
          <div className="details-grid-wide">
            <dt>Docker network attachments</dt>
            <dd data-testid="details-container-networks">
              {attachments.length === 0 ? (
                'None'
              ) : (
                <ul className="network-attachment-list">
                  {attachments.map((attachment) => {
                    const networkId =
                      attachment.endpoint.network_id ?? attachment.network?.id ?? null;
                    return (
                      <li
                        key={attachment.name}
                        data-testid={`details-container-network-${attachment.name}`}
                      >
                        <strong>{textOrDash(attachment.name)}</strong>
                        <span className="mono" data-testid={`details-container-network-id-${attachment.name}`}>
                          Network ID: {textOrDash(networkId)}
                        </span>
                        <span data-testid={`details-container-network-ipv4-${attachment.name}`}>
                          IPv4: {textOrDash(attachment.endpoint.ipv4_address)}
                        </span>
                        <span data-testid={`details-container-network-ipv6-${attachment.name}`}>
                          IPv6: {textOrDash(attachment.endpoint.ipv6_address)}
                        </span>
                        <span data-testid={`details-container-network-legacy-${attachment.name}`}>
                          Legacy IP: {textOrDash(attachment.endpoint.ip_address)}
                        </span>
                        <span data-testid={`details-container-network-mac-${attachment.name}`}>
                          MAC: {textOrDash(attachment.endpoint.mac_address)}
                        </span>
                        <span
                          className="attachment-membership"
                          data-testid={`details-container-network-membership-${attachment.name}`}
                        >
                          {attachment.isMember
                            ? 'Supplied topology edge: Docker network membership'
                            : inactive
                              ? 'Inactive container: retained attachment metadata only; no current graph membership edge'
                              : 'No supplied graph membership edge (the attachment may be stale or ambiguous)'}
                        </span>
                      </li>
                    );
                  })}
                </ul>
              )}
            </dd>
          </div>
          {dependencies.length > 0 && <div className="details-grid-wide">
            <dt>Compose dependencies</dt>
            <dd data-testid="details-compose-dependencies"><ul className="network-attachment-list">{dependencies.map((dependency) => <li key={`${dependency.service}:${dependency.condition ?? ''}`}>
              <strong>{dependency.service}</strong>
              <span>{dependency.condition ?? 'condition unspecified'}</span>
              <span className="mono">{dependency.source}</span>
            </li>)}</ul></dd>
          </div>}
          <div className="details-grid-wide">
            <p className="details-note" data-testid="details-container-membership-note">
              Membership edges show Docker network attachment. A namespace edge
              shows the child's saved configuration. List data cannot confirm
              live namespace identity after a stop or restart. These
              relationships do not prove traffic, reachability, or health.
            </p>
          </div>
        </dl>
        <ContainerMetricsPanel key={`${container.id}:${container.state === 'running'}:${metricsEnabled}`} containerId={container.id} state={container.state} enabled={metricsEnabled} />
      </section>
    );
  }

  if (selection.kind === 'volume') {
    const volume = topology.volumes.find((candidate) => candidate.id === selection.id);
    if (!volume) return <section className="details-panel" data-testid="details-panel"><h2 id="details-heading">Details</h2><p className="details-empty" data-testid="details-empty">The selected volume is no longer present.</p></section>;
    const mounts = topology.edges.filter((edge) => edge.kind === 'mount' && edge.target === volume.id);
    return <section className="details-panel" aria-labelledby="details-heading" data-testid="details-panel"><p className="details-kind">Named volume</p><h2 id="details-heading">{volume.name}</h2><dl className="details-grid"><div><dt>Driver</dt><dd>{volume.driver}</dd></div><div><dt>Scope</dt><dd>{volume.scope ?? '—'}</dd></div><div className="details-grid-wide"><dt>Container mounts</dt><dd>{mounts.length === 0 ? 'Not mounted by a listed container' : <ul className="compact-list">{mounts.map((edge) => { const container = topology.containers.find((candidate) => candidate.id === edge.source); const running = container?.state === 'running' || container?.state === 'paused'; return <li key={`${edge.source}:${edge.destination}`}><span>{container?.name ?? edge.source}</span> · <span className="mono">{edge.destination ?? '—'}</span> · {edge.read_only === true ? 'Read-only' : edge.read_only === false ? 'Read-write' : 'Access unknown'} · {running ? 'Current, inferred from state' : 'Configured'}</li>; })}</ul>}</dd></div></dl></section>;
  }

  const network = topology.networks.find(
    (candidate) => candidate.id === selection.id,
  );

  if (!network) {
    return (
      <section
        className="details-panel"
        aria-labelledby="details-heading"
        data-testid="details-panel"
      >
        <h2 id="details-heading">Details</h2>
        <p className="details-empty" data-testid="details-empty">
          The selected network is no longer present.
        </p>
      </section>
    );
  }

  const allMembers = getNetworkMembersWithAttachments(topology, network.id);
  const members = projectName
    ? allMembers.filter(({ container }) => container.compose_project === projectName)
    : allMembers;
  const ipamConfigs = getNetworkIpamConfigs(network);
  const overlapFindings = analyzeSubnetOverlaps(topology).findings.filter(
    (finding) =>
      finding.left.networkId === network.id || finding.right.networkId === network.id,
  );
  const counterpartFindings = new Map<string, typeof overlapFindings>();
  for (const finding of overlapFindings) {
    const counterpart = finding.left.networkId === network.id ? finding.right : finding.left;
    const matches = counterpartFindings.get(counterpart.networkId) ?? [];
    matches.push(finding);
    counterpartFindings.set(counterpart.networkId, matches);
  }

  return (
    <section
      className="details-panel"
      aria-labelledby="details-heading"
      aria-live="polite"
      data-testid="details-panel"
    >
      <div className="details-heading-row">
        <div>
          <p className="details-kind">Network</p>
          <h2 id="details-heading">{textOrDash(network.name || network.id)}</h2>
        </div>
      </div>
      <dl className="details-grid" data-testid="details-network">
        <div>
          <dt>Full network ID</dt>
          <dd className="mono" data-testid="details-network-id">
            {textOrDash(network.id)}
          </dd>
        </div>
        <div>
          <dt>Driver</dt>
          <dd data-testid="details-network-driver">
            {textOrDash(network.driver)}
          </dd>
        </div>
        <div>
          <dt>Scope</dt>
          <dd data-testid="details-network-scope">
            {textOrDash(network.scope)}
          </dd>
        </div>
        <div>
          <dt>Legacy subnet</dt>
          <dd className="mono" data-testid="details-network-subnet">
            {textOrDash(network.subnet)}
          </dd>
        </div>
        <div>
          <dt>Internal</dt>
          <dd data-testid="details-network-internal">
            {network.internal ? 'Yes' : 'No'}
          </dd>
        </div>
        <div className="details-grid-wide">
          <dt>All IPAM CIDRs</dt>
          <dd data-testid="details-network-cidrs">
            {ipamConfigs.length === 0 ? (
              <span data-testid="details-network-cidr-empty">—</span>
            ) : (
              <ul className="compact-list">
                {ipamConfigs.map((config, index) => (
                  <li
                    key={`${config.subnet ?? 'unknown'}-${index}`}
                    data-testid={`details-network-cidr-${index}`}
                  >
                    <span className="mono">{textOrDash(config.subnet)}</span>
                    <span className="port-binding">
                      {' '}
                      Gateway: {textOrDash(config.gateway)}
                    </span>
                  </li>
                ))}
              </ul>
            )}
          </dd>
        </div>
        {counterpartFindings.size > 0 && (
          <div className="details-grid-wide">
            <dt>Overlapping Docker-reported CIDRs</dt>
            <dd data-testid="details-network-overlaps">
              <p className="details-note">
                These ranges overlap in the current topology snapshot. This alone does not indicate a routing or reachability problem.
              </p>
              <ul className="compact-list">
                {[...counterpartFindings.entries()].map(([id, findings]) => {
                  const counterpart = topology.networks.find((candidate) => candidate.id === id);
                  const duplicateName = counterpart?.name && topology.networks.some((candidate) => candidate.id !== id && candidate.name === counterpart.name);
                  const cidrs = [...new Set(findings.map((finding) => {
                    const isLeft = finding.left.networkId === network.id;
                    const left = isLeft ? finding.left.cidr : finding.right.cidr;
                    const right = isLeft ? finding.right.cidr : finding.left.cidr;
                    return formatCidr(left.prefixLength >= right.prefixLength ? left : right);
                  }))];
                  return (
                    <li key={id} data-testid={`details-network-overlap-${id}`}>
                      <button type="button" className="details-link-button" onClick={() => onSelectNetwork(id)}>
                        {textOrDash(counterpart?.name || 'Unnamed network')}
                        {duplicateName ? ` (${id.slice(0, 8)})` : ''}
                      </button>: <span className="mono">{cidrs.join(', ')}</span>
                    </li>
                  );
                })}
              </ul>
            </dd>
          </div>
        )}
        <div className="details-grid-wide">
          <dt>Members from supplied topology edges</dt>
          <dd data-testid="details-network-members">
            {members.length === 0 ? (
              <span data-testid="details-network-member-empty">
                {projectName && allMembers.length > 0
                  ? 'No members in the selected Compose project.'
                  : 'No member connections in the supplied topology.'}
              </span>
            ) : (
              <ul className="member-list">
                {members.map(({ container, endpoint }) => (
                  <li
                    key={container.id}
                    data-testid={`details-network-member-${container.id}`}
                  >
                    <strong>{textOrDash(container.name || container.id)}</strong>
                    <span className="mono">{textOrDash(container.id)}</span>
                    <span>
                      IPv4: {textOrDash(endpoint?.ipv4_address)}
                    </span>
                    <span>
                      IPv6: {textOrDash(endpoint?.ipv6_address)}
                    </span>
                    <span>
                      State: {textOrDash(container.state)}
                    </span>
                  </li>
                ))}
              </ul>
            )}
          </dd>
        </div>
        <div className="details-grid-wide">
          <p className="details-note" data-testid="details-network-membership-note">
            Network member lists show Docker attachments. Namespace edges show
            the child's configured parent. A parent restart can leave the child
            in its original namespace. These relationships do not prove traffic
            or reachability.
          </p>
        </div>
      </dl>
    </section>
  );
}

export default DetailsPanel;
