import { expect, test } from './support/test';
import { expectNoHorizontalOverflow, openApp } from './support/ui';

test.describe('network subnet overlap details', () => {
  test('shows_and_navigates_real_overlapping_local_and_swarm_cidrs', async ({ page, docker }) => {
    // GIVEN an isolated daemon where Docker permits the same CIDR across local and swarm IPAM
    const subnet = '10.245.0.0/24';
    const local = await docker.createNetwork('overlap-local', { subnet });
    docker.initializeSwarm();
    const global = await docker.createNetwork('overlap-global', { driver: 'overlay', subnet });
    const localInspect = docker.inspectNetwork(local.id);
    const globalInspect = docker.inspectNetwork(global.id);
    expect(localInspect.Scope).toBe('local');
    expect(globalInspect.Scope).toBe('swarm');
    expect(localInspect.IPAM?.Config?.map((config) => config.Subnet)).toContain(subnet);
    expect(globalInspect.IPAM?.Config?.map((config) => config.Subnet)).toContain(subnet);

    // WHEN the topology is loaded and a network is selected
    await openApp(page);
    await expect(page.getByTestId('overlap-panel')).toHaveCount(0);
    await expect(page.getByTestId('details-network-overlaps')).toHaveCount(0);
    const networkFilter = page.getByTestId('network-filter');
    await networkFilter.selectOption(local.id);
    await page.getByTestId(`node-select-network-${local.id}`).click();

    // THEN the affected network shows the counterpart and shared CIDR, with selection navigation
    const overlap = page.getByTestId('details-network-overlaps');
    await expect(overlap).toContainText(global.name);
    await expect(overlap).toContainText(subnet);
    await expect(overlap).toContainText('does not indicate a routing or reachability problem');

    await overlap.getByRole('button', { name: global.name, exact: true }).click();
    await expect(networkFilter).toHaveValue(local.id);
    await expect(page.getByTestId('details-network-id')).toHaveText(global.id);
    await expect(page.getByTestId(`node-select-network-${global.id}`)).toHaveAttribute('aria-pressed', 'true');

    // The selected network and graph remain usable on narrow screens.
    await page.setViewportSize({ width: 390, height: 844 });
    await expectNoHorizontalOverflow(page);
    await expect(page.getByTestId('topology-graph')).toBeVisible();
  });

  test('shows_no_overlap_for_adjacent_real_docker_cidrs', async ({ page, docker }) => {
    // GIVEN two networks with adjacent CIDRs reported by the isolated daemon
    const alpha = await docker.createNetwork('overlap-alpha', { subnet: '10.42.0.0/24' });
    const beta = await docker.createNetwork('overlap-beta', { subnet: '10.42.1.0/24' });

    // WHEN the topology is loaded and the neighboring networks are inspected
    await openApp(page);

    // THEN each network reports its CIDR without showing overlap details
    for (const [network, cidr] of [[alpha, '10.42.0.0/24'], [beta, '10.42.1.0/24']] as const) {
      await page.getByTestId(`node-select-network-${network.id}`).click();
      await expect(page.getByTestId('details-network-id')).toHaveText(network.id);
      await expect(page.getByTestId('details-network-cidrs')).toContainText(cidr);
      await expect(page.getByTestId('details-network-overlaps')).toHaveCount(0);
    }
  });
});
