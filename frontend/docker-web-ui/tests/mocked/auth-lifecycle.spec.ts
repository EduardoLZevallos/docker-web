import { expect, test } from '@playwright/test';

test('sign_out_discards_a_pending_authenticated_status_response', async ({ page }) => {
  // GIVEN an authenticated session and a delayed expiry check
  let statusRequests = 0;
  let releaseStaleStatus: (() => void) | undefined;
  await page.route('**/api/**', async (route) => {
    const path = new URL(route.request().url()).pathname;
    if (path === '/api/auth/status') {
      statusRequests += 1;
      if (statusRequests === 1) {
        await route.fulfill({
          status: 200,
          contentType: 'application/json',
          body: JSON.stringify({ enabled: true, authenticated: true, expires_in_seconds: 0.1 }),
        });
      } else {
        await new Promise<void>((resolve) => { releaseStaleStatus = resolve; });
        await route.fulfill({
          status: 200,
          contentType: 'application/json',
          body: JSON.stringify({ enabled: true, authenticated: true }),
        });
      }
      return;
    }
    if (path === '/api/auth/logout') {
      await route.fulfill({ status: 204 });
      return;
    }
    if (path === '/api/config') {
      await route.fulfill({ status: 200, contentType: 'application/json', body: '{"theme":"light","demo_mode":false}' });
      return;
    }
    if (path === '/api/topology') {
      await route.fulfill({ status: 200, contentType: 'application/json', body: '{"containers":[],"networks":[],"edges":[],"timestamp":"2026-01-01T00:00:00Z"}' });
      return;
    }
    await route.abort();
  });

  await page.goto('/');
  await expect(page.getByRole('button', { name: 'Sign out' })).toBeVisible();
  await expect.poll(() => statusRequests).toBe(2);

  // WHEN the user signs out before that status request resolves
  await page.getByRole('button', { name: 'Sign out' }).click();
  await expect(page.getByLabel('Password')).toBeVisible();
  releaseStaleStatus?.();

  // THEN the stale response cannot restore the authenticated UI
  await expect(page.getByLabel('Password')).toBeVisible();
  await expect(page.getByRole('button', { name: 'Sign out' })).toHaveCount(0);
});

test('alert_poll_401_discards_the_cached_alert_snapshot_and_returns_to_sign_in', async ({ page }) => {
  // GIVEN an authenticated session with one visible alert and live topology responses
  await page.clock.install();
  let alertRequests = 0;
  await page.route('**/api/**', async (route) => {
    const path = new URL(route.request().url()).pathname;
    if (path === '/api/auth/status') {
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({ enabled: true, authenticated: true, expires_in_seconds: 60 }),
      });
      return;
    }
    if (path === '/api/config') {
      await route.fulfill({ status: 200, contentType: 'application/json', body: '{"theme":"light","demo_mode":false}' });
      return;
    }
    if (path === '/api/topology') {
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          containers: [], networks: [], edges: [],
          hosts: [{ id: 'local', name: 'Local', online: true, lan_subnets: [] }],
          timestamp: '2026-01-01T00:00:00Z',
        }),
      });
      return;
    }
    if (path === '/api/alerts') {
      alertRequests += 1;
      if (alertRequests === 1) {
        await route.fulfill({
          status: 200,
          contentType: 'application/json',
          body: JSON.stringify({
            engine_id: 'local', stale: false, observed_at: '2026-01-01T00:00:00Z',
            alerts: [{
              id: 'alert-1', engine_id: 'local', condition: 'engine_unavailable',
              resource_kind: 'engine', resource_id: 'local', resource_name: 'Local Engine',
              status: 'active', first_seen: '2026-01-01T00:00:00Z',
              updated_at: '2026-01-01T00:00:00Z', resolved_at: null,
              resolution: null, baseline: false, stale: false,
            }],
          }),
        });
      } else {
        await route.fulfill({ status: 401, contentType: 'application/json', body: '{"error":"authentication required"}' });
      }
      return;
    }
    await route.abort();
  });

  await page.goto('/');
  await expect(page.getByText('Docker Engine is unavailable')).toBeVisible();

  // WHEN the next periodic alert request reports an expired session
  await page.clock.fastForward(15_000);

  // THEN the cached alert is removed with the protected topology and sign-in is shown
  await expect(page.getByLabel('Password')).toBeVisible();
  await expect(page.getByTestId('alerts-panel')).toHaveCount(0);
  expect(alertRequests).toBe(2);
});
