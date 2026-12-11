import { expect, test, type Page } from '@playwright/test';
import { readGraphSnapshot } from '../../e2e/support/ui';

const ids = {
  alpha: '1'.repeat(64),
  bravo: '2'.repeat(64),
  modeNamespace: '3'.repeat(64),
  edgeNamespace: '4'.repeat(64),
  retained: '5'.repeat(64),
  unreported: '6'.repeat(64),
  networkA: 'a'.repeat(64),
  networkB: 'b'.repeat(64),
  bridge: 'c'.repeat(64),
  host: 'd'.repeat(64),
  none: 'e'.repeat(64),
};

const emptyEndpoint = {
  network_id: null,
  ipv4_address: null,
  ipv6_address: null,
  ip_address: null,
  mac_address: null,
};

function container(id: string, name: string, extra: Record<string, unknown> = {}) {
  return {
    id,
    name,
    image: 'alpine:3.20',
    status: 'Up 1 minute',
    state: 'running',
    created: 1_700_000_000,
    ports: [],
    networks: {},
    ...extra,
  };
}

const topology = {
  containers: [
    container(ids.alpha, 'frontapp--abcdefghijkAzzzzzzzz', {
      networks: { 'readable-a': emptyEndpoint },
    }),
    container(ids.bravo, 'frontapp--abcdefghijkBzzzzzzzz', {
      networks: { 'readable-b': emptyEndpoint },
    }),
    container(ids.modeNamespace, 'namespace-mode-child', {
      network_mode: 'container:missing-parent',
    }),
    container(ids.edgeNamespace, 'namespace-edge-child'),
    container(ids.retained, 'retained-stale-attachment', {
      networks: { 'removed-network': emptyEndpoint },
    }),
    container(ids.unreported, 'without-reported-attachment'),
  ],
  networks: [
    { id: ids.networkA, name: 'readable-a', driver: 'bridge', scope: 'local', subnet: null, ipam_configs: null, internal: false, containers: [] },
    { id: ids.networkB, name: 'readable-b', driver: 'bridge', scope: 'local', subnet: null, ipam_configs: null, internal: false, containers: [] },
    { id: ids.bridge, name: 'bridge', driver: 'bridge', scope: 'local', subnet: null, ipam_configs: null, internal: false, containers: [] },
    { id: ids.host, name: 'host', driver: 'host', scope: 'local', subnet: null, ipam_configs: null, internal: false, containers: [] },
    { id: ids.none, name: 'none', driver: 'null', scope: 'local', subnet: null, ipam_configs: null, internal: false, containers: [] },
  ],
  edges: [
    { source: ids.alpha, target: ids.networkA },
    { source: ids.bravo, target: ids.networkB },
    { source: ids.edgeNamespace, target: ids.alpha, kind: 'namespace_share' },
  ],
  timestamp: '2026-11-27T12:00:00Z',
};

async function mockApi(page: Page): Promise<void> {
  await page.route('**/api/**', async (route) => {
    const pathname = new URL(route.request().url()).pathname;
    if (pathname === '/api/auth/status') {
      await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ enabled: false, authenticated: true }) });
      return;
    }
    const body = pathname === '/api/config'
      ? { theme: 'light', demo_mode: false, discovery_interval: 30 }
      : pathname === '/api/topology'
        ? topology
        : null;
    if (body === null) {
      await route.abort();
      return;
    }
    await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(body) });
  });
}

test('graph_groups_unconnected_containers_and_focuses_selected_edges', async ({ page }) => {
  // GIVEN mocked Docker topology with colliding names, three no-membership reasons, and system networks.
  await mockApi(page);
  await page.goto('/');
  await expect.poll(async () => (await readGraphSnapshot(page))?.ready).toBe(true);

  // WHEN the graph is inspected and the first colliding container is selected.
  const initial = await readGraphSnapshot(page);
  if (!initial) throw new Error('graph bridge is unavailable');
  const alpha = initial.nodes.find((node) => node.rawId === ids.alpha);
  const bravo = initial.nodes.find((node) => node.rawId === ids.bravo);
  if (!alpha || !bravo) throw new Error('colliding graph nodes are unavailable');
  expect(alpha.label).not.toBe(bravo.label);
  expect(alpha.label.split('\n')).toHaveLength(2);
  expect(bravo.label.split('\n')).toHaveLength(2);
  expect(alpha.label.split('\n')[1]).toContain('A');
  expect(bravo.label.split('\n')[1]).toContain('B');

  const groupOf = (rawId: string) => initial.nodes.find((node) => node.rawId === rawId)?.group;
  expect(groupOf(ids.modeNamespace)).toBe('namespace');
  expect(groupOf(ids.edgeNamespace)).toBe('namespace');
  expect(groupOf(ids.retained)).toBe('retained');
  expect(groupOf(ids.unreported)).toBe('unreported');
  const yOf = (rawId: string) => initial.nodes.find((node) => node.rawId === rawId)?.modelPosition.y;
  expect(yOf(ids.retained)).toBeGreaterThan(yOf(ids.modeNamespace) ?? Number.POSITIVE_INFINITY);
  expect(yOf(ids.unreported)).toBeGreaterThan(yOf(ids.retained) ?? Number.POSITIVE_INFINITY);
  for (const systemId of [ids.bridge, ids.host, ids.none]) {
    const systemNode = initial.nodes.find((node) => node.rawId === systemId);
    expect(systemNode?.systemNetwork).toBe(true);
    expect(systemNode?.shape).toBe('hexagon');
    expect(systemNode?.borderStyle).toBe('dashed');
  }
  expect(initial.nodes.find((node) => node.rawId === ids.modeNamespace)?.borderStyle).toBe('dashed');
  expect(initial.nodes.find((node) => node.rawId === ids.retained)?.borderStyle).toBe('double');
  expect(initial.nodes.find((node) => node.rawId === ids.unreported)?.borderStyle).toBe('dotted');
  await expect(page.getByText('Namespace sharing configured (2)', { exact: true })).toBeVisible();
  await expect(page.getByText('Reported attachment (1)', { exact: true })).toBeVisible();
  await expect(page.getByText('No reported attachment (1)', { exact: true })).toBeVisible();
  await expect(page.getByText('System network', { exact: true })).toBeVisible();

  await page.getByTestId(`node-select-container-${ids.alpha}`).click();
  await expect(page.getByRole('heading', { name: 'frontapp--abcdefghijkAzzzzzzzz' })).toBeVisible();
  await expect(page.getByTestId('details-container-id')).toHaveText(ids.alpha);

  // THEN all labels expose their full names in the detail panel and only incident edges receive focus.
  await expect.poll(async () => (await readGraphSnapshot(page))?.focusedEdgeInternalIds)
    .toEqual([
      `edge:membership:container:${ids.alpha}->network:${ids.networkA}`,
      `edge:namespace_share:container:${ids.edgeNamespace}->container:${ids.alpha}`,
    ].sort());
  const after = await readGraphSnapshot(page);
  if (!after) throw new Error('graph bridge is unavailable after selection');
  expect(after.highlightedEdgeInternalIds).toContain(`edge:membership:container:${ids.alpha}->network:${ids.networkA}`);

  await page.getByTestId(`node-select-container-${ids.bravo}`).click();
  await expect(page.getByRole('heading', { name: 'frontapp--abcdefghijkBzzzzzzzz' })).toBeVisible();
  await expect(page.getByTestId('details-container-id')).toHaveText(ids.bravo);
});
