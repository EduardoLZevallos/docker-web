import { expect, test, type Page } from '@playwright/test';
import type { InferInput } from 'valibot';
import type { topologySchema } from '../../src/apiSchemas';

const CONTAINER_ID = '1'.repeat(64);
const NETWORK_ID = 'a'.repeat(64);
const INITIAL_TIMESTAMP = '2026-12-06T12:00:00.000Z';

const topology: InferInput<typeof topologySchema> = {
  containers: [
    {
      id: CONTAINER_ID,
      name: 'mock-logs-container',
      image: 'alpine:3.20',
      status: 'Up 1 minute',
      state: 'running',
      created: 1_700_000_000,
      ports: [],
      networks: {
        'mock-logs': {
          network_id: NETWORK_ID,
          ipv4_address: '10.0.0.2',
          ipv6_address: null,
          ip_address: '10.0.0.2',
          mac_address: '02:42:0a:00:00:02',
        },
      },
    },
  ],
  networks: [
    {
      id: NETWORK_ID,
      name: 'mock-logs',
      driver: 'bridge',
      scope: 'local',
      subnet: '10.0.0.0/24',
      ipam_configs: [{ subnet: '10.0.0.0/24', gateway: '10.0.0.1' }],
      internal: false,
      containers: [],
    },
  ],
  edges: [{ source: CONTAINER_ID, target: NETWORK_ID }],
  timestamp: '2026-12-06T12:00:00Z',
};

interface MockStreamResponse {
  status: number;
  contentType: string;
  body: string;
}

async function mockLogsApi(
  page: Page,
  stream: MockStreamResponse,
): Promise<void> {
  await page.route('**/api/**', async (route) => {
    const pathname = new URL(route.request().url()).pathname;
    if (pathname === '/api/auth/status') {
      await route.fulfill({ json: { enabled: false, authenticated: true } });
      return;
    }
    if (pathname === '/api/config') {
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          theme: 'light',
          demo_mode: false,
          discovery_interval: 30,
        }),
      });
      return;
    }
    if (pathname === '/api/topology') {
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify(topology),
      });
      return;
    }
    if (pathname === `/api/containers/${CONTAINER_ID}/logs`) {
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          container_id: CONTAINER_ID,
          entries: [
            {
              timestamp: INITIAL_TIMESTAMP,
              stream: 'stdout',
              line: 'initial-marker',
              truncated: false,
            },
          ],
          truncated: false,
          fetched_at: INITIAL_TIMESTAMP,
        }),
      });
      return;
    }
    if (pathname === `/api/containers/${CONTAINER_ID}/logs/stream`) {
      await route.fulfill(stream);
      return;
    }
    await route.abort();
  });
}

async function openLogs(page: Page): Promise<void> {
  await page.goto('/');
  const containerButton = page.getByTestId(
    `node-select-container-${CONTAINER_ID}`,
  );
  await expect(containerButton).toBeVisible();
  await containerButton.click();
  await page.getByTestId('container-logs-toggle').click();
  await expect(page.getByTestId('container-logs-list')).toContainText(
    'initial-marker',
  );
}

test.describe('mocked live container logs', () => {
  test('container_logs_noisy_follow_is_bounded_and_reports_dropped_output', async ({
    page,
  }) => {
    // GIVEN a single history entry and a follow stream with a 1500-line burst
    const start = Date.parse(INITIAL_TIMESTAMP);
    const burst = Array.from({ length: 1500 }, (_, index) =>
      JSON.stringify({
        type: 'line',
        timestamp: new Date(start + index).toISOString(),
        stream: 'stdout',
        line: `burst-${index}`,
        truncated: false,
      }),
    );
    await mockLogsApi(page, {
      status: 200,
      contentType: 'application/x-ndjson',
      body: `${burst.join('\n')}\n${JSON.stringify({
        type: 'end',
        reason: 'stream_closed',
      })}\n`,
    });

    // WHEN logs are opened and Follow consumes the whole burst
    await openLogs(page);
    await page.getByTestId('container-logs-follow-toggle').click();
    await expect(page.getByTestId('container-logs-status')).toContainText(
      'The log stream ended.',
    );

    // THEN the rendered list stays bounded and reports dropped output
    const lineCount = await page.getByTestId('container-log-line').count();
    expect(lineCount).toBeGreaterThan(0);
    expect(lineCount).toBeLessThanOrEqual(1000);
    await expect(page.getByTestId('container-logs-dropped')).toBeVisible();
  });

  test('container_logs_follow_rate_limit_error_is_explicit', async ({
    page,
  }) => {
    // GIVEN a follow stream rejected by the too-many-streams rate limit
    await mockLogsApi(page, {
      status: 429,
      contentType: 'application/json',
      body: JSON.stringify({
        error: 'Too many log streams',
        code: 'too_many_streams',
        message: 'Too many concurrent log streams; try again later',
        timestamp: INITIAL_TIMESTAMP,
      }),
    });

    // WHEN Follow is started
    await openLogs(page);
    await page.getByTestId('container-logs-follow-toggle').click();

    // THEN the error is explicit and the control is available for retry
    await expect(page.getByTestId('container-logs-error')).toContainText(
      'Too many log streams are open. Close another viewer and retry.',
    );
    const follow = page.getByTestId('container-logs-follow-toggle');
    await expect(follow).toHaveText('Retry follow');
    await expect(follow).toBeEnabled();
  });
});
