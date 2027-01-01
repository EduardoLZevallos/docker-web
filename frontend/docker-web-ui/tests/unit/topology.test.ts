import assert from 'node:assert/strict';
import test from 'node:test';
import { parse } from 'valibot';
import { topologySchema } from '../../src/apiSchemas.ts';
import type {
  Container,
  ContainerNetworkEndpoint,
  Network,
  ProxyRoute,
  Topology,
} from '../../src/types.ts';
import {
  composeProjectKey,
  filterTopology,
  getContainerNetworkAttachments,
  getNetworkMembersWithAttachments,
} from '../../src/utils/topology.ts';

function container(
  id: string,
  hostId: string | undefined,
  networkName: string,
  networkId: string | null | undefined,
): Container {
  const endpoint: ContainerNetworkEndpoint = {
    ...(networkId === undefined ? {} : { network_id: networkId }),
    ipv4_address: null,
    ipv6_address: null,
    ip_address: null,
    mac_address: null,
  };
  return {
    ...(hostId === undefined ? {} : { host_id: hostId }),
    id,
    name: id,
    image: 'alpine',
    status: 'Up 1 minute',
    state: 'running',
    created: 1_700_000_000,
    ports: [],
    networks: { [networkName]: endpoint },
  };
}

function network(id: string, name: string, hostId?: string): Network {
  return {
    ...(hostId === undefined ? {} : { host_id: hostId }),
    id,
    name,
    driver: 'bridge',
    scope: 'local',
    subnet: null,
    ipam_configs: null,
    internal: false,
    containers: [],
  };
}

function topology(containers: Container[], networks: Network[], edges: Topology['edges'] = []): Topology {
  return parse(topologySchema, {
    containers,
    networks,
    volumes: [],
    volume_inventory_degraded: false,
    health_inventory_degraded: false,
    edges,
    planned_services: [],
    compose_dependencies: [],
    compose_diagnostics: [],
    proxy_routes: [],
    proxy_route_sources: [],
    proxy_route_visibility: [],
    exposures: [],
    hosts: [],
    timestamp: '2026-12-13T00:00:00Z',
  });
}

test('getContainerNetworkAttachments_resolves_duplicate_names_on_the_container_host', () => {
  // GIVEN two hosts with a network of the same name and attachments without IDs
  const alpha = container('alpha-container', 'alpha', 'shared', null);
  const beta = container('beta-container', 'beta', 'shared', null);
  const alphaNetwork = network('alpha:shared-id', 'shared', 'alpha');
  const betaNetwork = network('beta:shared-id', 'shared', 'beta');
  const graph = topology(
    [alpha, beta],
    [alphaNetwork, betaNetwork],
    [
      { source: alpha.id, target: alphaNetwork.id, kind: 'membership' },
      { source: beta.id, target: betaNetwork.id, kind: 'membership' },
    ],
  );

  // WHEN each container's attachments and network members are resolved
  const alphaAttachment = getContainerNetworkAttachments(graph, alpha)[0];
  const betaAttachment = getContainerNetworkAttachments(graph, beta)[0];

  // THEN each resolves only to its own host's network
  assert.equal(alphaAttachment.network?.id, alphaNetwork.id);
  assert.equal(alphaAttachment.isMember, true);
  assert.equal(betaAttachment.network?.id, betaNetwork.id);
  assert.equal(betaAttachment.isMember, true);
  assert.deepEqual(
    getNetworkMembersWithAttachments(graph, alphaNetwork.id).map(({ container: member }) => member.id),
    [alpha.id],
  );
});

test('filterTopology_project_identity_is_host_scoped_and_keeps_empty_network_search', () => {
  // GIVEN same-named Compose projects on two engines and one empty network
  const alpha = { ...container('alpha-web', 'alpha', 'shared', null), compose_project: 'store', compose_service: 'web' };
  const beta = { ...container('beta-web', 'beta', 'shared', null), compose_project: 'store', compose_service: 'web' };
  const alphaNetwork = network('alpha:shared', 'shared', 'alpha');
  const betaNetwork = network('beta:shared', 'shared', 'beta');
  const emptyNetwork = network('alpha:empty', 'empty', 'alpha');
  const graph = topology([alpha, beta], [alphaNetwork, betaNetwork, emptyNetwork], [
    { source: alpha.id, target: alphaNetwork.id, kind: 'membership' },
    { source: beta.id, target: betaNetwork.id, kind: 'membership' },
  ]);

  // WHEN the project on alpha is selected and the empty network is searched without a project
  const selectedProject = filterTopology(graph, '', { projectKey: composeProjectKey('alpha', 'store') });
  const emptyNetworkSearch = filterTopology(graph, 'empty');

  // THEN containers and networks stay engine-scoped while ordinary empty-network search remains available
  assert.deepEqual(selectedProject.topology.containers.map(({ id }) => id), [alpha.id]);
  assert.deepEqual(selectedProject.topology.networks.map(({ id }) => id), [alphaNetwork.id]);
  assert.equal(emptyNetworkSearch.topology.networks.some(({ id }) => id === emptyNetwork.id), true);
});

test('filterTopology_cross_engine_ingress_scope_uses_backend_identity', () => {
  // GIVEN a route sourced on alpha whose published backend is on beta
  const backend = { ...container('beta:backend', 'beta', 'shared', 'beta:shared'), compose_project: 'store', compose_service: 'web', ports: [{ private: 8080, public: 18080, protocol: 'tcp', host_ip: '0.0.0.0' }] };
  const alphaNetwork = network('alpha:shared', 'shared', 'alpha');
  const betaNetwork = network('beta:shared', 'shared', 'beta');
  const route: ProxyRoute = {
    engine_id: 'alpha', id: 'web', provider: 'nginx_proxy_manager', proxy_id: 'npm', hostnames: ['web.example.test'],
    upstream: { scheme: 'http', host: '192.0.2.2', port: 18080 }, source: 'fixture', freshness: 'fresh', enabled: true,
    resolution: 'resolved', container_id: null, container_name: null, network_name: null,
    backend: { engine_id: 'beta', container_id: backend.id, container_name: backend.name, network_id: null, match_kind: 'published_host_binding', binding: { host_ip: '0.0.0.0', published_port: 18080, private_port: 8080, bind_kind: 'wildcard' } },
    diagnostic: null, visibility: 'public',
  };
  const graph = topology([backend], [alphaNetwork, betaNetwork], [{ source: backend.id, target: betaNetwork.id, kind: 'membership' }]);
  graph.proxy_routes = [route];
  graph.exposures = [{ id: 'ingress:web', engine_id: 'alpha', container_id: null, container_name: null, network_name: null, kind: 'ingress', classification: 'public', evidence: 'web.example.test', source: 'fixture', freshness: 'current', binding: null, ingress: { provider: route.provider, proxy_id: route.proxy_id, route_id: route.id, hostnames: route.hostnames, upstream_scheme: 'http', upstream_host: '192.0.2.2', upstream_port: 18080, network_name: null, diagnostic: null, route_freshness: 'fresh', source: 'fixture', backend: route.backend } }];

  // WHEN filtering by backend host, project, or exposure classification
  const byHost = filterTopology(graph, '', { hostId: 'beta' });
  const byProject = filterTopology(graph, '', { projectKey: composeProjectKey('beta', 'store') });
  const byExposure = filterTopology(graph, '', { exposure: 'public' });
  // THEN the route follows its backend scope and contributes classification to that container
  assert.equal(byHost.topology.proxy_routes.length, 1);
  assert.equal(byProject.topology.proxy_routes.length, 1);
  assert.equal(byProject.topology.exposures[0]?.id, "ingress:web");
  assert.equal(filterTopology(graph, "unrelated").topology.exposures.length, 0);
  assert.equal(byExposure.topology.proxy_routes.length, 1);
  const byNetwork = filterTopology(graph, '', { networkId: betaNetwork.id });
  assert.equal(byNetwork.topology.proxy_routes.length, 0);
});

test('getContainerNetworkAttachments_does_not_match_a_peer_host_by_name', () => {
  // GIVEN alpha has an attachment but only beta's same-named network is listed
  const alpha = container('alpha-container', 'alpha', 'shared', null);
  const betaNetwork = network('beta:shared-id', 'shared', 'beta');
  const graph = topology([alpha], [betaNetwork]);

  // WHEN alpha's attachment is resolved
  const [attachment] = getContainerNetworkAttachments(graph, alpha);

  // THEN the peer network is not reported as an attachment or membership
  assert.equal(attachment.network, null);
  assert.equal(attachment.isMember, false);
  assert.deepEqual(getNetworkMembersWithAttachments(graph, betaNetwork.id), []);
});

test('getContainerNetworkAttachments_prefers_explicit_ids_and_preserves_legacy_name_fallback', () => {
  // GIVEN duplicate host names and one legacy payload without host IDs or network IDs
  const alpha = container('alpha-container', 'alpha', 'shared', 'alpha:network-id');
  const stale = container('stale-container', 'alpha', 'shared', 'stale-network-id');
  const legacy = container('legacy-container', undefined, 'legacy', undefined);
  const alphaNetwork = network('alpha:network-id', 'shared', 'alpha');
  const betaNetwork = network('beta:network-id', 'shared', 'beta');
  const legacyNetwork = network('legacy-network-id', 'legacy');
  const graph = topology([alpha, stale, legacy], [alphaNetwork, betaNetwork, legacyNetwork]);

  // WHEN explicit, stale, and legacy attachments are resolved
  const [explicitAttachment] = getContainerNetworkAttachments(graph, alpha);
  const [staleAttachment] = getContainerNetworkAttachments(graph, stale);
  const [legacyAttachment] = getContainerNetworkAttachments(graph, legacy);

  // THEN IDs remain authoritative, stale IDs do not fall back, and legacy names still resolve
  assert.equal(explicitAttachment.network?.id, alphaNetwork.id);
  assert.equal(staleAttachment.network, null);
  assert.equal(legacyAttachment.network?.id, legacyNetwork.id);
});
