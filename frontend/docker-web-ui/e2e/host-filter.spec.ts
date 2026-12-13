import { expect, test } from './support/test';
import { runDocker } from './support/docker';
import { openApp, readGraphSnapshot } from './support/ui';

test('real_backend_host_filter_selects_one_configured_docker_engine', async ({ page, docker }) => {
  test.skip(process.env.E2E_HOST_MODE !== 'multi', 'requires the two-engine backend fixture');
  const betaDocker = docker.env.secondDockerHost;
  if (!betaDocker) throw new Error('multi-host browser fixture requires the beta Docker socket');

  // GIVEN each isolated Docker engine has a real, uniquely named fixture.
  const alphaNetwork = await docker.createNetwork('host-filter-alpha');
  const alphaContainer = await docker.createContainer('host-filter-alpha-container', {
    networks: [alphaNetwork.name],
  });
  const suffix = docker.env.runId.replace(/[^a-zA-Z0-9]/g, '').slice(-12);
  const betaNetwork = `host-filter-beta-${suffix}`;
  const betaContainer = `host-filter-beta-container-${suffix}`;
  let betaNetworkId = '';
  let betaContainerId = '';

  try {
    runDocker(betaDocker, ['pull', 'alpine:3.20']);
    betaNetworkId = runDocker(betaDocker, [
      'network', 'create', '--label', `${docker.env.runLabel}=${docker.env.runId}`, betaNetwork,
    ]);
    betaContainerId = runDocker(betaDocker, [
      'run', '-d', '--name', betaContainer, '--network', betaNetwork,
      '--label', `${docker.env.runLabel}=${docker.env.runId}`, 'alpine:3.20', 'sh', '-c', 'sleep 3600',
    ]);

    await openApp(page);
    const hostFilter = page.getByTestId('host-filter');
    await expect(hostFilter).toBeVisible();
    await expect(hostFilter.locator('option')).toHaveCount(3);

    // WHEN beta is selected.
    await hostFilter.selectOption('beta');
    await expect.poll(async () => (await readGraphSnapshot(page))?.nodes.map((node) => node.rawId))
      .toContain(`beta:${betaContainerId}`);
    await expect.poll(async () => (await readGraphSnapshot(page))?.nodes.map((node) => node.rawId))
      .toContain(`beta:${betaNetworkId}`);
    await expect.poll(async () => (await readGraphSnapshot(page))?.nodes.map((node) => node.rawId))
      .not.toContain(alphaContainer.id);
    await expect.poll(async () => (await readGraphSnapshot(page))?.nodes.map((node) => node.rawId))
      .not.toContain(alphaNetwork.id);

    // THEN selecting alpha exposes only alpha's independent fixtures.
    await hostFilter.selectOption('alpha');
    await expect.poll(async () => (await readGraphSnapshot(page))?.nodes.map((node) => node.rawId))
      .toContain(alphaContainer.id);
    await expect.poll(async () => (await readGraphSnapshot(page))?.nodes.map((node) => node.rawId))
      .toContain(alphaNetwork.id);
    await expect.poll(async () => (await readGraphSnapshot(page))?.nodes.map((node) => node.rawId))
      .not.toContain(`beta:${betaContainerId}`);
    await expect.poll(async () => (await readGraphSnapshot(page))?.nodes.map((node) => node.rawId))
      .not.toContain(`beta:${betaNetworkId}`);
  } finally {
    if (betaContainerId) runDocker(betaDocker, ['rm', '-f', betaContainerId]);
    if (betaNetworkId) runDocker(betaDocker, ['network', 'rm', betaNetworkId]);
  }
});
