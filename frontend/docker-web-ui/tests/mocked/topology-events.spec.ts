import { expect, test } from '@playwright/test';

test('topology_event_terminal_stream_error_recovers_and_refreshes_snapshot', async ({ page }) => {
  // GIVEN a signed-in UI whose first event handshake fails and whose reconnect waits for a changed snapshot
  let topologyRequests = 0;
  let eventRequests = 0;
  let releaseReconnect: (() => void) | null = null;
  let enterReconnect: (() => void) | null = null;
  const reconnectGate = new Promise<void>((resolve) => { releaseReconnect = resolve; });
  const reconnectEntered = new Promise<void>((resolve) => { enterReconnect = resolve; });
  let topology: { containers: object[]; networks: object[]; edges: object[]; timestamp: string } = {
    containers: [], networks: [], edges: [], timestamp: new Date().toISOString(),
  };
  await page.route('**/api/**', async (route) => {
    const path = new URL(route.request().url()).pathname;
    if (path === '/api/auth/status') {
      await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ enabled: false, authenticated: true }) });
    } else if (path === '/api/config') {
      await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ theme: 'light', demo_mode: false, discovery_interval: 30 }) });
    } else if (path === '/api/topology') {
      topologyRequests += 1;
      await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(topology) });
    } else if (path === '/api/topology/events') {
      eventRequests += 1;
      if (eventRequests === 1) {
        await route.fulfill({ status: 503, contentType: 'text/plain', body: 'temporarily unavailable' });
      } else {
        enterReconnect?.();
        await reconnectGate;
        await route.fulfill({ status: 200, contentType: 'text/event-stream', body: 'event: invalidate\ndata: {"kind":"reconcile","engine_id":"test","resource_id":null,"reconcile":true}\n\n' });
      }
    } else {
      await route.abort();
    }
  });

  // WHEN the first snapshot loads and the terminal stream error reaches a gated reconnect
  await page.goto('/');
  await expect.poll(() => eventRequests, { timeout: 8_000 }).toBeGreaterThanOrEqual(2);
  await reconnectEntered;

  // GIVEN a topology change made while the stream is unavailable
  const containerId = 'recovered-container-id';
  const networkId = 'recovered-network-id';
  topology = {
    containers: [{
      id: containerId, name: 'event-recovered', image: 'alpine', compose_project: null,
      compose_service: null, status: 'Up 1 second', state: 'running', network_mode: null,
      created: Date.now() / 1000, ports: [],
      networks: { test: { network_id: networkId, ipv4_address: '172.20.0.2', ipv6_address: null, ip_address: '172.20.0.2', mac_address: '02:42:ac:14:00:02' } },
    }],
    networks: [{
      id: networkId, name: 'recovered-network', driver: 'bridge', scope: 'local',
      subnet: null, ipam_configs: null, internal: false, containers: ['event-recovered'],
    }],
    edges: [{ source: containerId, target: networkId, kind: 'membership' }],
    timestamp: new Date().toISOString(),
  };
  releaseReconnect?.();

  // THEN the first successful reconcile fetch renders the missed container
  await expect.poll(() => topologyRequests, { timeout: 5_000 }).toBeGreaterThanOrEqual(2);
  await expect(page.getByTestId(`node-select-container-${containerId}`)).toBeVisible();
});

test('topology_event_burst_during_snapshot_coalesces_to_one_trailing_refresh', async ({ page }) => {
  // GIVEN an old snapshot request deliberately held in flight while an event invalidation arrives
  let topologyRequests = 0;
  let currentTopology: { containers: object[]; networks: object[]; edges: object[]; timestamp: string } = {
    containers: [], networks: [], edges: [], timestamp: new Date().toISOString(),
  };
  let releaseInitialSnapshot: (() => void) | null = null;
  let signalInitialSnapshot: (() => void) | null = null;
  const initialSnapshotGate = new Promise<void>((resolve) => { releaseInitialSnapshot = resolve; });
  const initialSnapshotStarted = new Promise<void>((resolve) => { signalInitialSnapshot = resolve; });
  let signalInvalidation: (() => void) | null = null;
  const invalidationDelivered = new Promise<void>((resolve) => { signalInvalidation = resolve; });
  await page.route('**/api/**', async (route) => {
    const path = new URL(route.request().url()).pathname;
    if (path === '/api/auth/status') {
      await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ enabled: false, authenticated: true }) });
    } else if (path === '/api/config') {
      await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ theme: 'light', demo_mode: false, discovery_interval: 30 }) });
    } else if (path === '/api/topology') {
      topologyRequests += 1;
      const responseTopology = topologyRequests === 1 ? currentTopology : null;
      if (topologyRequests === 1) {
        signalInitialSnapshot?.();
        await initialSnapshotGate;
      }
      await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(responseTopology ?? currentTopology) });
    } else if (path === '/api/topology/events') {
      await initialSnapshotStarted;
      await route.fulfill({ status: 200, contentType: 'text/event-stream', body: 'event: invalidate\ndata: {"kind":"reconcile","engine_id":"test","resource_id":null,"reconcile":true}\n\n' });
      signalInvalidation?.();
    } else await route.abort();
  });

  // WHEN the event arrives during the old request, then topology changes before that response is released
  await page.goto('/');
  await initialSnapshotStarted;
  await invalidationDelivered;
  const containerId = 'trailing-refresh-container';
  currentTopology = {
    containers: [{ id: containerId, name: 'new-after-event', image: 'alpine', compose_project: null, compose_service: null, status: 'Up', state: 'running', network_mode: null, created: 1, ports: [], networks: {} }],
    networks: [], edges: [], timestamp: new Date().toISOString(),
  };
  await page.waitForTimeout(150);
  expect(topologyRequests).toBe(1);
  releaseInitialSnapshot?.();

  // THEN a trailing authoritative snapshot renders the changed topology well before the 30-second poll
  await expect.poll(() => topologyRequests, { timeout: 5_000 }).toBe(2);
  await expect(page.getByTestId(`node-select-container-${containerId}`)).toBeVisible();
  await page.waitForTimeout(500);
  expect(topologyRequests).toBe(2);
});

test('topology_polling_refreshes_when_event_delivery_is_unavailable', async ({ page }) => {
  // GIVEN event delivery is unavailable while the configured fallback cadence is one second
  let topologyRequests = 0;
  await page.route('**/api/**', async (route) => {
    const path = new URL(route.request().url()).pathname;
    if (path === '/api/auth/status') {
      await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ enabled: false, authenticated: true }) });
    } else if (path === '/api/config') {
      await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ theme: 'light', demo_mode: false, discovery_interval: 1 }) });
    } else if (path === '/api/topology') {
      topologyRequests += 1;
      await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ containers: [], networks: [], edges: [], timestamp: new Date().toISOString() }) });
    } else if (path === '/api/topology/events') {
      await route.abort();
    } else await route.abort();
  });

  // WHEN event delivery remains unavailable longer than the fallback interval
  await page.goto('/');
  await expect.poll(() => topologyRequests, { timeout: 5_000 }).toBeGreaterThanOrEqual(2);

  // THEN polling refreshes authoritative topology without an event or manual action
  expect(topologyRequests).toBeGreaterThanOrEqual(2);
});
