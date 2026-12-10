import { expect, test } from './support/test';
import { openApp, listButton } from './support/ui';

test('filters duplicate topology names by configured Docker host and shows LAN status', async ({ page }) => {
  await page.route('**/api/topology', (route) => route.fulfill({
    status: 200,
    contentType: 'application/json',
    body: JSON.stringify({
      containers: [
        { id: 'alpha:container-a', host_id: 'alpha', name: 'same-name', image: 'alpine:3.20', status: 'Up', state: 'running', created: 1700000000, ports: [{ private: 80, public: 18080, protocol: 'tcp', host_ip: '0.0.0.0' }], networks: {} },
        { id: 'beta:container-b', host_id: 'beta', name: 'same-name', image: 'alpine:3.20', status: 'Up', state: 'running', created: 1700000000, ports: [{ private: 80, public: 18080, protocol: 'tcp', host_ip: '127.0.0.1' }], networks: {} },
      ],
      networks: [
        { id: 'alpha:network-a', host_id: 'alpha', name: 'same-network', driver: 'bridge', scope: 'local', subnet: '10.0.0.0/24', ipam_configs: [{ subnet: '10.0.0.0/24', gateway: null }], internal: false, containers: [] },
        { id: 'beta:network-b', host_id: 'beta', name: 'same-network', driver: 'bridge', scope: 'local', subnet: '10.0.0.0/24', ipam_configs: [{ subnet: '10.0.0.0/24', gateway: null }], internal: false, containers: [] },
      ],
      edges: [
        { source: 'alpha:container-a', target: 'alpha:network-a', kind: 'membership' },
        { source: 'beta:container-b', target: 'beta:network-b', kind: 'membership' },
      ],
      hosts: [
        { id: 'alpha', name: 'Alpha', online: true, lan_address: '192.0.2.10', lan_subnets: ['192.0.2.0/24'], last_successful_refresh: '2026-12-07T10:00:00Z' },
        { id: 'beta', name: 'Beta', online: false, lan_address: '192.0.2.11', lan_subnets: ['192.0.2.0/24'], last_successful_refresh: null },
      ],
      timestamp: '2026-12-07T10:00:00Z',
    }),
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

  await hostFilter.selectOption('beta');
  await expect(listButton(page, 'container', 'beta:container-b')).toBeVisible();
  await expect(listButton(page, 'container', 'alpha:container-a')).toHaveCount(0);
  await expect(listButton(page, 'network', 'beta:network-b')).toBeVisible();
  await expect(listButton(page, 'network', 'alpha:network-a')).toHaveCount(0);

  await listButton(page, 'container', 'beta:container-b').click();
  await expect(page.getByTestId('details-container-host')).toHaveText('Beta');
  await expect(page.getByTestId('details-container-ports')).toContainText('loopback');
  await expect(page.getByTestId('details-container-ports')).toContainText('Docker-reported');
});
