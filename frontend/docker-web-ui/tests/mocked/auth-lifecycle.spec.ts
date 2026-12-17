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
