import { readFile, rename, writeFile } from 'node:fs/promises';
import { innerDocker, innerDockerJson, outerDocker } from './support/docker';
import { expect, test } from './support/test';
import { openAppShell } from './support/ui';

test('proxy_routes_configured_providers_show_attribution_and_link_only_resolved_backends', async ({
  page, docker, request, e2eEnvironment,
}) => {
  // GIVEN literal Traefik labels and an NPM export mounted read-only into the private backend
  const exportPath = process.env.E2E_PROXY_ROUTE_EXPORT_FILE;
  expect(exportPath).toBeTruthy();
  if (!exportPath) throw new Error('Run proxy route tests through the managed frontend runner');
  const originalExport = await readFile(exportPath, 'utf8');
  const replaceExport = async (contents: string) => {
    const nextExportPath = `${exportPath}.next`;
    await writeFile(nextExportPath, contents);
    await rename(nextExportPath, exportPath);
  };
  const network = 'bridge';
  const backend = await docker.createContainer('route-backend', {
    networks: [network], exposePorts: [8080], composeProject: 'billing-fixture', composeService: 'worker',
    labels: {
      'traefik.enable': 'true',
      'traefik.docker.network': network,
      'traefik.http.routers.fixture.rule': 'Host(`traefik-routes.example.test`)',
      'traefik.http.routers.fixture.service': 'fixture-service',
      'traefik.http.services.fixture-service.loadbalancer.server.port': '8080',
      'traefik.http.routers.unsupported.rule': 'HostRegexp(`{name:[a-z]+}.example.test`)',
      'traefik.http.routers.unsupported.service': 'fixture-service',
      'traefik.http.routers.invalid-upstream.rule': 'Host(`invalid-upstream.example.test`)',
      'traefik.http.routers.invalid-upstream.service': 'invalid-upstream',
      'traefik.http.services.invalid-upstream.loadbalancer.server.url': 'http://user:private-fixture-secret@backend.invalid/',
      'traefik.http.services.invalid-upstream.loadbalancer.server.port': '8080',
      'traefik.http.routers.shared-one.rule': 'Host(`shared-one.example.test`)',
      'traefik.http.routers.shared-one.service': 'shared-backend',
      'traefik.http.services.shared-backend.loadbalancer.server.port': '8080',
      'traefik.tcp.routers.fixture-tcp.rule': 'HostSNI(`tcp-routes.example.test`)',
      'traefik.tcp.routers.fixture-tcp.tls': 'true',
      'traefik.tcp.routers.fixture-tcp.service': 'fixture-tcp',
      'traefik.tcp.services.fixture-tcp.loadbalancer.server.port': '8080',
      'traefik.http.middlewares.fixture.basicauth.users': 'private-fixture-user:private-fixture-hash',
    },
  });
  const routeNetwork = await docker.createNetwork('route-network');
  const otherNetwork = await docker.createNetwork('other-network');
  await docker.createContainer('route-unrelated', {
    networks: [routeNetwork.name, otherNetwork.name],
    exposePorts: [8080],
    composeProject: 'marketing-fixture',
    composeService: 'site',
    labels: {
      'traefik.enable': 'true',
      'traefik.http.routers.multi-network.rule': 'Host(`ambiguous-routes.example.test`)',
      'traefik.http.services.ambiguous-backend.loadbalancer.server.port': '8080',
    },
  });
  await docker.createContainer('route-shared', {
    networks: [network],
    exposePorts: [8080],
    labels: {
      'traefik.enable': 'true',
      'traefik.docker.network': network,
      'traefik.http.routers.shared-two.rule': 'Host(`shared-two.example.test`)',
      'traefik.http.routers.shared-two.service': 'shared-backend',
      'traefik.http.services.shared-backend.loadbalancer.server.port': '8080',
    },
  });
  const attachments = innerDockerJson<Record<string, { IPAddress: string }>>(docker.env, [
    'inspect', '--format', '{{json .NetworkSettings.Networks}}', backend.id,
  ]);
  const target = attachments[network]?.IPAddress;
  expect(target).toBeTruthy();
  const probePort = 18080;
  // The listener shares the private DinD network namespace, so the backend fixture can reach it.
  const probe = await docker.createContainer('route-probe', {
    image: 'busybox:1.37',
    networks: ['host'],
    command: ['sh', '-c', `echo ready > /tmp/index.html; exec httpd -f -vv -p ${probePort} -h /tmp 2>&1`],
  });
  const probeHost = outerDocker(e2eEnvironment, [
    'inspect', '--format', '{{.NetworkSettings.Networks.bridge.IPAddress}}', e2eEnvironment.dindId,
  ]);
  expect(probeHost).toMatch(/^\d+\.\d+\.\d+\.\d+$/);
  const probeOrigin = `http://${probeHost}:${probePort}`;
  await expect.poll(async () => {
    try {
      return (await request.get(probeOrigin, { timeout: 1_000 })).status();
    } catch {
      return 0;
    }
  }).toBe(200);
  const probeLog = () => innerDocker(docker.env, ['logs', probe.id]);
  await expect.poll(probeLog).toMatch(/connected|url:|GET /i);
  const initialProbeLog = probeLog();
  const npmExport = {
    schema_version: 1,
    generated_at: new Date().toISOString(),
    proxy_hosts: [
      { id: '43', enabled: true, domain_names: ['npm-routes.example.test', 'www.npm-routes.example.test'],
        forward_scheme: 'http', forward_host: target, forward_port: 8080, path: '/docs' },
      { id: '44', enabled: true, domain_names: ['outside-routes.example.test'],
        forward_scheme: 'https', forward_host: '198.51.100.23', forward_port: 443 },
      { id: '45', enabled: false, domain_names: ['disabled-routes.example.test'],
        forward_scheme: 'http', forward_host: target, forward_port: 8080 },
      { id: '46', enabled: true, domain_names: ['name-only-routes.example.test'],
        forward_scheme: 'http', forward_host: backend.name, forward_port: 8080 },
      { id: '47', enabled: true, domain_names: ['unknown-port-routes.example.test'],
        forward_scheme: 'http', forward_host: target, forward_port: 8081 },
      { id: '48', enabled: true, domain_names: ['probe-routes.example.test'],
        forward_scheme: 'http', forward_host: probeHost, forward_port: probePort },
    ],
  };
  const loadTopology = async () => {
    const response = await request.get(new URL('/api/topology', e2eEnvironment.backendUrl).href);
    expect(response.ok()).toBe(true);
    return response.json();
  };

  try {
    await replaceExport(JSON.stringify(npmExport));
    const topology = await loadTopology();
    expect(topology.proxy_routes).toEqual(expect.arrayContaining([
      expect.objectContaining({ provider: 'traefik', proxy_id: 'traefik-fixture', resolution: 'resolved',
        hostnames: ['traefik-routes.example.test'], container_id: backend.id }),
      expect.objectContaining({ provider: 'traefik', proxy_id: 'traefik-fixture', resolution: 'resolved',
        hostnames: ['tcp-routes.example.test'], container_id: backend.id,
        upstream: expect.objectContaining({ scheme: 'tcp' }) }),
      expect.objectContaining({ provider: 'traefik', hostnames: [], container_id: null,
        diagnostic: expect.stringMatching(/unsupported|literal/i) }),
      expect.objectContaining({ provider: 'traefik', hostnames: ['invalid-upstream.example.test'],
        resolution: 'unresolved', container_id: null }),
      expect.objectContaining({ provider: 'traefik', hostnames: ['shared-one.example.test'],
        resolution: 'ambiguous', container_id: null }),
      expect.objectContaining({ provider: 'traefik', hostnames: ['shared-two.example.test'],
        resolution: 'ambiguous', container_id: null }),
      expect.objectContaining({ provider: 'nginx_proxy_manager', proxy_id: 'npm-fixture', resolution: 'resolved',
        hostnames: ['npm-routes.example.test', 'www.npm-routes.example.test'], container_id: backend.id }),
      expect.objectContaining({ resolution: 'external', hostnames: ['outside-routes.example.test'], container_id: null }),
      expect.objectContaining({ enabled: false, hostnames: ['disabled-routes.example.test'], container_id: null }),
      expect.objectContaining({ resolution: 'ambiguous', hostnames: ['ambiguous-routes.example.test'], container_id: null }),
      expect.objectContaining({ resolution: 'unresolved', hostnames: ['name-only-routes.example.test'], container_id: null }),
      expect.objectContaining({ resolution: 'unresolved', hostnames: ['unknown-port-routes.example.test'], container_id: null }),
    ]));
    expect(topology.proxy_route_sources).toEqual(expect.arrayContaining([
      expect.objectContaining({ provider: 'nginx_proxy_manager', state: 'unavailable',
        source: expect.stringContaining('npm-unavailable-fixture') }),
    ]));
    expect(topology.proxy_route_visibility).toEqual(expect.arrayContaining([
      expect.objectContaining({ engine_id: 'default', provider: 'nginx_proxy_manager', proxy_id: 'npm-fixture',
        route_id: '43', visibility: 'lan_only' }),
    ]));
    expect(JSON.stringify(topology)).not.toContain('private-fixture-hash');
    expect(JSON.stringify(topology)).not.toContain('private-fixture-secret');
    expect(JSON.stringify(topology)).not.toContain('HostRegexp(');

    // WHEN the browser opens topology and follows a route whose upstream is matched
    await openAppShell(page);
    const ingressToggle = page.getByRole('checkbox', { name: 'Ingress paths' });
    await expect(ingressToggle).not.toBeChecked();
    const ordinaryGraph = await page.evaluate(() => window.__DOCKER_WEB_GRAPH__?.getSnapshot());
    expect(ordinaryGraph?.edges.some((edge) => edge.kind.startsWith('ingress-'))).toBe(false);
    await ingressToggle.check();
    await expect.poll(async () => page.evaluate(() => window.__DOCKER_WEB_GRAPH__?.getSnapshot().edges.some((edge) => edge.kind === 'ingress-host-proxy'))).toBe(true);
    const routes = page.getByRole('region', { name: 'Reverse proxy routes' });
    await expect(routes.getByText('traefik-routes.example.test', { exact: true })).toBeVisible();
    await expect(routes.getByText('outside-routes.example.test', { exact: true })).toBeVisible();
    await expect(routes.getByText('disabled-routes.example.test', { exact: true })).toBeVisible();
    await expect(routes.getByText('ambiguous-routes.example.test', { exact: true })).toBeVisible();
    await expect(routes.getByText('198.51.100.23:443', { exact: false })).toBeVisible();
    await routes.getByRole('button', { name: new RegExp(`Show ${backend.name}`) }).first().click();
    await expect(page.getByTestId('details-container-id')).toHaveText(backend.id);

    // THEN the route follows project filters and an invalid export does not erase Docker or Traefik data
    const projectFilter = page.getByTestId('project-filter');
    await projectFilter.selectOption({ label: 'marketing-fixture' });
    await expect(routes.getByText('traefik-routes.example.test', { exact: true })).toHaveCount(0);
    await projectFilter.selectOption('');
    await expect(routes.getByText('traefik-routes.example.test', { exact: true })).toBeVisible();
    const networkFilter = page.getByTestId('network-filter');
    await networkFilter.selectOption(routeNetwork.id);
    await expect(routes.getByText('traefik-routes.example.test', { exact: true })).toHaveCount(0);
    await networkFilter.selectOption({ label: 'bridge' });
    await expect(routes.getByText('traefik-routes.example.test', { exact: true })).toBeVisible();
    await expect(routes.getByText('outside-routes.example.test', { exact: true })).toHaveCount(0);
    const selectedNetwork = await networkFilter.inputValue();
    const routePath = routes.getByRole('row').filter({ hasText: 'traefik-routes.example.test' })
      .getByRole('button', { name: 'Show ingress path' });
    await ingressToggle.uncheck();
    await routePath.focus();
    await routePath.press('Enter');
    await expect(ingressToggle).toBeChecked();
    await expect(routePath).toHaveAttribute('aria-pressed', 'true');
    await expect(networkFilter).toHaveValue(selectedNetwork);

    // A topology search hides the route when its backend is outside the graph.
    await page.getByTestId('search-input').fill('no-matching-backend');
    await expect(routePath).toHaveCount(0);
    await expect(routes.getByText('traefik-routes.example.test', { exact: true })).toHaveCount(0);
    await page.getByRole('button', { name: 'Clear search' }).click();
    await expect(routePath).toHaveAttribute('aria-pressed', 'true');

    const topologyPath = '**/api/topology';
    await page.route(topologyPath, (request) => request.fulfill({ status: 503, json: { error: 'Docker unavailable' } }));
    try {
      await page.getByTestId('refresh-button').click();
      await expect(page.getByTestId('topology-error')).toBeVisible();
      await expect.poll(() => page.evaluate((id) => {
        const graph = window.__DOCKER_WEB_GRAPH__?.getSnapshot();
        return graph?.nodes.some((node) => node.rawId === id)
          && !graph.edges.some((edge) => edge.kind.startsWith('ingress-'));
      }, backend.id)).toBe(true);
    } finally {
      await page.unroute(topologyPath);
    }
    await page.getByTestId('refresh-button').click();
    await expect(page.getByTestId('topology-error')).toHaveCount(0);
    await expect(ingressToggle).toBeChecked();

    await replaceExport(JSON.stringify({ ...npmExport, generated_at: '2000-01-01T00:00:00Z' }));
    const stale = await loadTopology();
    expect(stale.proxy_route_sources).toEqual(expect.arrayContaining([
      expect.objectContaining({ provider: 'nginx_proxy_manager', state: 'stale' }),
    ]));
    expect(stale.proxy_routes).toEqual(expect.arrayContaining([
      expect.objectContaining({ provider: 'nginx_proxy_manager', freshness: 'stale', id: '43' }),
    ]));

    await replaceExport(JSON.stringify({ ...npmExport, schema_version: 99 }));
    const degraded = await loadTopology();
    expect(degraded.containers).toEqual(expect.arrayContaining([expect.objectContaining({ id: backend.id })]));
    expect(degraded.proxy_route_sources).toEqual(expect.arrayContaining([
      expect.objectContaining({ provider: 'nginx_proxy_manager', state: 'invalid' }),
    ]));
    expect(degraded.proxy_routes).toEqual(expect.arrayContaining([
      expect.objectContaining({ provider: 'traefik', container_id: backend.id }),
    ]));
    expect(probeLog()).toBe(initialProbeLog);
  } finally {
    await replaceExport(originalExport);
  }
});
