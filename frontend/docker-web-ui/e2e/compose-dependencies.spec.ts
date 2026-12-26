import type { Page } from '@playwright/test';
import { expect, test } from './support/test';
import { readGraphSnapshot } from './support/ui';
import type { Topology } from '../src/types';

const alphaWeb = '1'.repeat(64);
const alphaDb = '2'.repeat(64);
const betaWebLow = '3'.repeat(64);
const betaDbLow = '4'.repeat(64);
const betaWebVisible = 'e'.repeat(64);
const betaDbVisible = 'f'.repeat(64);

function serviceContainer(
  id: string,
  service: string,
  hostId: string,
  publishedPort: number | null = null,
  oneOff = false,
): Topology['containers'][number] {
  return {
    id,
    host_id: hostId,
    name: `${hostId}-${service}-${id.slice(0, 4)}`,
    image: 'alpine:3.20',
    compose_project: 'shared-project',
    compose_service: service,
    compose_oneoff: oneOff,
    status: 'Up 1 minute',
    state: 'running',
    created: 1_700_000_000,
    ports: publishedPort === null ? [] : [{
      private: service === 'web' ? 8080 : 5432,
      public: publishedPort,
      protocol: 'tcp',
      host_ip: '127.0.0.1',
    }],
    networks: {},
  };
}

const topology: Topology = {
  containers: [
    serviceContainer(alphaWeb, 'web', 'alpha'),
    serviceContainer(alphaDb, 'db', 'alpha'),
    serviceContainer('0'.repeat(64), 'web', 'beta', null, true),
    serviceContainer(betaWebLow, 'web', 'beta'),
    serviceContainer(betaDbLow, 'db', 'beta'),
    serviceContainer(betaWebVisible, 'web', 'beta', 18080),
    serviceContainer(betaDbVisible, 'db', 'beta', 15432),
  ],
  planned_services: [],
  compose_diagnostics: [],
  compose_dependencies: [
    {
      host_id: 'alpha', project: 'shared-project', source: '/compose/alpha.yaml',
      source_service: 'web', target_service: 'db', condition: 'service_started',
    },
    {
      host_id: 'beta', project: 'shared-project', source: '/compose/beta.yaml',
      source_service: 'web', target_service: 'db', condition: 'service_healthy',
    },
  ],
  networks: [],
  edges: [],
  hosts: [
    { id: 'alpha', name: 'Alpha', online: true, lan_address: null, lan_subnets: [], last_successful_refresh: null },
    { id: 'beta', name: 'Beta', online: true, lan_address: null, lan_subnets: [], last_successful_refresh: null },
  ],
  timestamp: '2026-12-17T12:00:00Z',
};

async function mockTopology(page: Page): Promise<void> {
  await page.route('**/api/**', async (route) => {
    const pathname = new URL(route.request().url()).pathname;
    if (pathname === '/api/auth/status') {
      await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ enabled: false, authenticated: true }) });
    } else if (pathname === '/api/config') {
      await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ theme: 'light', demo_mode: false, discovery_interval: 3600 }) });
    } else if (pathname === '/api/topology') {
      await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(topology) });
    } else {
      await route.abort();
    }
  });
}

test('compose_dependency_uses_host_scoped_visible_replicas_and_details', async ({ page }) => {
  // GIVEN identical Compose project and service names on two Docker hosts
  await mockTopology(page);
  await page.goto('/');

  // WHEN the unfiltered graph is rendered
  await expect.poll(async () => (await readGraphSnapshot(page))?.edges
    .filter((edge) => edge.kind === 'compose_dependency')
    .map((edge) => `${edge.rawSourceId}->${edge.rawTargetId}`)
    .sort()).toEqual([
    `${alphaWeb}->${alphaDb}`,
    `${betaWebLow}->${betaDbLow}`,
  ]);

  // THEN selecting Beta's service shows only Beta's Compose dependency source and condition
  await page.getByTestId(`node-select-container-${betaWebLow}`).click();
  await expect(page.getByTestId('details-compose-dependencies')).toContainText('/compose/beta.yaml');
  await expect(page.getByTestId('details-compose-dependencies')).toContainText('service_healthy');
  await expect(page.getByTestId('details-compose-dependencies')).not.toContainText('/compose/alpha.yaml');
  await expect(page.getByTestId('details-panel')).toContainText(betaWebLow);
  await expect(page.getByTestId('details-panel')).not.toContainText('0'.repeat(64));

  // WHEN filters hide each host's lowest-ID replicas but retain only Beta's later replicas
  await page.getByTestId('published-filter').check();

  // THEN Beta's dependency edge uses its visible replicas and cannot resolve through Alpha
  await expect.poll(async () => (await readGraphSnapshot(page))?.edges
    .filter((edge) => edge.kind === 'compose_dependency')
    .map((edge) => `${edge.rawSourceId}->${edge.rawTargetId}`)).toEqual([
    `${betaWebVisible}->${betaDbVisible}`,
  ]);
});
