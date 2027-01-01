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
  test('project_logs_history_merges_sources_and_supports_local_search', async ({ page, docker }) => {
    // GIVEN two real containers carrying the same Compose project and different services.
    const project = `project-logs-${Date.now()}`;
    await docker.createContainer('project-logs-api', { composeProject: project, composeService: 'api', command: ['sh', '-c', 'echo project-api-marker; sleep 3600'] });
    const db = await docker.createContainer('project-logs-db', { composeProject: project, composeService: 'db', command: ['sh', '-c', 'echo project-db-marker; sleep 3600'] });

    // WHEN the Compose project is selected and its project history is opened.
    await openApp(page);
    await page.getByTestId('project-filter').selectOption({ label: project });
    await page.getByRole('button', { name: new RegExp(`Project logs for ${project}`) }).click();
    const viewer = page.getByTestId('project-logs');
    await expect(viewer).toContainText('project-api-marker');
    await expect(viewer).toContainText('project-db-marker');

    // THEN source outcomes and local literal search work without changing the scoped viewer.
    await viewer.getByLabel('Search').fill('project-db-marker');
    await expect(viewer).toContainText('project-db-marker');
    await expect(viewer).not.toContainText('project-api-marker');
    await expect(viewer.getByText(/History · no live session/)).toBeVisible();

    // WHEN a previously selected source disappears before refreshing history.
    await viewer.getByLabel('Search').clear();
    const source = viewer.getByRole('combobox', { name: 'Source', exact: true });
    await source.selectOption(db.id);
    await expect(source).toHaveValue(db.id);
    docker.removeContainer(db);
    await viewer.getByRole('button', { name: 'Refresh history' }).click();

    // THEN the source filter falls back to all remaining sources.
    await expect(source).toHaveValue('');
    await expect(viewer).toContainText('project-api-marker');
  });

  test('project_logs_follow_keeps_scope_and_shows_live_source_session', async ({ page, docker }) => {
    // GIVEN a running Compose service that emits a source-specific live marker.
    const project = `project-follow-${Date.now()}`;
    const otherProject = `project-other-${Date.now()}`;
    const source = await docker.createContainer('project-follow-api', { composeProject: project, composeService: 'api', command: ['sh', '-c', 'while true; do echo project-live-marker; sleep 0.2; done'] });
    await docker.createContainer('project-follow-other', { composeProject: otherProject, composeService: 'worker', command: ['sh', '-c', 'echo other-scope-marker; sleep 3600'] });

    // WHEN project logs are opened and follow is restarted for that scope.
    await openApp(page);
    await page.getByTestId('project-filter').selectOption({ label: project });
    await page.getByRole('button', { name: new RegExp(`Project logs for ${project}`) }).click();
    const viewer = page.getByTestId('project-logs');
    await viewer.getByRole('button', { name: 'Start follow' }).click();
    const firstFollow = viewer.getByRole('region', { name: 'Live follow session 1' });
    await expect(firstFollow).toContainText('project-live-marker');

    // THEN live rows retain their Engine/project source labels, session boundary, and selected scope.
    await expect(firstFollow).toContainText(`api · ${source.name}`);
    await page.getByTestId('project-filter').selectOption({ label: otherProject });
    await expect(viewer).toContainText(`Engine local`);
    await expect(viewer).toContainText(project);
    await expect(viewer).not.toContainText('other-scope-marker');
    await viewer.getByRole('button', { name: 'Stop follow' }).click();
    await viewer.getByRole('button', { name: 'Restart follow' }).click();
    const secondFollow = viewer.getByRole('region', { name: 'Live follow session 2' });
    await expect(secondFollow).toContainText('project-live-marker');
    await expect(firstFollow).toContainText('project-live-marker');

    // WHEN a subsequent stream delivers an older timestamp after a newer event.
    await viewer.getByRole('button', { name: 'Stop follow' }).click();
    const line = { type: 'line', container_id: source.id, stream: 'stdout', truncated: false };
    await page.route('**/api/project-logs/stream?*', async (route) => {
      const frames = [
        { type: 'start', engine_id: 'local', project, sources: [{ container_id: source.id, container_name: source.name, service: 'api' }] },
        { ...line, sequence: 0, timestamp: '2026-12-31T07:00:01Z', line: 'newer-line', late: false },
        { ...line, sequence: 1, timestamp: '2026-12-31T07:00:00Z', line: 'delayed-line', late: true, truncated: true },
        { type: 'end', reason: 'all_sources_closed' },
      ];
      await route.fulfill({ contentType: 'application/x-ndjson', body: `${frames.map((frame) => JSON.stringify(frame)).join('\n')}\n` });
    });
    await viewer.getByRole('button', { name: 'Restart follow' }).click();

    // THEN the delayed line is labeled and searchable within its own follow session.
    const thirdFollow = viewer.getByRole('region', { name: 'Live follow session 3' });
    const delayed = thirdFollow.getByRole('listitem').filter({ hasText: 'delayed-line' });
    await expect(delayed.getByText('late', { exact: true })).toBeVisible();
    await expect(delayed.getByText('truncated', { exact: true })).toBeVisible();
    await viewer.getByLabel('Search').fill('DELAYED-LINE');
    await expect(thirdFollow).toContainText('delayed-line');
    await expect(thirdFollow).not.toContainText('newer-line');
    await expect(viewer.getByText('History · no live session')).toBeVisible();
  });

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

  test('container_logs_live_burst_retains_recent_lines_and_allows_scroll_navigation', async ({
    page, docker, e2eEnvironment,
  }) => {
    // GIVEN a container with scrollable history and a burst released by a trigger file
    const burst = [
      'seq 1 80',
      'echo history-ready',
      'while [ ! -f /tmp/log-burst ]; do sleep 0.1; done',
      'seq 1 1400 | sed "s/^/burst-/"',
      'awk \'BEGIN { printf "stderr-marker "; for (i=0; i<8177; i++) printf "a"; print "猫" }\' >&2',
      'echo burst-end',
      'sleep 3600',
    ].join('; ');
    const container = await docker.createContainer('logs-burst', { command: ['sh', '-c', burst] });
    await waitForContainerOutput(e2eEnvironment, container.id, 'history-ready');
    await openApp(page);
    await openContainerLogs(page, container.id);

    // WHEN the viewer is scrolled back and the user jumps to the current output
    const list = page.getByTestId('container-logs-list');
    await expect(list).toContainText('history-ready');
    const scroll = page.getByRole('region', { name: 'Container log output' });
    await scroll.evaluate((element) => { element.scrollTop = 0; });
    const jump = page.getByRole('button', { name: 'Jump to latest' });
    await expect(jump).toBeVisible();
    await jump.click();
    await expect(jump).toBeHidden();

    // WHEN the container emits a large burst while following
    await page.getByTestId('container-logs-follow-toggle').click();
    await expect(page.getByTestId('container-logs-status')).toContainText('Following');
    innerDocker(e2eEnvironment, ['exec', container.id, 'touch', '/tmp/log-burst']);

    // THEN older lines are evicted and the long stderr line remains visibly truncated
    await expect(list).toContainText('burst-end');
    await expect(list).not.toContainText('history-ready');
    expect(await list.getByTestId('container-log-line').count()).toBeLessThanOrEqual(1000);
    await expect(page.getByTestId('container-logs-dropped')).toBeVisible();
    const stderr = list.getByTestId('container-log-line').filter({ hasText: 'stderr-marker' });
    await expect(stderr).toHaveAttribute('data-stream', 'stderr');
    await expect(stderr.getByTestId('container-logs-line-truncated')).toBeVisible();
  });

  test('container_logs_disconnected_requests_can_retry_and_idle_follow_closes_on_exit', async ({
    page, docker, e2eEnvironment,
  }) => {
    // GIVEN an idle Docker container and a one-time network failure for history and follow
    const container = await docker.createContainer('logs-retry', {
      command: ['sh', '-c', 'sleep 3600'],
    });
    const historyRoute = `**/api/containers/${container.id}/logs?*`;
    const streamRoute = `**/api/containers/${container.id}/logs/stream?*`;
    await page.route(historyRoute, (route) => route.abort(), { times: 1 });
    await page.route(streamRoute, (route) => route.abort(), { times: 1 });
    await openApp(page);
    await openContainerLogs(page, container.id);

    // WHEN the errors are retried, history and a heartbeat are read from the real backend
    const error = page.getByTestId('container-logs-error');
    const retry = error.getByRole('button', { name: 'Retry', exact: true });
    await expect(error).toBeVisible();
    await retry.click();
    await expect(page.getByTestId('container-logs-empty')).toBeVisible();
    const follow = page.getByTestId('container-logs-follow-toggle');
    await follow.click();
    await expect(follow).toHaveText('Retry follow');
    await retry.click();
    await expect(page.getByTestId('container-logs-status')).toHaveText(
      'Following. Waiting for new output.', { timeout: 22_000 },
    );

    // THEN stopping the selected container ends follow while keeping history accessible
    innerDocker(e2eEnvironment, ['kill', container.id]);
    await expect(follow).toBeDisabled();
    await expect(page.getByTestId('container-logs-follow-disabled')).toBeVisible();
    await expect(page.getByTestId('container-logs-empty')).toBeVisible();
  });
});
