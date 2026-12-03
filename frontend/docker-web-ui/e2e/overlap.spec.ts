import { expect, test } from './support/test';
import { expectNoHorizontalOverflow, openApp } from './support/ui';

test.describe('Docker-reported subnet overlap panel', () => {
  test('finds_and_selects_overlapping_local_and_swarm_cidrs_from_docker', async ({
    page,
    docker,
  }) => {
    // GIVEN a private daemon with the same CIDR in Docker's local and global IPAM spaces
    const subnet = '10.245.0.0/24';
    const local = await docker.createNetwork('overlap-local', { subnet });
    docker.initializeSwarm();
    const global = await docker.createNetwork('overlap-global', {
      driver: 'overlay',
      subnet,
    });
    const localInspect = docker.inspectNetwork(local.id);
    const globalInspect = docker.inspectNetwork(global.id);
    expect(localInspect.Scope).toBe('local');
    expect(globalInspect.Scope).toBe('swarm');
    expect(localInspect.IPAM?.Config?.map((config) => config.Subnet)).toContain(subnet);
    expect(globalInspect.IPAM?.Config?.map((config) => config.Subnet)).toContain(subnet);

    // WHEN the real backend reports the isolated daemon's topology
    await openApp(page);
    const panel = page.getByTestId('overlap-panel');
    await expect(panel).toBeVisible();
    await expect(panel).toHaveAttribute('data-finding-count', '1');
    await expect(page.getByTestId('overlap-badge')).toHaveText('Overlap found');
    await page.getByTestId('overlap-toggle').click();

    // THEN the real CIDR pair is shown and selecting it clears filters and opens details
    const finding = page.getByTestId('overlap-finding');
    await expect(finding).toHaveAttribute('data-relation', 'equal');
    await expect(finding).toContainText(local.name);
    await expect(finding).toContainText(global.name);
    await expect(finding).toContainText(subnet);

    await page.getByTestId('search-input').fill('no-network-can-match-this');
    await page.getByTestId('network-filter').selectOption(local.id);
    await page.getByTestId('published-filter').check();
    await finding.locator(`[data-network-id="${global.id}"]`).click();

    await expect(page.getByTestId('search-input')).toHaveValue('');
    await expect(page.getByTestId('network-filter')).toHaveValue('');
    await expect(page.getByTestId('published-filter')).not.toBeChecked();
    await expect(page.getByTestId('details-network-id')).toHaveText(global.id);
    await expect(page.getByTestId(`node-select-network-${global.id}`)).toHaveAttribute(
      'aria-pressed',
      'true',
    );
  });

  test('shows no false overlap findings for distinct adjacent real Docker CIDRs', async ({
    page,
    docker,
  }) => {
    await docker.createNetwork('overlap-alpha', {
      subnets: ['10.42.0.0/24'],
    });
    await docker.createNetwork('overlap-beta', {
      subnets: ['10.42.1.0/24'],
    });

    await openApp(page);

    const panel = page.getByTestId('overlap-panel');
    await expect(panel).toBeVisible();
    await expect(panel).toHaveAttribute('data-finding-count', '0');
    await expect(page.getByTestId('overlap-badge')).toHaveText('No overlaps');
    await expect(page.getByTestId('overlap-summary')).toContainText(
      'No overlapping Docker-reported CIDRs',
    );

    await page.getByTestId('overlap-toggle').click();
    await expect(page.getByTestId('overlap-empty')).toBeVisible();
    await expect(page.getByTestId('overlap-note')).toContainText(
      'Adjacent CIDRs are not overlaps',
    );
    await expect(page.getByTestId('overlap-note')).toContainText(
      'does not prove routing, reachability, or traffic',
    );

    await page.setViewportSize({ width: 390, height: 844 });
    await expectNoHorizontalOverflow(page);
    const panelBox = await panel.boundingBox();
    expect(panelBox).not.toBeNull();
    expect(panelBox!.width).toBeLessThanOrEqual(390);
    await expect(page.getByTestId('topology-graph')).toBeVisible();
  });
});
