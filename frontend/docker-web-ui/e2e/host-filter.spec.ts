import { expect, test } from './support/test';
import { runDocker } from './support/docker';
import { listButton, openApp, readGraphSnapshot } from './support/ui';
import { rename, writeFile } from 'node:fs/promises';

test('real_backend_host_filter_selects_one_configured_docker_engine', async ({ page, docker }) => {
  test.skip(process.env.E2E_HOST_MODE !== 'multi', 'requires the two-engine backend fixture');
  const betaDocker = docker.env.secondDockerHost;
  if (!betaDocker) throw new Error('multi-host browser fixture requires the beta Docker socket');

  // GIVEN each isolated Docker engine has a real fixture with names duplicated across hosts.
  const suffix = docker.env.runId.replace(/[^a-zA-Z0-9]/g, '').slice(-12);
  const networkName = `host-filter-network-${suffix}`;
  const containerName = `host-filter-container-${suffix}`;
  const alphaNetwork = await docker.createNetwork(networkName);
  const alphaContainer = await docker.createContainer(containerName, {
    networks: [alphaNetwork.name],
  });
  const alphaNetworkNodeId = `alpha:${alphaNetwork.id}`;
  const alphaContainerNodeId = `alpha:${alphaContainer.id}`;
  const betaNetwork = alphaNetwork.name;
  const betaContainer = alphaContainer.name;
  let betaNetworkId = '';
  let betaContainerId = '';

  try {
    runDocker(betaDocker, ['pull', 'alpine:3.20']);
    betaNetworkId = runDocker(betaDocker, [
      'network', 'create', '--label', `${docker.env.runLabel}=${docker.env.runId}`, betaNetwork,
    ]);
    betaContainerId = runDocker(betaDocker, [
      'run', '-d', '--name', betaContainer, '--network', betaNetwork,
      '--label', `${docker.env.runLabel}=${docker.env.runId}`, 'alpine:3.20', 'sh', '-c', 'echo beta-log-marker; sleep 3600',
    ]);
    const betaNetworkNodeId = `beta:${betaNetworkId}`;
    const betaContainerNodeId = `beta:${betaContainerId}`;

    // GIVEN one detached Alpha observation in the same-engine snapshot fixture.
    const listenerPath = process.env.E2E_HOST_LISTENER_SNAPSHOT_FILE;
    if (!listenerPath) throw new Error('host listener snapshot fixture path is missing');
    const listenerNow = new Date().toISOString();
    const nextListenerPath = `${listenerPath}.next`;
    await writeFile(nextListenerPath, JSON.stringify({
      schema_version: 1,
      engine_id: 'alpha',
      generated_at: listenerNow,
      status: 'available',
      listeners: [{
        container_id: null,
        container_started_at: null,
        pid: 119,
        process_started_at: listenerNow,
        namespace_id: 'net:[4026535001]',
        protocol: 'udp',
        address: '::1',
        address_family: 'ipv6',
        port: 47001,
        socket_state: 'udp_bound',
      }],
    }));
    await rename(nextListenerPath, listenerPath);

    await openApp(page);
    const hostFilter = page.getByTestId('host-filter');
    await expect(hostFilter).toBeVisible();
    await expect(hostFilter.locator('option')).toHaveCount(3);

    // WHEN the combined two-host inventory is shown in table view.
    await page.getByRole('button', { name: 'Table', exact: true }).click();
    const containerTable = page.getByRole('table', { name: 'Container inventory' });
    const alphaContainerRow = containerTable
      .getByRole('button', { name: `Select container ${alphaContainer.name} on Alpha` })
      .locator('xpath=ancestor::tr');
    const betaContainerRow = containerTable
      .getByRole('button', { name: `Select container ${alphaContainer.name} on Beta` })
      .locator('xpath=ancestor::tr');
    await expect(alphaContainerRow.getByRole('cell').first()).toHaveText('Alpha');
    await expect(betaContainerRow.getByRole('cell').first()).toHaveText('Beta');
    const betaMetricsPath = `/api/engines/beta/containers/${betaContainerId}/metrics`;
    const betaMetricsResponse = page.waitForResponse((response) =>
      new URL(response.url()).pathname === betaMetricsPath && response.ok(),
    );
    await betaContainerRow.getByRole('button', { name: `Select container ${alphaContainer.name} on Beta` }).click();
    const betaMetrics = await (await betaMetricsResponse).json();
    expect(betaMetrics).toMatchObject({
      engine_id: 'beta', container_id: betaContainerId, status: 'available',
    });
    await expect(page.getByTestId('details-container-host')).toHaveText('Beta');

    // WHEN the log history is opened for a container on the second Docker engine.
    await page.getByTestId('container-logs-toggle').click();
    // THEN the selected engine supplies the log output even when the names match.
    await expect(page.getByTestId('container-logs-list')).toContainText('beta-log-marker');
    await page.getByTestId('container-logs-toggle').click();
    await page.getByRole('button', { name: 'Graph', exact: true }).click();

    const combined = await readGraphSnapshot(page);
    if (!combined) throw new Error('graph snapshot unavailable for both engines');
    const alphaNodes = combined.nodes.filter((node) => node.rawId.startsWith('alpha:'));
    const betaNodes = combined.nodes.filter((node) => node.rawId.startsWith('beta:'));
    expect(alphaNodes.length).toBeGreaterThan(0);
    expect(betaNodes.length).toBeGreaterThan(0);
    expect(Math.max(...alphaNodes.map((node) => node.modelPosition.y)))
      .toBeLessThan(Math.min(...betaNodes.map((node) => node.modelPosition.y)));

    // WHEN beta is selected.
    await hostFilter.selectOption('beta');
    await expect.poll(async () => (await readGraphSnapshot(page))?.nodes.map((node) => node.rawId))
      .toContain(betaContainerNodeId);
    await expect.poll(async () => (await readGraphSnapshot(page))?.nodes.map((node) => node.rawId))
      .toContain(betaNetworkNodeId);
    await expect.poll(async () => (await readGraphSnapshot(page))?.nodes.map((node) => node.rawId))
      .not.toContain(alphaContainerNodeId);
    await expect.poll(async () => (await readGraphSnapshot(page))?.nodes.map((node) => node.rawId))
      .not.toContain(alphaNetworkNodeId);
    await expect(page.getByTestId('host-listener-exposure-view')).toHaveCount(0);

    // THEN selecting alpha exposes only alpha's independent fixtures.
    await hostFilter.selectOption('alpha');
    await expect.poll(async () => (await readGraphSnapshot(page))?.nodes.map((node) => node.rawId))
      .toContain(alphaContainerNodeId);
    await expect.poll(async () => (await readGraphSnapshot(page))?.nodes.map((node) => node.rawId))
      .toContain(alphaNetworkNodeId);
    await expect.poll(async () => (await readGraphSnapshot(page))?.nodes.map((node) => node.rawId))
      .not.toContain(betaContainerNodeId);
    await expect.poll(async () => (await readGraphSnapshot(page))?.nodes.map((node) => node.rawId))
      .not.toContain(betaNetworkNodeId);
    await expect(page.getByTestId('host-listener-exposure-view')).toContainText('47001');

    // WHEN the host-only filter is cleared.
    await expect(page.getByTestId('filter-reset')).toBeVisible();
    await page.getByTestId('filter-reset').click();
    await expect(hostFilter).toHaveValue('');
    await expect.poll(async () => (await readGraphSnapshot(page))?.nodes.map((node) => node.rawId))
      .toContain(betaContainerNodeId);
    await hostFilter.selectOption('beta');
    const canvas = page.getByTestId('topology-graph');
    await canvas.scrollIntoViewIfNeeded();
    const bounds = await canvas.boundingBox();
    if (!bounds) throw new Error('graph canvas has no bounds');
    const beforePan = await readGraphSnapshot(page);
    if (!beforePan) throw new Error('graph snapshot unavailable before pan');
    await page.mouse.move(bounds.x + 8, bounds.y + 8);
    await page.mouse.down();
    await page.mouse.move(bounds.x + 88, bounds.y + 58, { steps: 4 });
    await page.mouse.up();
    const panned = await readGraphSnapshot(page);
    if (!panned) throw new Error('graph snapshot unavailable after pan');
    expect(panned.pan).not.toEqual(beforePan.pan);

    // THEN changing hosts refits the visible graph and either host can be selected.
    await hostFilter.selectOption('alpha');
    await expect.poll(async () => (await readGraphSnapshot(page))?.nodes.map((node) => node.rawId))
      .toContain(alphaContainerNodeId);
    const alphaFit = await readGraphSnapshot(page);
    if (!alphaFit) throw new Error('graph snapshot unavailable after host switch');
    expect(alphaFit.pan).not.toEqual(panned.pan);
    await hostFilter.selectOption('beta');
    await listButton(page, 'container', betaContainerNodeId).click();
    await expect(page.getByTestId('details-container-host')).toHaveText('Beta');
    await page.getByTestId('filter-reset').click();
    await expect(hostFilter).toHaveValue('');
  } finally {
    if (betaContainerId) runDocker(betaDocker, ['rm', '-f', betaContainerId]);
    if (betaNetworkId) runDocker(betaDocker, ['network', 'rm', betaNetworkId]);
  }
});
