import { expect, test } from '@playwright/test';

const CONTAINER_ID = '1'.repeat(64);
const NETWORK_ID = 'a'.repeat(64);

const compatibleTopology = {
  containers: [{
    id: CONTAINER_ID,
    name: 'constructor',
    image: 'alpine:3.20',
    status: 'Up 1 minute',
    created: 1_700_000_000,
    ports: [],
    networks: {
      constructor: {
        ip_address: '10.0.0.2',
        mac_address: '02:42:0a:00:00:02',
      },
    },
  }],
  networks: [{
    id: NETWORK_ID,
    name: 'constructor',
    driver: 'bridge',
    scope: 'local',
    subnet: null,
    internal: false,
    containers: [],
  }],
  edges: [{ source: CONTAINER_ID, target: NETWORK_ID }],
  timestamp: '2026-11-27T12:00:00Z',
};

test('invalid_topology_refresh_preserves_graph_and_reports_invalid_field', async ({ page }) => {
  // GIVEN an older compatible payload that omits nullable optional fields, followed by an invalid port
  let topologyRequests = 0;
  await page.route('**/api/**', async (route) => {
    const pathname = new URL(route.request().url()).pathname;
    if (pathname === '/api/auth/status') {
      await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ enabled: false, authenticated: true }) });
      return;
    }
    if (pathname === '/api/config') {
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({ theme: 'light', demo_mode: false }),
      });
      return;
    }
    if (pathname === '/api/topology') {
      topologyRequests += 1;
      const payload = topologyRequests === 1
        ? compatibleTopology
        : {
            ...compatibleTopology,
            containers: [{
              ...compatibleTopology.containers[0],
              ports: [{ private: 65_536, public: null, protocol: 'tcp' }],
            }],
          };
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify(payload),
      });
      return;
    }
    await route.abort();
  });

  // WHEN the initial topology loads and a later refresh returns the invalid port
  await page.goto('/');
  await expect(page.getByTestId(`node-select-container-${CONTAINER_ID}`)).toBeVisible();
  await page.getByTestId(`node-select-container-${CONTAINER_ID}`).click();
  await expect(page.getByTestId('details-container-networks')).toContainText('constructor');
  await expect(page.getByTestId('details-container-networks')).toContainText('10.0.0.2');
  await page.getByTestId('refresh-button').click();

  // THEN the prior graph remains visible and the error identifies the precise field
  await expect(page.getByTestId('topology-error')).toContainText(
    'The last successful topology remains visible.',
  );
  await expect(page.getByTestId('topology-error')).toContainText(
    'topology.containers[0].ports[0].private',
  );
  await expect(page.getByTestId(`node-select-container-${CONTAINER_ID}`)).toBeVisible();
  await expect(page.getByTestId('topology-summary')).toHaveText('1 container · 1 network');
});
