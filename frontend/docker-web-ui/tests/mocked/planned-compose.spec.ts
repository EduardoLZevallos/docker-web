import { expect, test, type Page } from '@playwright/test';
import type { Topology } from '../../src/types';

const plannedId = JSON.stringify(['beta', 'shared-project', 'web']);

function container(id: string, name: string, hostId: string): Topology['containers'][number] {
  return {
    id,
    host_id: hostId,
    name,
    image: 'alpine:3.20',
    compose_project: 'shared-project',
    compose_service: 'web',
    compose_oneoff: false,
    status: 'Up 1 minute',
    state: 'running',
    created: 1_700_000_000,
    ports: [],
    networks: {},
  };
}

const initialTopology: Topology = {
  containers: [container('alpha-container', 'alpha-web', 'alpha')],
  planned_services: [{
    id: plannedId,
    host_id: 'beta',
    project: 'shared-project',
    service: 'web',
    profiles: [],
    profile_state: 'default',
    source: '/app/compose/beta.yaml',
  }],
  compose_diagnostics: [],
  networks: [],
  edges: [],
  hosts: [
    { id: 'alpha', name: 'Alpha', online: true, lan_address: null, lan_subnets: [], last_successful_refresh: null },
    { id: 'beta', name: 'Beta', online: true, lan_address: null, lan_subnets: [], last_successful_refresh: null },
  ],
  timestamp: '2026-12-17T12:00:00Z',
};

const withBetaInstances: Topology = {
  ...initialTopology,
  containers: [
    ...initialTopology.containers,
    container('beta-container-a', 'beta-web-a', 'beta'),
    container('beta-container-z', 'beta-web-z-visible', 'beta'),
  ],
  planned_services: [],
};

async function mockApi(page: Page): Promise<void> {
  let topologyRequests = 0;
  await page.route('**/api/**', async (route) => {
    const pathname = new URL(route.request().url()).pathname;
    if (pathname === '/api/auth/status') {
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({ enabled: false, authenticated: true }),
      });
    } else if (pathname === '/api/config') {
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({ theme: 'light', demo_mode: false, discovery_interval: 30 }),
      });
    } else if (pathname === '/api/topology') {
      topologyRequests += 1;
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify(topologyRequests === 1 ? initialTopology : withBetaInstances),
      });
    } else {
      await route.abort();
    }
  });
}

test('planned_service_selection_handoff_stays_on_engine_and_uses_visible_replica', async ({ page }) => {
  // GIVEN the same Compose project/service on Alpha and an uninstantiated service on Beta
  await mockApi(page);
  await page.goto('/');
  await expect(page.getByTestId(`node-select-planned-${plannedId}`)).toBeVisible();

  // WHEN the Beta service is selected and its replicas appear on refresh
  await page.getByTestId(`node-select-planned-${plannedId}`).click();
  await expect(page.getByTestId('details-panel')).toContainText('Beta');
  await page.getByTestId('refresh-button').click();
  await expect(page.getByTestId('topology-list-containers')).toContainText('beta-web-a');

  // THEN filtering to Alpha preserves Beta's logical selection without selecting Alpha's instance
  await page.getByTestId('host-filter').selectOption('alpha');
  await expect(page.getByTestId('details-panel')).toContainText('Beta');
  await expect(page.getByTestId('planned-selection-filtered')).toBeVisible();
  await expect(page.getByTestId('details-panel')).not.toContainText('alpha-container');

  // WHEN all hosts are shown and search leaves only Beta's later replica visible
  await page.getByTestId('host-filter').selectOption('');
  await page.getByTestId('search-input').fill('beta-web-z-visible');

  // THEN the details panel and selection handoff use that visible Beta replica
  await expect(page.getByTestId('details-panel')).toContainText('beta-container-z');
  await expect(page.getByTestId('planned-selection-filtered')).toHaveCount(0);
  await expect(page.getByTestId('topology-list-containers')).not.toContainText('beta-web-a');
});
