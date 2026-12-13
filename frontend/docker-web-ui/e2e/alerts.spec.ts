import type { APIRequestContext } from '@playwright/test';
import { parse } from 'valibot';
import { alertsSchema } from '../src/apiSchemas';
import { innerDocker } from './support/docker';
import { expect, test } from './support/test';

async function readAlerts(request: APIRequestContext, origin: string) {
  const response = await request.get(new URL('/api/alerts', origin).href);
  expect(response.ok()).toBe(true);
  return parse(alertsSchema, await response.json());
}

test('alerts_incident_without_browser_shares_one_alert_and_links_to_recovered_container', async ({
  baseURL, browser, docker, e2eEnvironment, page, request,
}) => {
  // GIVEN a running backend with a baseline and no browser viewing the alerts
  const backend = e2eEnvironment.backendUrl;
  await expect.poll(async () => (await readAlerts(request, backend)).observed_at).not.toBeNull();
  const container = await docker.createContainer('alerts-health', {
    healthCheck: { command: 'test -f /tmp/healthy', interval: '1s', retries: 1 },
  });
  const readIncident = async (client: APIRequestContext, origin: string) =>
    (await readAlerts(client, origin)).alerts.filter((alert) => alert.resource_id === container.id);
  await expect.poll(async () => (await readIncident(request, backend)).map((alert) => alert.status), {
    timeout: 25_000,
  }).toEqual(['active']);
  const [incident] = await readIncident(request, backend);
  expect(incident).toMatchObject({
    condition: 'container_unhealthy', resource_name: container.name, baseline: false,
  });
  expect(Number.isNaN(Date.parse(incident.first_seen))).toBe(false);

  // WHEN two independent browser sessions open and one follows the alert through a search filter
  const other = await browser.newPage({ baseURL });
  try {
    await Promise.all([page.goto('/'), other.goto('/')]);
    const firstRow = page.getByTestId('alerts-panel').getByRole('listitem').filter({ hasText: container.name });
    const otherRow = other.getByTestId('alerts-panel').getByRole('listitem').filter({ hasText: container.name });
    await expect(firstRow.getByText('Container is unhealthy')).toBeVisible();
    await expect(otherRow.getByText('Container is unhealthy')).toBeVisible();
    for (const client of [page, other]) {
      expect(await readIncident(client.request, client.url())).toEqual([incident]);
    }

    await page.getByRole('button', { name: 'Table', exact: true }).click();
    const inventory = page.getByRole('table', { name: 'Container inventory' });
    const containerButton = inventory.getByRole('button', { name: container.name });
    await expect(containerButton).toBeVisible();
    const search = page.getByTestId('search-input');
    await search.fill('hide-alert-resource-from-inventory');
    await expect(containerButton).toHaveCount(0);
    await firstRow.getByRole('button', { name: `Show ${container.name} in topology` }).click();

    // THEN the shortcut reveals the container and the same alert resolves in both sessions
    await expect(search).toHaveValue('');
    await expect(page.getByTestId('details-container-id')).toHaveText(container.id);
    await expect(firstRow.locator('time')).toHaveAttribute('datetime', incident.first_seen);
    innerDocker(docker.env, ['exec', container.id, 'touch', '/tmp/healthy']);
    await Promise.all([firstRow, otherRow].map(async (row) => {
      await expect(row.getByText('resolved', { exact: true })).toBeVisible({ timeout: 35_000 });
      await expect(row).toHaveCount(1);
    }));
    const [resolved] = await readIncident(page.request, page.url());
    expect(resolved).toMatchObject({ id: incident.id, first_seen: incident.first_seen, resolution: 'recovered' });
    expect(Date.parse(resolved.resolved_at ?? '')).toBeGreaterThanOrEqual(Date.parse(incident.first_seen));
  } finally {
    await other.close();
  }
});
