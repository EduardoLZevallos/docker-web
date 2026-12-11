import { expect, test } from './support/test';
import { openAppShell } from './support/ui';

const metricsPath = (id: string) => `/api/engines/default/containers/${id}/metrics`;

test('metrics_selection_switch_cancels_previous_request_and_displays_running_sample', async ({
  page, docker,
}) => {
  // GIVEN a running workload and a stopped container on the isolated Docker engine
  const network = await docker.createNetwork('metrics-net');
  const running = await docker.createContainer('metrics-running', { networks: [network.name] });
  const stopped = await docker.createContainer('metrics-stopped', {
    networks: [network.name], start: false,
  });
  const metricRequests: string[] = [];
  page.on('request', (request) => {
    const path = new URL(request.url()).pathname;
    if (path.endsWith('/metrics')) metricRequests.push(path);
  });
  await openAppShell(page);
  await page.getByRole('button', { name: 'Table', exact: true }).click();
  const inventory = page.getByRole('table', { name: 'Container inventory' });
  const selectRunning = inventory.getByRole('button', { name: running.name });
  const selectStopped = inventory.getByRole('button', { name: stopped.name });
  await expect(selectRunning).toBeVisible();
  await expect(selectStopped).toBeVisible();
  expect(metricRequests).toEqual([]);

  // WHEN the running container's request is held and selection switches to the stopped container
  const held = Promise.withResolvers<void>();
  const release = Promise.withResolvers<void>();
  await page.route(`**${metricsPath(running.id)}`, async (route) => {
    held.resolve();
    await release.promise;
    await route.abort().catch(() => {});
  }, { times: 1 });
  const metrics = page.getByTestId('container-metrics');
  try {
    await selectRunning.click();
    await held.promise;
    const cancelled = page.waitForEvent('requestfailed', (request) =>
      new URL(request.url()).pathname === metricsPath(running.id),
    );
    await selectStopped.click();
    await cancelled;
    await expect(page.getByTestId('details-container-id')).toHaveText(stopped.id);
    await expect(metrics.getByTestId('container-metrics-status')).toContainText(/stopped/i);
    await expect(metrics.locator('time')).toHaveCount(0);
    expect(metricRequests).toEqual([metricsPath(running.id)]);
  } finally {
    release.resolve();
  }

  // THEN a fresh selection renders a real sample for the running container
  const response = page.waitForResponse((candidate) =>
    new URL(candidate.url()).pathname === metricsPath(running.id) && candidate.ok(),
  );
  await selectRunning.click();
  const sample = await (await response).json();
  expect(sample).toMatchObject({ engine_id: 'default', container_id: running.id, status: 'available' });
  for (const value of [sample.cpu_percent, sample.memory_used_bytes, sample.network_rx_bytes, sample.network_tx_bytes]) {
    expect(typeof value).toBe('number');
    expect(value).toBeGreaterThanOrEqual(0);
  }
  expect(Number.isNaN(Date.parse(sample.sampled_at))).toBe(false);
  await expect(page.getByTestId('details-container-id')).toHaveText(running.id);
  await expect(metrics.getByTestId('container-metrics-cpu')).toContainText('%');
  await expect(metrics.getByTestId('container-metrics-memory-used')).toContainText(/bytes|B\b/);
  await expect(metrics.getByTestId('container-metrics-network-rx')).toContainText(/bytes|B\b/);
  await expect(metrics.getByTestId('container-metrics-sampled-at')).toHaveAttribute(
    'datetime', new Date(sample.sampled_at).toISOString(),
  );

  // WHEN a later request returns a stale sample just before its retention deadline
  await selectStopped.click();
  await page.route(`**${metricsPath(running.id)}`, (route) => route.fulfill({
    json: { ...sample, status: 'stale', age_ms: 28_000 },
  }), { times: 1 });
  await selectRunning.click();
  const status = metrics.getByTestId('container-metrics-status');
  await expect(status).toHaveText('Stale sample');
  await expect(metrics.locator('time')).toBeVisible();

  // THEN it expires while the next poll is still scheduled and a fresh poll can recover
  await expect(status).toContainText(/unavailable/i, { timeout: 4_000 });
  await expect(metrics.locator('time')).toHaveCount(0);
  await expect(status).toHaveText('Available');

  // WHEN a subsequent topology refresh reports the engine unavailable
  await page.route('**/api/topology', (route) => route.fulfill({
    status: 503, json: { error: 'Docker connection failed' },
  }));
  await page.getByTestId('refresh-button').click();

  // THEN the last topology remains readable and the previous metrics sample is cleared
  await expect(status).toContainText(/unavailable/i);
  await expect(metrics.locator('time')).toHaveCount(0);
  await expect(selectRunning).toBeVisible();
  await expect(page.getByTestId('details-container-id')).toHaveText(running.id);
});
