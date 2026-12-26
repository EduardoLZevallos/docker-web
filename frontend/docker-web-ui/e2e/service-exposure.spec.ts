import { readFile, rename, writeFile } from 'node:fs/promises';
import { innerDockerJson, outerDocker } from './support/docker';
import { expect, test } from './support/test';
import { openApp, readGraphSnapshot } from './support/ui';

test('service_exposure_private_bindings_and_ingress_keep_evidence_separate_across_views', async ({
  page, docker, request, e2eEnvironment,
}) => {
  // GIVEN a configured LAN subnet, observed Docker bindings, and a private read-only ingress export
  const exportPath = process.env.E2E_PROXY_ROUTE_EXPORT_FILE;
  if (!exportPath) throw new Error('Run exposure tests through the managed frontend runner');
  const originalExport = await readFile(exportPath, 'utf8');
  const replaceExport = async (contents: string) => {
    await writeFile(`${exportPath}.next`, contents);
    await rename(`${exportPath}.next`, exportPath);
  };
  const lan = await docker.createNetwork('exposure-lan', { subnet: '198.18.48.0/24' });
  const project = 'exposure-fixture';
  const bindings = await docker.createContainer('exposure-bindings', {
    networks: ['bridge', lan.name],
    composeProject: project,
    composeService: 'bindings',
    bindings: [
      { hostIp: '127.0.0.1', containerPort: 8080 },
      { hostIp: '198.18.48.1', containerPort: 8081 },
      { hostIp: '0.0.0.0', containerPort: 8082 },
      { hostIp: '::', containerPort: 8083 },
    ],
  });
  const publicBackend = await docker.createContainer('public-ingress', {
    networks: ['bridge', lan.name],
    composeProject: project,
    composeService: 'ingress',
    exposePorts: [8080],
  });
  const noEvidence = await docker.createContainer('no-exposure-evidence', {
    networks: [lan.name],
    composeProject: project,
    composeService: 'internal',
  });
  const bridgeAddress = (id: string) => innerDockerJson<string>(docker.env, [
    'inspect', '--format', '{{json .NetworkSettings.Networks.bridge.IPAddress}}', id,
  ]);
  const exportRow = (id: string, domain: string, forward_host: string, forward_port: number) => ({
    id, enabled: true, domain_names: [domain], forward_scheme: 'http', forward_host, forward_port,
  });
  const publicAddress = bridgeAddress(publicBackend.id);
  const privateAddress = bridgeAddress(bindings.id);
  await docker.createContainer('inactive-traefik-source', {
    start: false,
    networks: ['bridge'],
    labels: {
      'traefik.enable': 'true',
      'traefik.docker.network': 'bridge',
      'traefik.http.routers.inactive-source.rule': 'Host(`inactive-source.example.test`)',
      'traefik.http.routers.inactive-source.service': 'inactive-upstream',
      'traefik.http.services.inactive-upstream.loadbalancer.server.url': `http://${publicAddress}:8080`,
    },
  });
  const npmExport = {
    schema_version: 1,
    generated_at: new Date().toISOString(),
    proxy_hosts: [
      exportRow('68', 'public-exposure.example.test', publicAddress, 8080),
      exportRow('69', 'lan-exposure.example.test', privateAddress, 8081),
      exportRow('70', 'ambiguous-first.example.test', publicAddress, 8080),
      exportRow('70', 'ambiguous-second.example.test', privateAddress, 8081),
      exportRow('71', 'unclassified-exposure.example.test', publicAddress, 8080),
      { ...exportRow('72', 'disabled-exposure.example.test', publicAddress, 8080), enabled: false },
      exportRow('73', 'conflicting-intent.example.test', publicAddress, 8080),
    ],
  };
  const loadTopology = async () => {
    const response = await request.get(new URL('/api/topology', e2eEnvironment.backendUrl).href);
    expect(response.ok()).toBe(true);
    return response.json();
  };

  try {
    // WHEN topology classifies each Docker binding and explicit ingress route
    await replaceExport(JSON.stringify(npmExport));
    const topology = await loadTopology();
    const binding = (classification: string, address: string) => expect.objectContaining({
      engine_id: 'local',
      container_id: bindings.id,
      kind: 'binding',
      classification,
      evidence: expect.stringContaining(address),
      binding: expect.objectContaining({
        host_ip: address,
        published_port: expect.any(Number),
        protocol: 'tcp',
        lan_cidr: classification === 'lan' ? '198.18.48.0/24' : null,
      }),
      ingress: null,
    });
    const ingress = (classification: string, container_id: string | null, domain: string) =>
      expect.objectContaining({
        engine_id: 'local',
        container_id,
        kind: 'ingress',
        classification,
        evidence: expect.stringContaining(domain),
        binding: null,
        ingress: expect.objectContaining({
          hostnames: [domain],
          route_id: expect.any(String),
          route_freshness: expect.any(String),
        }),
      });
    expect(topology.exposures).toEqual(expect.arrayContaining([
      binding('loopback', '127.0.0.1'),
      binding('lan', '198.18.48.1'),
      binding('unknown', '0.0.0.0'),
      binding('unknown', '::'),
      ingress('public', publicBackend.id, 'public-exposure.example.test'),
      ingress('lan', bindings.id, 'lan-exposure.example.test'),
      ingress('unknown', null, 'ambiguous-first.example.test'),
      ingress('unknown', null, 'ambiguous-second.example.test'),
      ingress('unknown', publicBackend.id, 'unclassified-exposure.example.test'),
      ingress('unknown', null, 'disabled-exposure.example.test'),
      ingress('unknown', null, 'inactive-source.example.test'),
      expect.objectContaining({
        kind: 'ingress',
        classification: 'unknown',
        container_id: publicBackend.id,
        ingress: expect.objectContaining({
          route_id: '73',
          diagnostic: expect.stringMatching(/conflicting configured visibility/i),
        }),
      }),
    ]));
    const evidenceIds = topology.exposures.map((row: { id: string }) => row.id);
    expect(new Set(evidenceIds).size).toBe(evidenceIds.length);
    expect(topology.exposures.filter((row: { classification: string }) => row.classification === 'public'))
      .toEqual([ingress('public', publicBackend.id, 'public-exposure.example.test')]);
    expect(topology.exposures).not.toEqual(expect.arrayContaining([
      expect.objectContaining({ container_id: noEvidence.id }),
    ]));

    // THEN the filter composes across the graph, list, table, and selected evidence
    await openApp(page);
    const exposureFilter = page.getByTestId('exposure-filter');
    await exposureFilter.selectOption('public');
    await expect(page.getByTestId(`node-select-container-${publicBackend.id}`)).toBeVisible();
    await expect(page.getByTestId(`node-select-container-${bindings.id}`)).toHaveCount(0);
    await expect.poll(async () => (
      (await readGraphSnapshot(page))?.nodes.filter((node) => node.kind === 'container').map((node) => node.rawId)
    )).toEqual([publicBackend.id]);
    const unattached = page.getByTestId(/^unattached-exposure-/).filter({
      hasText: 'ambiguous-first.example.test',
    });
    await expect(unattached).toHaveCount(0);
    await exposureFilter.selectOption('unknown');
    await expect(unattached).toContainText(/unknown/i);
    await exposureFilter.selectOption('public');
    await page.getByTestId('project-filter').selectOption({ label: project });
    const networkFilter = page.getByTestId('network-filter');
    await networkFilter.selectOption({ label: lan.name });
    await expect(page.getByTestId(`node-select-container-${publicBackend.id}`)).toHaveCount(0);
    await networkFilter.selectOption({ label: 'bridge' });
    await page.getByTestId('search-input').fill('public-ingress');
    await expect(page.getByTestId('topology-summary')).toContainText(/^1 of \d+ containers/);
    await expect(exposureFilter).toHaveAccessibleName('Exposure (1)');
    await page.getByTestId('published-filter').check();
    await expect(page.getByTestId(`node-select-container-${publicBackend.id}`)).toHaveCount(0);
    await expect(exposureFilter).toHaveAccessibleName('Exposure (0)');
    await page.getByTestId('published-filter').uncheck();
    await page.getByRole('button', { name: 'Table', exact: true }).click();
    const table = page.getByRole('table', { name: 'Container inventory' });
    await table.getByRole('button', { name: publicBackend.name }).click();
    const details = page.getByTestId('details-container-exposures');
    const publicEvidence = details.getByRole('listitem').filter({ hasText: 'public-exposure.example.test' });
    await expect(publicEvidence).toContainText(/public/i);
    await expect(publicEvidence).toContainText(/nginx.proxy.manager|configured ingress/i);
    await expect(table.getByRole('button', { name: bindings.name })).toHaveCount(0);

    // WHEN the private engine is offline, cached public evidence leaves the live filter
    outerDocker(e2eEnvironment, ['pause', e2eEnvironment.dindId]);
    try {
      await expect(page.getByTestId('topology-error')).toBeVisible({ timeout: 30_000 });
      await expect(table.getByRole('button', { name: publicBackend.name })).toHaveCount(0);
    } finally {
      outerDocker(e2eEnvironment, ['unpause', e2eEnvironment.dindId]);
    }
    await expect(page.getByTestId('topology-error')).toHaveCount(0, { timeout: 30_000 });
    await expect(table.getByRole('button', { name: publicBackend.name })).toBeVisible();

    // A network filter keeps a host binding but excludes ingress scoped to another network
    await page.getByTestId('search-input').fill('exposure-bindings');
    await exposureFilter.selectOption('lan');
    await networkFilter.selectOption(lan.id);
    await table.getByRole('button', { name: bindings.name }).click();
    await expect(details.getByRole('listitem').filter({ hasText: '198.18.48.1' })).toContainText(/Docker/i);
    await expect(details.getByText('lan-exposure.example.test', { exact: false })).toHaveCount(0);
    await expect(exposureFilter).toHaveAccessibleName('Exposure (1)');
    await networkFilter.selectOption({ label: 'bridge' });

    // WHEN the selected backend stops, its previously public route becomes unknown
    docker.stop(publicBackend);
    await docker.waitForState(publicBackend.id, 'exited');
    const stopped = await loadTopology();
    expect(stopped.exposures).toEqual(expect.arrayContaining([
      ingress('unknown', null, 'public-exposure.example.test'),
      binding('loopback', '127.0.0.1'),
    ]));
    docker.start(publicBackend);
    await docker.waitForState(publicBackend.id, 'running');

    // THEN stale and unavailable ingress still leave independent current Docker evidence usable
    const restartedAddress = bridgeAddress(publicBackend.id);
    await replaceExport(JSON.stringify({
      ...npmExport,
      generated_at: '2000-01-01T00:00:00Z',
      proxy_hosts: npmExport.proxy_hosts.map((route) => route.forward_host === publicAddress
        ? { ...route, forward_host: restartedAddress }
        : route),
    }));
    const stale = await loadTopology();
    expect(stale.exposures).toEqual(expect.arrayContaining([
      binding('loopback', '127.0.0.1'),
      binding('lan', '198.18.48.1'),
      ingress('unknown', publicBackend.id, 'public-exposure.example.test'),
    ]));
    await replaceExport('{invalid');
    const unavailable = await loadTopology();
    expect(unavailable.exposures).toEqual(expect.arrayContaining([
      binding('loopback', '127.0.0.1'),
      binding('lan', '198.18.48.1'),
    ]));
    expect(unavailable.proxy_route_sources).toEqual(expect.arrayContaining([
      expect.objectContaining({
        source: expect.stringContaining('(npm-fixture)'),
        state: 'invalid',
      }),
    ]));
    expect(unavailable.exposures).not.toEqual(expect.arrayContaining([
      expect.objectContaining({ kind: 'ingress', classification: 'public' }),
    ]));
    await page.getByTestId('search-input').fill('exposure-bindings');
    await exposureFilter.selectOption('lan');
    await page.getByTestId('refresh-button').click();
    await table.getByRole('button', { name: bindings.name }).click();
    const lanEvidence = details.getByRole('listitem').filter({ hasText: '198.18.48.1' });
    await expect(lanEvidence).toContainText(/Docker/i);
    await expect(details).toContainText(/ingress.*unavailable/i);

    // A container without binding or ingress records is separate from unknown evidence
    await exposureFilter.selectOption('all');
    await networkFilter.selectOption(lan.id);
    await page.getByTestId('search-input').fill('no-exposure-evidence');
    await table.getByRole('button', { name: noEvidence.name }).click();
    await expect(details).toContainText(/no exposure (evidence|rows)/i);
  } finally {
    await replaceExport(originalExport);
  }
});
