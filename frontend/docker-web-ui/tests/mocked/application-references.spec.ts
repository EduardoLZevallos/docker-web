import type { Page } from '@playwright/test';
import { expect, test } from '@playwright/test';
import { readGraphSnapshot } from '../../e2e/support/ui';
import type { Topology } from '../../src/types';

const web = '1'.repeat(64);
const db = '2'.repeat(64);
const cache = '3'.repeat(64);
const engine = { id: 'alpha', name: 'Alpha', online: true, lan_address: null, lan_subnets: [], last_successful_refresh: null };
const container = (id: string, name: string): Topology['containers'][number] => ({
  id, host_id: 'alpha', name, image: 'alpine:3.20', compose_project: null, compose_service: null,
  compose_oneoff: false, status: 'Up', state: 'running', created: 1_700_000_000, ports: [], networks: {},
});
const reference = (id: string, provenance: 'label' | 'environment', target: string): Topology['application_references'][number] => ({
  source_engine_id: 'alpha', source_container_id: web, reference_id: id, provenance, host: id === 'database' ? 'db' : 'cache', port: id === 'database' ? 5432 : 6379,
  resolution: 'resolved', reason: null, match_kind: 'declared_container',
  target_engine_id: 'alpha', target_container_id: target, network_id: null,
});
const topology: Topology = {
  containers: [container(web, 'web'), container(db, 'db'), container(cache, 'cache')],
  networks: [], edges: [], planned_services: [], compose_diagnostics: [], compose_dependencies: [],
  application_references: [reference('database', 'label', db), reference('cache', 'environment', cache)],
  hosts: [engine], timestamp: '2026-12-31T00:00:00Z',
};

async function mock(page: Page, readTopology: () => Topology): Promise<void> {
  await page.route('**/api/**', async (route) => {
    const path = new URL(route.request().url()).pathname;
    if (path === '/api/auth/status') await route.fulfill({ json: { enabled: false, authenticated: true } });
    else if (path === '/api/config') await route.fulfill({ json: { theme: 'light', demo_mode: false, discovery_interval: 3600 } });
    else if (path === '/api/topology') await route.fulfill({ json: readTopology() });
    else await route.abort();
  });
}

test('application_reference_layer_is_off_by_default_and_details_keep_provenance', async ({ page }) => {
  // GIVEN a topology with two references from one container
  let currentTopology = topology;
  await mock(page, () => currentTopology);
  await page.goto('/');
  const toggle = page.getByRole('checkbox', { name: 'Application references' });

  // WHEN the graph first loads, then the optional layer is enabled
  await expect(toggle).not.toBeChecked();
  await expect.poll(async () => (await readGraphSnapshot(page))?.edges.filter((edge) => edge.kind === 'application_reference').length).toBe(0);
  await toggle.check();

  // THEN both directed edges render and selecting the source exposes each provenance
  await expect.poll(async () => (await readGraphSnapshot(page))?.edges.filter((edge) => edge.kind === 'application_reference').length).toBe(2);
  await page.getByTestId(`node-select-container-${web}`).click();
  await expect(page.getByTestId('application-references')).toContainText('database · label');
  await expect(page.getByTestId('application-references')).toContainText('cache · environment');

  // WHEN Docker resolves the same reference to another visible target
  currentTopology = {
    ...topology,
    application_references: [reference('database', 'label', cache), reference('cache', 'environment', db)],
  };
  await page.getByTestId('refresh-button').click();

  // THEN each rendered edge follows its new target without hiding either container
  await expect.poll(async () => (await readGraphSnapshot(page))?.edges
    .filter((edge) => edge.kind === 'application_reference')
    .map(({ label, targetInternalId }) => [label, targetInternalId])).toEqual([
      ['database · label', `container:${cache}`],
      ['cache · environment', `container:${db}`],
    ]);
});
