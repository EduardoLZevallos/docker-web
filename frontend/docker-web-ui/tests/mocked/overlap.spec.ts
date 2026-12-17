import { expect, test, type Page } from '@playwright/test';
import type { Topology } from '../../src/types';

const NETWORK_A_ID = 'a'.repeat(64);
const NETWORK_B_ID = 'b'.repeat(64);
const NETWORK_INVALID_ID = 'c'.repeat(64);
const CONTAINER_A_ID = '1'.repeat(64);
const CONTAINER_B_ID = '2'.repeat(64);

const topology: Topology = {
  containers: [
    {
      id: CONTAINER_A_ID,
      name: 'mock-alpha-container',
      image: 'alpine:3.20',
      status: 'Up 1 minute',
      state: 'running',
      created: 1_700_000_000,
      ports: [],
      networks: {
        'mock-alpha': {
          network_id: NETWORK_A_ID,
          ipv4_address: '10.0.0.2',
          ipv6_address: null,
          ip_address: '10.0.0.2',
          mac_address: '02:42:0a:00:00:02',
        },
      },
    },
    {
      id: CONTAINER_B_ID,
      name: 'mock-beta-container',
      image: 'alpine:3.20',
      status: 'Up 1 minute',
      state: 'running',
      created: 1_700_000_000,
      ports: [],
      networks: {
        'mock-beta': {
          network_id: NETWORK_B_ID,
          ipv4_address: '10.0.0.3',
          ipv6_address: null,
          ip_address: '10.0.0.3',
          mac_address: '02:42:0a:00:00:03',
        },
      },
    },
  ],
  networks: [
    {
      id: NETWORK_A_ID,
      name: 'mock-alpha',
      driver: 'bridge',
      scope: 'local',
      subnet: '10.0.0.0/24',
      ipam_configs: [
        { subnet: '10.0.0.0/24', gateway: '10.0.0.1' },
        { subnet: 'fd00::/64', gateway: 'fd00::1' },
      ],
      internal: false,
      containers: [],
    },
    {
      id: NETWORK_B_ID,
      name: 'mock-beta',
      driver: 'bridge',
      scope: 'local',
      subnet: '10.0.0.0/24',
      ipam_configs: [{ subnet: '10.0.0.0/24', gateway: '10.0.0.1' }],
      internal: false,
      containers: [],
    },
    {
      id: NETWORK_INVALID_ID,
      name: 'mock-invalid-ipam',
      driver: 'bridge',
      scope: 'local',
      subnet: 'not-a-cidr',
      ipam_configs: [{ subnet: 'not-a-cidr', gateway: null }],
      internal: false,
      containers: [],
    },
  ],
  edges: [
    { source: CONTAINER_A_ID, target: NETWORK_A_ID },
    { source: CONTAINER_B_ID, target: NETWORK_B_ID },
  ],
  timestamp: '2026-11-27T12:00:00Z',
};

async function mockApi(
  page: Page,
  options: { failTopologyAfter?: number; topologyPayload?: typeof topology } = {},
): Promise<void> {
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
        body: JSON.stringify({
          theme: 'light',
          demo_mode: false,
          discovery_interval: 30,
        }),
      });
      return;
    }
    if (pathname === '/api/topology') {
      topologyRequests += 1;
      if (
        options.failTopologyAfter !== undefined &&
        topologyRequests > options.failTopologyAfter
      ) {
        await route.fulfill({
          status: 503,
          contentType: 'application/json',
          body: JSON.stringify({ error: 'mocked topology outage' }),
        });
        return;
      }
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify(options.topologyPayload ?? topology),
      });
      return;
    }
    await route.abort();
  });
}

test.describe('mocked topology overlap details', () => {
  test('classify_host_binding_expanded_ipv6_returns_wildcard_and_loopback', async ({ page }) => {
    // GIVEN a real app receiving Docker-shaped host addresses through its HTTP API
    const payload = structuredClone(topology);
    payload.containers[0].ports = [
      { private: 8080, public: 18080, protocol: 'tcp', host_ip: '0::' },
      { private: 8081, public: 18081, protocol: 'tcp', host_ip: '0::1' },
      {
        private: 8082,
        public: 18082,
        protocol: 'tcp',
        host_ip: '::ffff:7f00:1',
      },
    ];
    await mockApi(page, { topologyPayload: payload });

    // WHEN the container's published bindings are viewed
    await page.goto('/');
    await page.getByTestId(`node-select-container-${CONTAINER_A_ID}`).click();

    // THEN exact unspecified IPv6 is wildcard and both loopback forms are local
    const ports = page.getByTestId('details-container-ports');
    await expect(ports.locator('[data-testid="details-container-port-0"]')).toContainText('wildcard');
    await expect(ports.locator('[data-testid="details-container-port-1"]')).toContainText('loopback');
    await expect(ports.locator('[data-testid="details-container-port-2"]')).toContainText('loopback');
  });

  test('shows_affected_network_overlap_and_navigates_without_clearing_filters', async ({ page }) => {
    // GIVEN a snapshot containing an IPv4 overlap, IPv6 metadata, and invalid IPAM
    await mockApi(page);
    await page.goto('/');
    await expect(page.getByTestId('details-network-overlaps')).toHaveCount(0);

    // WHEN a network is selected and a search filter is active
    await page.getByTestId(`node-select-network-${NETWORK_A_ID}`).click();
    await page.getByTestId('search-input').fill('no-match');

    // THEN overlap details show the counterpart and shared CIDR, with navigation retaining context
    await expect(page.getByTestId('container-list-empty')).toBeVisible();
    await expect(page.getByTestId(`node-select-container-${CONTAINER_A_ID}`)).toHaveCount(0);
    await expect(page.getByTestId(`node-select-container-${CONTAINER_B_ID}`)).toHaveCount(0);
    await expect(page.getByTestId(`node-select-network-${NETWORK_B_ID}`)).toHaveCount(0);
    await expect(page.getByTestId(`node-select-network-${NETWORK_A_ID}`)).toBeVisible();
    const overlap = page.getByTestId('details-network-overlaps');
    await expect(overlap).toContainText('mock-beta');
    await expect(overlap).toContainText('10.0.0.0/24');
    await expect(overlap).not.toContainText('fd00::/64');
    await expect(overlap).toContainText('does not indicate a routing or reachability problem');
    await page.getByTestId(`details-network-overlap-${NETWORK_B_ID}`)
      .getByRole('button', { name: 'mock-beta' })
      .click();
    await expect(page.getByTestId('details-network-id')).toHaveText(NETWORK_B_ID);
    await expect(page.getByTestId('search-input')).toHaveValue('no-match');
  });

  test('uses_existing_topology_alert_when_overlap_snapshot_becomes_stale', async ({ page }) => {
    // GIVEN an affected selected network and a later topology refresh failure
    await mockApi(page, { failTopologyAfter: 1 });
    await page.goto('/');
    await page.getByTestId(`node-select-network-${NETWORK_A_ID}`).click();
    await expect(page.getByTestId('details-network-overlaps')).toBeVisible();

    // WHEN refresh fails
    await page.getByTestId('refresh-button').click();

    // THEN the existing alert explains that the last successful snapshot remains visible
    await expect(page.getByTestId('topology-error')).toContainText('The last successful topology remains visible.');
    await expect(page.getByTestId('details-network-overlaps')).toContainText('mock-beta');
  });
});
