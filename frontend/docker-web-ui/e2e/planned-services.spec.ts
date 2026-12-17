import { expect, test } from '@playwright/test';
import { readGraphSnapshot } from './support/ui';

const lowId = '1'.repeat(64);
const highId = 'f'.repeat(64);
const infraId = '2'.repeat(64);
const networkId = 'a'.repeat(64);
const plannedId = (service: string) => JSON.stringify(['local', 'shop', service]);
const projectKey = JSON.stringify(['local', 'shop']);

function container(id: string) {
  return {
    id, host_id: 'local', name: `replica-${id.slice(0, 4)}`, image: 'alpine:3.20',
    compose_project: 'shop', compose_service: 'web', status: 'Up 1 minute', state: 'running',
    created: 1_700_000_000,
    ports: id === highId ? [{ private: 8080, public: 18080, protocol: 'tcp', host_ip: '127.0.0.1' }] : [],
    networks: {},
  };
}

function infraContainer() {
  return { ...container(infraId), name: 'infra-api', compose_project: 'infra', compose_service: 'api',
    networks: { 'infra-network': { network_id: networkId, ipv4_address: '10.0.0.2', ipv6_address: null, ip_address: '10.0.0.2', mac_address: null } } };
}

function databaseContainer() {
  return { ...container('3'.repeat(64)), name: 'database', compose_service: 'db',
    ports: [{ private: 5432, public: 15432, protocol: 'tcp', host_ip: '127.0.0.1' }] };
}

test('selected_planned_service_reconciles_to_lowest_full_id_replica', async ({ page }) => {
  // GIVEN a planned service in the first topology snapshot
  let appeared = false;
  await page.route('**/api/**', async (route) => {
    const pathname = new URL(route.request().url()).pathname;
    const body = pathname === '/api/auth/status'
      ? { enabled: false, authenticated: true }
      : pathname === '/api/config'
      ? { theme: 'light', demo_mode: false, discovery_interval: 3600 }
      : pathname === '/api/topology'
        ? {
            containers: appeared ? [container(highId), container(lowId), databaseContainer(), infraContainer()] : [infraContainer()],
            planned_services: appeared ? [] : [
              { id: plannedId('web'), host_id: 'local', project: 'shop', service: 'web', profiles: [], profile_state: 'default', source: '/compose/shop.yaml' },
              { id: plannedId('db'), host_id: 'local', project: 'shop', service: 'db', profiles: [], profile_state: 'default', source: '/compose/shop.yaml' },
              { id: plannedId('debug'), host_id: 'local', project: 'shop', service: 'debug', profiles: ['debug'], profile_state: 'active', source: '/compose/shop.yaml' },
              { id: plannedId('optional'), host_id: 'local', project: 'shop', service: 'optional', profiles: ['optional'], profile_state: 'inactive', source: '/compose/shop.yaml' },
            ],
            compose_diagnostics: [],
            compose_dependencies: [{ host_id: 'local', project: 'shop', source: '/compose/shop.yaml', source_service: 'web', target_service: 'db', condition: 'service_healthy' }],
            networks: [{ id: networkId, host_id: 'local', name: 'infra-network', driver: 'bridge', scope: 'local', subnet: null, ipam_configs: null, internal: false, containers: [infraId] }],
            edges: [{ source: infraId, target: networkId }], timestamp: new Date().toISOString(),
            hosts: [{ id: 'local', name: 'Legacy host', online: true, lan_address: null, lan_subnets: [], last_successful_refresh: null }],
          }
        : null;
    if (!body) return route.abort();
    await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(body) });
  });
  await page.goto('/');
  await expect(page.getByTestId(`node-select-planned-${plannedId('web')}`)).toBeVisible();
  await expect.poll(async () => (await readGraphSnapshot(page))?.nodes.some((node) => node.kind === 'planned-service')).toBe(true);

  // AND project, network, and text filters scope planned services explicitly.
  await page.getByTestId('project-filter').selectOption(projectKey);
  await expect(page.getByTestId(`node-select-planned-${plannedId('web')}`)).toBeVisible();
  await page.getByTestId('profile-state-filter').selectOption('inactive');
  await expect(page.getByTestId(`node-select-planned-${plannedId('optional')}`)).toBeVisible();
  await expect(page.getByTestId(`node-select-planned-${plannedId('web')}`)).toHaveCount(0);
  await page.getByTestId('profile-state-filter').selectOption('all');
  await page.getByTestId('project-filter').selectOption('');
  await page.getByTestId('network-filter').selectOption(networkId);
  await expect(page.getByTestId(`node-select-planned-${plannedId('web')}`)).toHaveCount(0);
  await page.getByTestId('network-filter').selectOption('');
  await page.getByTestId('project-filter').selectOption(projectKey);
  await page.getByTestId('search-input').fill('web');
  await expect(page.getByTestId(`node-select-planned-${plannedId('web')}`)).toBeVisible();
  await page.getByTestId('search-clear').click();

  // WHEN the selected service gains two replicas and the next refresh arrives
  await page.getByTestId(`node-select-planned-${plannedId('web')}`).click();
  await expect(page.getByTestId('details-panel')).toContainText('Planned Compose service');
  await expect(page.getByTestId('details-compose-dependencies')).toContainText('db');
  await expect(page.getByTestId('details-compose-dependencies')).toContainText('service_healthy');
  await expect(page.getByTestId('details-compose-dependencies')).toContainText('/compose/shop.yaml');
  await expect.poll(async () => (await readGraphSnapshot(page))?.edges.some((edge) =>
    edge.kind === 'compose_dependency' && edge.rawSourceId === plannedId('web') && edge.rawTargetId === plannedId('db')
      && edge.lineStyle === 'dotted' && edge.targetArrowShape === 'triangle')).toBe(true);
  appeared = true;
  await page.getByTestId('refresh-button').click();

  // THEN the logical selection stays focused on the deterministic lowest full-ID replica
  await expect(page.getByTestId('details-panel')).toContainText(lowId);
  await expect(page.getByTestId('details-panel')).toContainText('Replicas');
  await expect.poll(async () => (await readGraphSnapshot(page))?.selectedNodeRawIds).toEqual([lowId]);
  await page.getByTestId('published-filter').check();
  await expect.poll(async () => (await readGraphSnapshot(page))?.edges
    .map((edge) => `${edge.kind}:${edge.rawSourceId}->${edge.rawTargetId}`)).toEqual([
    `compose_dependency:${highId}->${'3'.repeat(64)}`,
  ]);
  await expect(page.getByTestId('details-panel')).toContainText(highId);
  await expect(page.getByTestId('details-panel')).not.toContainText('planned-selection-filtered');
  await page.getByTestId('published-filter').uncheck();

  // AND preserve the logical service selection when a project filter hides its representative.
  await page.getByTestId('project-filter').selectOption({ label: 'infra' });
  await expect(page.getByTestId('planned-selection-filtered')).toBeVisible();
  await page.getByTestId('project-filter').selectOption(projectKey);
  await expect(page.getByTestId('planned-selection-filtered')).toHaveCount(0);
  await expect.poll(async () => (await readGraphSnapshot(page))?.selectedNodeRawIds).toEqual([lowId]);
});
