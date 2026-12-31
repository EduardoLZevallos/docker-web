import { expect, test } from '@playwright/test';

const observedAt = '2026-12-31T12:34:56Z';
const topology = {
  containers: [], networks: [], edges: [], proxy_routes: [],
  proxy_route_sources: [{
    engine_id: 'local', provider: 'nginx_proxy_manager', proxy_id: 'npm-main',
    source: 'Nginx Proxy Manager config directory (npm-main)', state: 'fresh',
    observed_at: observedAt, files_seen: 3, files_skipped: 2,
    diagnostic: 'Some rendered proxy files were skipped because their routing is unsupported.',
  }],
  timestamp: observedAt,
};

test('npm_directory_source_coverage_and_scan_time_are_visible', async ({ page }) => {
  // GIVEN a completed NPM directory scan with skipped candidates
  await page.route('**/api/**', async (route) => {
    const pathname = new URL(route.request().url()).pathname;
    if (pathname === '/api/auth/status') {
      await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ enabled: false, authenticated: true }) });
    } else if (pathname === '/api/config') {
      await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ theme: 'light', demo_mode: false }) });
    } else if (pathname === '/api/topology') {
      await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(topology) });
    } else {
      await route.abort();
    }
  });

  // WHEN the route source panel renders the source status
  await page.goto('/');
  const source = page.getByRole('list', { name: 'Route sources' });
  await expect(source).toContainText('Nginx Proxy Manager config directory (npm-main)');

  // THEN the scan time and explicit skipped coverage are visible to the operator
  await expect(source).toContainText('3 candidate files, 2 skipped');
  await expect(source).toContainText('Some rendered proxy files were skipped because their routing is unsupported.');
  await expect(source.locator('time')).toHaveAttribute('datetime', observedAt);
});
