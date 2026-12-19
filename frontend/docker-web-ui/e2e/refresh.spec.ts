import { expect, test } from './support/test';
import {
  expectedContainer,
  expectedGraphEdgeInternalIds,
  expectedNetwork,
} from './support/fixtures';
import {
  expectGraph,
  expectNoSelection,
  expectSelection,
  listButton,
  openApp,
  readGraphSnapshot,
} from './support/ui';

test.describe('real Docker mutations and refresh behavior', () => {
  test('manual_refresh_default_bridge_container_lifecycle_updates_graph_membership', async ({
    page,
    docker,
  }) => {
    // GIVEN a custom-network container and a running peer on Docker's default
    // built-in bridge, all present before the first render.
    const network = await docker.createNetwork('manual-refresh');
    const first = await docker.createContainer('first', {
      networks: [network.name],
    });
    const bridgePeer = await docker.createContainer('bridge-peer');
    const bridge = docker.inspectNetwork('bridge');
    const bridgeId = bridge.Id;
    expect(bridge.Name).toBe('bridge');

    const initial = docker.expectedTopology();
    expect(expectedNetwork(initial, bridgeId).name).toBe('bridge');
    expect(initial.edges).toEqual(
      [`${first.id}->${network.id}`, `${bridgePeer.id}->${bridgeId}`].sort(),
    );

    // WHEN the app renders the initial inventory
    await openApp(page);
    await expectGraph(page, initial);

    // WHEN a new container starts on the default bridge without --network and
    // the user manually refreshes
    const second = await docker.createContainer('second');
    const secondInspect = docker.inspectContainer(second.id);
    expect(secondInspect.NetworkSettings?.Networks?.bridge?.NetworkID).toBe(
      bridge.Id,
    );

    const afterCreate = docker.expectedTopology();
    expect(afterCreate.edges).toEqual(
      [
        `${first.id}->${network.id}`,
        `${bridgePeer.id}->${bridgeId}`,
        `${second.id}->${bridgeId}`,
      ].sort(),
    );

    await page.getByTestId('refresh-button').click();
    await expectGraph(page, afterCreate);

    // THEN the new container is inventoried with a real bridge edge and the
    // bridge details list both running members.
    await expect(listButton(page, 'container', second.id)).toBeVisible();
    await listButton(page, 'network', bridgeId).click();
    await expect(page.getByTestId('details-network-id')).toHaveText(bridgeId);
    await expect(
      page.getByTestId(`details-network-member-${second.id}`),
    ).toBeVisible();
    await expect(
      page.getByTestId(`details-network-member-${bridgePeer.id}`),
    ).toBeVisible();

    // WHEN the bridge member is stopped and the user manually refreshes
    docker.stop(second);
    const afterStop = docker.expectedTopology();
    expect(afterStop.edges).toEqual(
      [`${first.id}->${network.id}`, `${bridgePeer.id}->${bridgeId}`].sort(),
    );
    const stopped = expectedContainer(afterStop, second.id);
    expect(stopped.inspect.State?.Status).toBe('exited');
    expect(stopped.status).toContain('Exited');

    await page.getByTestId('refresh-button').click();
    await expectGraph(page, afterStop);

    // THEN the already-selected bridge details update in place: the stopped
    // member disappears while the bridge keeps the running peer.
    await expect(page.getByTestId('details-network-id')).toHaveText(bridgeId);
    await expect(
      page.getByTestId(`details-network-member-${bridgePeer.id}`),
    ).toBeVisible();
    await expect(
      page.getByTestId(`details-network-member-${second.id}`),
    ).toHaveCount(0);

    await listButton(page, 'container', second.id).click();
    await expect(page.getByTestId('details-container-status')).toHaveText(
      /Exited/,
    );

    // WHEN the existing bridge selection is restored before the restart
    await listButton(page, 'network', bridgeId).click();
    await expect(page.getByTestId('details-network-id')).toHaveText(bridgeId);

    // WHEN the same container starts again and the user manually refreshes
    docker.start(second);
    await docker.waitForState(second.id, 'running');
    const afterRestart = docker.expectedTopology();
    expect(afterRestart.edges).toEqual(
      [
        `${first.id}->${network.id}`,
        `${bridgePeer.id}->${bridgeId}`,
        `${second.id}->${bridgeId}`,
      ].sort(),
    );

    await page.getByTestId('refresh-button').click();
    await expectGraph(page, afterRestart);

    // THEN the already-selected bridge details regain the member in place for
    // the same container ID.
    await expect(page.getByTestId('details-network-id')).toHaveText(bridgeId);
    await expect(
      page.getByTestId(`details-network-member-${second.id}`),
    ).toBeVisible();
    await listButton(page, 'container', second.id).click();
    await expect(page.getByTestId('details-container-status')).toHaveText(
      /^Up /,
    );

    // WHEN the same container is removed and the user manually refreshes
    docker.removeContainer(second);
    const afterRemove = docker.expectedTopology();
    expect(
      afterRemove.containers.some((container) => container.id === second.id),
    ).toBe(false);
    expect(afterRemove.edges).toEqual(
      [`${first.id}->${network.id}`, `${bridgePeer.id}->${bridgeId}`].sort(),
    );

    // THEN it is gone from the list and graph while the bridge and its running
    // peer remain.
    await page.getByTestId('refresh-button').click();
    await expectGraph(page, afterRemove);
    await expect(listButton(page, 'container', second.id)).toHaveCount(0);
    await listButton(page, 'network', bridgeId).click();
    await expect(page.getByTestId('details-network-id')).toHaveText(bridgeId);
    await expect(
      page.getByTestId(`details-network-member-${bridgePeer.id}`),
    ).toBeVisible();
  });

  test('automatic polling discovers a new container without a manual refresh', async ({
    page,
    docker,
  }) => {
    const network = await docker.createNetwork('polling');
    const first = await docker.createContainer('first-polled', {
      networks: [network.name],
    });

    const initial = docker.expectedTopology();
    await openApp(page);
    await expectGraph(page, initial);
    await expect(page.getByTestId('topology-summary')).toHaveText(
      `1 container · ${initial.networks.length} networks`,
    );

    const before = await page
      .getByTestId('last-success-timestamp')
      .locator('time')
      .getAttribute('datetime');
    expect(before).not.toBeNull();

    const second = await docker.createContainer('second-polled', {
      networks: [network.name],
    });
    const afterCreate = docker.expectedTopology();
    expect(afterCreate.edges).toHaveLength(2);

    await expectGraph(page, afterCreate);
    await expect(listButton(page, 'container', second.id)).toBeVisible();
    await expect(listButton(page, 'container', first.id)).toBeVisible();
    await expect
      .poll(
        async () =>
          page
            .getByTestId('last-success-timestamp')
            .locator('time')
            .getAttribute('datetime'),
        { timeout: 20_000 },
      )
      .not.toBe(before);
  });

  test('docker_network_attach_updates_graph_from_event_before_long_poll_fallback', async ({
    page,
    docker,
  }) => {
    // GIVEN a running member on one network and an empty second network
    const firstNetwork = await docker.createNetwork('event-first');
    const secondNetwork = await docker.createNetwork('event-second');
    const member = await docker.createContainer('event-member', {
      networks: [firstNetwork.name],
    });
    const initial = docker.expectedTopology();
    await openApp(page);
    await expectGraph(page, initial);
    const before = await page
      .getByTestId('last-success-timestamp')
      .locator('time')
      .getAttribute('datetime');

    // WHEN Docker attaches the existing container while fallback polling is five seconds
    docker.connectNetwork(secondNetwork, member);
    const connected = docker.expectedTopology();
    expect(connected.edges).toContain(`${member.id}->${secondNetwork.id}`);

    // THEN the event stream updates the rendered edge without a manual action
    // or waiting for the five-second polling fallback.
    await expect
      .poll(
        async () => {
          const timestamp = await page
            .getByTestId('last-success-timestamp')
            .locator('time')
            .getAttribute('datetime');
          const graph = await readGraphSnapshot(page);
          const attached = graph?.edges.some(
            (edge) => edge.rawSourceId === member.id && edge.rawTargetId === secondNetwork.id,
          );
          return { timestamp, attached };
        },
        { timeout: 3_500 },
      )
      .toMatchObject({ attached: true });
    await expectGraph(page, connected);
    const after = await page
      .getByTestId('last-success-timestamp')
      .locator('time')
      .getAttribute('datetime');
    expect(after).not.toBe(before);
    await expect(listButton(page, 'container', member.id)).toBeVisible();
  });

  test('manual_refresh_network_membership_and_removal_updates_selected_details_and_filter', async ({
    page,
    docker,
  }) => {
    // GIVEN a running container on its original network and a second empty network
    const firstNetwork = await docker.createNetwork('refresh-first');
    const secondNetwork = await docker.createNetwork('refresh-second');
    const member = await docker.createContainer('refresh-member', {
      networks: [firstNetwork.name],
    });
    const initial = docker.expectedTopology();
    expect(initial.edges).toEqual([`${member.id}->${firstNetwork.id}`]);

    await openApp(page);
    await expectGraph(page, initial);
    await listButton(page, 'network', secondNetwork.id).click();
    await expect(page.getByTestId('details-network-id')).toHaveText(
      secondNetwork.id,
    );
    await expect(page.getByTestId('details-network-member-empty')).toBeVisible();

    // WHEN Docker connects the running member to the selected network and the
    // user manually refreshes
    docker.connectNetwork(secondNetwork, member);
    await docker.waitForState(member.id, 'running');
    const connected = docker.expectedTopology();
    expect(connected.edges).toEqual(
      [`${member.id}->${firstNetwork.id}`, `${member.id}->${secondNetwork.id}`].sort(),
    );
    await page.getByTestId('refresh-button').click();
    await expectGraph(page, connected);
    await expectSelection(page, {
      selected: [secondNetwork.id],
      highlighted: [secondNetwork.id, member.id, firstNetwork.id],
      highlightedEdges: expectedGraphEdgeInternalIds(connected),
    });

    // THEN the selected network details update in place without reselecting it
    await expect(page.getByTestId('details-network-id')).toHaveText(
      secondNetwork.id,
    );
    await expect(
      page.getByTestId(`details-network-member-${member.id}`),
    ).toBeVisible();

    // WHEN the member disconnects from the selected network and the user refreshes
    docker.disconnectNetwork(secondNetwork, member);
    const disconnected = docker.expectedTopology();
    expect(disconnected.edges).toEqual([`${member.id}->${firstNetwork.id}`]);
    await page.getByTestId('refresh-button').click();
    await expectGraph(page, disconnected);
    await expectSelection(page, {
      selected: [secondNetwork.id],
      highlighted: [secondNetwork.id],
      highlightedEdges: [],
    });

    // THEN the original edge remains and the still-open details show no members
    await expect(page.getByTestId('details-network-id')).toHaveText(
      secondNetwork.id,
    );
    await expect(page.getByTestId('details-network-member-empty')).toBeVisible();
    await expect(
      page.getByTestId(`details-network-member-${member.id}`),
    ).toHaveCount(0);

    // WHEN the selected network is also applied as a filter and then removed
    await page.getByTestId('network-filter').selectOption(secondNetwork.id);
    await expect(page.getByTestId('network-filter')).toHaveValue(secondNetwork.id);
    await expectGraph(page, {
      nodes: [`network:${secondNetwork.id}`],
      edges: [],
    });
    await expectSelection(page, {
      selected: [secondNetwork.id],
      highlighted: [secondNetwork.id],
      highlightedEdges: [],
    });
    await expect(page.getByTestId('details-network-id')).toHaveText(
      secondNetwork.id,
    );

    docker.removeNetwork(secondNetwork);
    const afterRemoval = docker.expectedTopology();
    expect(afterRemoval.edges).toEqual([`${member.id}->${firstNetwork.id}`]);

    await page.getByTestId('refresh-button').click();
    await expectGraph(page, afterRemoval);

    // THEN stale filter and graph selection are cleared and the network option
    // disappears while the original membership edge remains visible
    await expect(page.getByTestId('network-filter')).toHaveValue('');
    await expect(
      page.locator(`#network-filter option[value="${secondNetwork.id}"]`),
    ).toHaveCount(0);
    await expect(page.getByTestId('details-panel')).toHaveCount(0);
    await expectNoSelection(page);
  });
});
