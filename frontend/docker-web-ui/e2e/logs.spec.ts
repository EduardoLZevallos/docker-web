import type { Page } from '@playwright/test';
import { expect, test } from './support/test';
import type { E2EEnvironment } from './support/env';
import { innerDocker } from './support/docker';
import { listButton, openApp } from './support/ui';

async function waitForContainerOutput(
  env: E2EEnvironment,
  containerId: string,
  marker: string,
): Promise<void> {
  await expect
    .poll(() => innerDocker(env, ['logs', containerId]), { timeout: 10_000 })
    .toContain(marker);
}

async function openContainerLogs(
  page: Page,
  containerId: string,
): Promise<void> {
  await listButton(page, 'container', containerId).click();
  await expect(page.getByTestId('details-container-id')).toHaveText(containerId);
  await page.getByTestId('container-logs-toggle').click();
  await expect(page.getByTestId('container-logs-panel')).toBeVisible();
}

test.describe('live container logs', () => {
  test('container_logs_view_shows_recent_output_and_timestamps', async ({
    page,
    docker,
    e2eEnvironment,
  }) => {
    // GIVEN a running container that printed distinct marker lines
    const container = await docker.createContainer('logs-history', {
      command: ['sh', '-c', 'echo log-alpha; echo log-beta; sleep 3600'],
    });
    await waitForContainerOutput(e2eEnvironment, container.id, 'log-alpha');
    await waitForContainerOutput(e2eEnvironment, container.id, 'log-beta');

    // WHEN the container is selected from the list and View logs is opened
    await openApp(page);
    await openContainerLogs(page, container.id);

    // THEN both markers, a timestamp, and no error state are shown
    const list = page.getByTestId('container-logs-list');
    await expect(list).toContainText('log-alpha');
    await expect(list).toContainText('log-beta');
    await expect(list.locator('time').first()).toBeVisible();
    await expect(page.getByTestId('container-logs-error')).toHaveCount(0);
  });

  test('container_logs_reopening_after_hidden_output_refreshes_history', async ({
    page,
    docker,
    e2eEnvironment,
  }) => {
    // GIVEN a running container with an initial log marker
    const container = await docker.createContainer('logs-reopen', {
      command: ['sh', '-c', 'echo initial-marker; sleep 3600'],
    });
    await waitForContainerOutput(e2eEnvironment, container.id, 'initial-marker');
    await openApp(page);
    await openContainerLogs(page, container.id);
    const list = page.getByTestId('container-logs-list');
    await expect(list).toContainText('initial-marker');

    // WHEN the viewer is hidden, a marker is written to the same container's stdout, then reopened
    await page.getByTestId('container-logs-toggle').click();
    await expect(page.getByTestId('container-logs-panel')).toHaveCount(0);
    innerDocker(e2eEnvironment, [
      'exec',
      container.id,
      'sh',
      '-c',
      'echo hidden-marker > /proc/1/fd/1',
    ]);
    await waitForContainerOutput(e2eEnvironment, container.id, 'hidden-marker');
    await page.getByTestId('container-logs-toggle').click();
    await expect(page.getByTestId('container-logs-panel')).toBeVisible();

    // THEN refreshed history includes output emitted while the viewer was hidden
    await expect(list).toContainText('hidden-marker');
  });

  test('container_logs_follow_shows_output_emitted_after_follow_starts', async ({
    page,
    docker,
    e2eEnvironment,
  }) => {
    // GIVEN a running container that waits for a trigger file before printing
    const container = await docker.createContainer('logs-follow', {
      command: [
        'sh',
        '-c',
        'echo initial-marker; while [ ! -f /tmp/log-live-trigger ]; do sleep 0.1; done; echo live-marker; sleep 3600',
      ],
    });
    await waitForContainerOutput(e2eEnvironment, container.id, 'initial-marker');

    // WHEN history is opened, Follow is started, and the trigger file is created
    await openApp(page);
    await openContainerLogs(page, container.id);
    const list = page.getByTestId('container-logs-list');
    await expect(list).toContainText('initial-marker');

    const follow = page.getByTestId('container-logs-follow-toggle');
    await follow.click();
    await expect(page.getByTestId('container-logs-status')).toContainText(
      'Following',
    );
    innerDocker(e2eEnvironment, [
      'exec',
      container.id,
      'sh',
      '-c',
      'touch /tmp/log-live-trigger',
    ]);

    // THEN the live marker appears while following, and stopping reports stopped
    await expect(list).toContainText('live-marker');
    await follow.click();
    await expect(page.getByTestId('container-logs-status')).toContainText(
      'Follow stopped.',
    );
    await expect(follow).toHaveText('Follow');
    await expect(follow).toHaveAttribute('aria-pressed', 'false');
  });

  test('container_logs_switching_containers_replaces_previous_output', async ({
    page,
    docker,
    e2eEnvironment,
  }) => {
    // GIVEN two running containers looping over distinct output markers
    const alpha = await docker.createContainer('logs-alpha', {
      command: [
        'sh',
        '-c',
        'i=0; while true; do echo alpha-$i; i=$((i+1)); sleep 0.2; done',
      ],
    });
    const beta = await docker.createContainer('logs-beta', {
      command: [
        'sh',
        '-c',
        'i=0; while true; do echo beta-$i; i=$((i+1)); sleep 0.2; done',
      ],
    });
    await waitForContainerOutput(e2eEnvironment, alpha.id, 'alpha-');
    await waitForContainerOutput(e2eEnvironment, beta.id, 'beta-');

    // WHEN alpha logs are followed and then beta is selected and followed
    await openApp(page);
    await openContainerLogs(page, alpha.id);
    await page.getByTestId('container-logs-follow-toggle').click();
    await expect(page.getByTestId('container-logs-status')).toContainText(
      'Following',
    );
    await expect(page.getByTestId('container-logs-list')).toContainText(
      'alpha-',
    );

    await openContainerLogs(page, beta.id);
    await page.getByTestId('container-logs-follow-toggle').click();
    await expect(page.getByTestId('container-logs-status')).toContainText(
      'Following',
    );

    // THEN beta output replaces alpha output instead of reusing display state
    const list = page.getByTestId('container-logs-list');
    await expect(list).toContainText('beta-');
    await expect(list).not.toContainText('alpha-');
  });

  test('container_logs_unsupported_driver_shows_explicit_state', async ({
    page,
    docker,
  }) => {
    // GIVEN a running container whose logging driver cannot be read
    const container = await docker.createContainer('logs-none-driver', {
      logDriver: 'none',
    });

    // WHEN its logs are opened
    await openApp(page);
    await openContainerLogs(page, container.id);

    // THEN the unsupported-driver error is explicit and Follow is disabled
    await expect(page.getByTestId('container-logs-error')).toContainText(
      'does not support reading logs',
    );
    await expect(page.getByTestId('container-logs-follow-toggle')).toBeDisabled();
  });

  test('container_logs_empty_history_shows_empty_state', async ({
    page,
    docker,
  }) => {
    // GIVEN a running container that prints nothing
    const container = await docker.createContainer('logs-empty', {
      command: ['sh', '-c', 'sleep 3600'],
    });

    // WHEN its logs are opened
    await openApp(page);
    await openContainerLogs(page, container.id);

    // THEN the explicit empty state is shown and Follow remains available
    await expect(page.getByTestId('container-logs-empty')).toHaveText(
      'No recent output.',
    );
    await expect(page.getByTestId('container-logs-follow-toggle')).toBeEnabled();
  });
});
