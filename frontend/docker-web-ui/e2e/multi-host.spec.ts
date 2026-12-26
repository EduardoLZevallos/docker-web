import { expect, test } from './support/test';
import { openApp, listButton, readGraphSnapshot } from './support/ui';

test('filters duplicate topology names by configured Docker host and shows LAN status', async ({ page }) => {
  const metricRequests: string[] = [];
  page.on('request', (request) => {
    const path = new URL(request.url()).pathname;
    if (path.endsWith('/metrics')) metricRequests.push(path);
  });
  const topologyResponse = {
      containers: [
        { id: 'alpha:container-a', host_id: 'alpha', compose_project: 'same-project', compose_service: 'web', name: 'same-name', image: 'alpine:3.20', status: 'Up', state: 'running', created: 1700000000, ports: [{ private: 80, public: 18080, protocol: 'tcp', host_ip: '0.0.0.0' }], networks: {} },
        { id: 'beta:container-b', host_id: 'beta', compose_project: 'same-project', compose_service: 'web', name: 'same-name', image: 'alpine:3.20', status: 'Up', state: 'running', created: 1700000000, ports: [{ private: 80, public: 18080, protocol: 'tcp', host_ip: '127.0.0.1' }], networks: {} },
      ],
      networks: [
        { id: 'alpha:network-a', host_id: 'alpha', name: 'same-network', driver: 'bridge', scope: 'local', subnet: '10.0.0.0/24', ipam_configs: [{ subnet: '10.0.0.0/24', gateway: null }], internal: false, containers: [] },
        { id: 'beta:network-b', host_id: 'beta', name: 'same-network', driver: 'bridge', scope: 'local', subnet: '10.0.0.0/24', ipam_configs: [{ subnet: '10.0.0.0/24', gateway: null }], internal: false, containers: [] },
        { id: 'gamma:network-only', host_id: 'gamma', name: 'network-only', driver: 'bridge', scope: 'local', subnet: '10.0.0.0/24', ipam_configs: [{ subnet: '10.0.0.0/24', gateway: null }], internal: false, containers: [] },
      ],
      edges: [
        { source: 'alpha:container-a', target: 'alpha:network-a', kind: 'membership' },
        { source: 'beta:container-b', target: 'beta:network-b', kind: 'membership' },
      ],
      hosts: [
        { id: 'alpha', name: 'Alpha', online: true, lan_address: '192.0.2.10', lan_subnets: ['192.0.2.0/24'], last_successful_refresh: '2026-12-07T10:00:00Z' },
        { id: 'beta', name: 'Beta', online: false, lan_address: '192.0.2.11', lan_subnets: ['192.0.2.0/24'], last_successful_refresh: null },
        { id: 'gamma', name: 'Gamma', online: true, lan_address: null, lan_subnets: [], last_successful_refresh: '2026-12-07T10:00:00Z' },
      ],
      timestamp: '2026-12-07T10:00:00Z',
  };
  await page.route('**/api/**', async (route) => {
    const path = new URL(route.request().url()).pathname;
    const body = path === '/api/auth/status'
      ? { enabled: false, authenticated: true }
      : path === '/api/config'
        ? { theme: 'light', demo_mode: false, discovery_interval: 30 }
        : path === '/api/topology'
          ? topologyResponse
          : null;
    if (body === null) {
      await route.abort();
      return;
    }
    await route.fulfill({
      status: 200,
      contentType: 'application/json',
      body: JSON.stringify(body),
    });
  });
  await page.route('**/api/engines/alpha/containers/container-a/metrics', (route) => route.fulfill({
    json: {
      engine_id: 'alpha', container_id: 'container-a', status: 'available',
      sampled_at: new Date().toISOString(), age_ms: 0,
      cpu_percent: 0, memory_used_bytes: 0, memory_limit_bytes: 0,
      network_rx_bytes: 0, network_tx_bytes: 0,
    },
  }));

  await openApp(page);
  const hostFilter = page.getByTestId('host-filter');
  await expect(hostFilter).toBeVisible();
  await expect(page.getByTestId('engine-status-beta')).toContainText('Offline');
  await expect(page.getByTestId('engine-status-beta')).toContainText('192.0.2.11');
  await expect(listButton(page, 'container', 'alpha:container-a')).toBeVisible();
  await expect(listButton(page, 'container', 'beta:container-b')).toBeVisible();
  await expect(listButton(page, 'network', 'alpha:network-a')).toBeVisible();
  await expect(listButton(page, 'network', 'beta:network-b')).toBeVisible();
  await expect(listButton(page, 'network', 'gamma:network-only')).toBeVisible();

  // GIVEN duplicate container and network names exist on two configured hosts.
  // WHEN the table view is selected and a host-specific container is chosen.
  await page.getByRole('button', { name: 'Table', exact: true }).click();
  const containerTable = page.getByRole('table', { name: 'Container inventory' });
  const networkTable = page.getByRole('table', { name: 'Network inventory' });
  await expect(containerTable.getByRole('row').filter({ hasText: 'same-name' })).toHaveCount(2);
  const alphaContainerRow = containerTable
    .getByRole('button', { name: 'Select container same-name on Alpha' })
    .locator('xpath=ancestor::tr');
  const betaContainerRow = containerTable
    .getByRole('button', { name: 'Select container same-name on Beta' })
    .locator('xpath=ancestor::tr');
  const alphaNetworkRow = networkTable
    .getByRole('button', { name: 'Select network same-network on Alpha' })
    .locator('xpath=ancestor::tr');
  const betaNetworkRow = networkTable
    .getByRole('button', { name: 'Select network same-network on Beta' })
    .locator('xpath=ancestor::tr');
  await expect(alphaContainerRow.getByRole('cell').first()).toHaveText('Alpha');
  await expect(betaContainerRow.getByRole('cell').first()).toHaveText('Beta');
  await expect(alphaContainerRow.getByRole('cell', { name: 'same-project · Alpha', exact: true })).toBeVisible();
  await expect(betaContainerRow.getByRole('cell', { name: 'same-project · Beta', exact: true })).toBeVisible();
  await expect(alphaNetworkRow.getByRole('cell').first()).toHaveText('Alpha');
  await expect(betaNetworkRow.getByRole('cell').first()).toHaveText('Beta');
  await containerTable.getByRole('button', { name: 'Select container same-name on Alpha' }).click();
  await expect(page.getByTestId('details-container-host')).toHaveText('Alpha');
  await expect(page.getByTestId('container-metrics-status')).toHaveText('Available');
  expect(metricRequests[0]).toBe('/api/engines/alpha/containers/container-a/metrics');

  // THEN filtering to Beta leaves its duplicate row visible and labels it with Beta.
  await hostFilter.selectOption('beta');
  await expect(containerTable.getByRole('row').filter({ hasText: 'same-name' })).toHaveCount(1);
  await expect(containerTable.getByRole('cell').filter({ hasText: 'Beta' })).toHaveCount(1);
  await page.getByTestId('filter-reset').click();
  await page.getByRole('button', { name: 'Graph', exact: true }).click();

  const projectFilter = page.getByTestId('project-filter');
  await expect(projectFilter.locator('option')).toContainText(['same-project · Alpha (alpha)', 'same-project · Beta (beta)']);
  await projectFilter.selectOption({ label: 'same-project · Alpha (alpha)' });
  await expect(listButton(page, 'container', 'alpha:container-a')).toBeVisible();
  await expect(listButton(page, 'container', 'beta:container-b')).toHaveCount(0);
  await expect(listButton(page, 'network', 'alpha:network-a')).toBeVisible();
  await expect(listButton(page, 'network', 'beta:network-b')).toHaveCount(0);
  await page.getByTestId('filter-reset').click();
  await hostFilter.selectOption('beta');
  await expect(projectFilter.locator('option')).toHaveCount(2);
  await expect(projectFilter.locator('option').nth(1)).toHaveText('same-project');
  await page.getByTestId('filter-reset').click();

  const grouped = await readGraphSnapshot(page);
  if (!grouped) throw new Error('graph snapshot unavailable for combined hosts');
  const alphaNodes = grouped.nodes.filter((node) => node.rawId.startsWith('alpha:'));
  const betaNodes = grouped.nodes.filter((node) => node.rawId.startsWith('beta:'));
  expect(alphaNodes.length).toBe(2);
  expect(betaNodes.length).toBe(2);
  const gammaNetwork = grouped.nodes.find((node) => node.rawId === 'gamma:network-only');
  if (!gammaNetwork) throw new Error('network-only host was missing from the combined graph');
  expect(Math.max(...alphaNodes.map((node) => node.modelPosition.y)))
    .toBeLessThan(Math.min(...betaNodes.map((node) => node.modelPosition.y)));
  expect(Math.max(...betaNodes.map((node) => node.modelPosition.y)))
    .toBeLessThan(gammaNetwork.modelPosition.y);

  await hostFilter.selectOption('beta');
  await expect(page.getByTestId('filter-reset')).toBeVisible();
  await expect(page.getByTestId('network-filter').locator('option')).toHaveCount(2);
  await expect(listButton(page, 'container', 'beta:container-b')).toBeVisible();
  await expect(listButton(page, 'container', 'alpha:container-a')).toHaveCount(0);
  await expect(listButton(page, 'network', 'beta:network-b')).toBeVisible();
  await expect(listButton(page, 'network', 'alpha:network-a')).toHaveCount(0);

  const graph = page.getByTestId('topology-graph');
  await graph.scrollIntoViewIfNeeded();
  const bounds = await graph.boundingBox();
  if (!bounds) throw new Error('graph canvas has no bounds');
  const beforePan = await readGraphSnapshot(page);
  if (!beforePan) throw new Error('graph snapshot unavailable before panning');
  await page.mouse.move(bounds.x + 8, bounds.y + 8);
  await page.mouse.down();
  await page.mouse.move(bounds.x + 88, bounds.y + 58, { steps: 4 });
  await page.mouse.up();
  const panned = await readGraphSnapshot(page);
  if (!panned) throw new Error('graph snapshot unavailable after panning');
  expect(panned.pan).not.toEqual(beforePan.pan);

  await hostFilter.selectOption('alpha');
  await expect.poll(async () => (await readGraphSnapshot(page))?.nodes.map((node) => node.rawId))
    .toContain('alpha:container-a');
  const refitted = await readGraphSnapshot(page);
  if (!refitted) throw new Error('graph snapshot unavailable after switching hosts');
  expect(refitted.pan).not.toEqual(panned.pan);

  await page.getByTestId('filter-reset').click();
  await expect(hostFilter).toHaveValue('');
  await expect(listButton(page, 'container', 'alpha:container-a')).toBeVisible();
  await expect(listButton(page, 'container', 'beta:container-b')).toBeVisible();

  await hostFilter.selectOption('gamma');
  await expect(page.getByTestId('network-filter').locator('option')).toHaveCount(2);
  await expect(listButton(page, 'network', 'gamma:network-only')).toBeVisible();
  await expect(listButton(page, 'container', 'alpha:container-a')).toHaveCount(0);
  await expect(listButton(page, 'container', 'beta:container-b')).toHaveCount(0);
  await page.getByTestId('filter-reset').click();

  await hostFilter.selectOption('beta');
  await listButton(page, 'container', 'beta:container-b').click();
  await expect(page.getByTestId('details-container-host')).toHaveText('Beta');
  await expect(page.getByTestId('details-container-ports')).toContainText('loopback');
  await expect(page.getByTestId('details-container-ports')).toContainText('Docker-reported');
  await expect(page.getByTestId('container-metrics-status')).toContainText('paused');
  expect(metricRequests.every((path) => path === '/api/engines/alpha/containers/container-a/metrics')).toBe(true);

  topologyResponse.hosts = topologyResponse.hosts.filter((host) => host.id !== 'beta');
  topologyResponse.containers = topologyResponse.containers.filter((container) => container.host_id !== 'beta');
  topologyResponse.networks = topologyResponse.networks.filter((network) => network.host_id !== 'beta');
  topologyResponse.edges = topologyResponse.edges.filter((edge) =>
    !edge.source.startsWith('beta:') && !edge.target.startsWith('beta:'),
  );
  await page.getByTestId('refresh-button').click();
  await expect(hostFilter).toHaveValue('');
  await expect(listButton(page, 'container', 'beta:container-b')).toHaveCount(0);
});
