import { expect, test } from './support/test';
import { innerDocker } from './support/docker';
import {
  CASE_LABEL,
  expectedAttachments,
  expectedContainer,
  expectedGraphEdgeInternalIds,
  expectedNetwork,
  expectedNetworkCidrs,
  expectedPortBindings,
  graphEdgeInternalId,
  type TopologyApiSnapshot,
} from './support/fixtures';
import {
  clickGraphBackground,
  clickGraphNode,
  detailsPanel,
  expectContainerDetails,
  expectGraph,
  expectNoSelection,
  expectSelection,
  graphNode,
  listButton,
  openApp,
  readGraphSnapshot,
} from './support/ui';

test.describe('real Docker topology rendered through the real backend', () => {
  test('wide_unicode_network_names_keep_two_bounded_grapheme_safe_lines_and_full_details', async ({
    page,
    docker,
  }) => {
    // GIVEN two raw Docker names with wide graphemes that the slugifying fixture helper cannot represent.
    const names = ['abcdefghi🙂jk-long-network', '界'.repeat(22), 'alpha\nbeta\ngamma'];
    const networks = names.map((name) => ({
      name,
      id: innerDocker(docker.env, [
        'network', 'create',
        '--label', `${docker.env.runLabel}=${docker.env.runId}`,
        '--label', `${CASE_LABEL}=${docker.caseLabel}`,
        name,
      ]),
    }));
    const expected = docker.expectedTopology();

    // WHEN the real backend topology is rendered in Chromium.
    await openApp(page);
    const snapshot = await expectGraph(page, expected);
    for (const network of networks) {
      const node = graphNode(snapshot, network.id);
      expect(node.label.split('\n').length).toBeLessThanOrEqual(2);
      expect(node.label).not.toMatch(/[\uD800-\uDBFF](?![\uDC00-\uDFFF])|(?<![\uD800-\uDBFF])[\uDC00-\uDFFF]/u);
      if (network.name.includes('🙂')) expect(node.label).toContain('🙂');
      const label = node.renderedLabelBounds;
      const body = node.renderedBodyBounds;
      expect(label.x1, node.label).toBeGreaterThanOrEqual(body.x1 - 0.5);
      expect(label.x2, node.label).toBeLessThanOrEqual(body.x2 + 0.5);
      expect(label.y1, node.label).toBeGreaterThanOrEqual(body.y1 - 0.5);
      expect(label.y2, node.label).toBeLessThanOrEqual(body.y2 + 0.5);

      // THEN selecting either graph node exposes its complete Docker name in Details.
      await clickGraphNode(page, node);
      await expect.poll(() => page.getByTestId('details-panel').locator('h2').textContent())
        .toBe(network.name);
      await expect(page.getByTestId('details-network-id')).toHaveText(network.id);
    }
  });

  test('renders 2, 3, and 4 container networks with nine inspected edges', async ({
    page,
    docker,
  }) => {
    const two = await docker.createNetwork('two-containers');
    const three = await docker.createNetwork('three-containers');
    const four = await docker.createNetwork('four-containers');

    for (let index = 1; index <= 2; index += 1) {
      await docker.createContainer(`two-${index}`, {
        networks: [two.name],
      });
    }
    for (let index = 1; index <= 3; index += 1) {
      await docker.createContainer(`three-${index}`, {
        networks: [three.name],
      });
    }
    for (let index = 1; index <= 4; index += 1) {
      await docker.createContainer(`four-${index}`, {
        networks: [four.name],
      });
    }

    const expected = docker.expectedTopology();
    expect(expected.edges).toHaveLength(9);
    expect(expected.containers).toHaveLength(9);

    const snapshot = await openApp(page);
    await expectGraph(page, expected);

    await expect(page.getByTestId('topology-summary')).toHaveText(
      `${expected.containers.length} containers · ${expected.networks.length} networks`,
    );

    expect(snapshot.edgeCount).toBe(9);
    for (const container of expected.containers) {
      const label = graphNode(snapshot, container.id).label;
      expect(label.trim()).not.toBe('');
      expect(label.split('\n').length).toBeLessThanOrEqual(2);
      expect(label.split('\n').every((line) => line.length <= 10)).toBe(true);
    }
    for (const network of [two, three, four]) {
      const label = graphNode(snapshot, network.id).label;
      expect(label.trim()).not.toBe('');
      expect(label.split('\n').length).toBeLessThanOrEqual(2);
      expect(label.split('\n').every((line) => line.length <= 10)).toBe(true);
    }
  });

  test('graph_selection_shared_container_highlights_the_connected_networks_and_their_members', async ({
    page,
    docker,
  }) => {
    // GIVEN backend and frontend networks joined by one shared container,
    // alongside a separate connected group and an empty network.
    const backend = await docker.createNetwork('backend');
    const frontend = await docker.createNetwork('frontend');
    const separate = await docker.createNetwork('separate');
    const idle = await docker.createNetwork('unattached', { internal: true });
    const frontendOnly = await docker.createContainer('frontend-only', {
      networks: [frontend.name],
    });
    const shared = await docker.createContainer('shared-service', {
      networks: [backend.name, frontend.name],
    });
    await docker.createContainer('separate-service', { networks: [separate.name] });

    const expected = docker.expectedTopology();
    const highlighted = [backend.id, shared.id, frontend.id, frontendOnly.id];
    const highlightedEdges = [
      { containerId: shared.id, networkId: backend.id },
      { containerId: shared.id, networkId: frontend.id },
      { containerId: frontendOnly.id, networkId: frontend.id },
    ].map((edge) => graphEdgeInternalId(expected, edge));

    await openApp(page);
    const snapshot = await expectGraph(page, expected);

    // WHEN the backend network is clicked on the graph
    await clickGraphNode(page, graphNode(snapshot, backend.id));

    // THEN the frontend network and its member are highlighted through the
    // shared container. The unrelated group is excluded and details stay on backend.
    await expectSelection(page, {
      selected: [backend.id],
      highlighted,
      highlightedEdges,
    });
    await expect(page.getByTestId('details-network-id')).toHaveText(backend.id);
    await expect(page.getByTestId(`details-network-member-${shared.id}`)).toBeVisible();
    await expect(page.getByTestId(`details-network-member-${frontendOnly.id}`)).toHaveCount(0);

    await clickGraphNode(page, graphNode(snapshot, shared.id));
    await expectSelection(page, {
      selected: [shared.id],
      highlighted,
      highlightedEdges,
    });

    await expect(detailsPanel(page)).toContainText(shared.name);
    for (const attachment of expectedAttachments(
      expectedContainer(expected, shared.id),
      expected.networks,
    )) {
      await expect(
        page.locator(
          `[data-testid="details-container-network-${attachment.name}"]`,
        ),
      ).toBeVisible();
      await expect(
        page.getByTestId(`details-container-network-ipv4-${attachment.name}`),
      ).toHaveText(`IPv4: ${attachment.ipv4Address}`);
      await expect(
        page.getByTestId(`details-container-network-ipv6-${attachment.name}`),
      ).toHaveText(`IPv6: ${attachment.ipv6Address || '—'}`);
    }

    // WHEN a search hides the shared container with the frontend still selected
    await listButton(page, 'network', frontend.id).click();
    await page.getByTestId('search-input').fill('frontend-only');
    await expectSelection(page, {
      selected: [frontend.id],
      highlighted: [frontend.id, frontendOnly.id],
      highlightedEdges: [graphEdgeInternalId(expected, {
        containerId: frontendOnly.id,
        networkId: frontend.id,
      })],
    });

    // THEN clearing the filter restores the graph, and an isolated selection
    // highlights only itself.
    await page.getByTestId('search-clear').click();
    await expectGraph(page, expected);
    await expectSelection(page, { selected: [frontend.id], highlighted, highlightedEdges });
    await listButton(page, 'network', idle.id).click();
    await expectSelection(page, {
      selected: [idle.id],
      highlighted: [idle.id],
      highlightedEdges: [],
    });
    await expect(page.getByTestId('details-network-id')).toHaveText(idle.id);
    await expect(page.getByTestId('details-network-internal')).toHaveText(
      'Yes',
    );
    await expect(
      page.getByTestId('details-network-member-empty'),
    ).toBeVisible();
  });

  test('container_network_mode_running_shows_directional_namespace_edge_without_inherited_metadata', async ({
    page,
    docker,
  }) => {
    // GIVEN a running peer on Docker's default built-in bridge and a running
    // companion that shares the peer network namespace without its own attachment
    const peer = await docker.createContainer('network-mode-peer', {
      publishPort: 80,
    });
    const shortParentId = peer.id.slice(0, 12);
    const companion = await docker.createContainer('network-mode-companion', {
      networks: [`container:${shortParentId}`],
    });
    const bridge = docker.inspectNetwork('bridge');
    const bridgeId = bridge.Id;
    expect(bridge.Name).toBe('bridge');

    const expected = docker.expectedTopology();
    const peerExpected = expectedContainer(expected, peer.id);
    const companionExpected = expectedContainer(expected, companion.id);
    expect(peerExpected.inspect.State?.Status).toBe('running');
    expect(companionExpected.inspect.State?.Status).toBe('running');
    expect(companionExpected.inspect.HostConfig?.NetworkMode).toBe(
      `container:${peerExpected.inspect.Id}`,
    );
    const initialPeerNamespace = docker.networkNamespaceId(peer);
    const initialChildNamespace = docker.networkNamespaceId(companion);
    expect(initialChildNamespace).toBe(initialPeerNamespace);
    expect(companionExpected.inspect.NetworkSettings?.Networks ?? {}).toEqual(
      {},
    );
    expect(expectedAttachments(companionExpected, expected.networks)).toEqual(
      [],
    );
    expect(
      expectedAttachments(peerExpected, expected.networks).map((attachment) => ({
        name: attachment.name,
        networkId: attachment.networkId,
      })),
    ).toEqual([{ name: 'bridge', networkId: bridgeId }]);
    expect(expected.edges).toEqual([`${companion.id}->${peer.id}`, `${peer.id}->${bridgeId}`].sort());

    // WHEN the app renders the topology derived from real Docker inspect data
    await openApp(page);
    const snapshot = await expectGraph(page, expected);

    // THEN the companion has a labeled directional namespace edge and only
    // the peer is a member of the built-in bridge.
    expect(graphNode(snapshot, companion.id).kind).toBe('container');
    expect(graphNode(snapshot, companion.id).group).toBe('namespace');
    const namespaceEdge = snapshot.edges.find((edge) => edge.rawSourceId === companion.id);
    expect(namespaceEdge?.rawTargetId).toBe(peer.id);
    expect(namespaceEdge?.kind).toBe('namespace_share');
    expect(namespaceEdge?.label).toBe('Configured to share namespace');
    expect(namespaceEdge?.lineStyle).toBe('dashed');
    expect(namespaceEdge?.targetArrowShape).toBe('triangle');
    await page.getByTestId('search-input').fill(companionExpected.name);
    await expect.poll(async () => {
      const filtered = await readGraphSnapshot(page);
      return Boolean(
        filtered?.nodes.some((node) => node.rawId === companion.id) &&
        !filtered.nodes.some((node) => node.rawId === peer.id) &&
        !filtered.edges.some((edge) => edge.kind === 'namespace_share'),
      );
    }).toBe(true);
    const filteredChildButton = listButton(page, 'container', companion.id);
    await expect(filteredChildButton).toBeVisible();
    await filteredChildButton.focus();
    await filteredChildButton.press('Enter');
    const namespaceParent = page.getByTestId('details-container-namespace-parent');
    await expect(namespaceParent).toContainText(peerExpected.name);
    await expect(namespaceParent).toContainText(peer.id);
    await page.getByTestId('search-input').fill('');

    await listButton(page, 'container', companion.id).click();
    await expect(page.getByTestId('details-container-networks')).toHaveText(
      'None',
    );
    await expect(page.getByTestId('details-container-ports')).toContainText('None');
    await expect(page.getByTestId('details-container-binding-count')).toHaveText(
      'Current host port bindings: 0 (Docker-reported, not a listening or reachability check)',
    );
    await expect(page.getByTestId('details-container-port-0')).toHaveCount(0);

    await listButton(page, 'container', peer.id).click();
    await expect(page.getByTestId('details-container-binding-count')).toContainText(
      'Current host port bindings: 1',
    );
    await expect(page.getByTestId('details-container-port-0')).toBeVisible();

    await listButton(page, 'network', bridgeId).click();
    await expect(page.getByTestId('details-network-id')).toHaveText(bridgeId);
    await expect(
      page.getByTestId(`details-network-member-${peer.id}`),
    ).toBeVisible();
    await expect(
      page.getByTestId(`details-network-member-${companion.id}`),
    ).toHaveCount(0);

    // WHEN the parent is stopped and restarted with the same Docker ID
    docker.stop(peer);
    await docker.waitForState(peer.id, 'exited');
    docker.start(peer);
    await docker.waitForState(peer.id, 'running');

    // THEN the live kernel namespaces differ while the configured edge remains.
    expect(docker.networkNamespaceId(peer)).not.toBe(
      docker.networkNamespaceId(companion),
    );
    const afterRestart = docker.expectedTopology();
    const refreshResponsePromise = page.waitForResponse(
      (response) =>
        response.url().endsWith('/api/topology') &&
        response.request().method() === 'GET',
    );
    await page.getByTestId('refresh-button').click();
    const refreshResponse = await refreshResponsePromise;
    const restartedApi = (await refreshResponse.json()) as TopologyApiSnapshot;
    expect(restartedApi.containers.some((container) => container.id === peer.id)).toBe(true);
    expect(restartedApi.edges).toContainEqual({
      source: companion.id,
      target: peer.id,
      kind: 'namespace_share',
    });
    const restartedGraph = await expectGraph(page, afterRestart);
    const configuredEdge = restartedGraph.edges.find(
      (edge) => edge.rawSourceId === companion.id,
    );
    expect(configuredEdge?.rawTargetId).toBe(peer.id);
    expect(configuredEdge?.kind).toBe('namespace_share');
    expect(configuredEdge?.label).toBe('Configured to share namespace');
    expect(configuredEdge?.lineStyle).toBe('dashed');
    expect(configuredEdge?.targetArrowShape).toBe('triangle');

    // WHEN the parent is removed from the isolated Docker daemon
    docker.removeContainer(peer);
    // THEN refresh shows the child but omits the now-absent parent and edge.
    await page.getByTestId('refresh-button').click();
    await expect.poll(async () => {
      const afterRemoval = await readGraphSnapshot(page);
      return Boolean(
        afterRemoval?.nodes.some((node) => node.rawId === companion.id) &&
        !afterRemoval.nodes.some((node) => node.rawId === peer.id) &&
        !afterRemoval.edges.some((edge) => edge.rawSourceId === companion.id),
      );
    }).toBe(true);
    const rawTopology = await page.evaluate(async () => {
      const response = await fetch('/api/topology');
      return (await response.json()) as TopologyApiSnapshot;
    });
    expect(rawTopology.containers.some((container) => container.id === peer.id)).toBe(false);
    expect(rawTopology.containers.some((container) => container.id === companion.id)).toBe(true);
    expect(
      rawTopology.edges.some(
        (edge) => edge.source === companion.id && edge.target === peer.id,
      ),
    ).toBe(false);
    await listButton(page, 'container', companion.id).click();
    await expect(page.getByTestId('details-container-namespace-parent')).toContainText(
      'Absent from current snapshot',
    );
    await expect(page.getByTestId('details-container-namespace-parent')).toContainText(
      peer.id,
    );
  });

  test('keeps created and exited containers visible without attachment edges', async ({
    page,
    docker,
  }) => {
    const network = await docker.createNetwork('inactive');
    const created = await docker.createContainer('created', {
      networks: [network.name],
      start: false,
    });
    const exited = await docker.createContainer('exited', {
      networks: [network.name],
      command: ['sh', '-c', 'exit 7'],
      waitForState: 'exited',
    });
    const running = await docker.createContainer('running', {
      networks: [network.name],
    });

    const exitedInspect = docker.inspectContainer(exited.id);
    expect(exitedInspect.State?.Status).toBe('exited');
    expect(exitedInspect.State?.ExitCode).toBe(7);

    const expected = docker.expectedTopology();
    expect(expected.edges).toEqual([`${running.id}->${network.id}`]);
    expect(expected.containers.map((container) => container.id).sort()).toEqual(
      [created.id, exited.id, running.id].sort(),
    );

    const snapshot = await openApp(page);
    await expectGraph(page, expected);
    expect(graphNode(snapshot, created.id).kind).toBe('container');
    expect(graphNode(snapshot, exited.id).kind).toBe('container');
    expect(graphNode(snapshot, created.id).group).toBe('retained');
    expect(graphNode(snapshot, exited.id).group).toBe('retained');

    await listButton(page, 'container', exited.id).click();
    await expect(page.getByTestId('details-container-status')).toHaveText(
      /Exited \(7\)/,
    );
    await expectSelection(page, {
      selected: [exited.id],
      highlighted: [exited.id],
      highlightedEdges: [],
    });

    await listButton(page, 'container', created.id).click();
    await expect(page.getByTestId('details-container-status')).toHaveText(
      /^Created$/,
    );
    await expectSelection(page, {
      selected: [created.id],
      highlighted: [created.id],
      highlightedEdges: [],
    });
  });

  test('keeps paused containers rendered with their network edges', async ({
    page,
    docker,
  }) => {
    const network = await docker.createNetwork('paused');
    const paused = await docker.createContainer('paused-container', {
      networks: [network.name],
      pause: true,
    });
    const running = await docker.createContainer('running-peer', {
      networks: [network.name],
    });

    const expected = docker.expectedTopology();
    const pausedExpected = expectedContainer(expected, paused.id);
    expect(pausedExpected.inspect.State?.Status).toBe('paused');
    expect(pausedExpected.status).toContain('(Paused)');
    expect(expected.edges).toEqual(
      [`${paused.id}->${network.id}`, `${running.id}->${network.id}`].sort(),
    );

    const snapshot = await openApp(page);
    await expectGraph(page, expected);

    await clickGraphNode(page, graphNode(snapshot, paused.id));
    await expect(page.getByTestId('details-container-status')).toHaveText(
      /\(Paused\)/,
    );
    await expectSelection(page, {
      selected: [paused.id],
      highlighted: [paused.id, network.id, running.id],
      highlightedEdges: expectedGraphEdgeInternalIds(expected),
    });
  });

  test('canvas clicks highlight real nodes and show ports, IP, and MAC details', async ({
    page,
    docker,
  }) => {
    const network = await docker.createNetwork('detail');
    const detailed = await docker.createContainer('published-details', {
      networks: [network.name],
      publishPort: 8080,
    });
    const peer = await docker.createContainer('peer-details', {
      networks: [network.name],
    });

    const expected = docker.expectedTopology();
    const detailedExpected = expectedContainer(expected, detailed.id);
    const networkExpected = expectedNetwork(expected, network.id);
    const portBindings = expectedPortBindings(detailedExpected);
    expect(portBindings.length).toBeGreaterThan(0);
    expect(portBindings.every((binding) => binding.public !== null)).toBe(true);
    expect(portBindings.map((binding) => binding.kind)).toContain('loopback');

    const createdSeconds = Math.floor(
      Date.parse(detailedExpected.inspect.Created) / 1000,
    );
    const subnet =
      networkExpected.inspect.IPAM?.Config?.[0]?.Subnet ?? '—';

    let snapshot = await openApp(page);
    snapshot = await expectGraph(page, expected);

    await clickGraphNode(page, graphNode(snapshot, detailed.id));
    await expectSelection(page, {
      selected: [detailed.id],
      highlighted: [detailed.id, network.id, peer.id],
      highlightedEdges: expectedGraphEdgeInternalIds(expected),
    });
    await expectContainerDetails(page, {
      id: detailed.id,
      name: detailed.name,
      image: detailedExpected.inspect.Config?.Image ?? 'alpine:3.20',
      state: detailedExpected.inspect.State?.Status ?? null,
      statusPattern: /^Up /,
      createdIso: new Date(createdSeconds * 1000).toISOString(),
      createdSeconds,
      portBindings,
      attachments: expectedAttachments(detailedExpected, expected.networks),
      currentBindingCount: portBindings.filter(
        (binding) => binding.public !== null,
      ).length,
    });

    const nextSnapshot = await readGraphSnapshot(page);
    if (!nextSnapshot) {
      throw new Error('graph bridge disappeared before the second canvas click');
    }
    snapshot = nextSnapshot;
    await clickGraphNode(page, graphNode(snapshot, network.id));
    await expectSelection(page, {
      selected: [network.id],
      highlighted: [network.id, detailed.id, peer.id],
      highlightedEdges: expectedGraphEdgeInternalIds(expected),
    });

    await expect(page.getByTestId('details-network-id')).toHaveText(network.id);
    await expect(page.getByTestId('details-network-driver')).toHaveText(
      networkExpected.inspect.Driver ?? 'bridge',
    );
    await expect(page.getByTestId('details-network-scope')).toHaveText(
      networkExpected.inspect.Scope ?? 'local',
    );
    await expect(page.getByTestId('details-network-subnet')).toHaveText(
      subnet,
    );
    const cidrs = expectedNetworkCidrs(networkExpected);
    for (const [index, cidr] of cidrs.entries()) {
      await expect(
        page.getByTestId(`details-network-cidr-${index}`),
      ).toContainText(cidr.subnet || '—');
      await expect(
        page.getByTestId(`details-network-cidr-${index}`),
      ).toContainText(`Gateway: ${cidr.gateway || '—'}`);
    }
    await expect(page.getByTestId('details-network-internal')).toHaveText(
      networkExpected.inspect.Internal ? 'Yes' : 'No',
    );

    for (const member of [detailed, peer]) {
      const memberItem = page.locator(
        `[data-testid="details-network-member-${member.id}"]`,
      );
      await expect(memberItem).toBeVisible();
      await expect(memberItem).toContainText(member.name);
    }

    await clickGraphBackground(page);
    await expectNoSelection(page);
    await expect(page.getByTestId('details-panel')).toHaveCount(0);
  });

  test('shows nullable metadata for a created container and a real click on the built-in none network', async ({
    page,
    docker,
  }) => {
    const network = await docker.createNetwork('nullable');
    const created = await docker.createContainer('created-nullable', {
      networks: [network.name],
      start: false,
    });

    const expected = docker.expectedTopology();
    const createdExpected = expectedContainer(expected, created.id);
    expect(createdExpected.inspect.State?.Status).toBe('created');
    expect(expected.edges).toEqual([]);
    expect(expectedPortBindings(createdExpected)).toEqual([]);

    const noneNetwork = expected.networks.find(
      (candidate) => candidate.name === 'none',
    );
    if (!noneNetwork) {
      throw new Error('the isolated Docker daemon did not expose the none network');
    }
    const initialSnapshot = await openApp(page);
    for (const builtin of expected.networks.filter((candidate) =>
      (candidate.name === 'bridge' && candidate.inspect.Driver === 'bridge') ||
      (candidate.name === 'host' && candidate.inspect.Driver === 'host') ||
      (candidate.name === 'none' && candidate.inspect.Driver === 'null'),
    )) {
      const systemNode = graphNode(initialSnapshot, builtin.id);
      expect(systemNode.systemNetwork).toBe(true);
      expect(systemNode.shape).toBe('hexagon');
      expect(systemNode.borderStyle).toBe('dashed');
    }
    const noneSubnet = noneNetwork.inspect.IPAM?.Config?.[0]?.Subnet ?? null;
    expect(noneSubnet).toBeNull();

    const createdSeconds = Math.floor(
      Date.parse(createdExpected.inspect.Created) / 1000,
    );

    let snapshot = initialSnapshot;
    snapshot = await expectGraph(page, expected);

    await clickGraphNode(page, graphNode(snapshot, created.id));
    await expect(page.getByTestId('details-container-status')).toHaveText(
      /^Created$/,
    );
    await expect(page.getByTestId('details-container-ports')).toContainText(
      'None',
    );
    await expectSelection(page, {
      selected: [created.id],
      highlighted: [created.id],
      highlightedEdges: [],
    });
    await expectContainerDetails(page, {
      id: created.id,
      name: created.name,
      image: createdExpected.inspect.Config?.Image ?? 'alpine:3.20',
      state: 'created',
      statusPattern: /^Created$/,
      createdIso: new Date(createdSeconds * 1000).toISOString(),
      createdSeconds,
      portBindings: [],
      attachments: expectedAttachments(createdExpected, expected.networks),
      currentBindingCount: 0,
    });
    for (const attachment of expectedAttachments(createdExpected, expected.networks)) {
      const item = page.locator(
        `[data-testid="details-container-network-${attachment.name}"]`,
      );
      await expect(item).toContainText('IPv4: —');
      await expect(item).toContainText('IPv6: —');
      await expect(item).toContainText('MAC: —');
      await expect(
        page.getByTestId(
          `details-container-network-membership-${attachment.name}`,
        ),
      ).toContainText('retained attachment metadata only');
    }

    const nextSnapshot = await readGraphSnapshot(page);
    if (!nextSnapshot) {
      throw new Error('graph bridge disappeared before the none-network click');
    }
    snapshot = nextSnapshot;
    await clickGraphNode(page, graphNode(snapshot, noneNetwork.id));
    await expectSelection(page, {
      selected: [noneNetwork.id],
      highlighted: [noneNetwork.id],
      highlightedEdges: [],
    });
    await expect(page.getByTestId('details-network-id')).toHaveText(
      noneNetwork.id,
    );
    await expect(page.getByTestId('details-network-driver')).toHaveText(
      noneNetwork.inspect.Driver ?? 'null',
    );
    await expect(page.getByTestId('details-network-scope')).toHaveText(
      noneNetwork.inspect.Scope ?? 'local',
    );
    await expect(page.getByTestId('details-network-subnet')).toHaveText('—');
    await expect(page.getByTestId('details-network-internal')).toHaveText(
      noneNetwork.inspect.Internal ? 'Yes' : 'No',
    );
    await expect(
      page.getByTestId('details-network-member-empty'),
    ).toBeVisible();
  });
});

test('named_volume_shared_across_containers_and_stopped_mounts_remain_visible', async ({ page, docker }) => {
  // GIVEN one named volume shared at two destinations, plus bind and tmpfs mounts and a stopped user.
  const volume = await docker.createVolume('shared-data');
  const unmounted = await docker.createVolume('unmounted-data');
  const first = await docker.createContainer('volume-reader', {
    mounts: [`type=volume,source=${volume},target=/data,readonly`, 'type=bind,source=/tmp,target=/host-data,readonly', 'type=tmpfs,target=/cache'],
  });
  const second = await docker.createContainer('volume-writer', {
    mounts: [`type=volume,source=${volume},target=/backup`],
  });
  const stopped = await docker.createContainer('volume-stopped', {
    mounts: [`type=volume,source=${volume},target=/saved`],
  });
  docker.stop(stopped);

  // WHEN the real UI loads the inventory.
  await openApp(page);
  const response = await page.request.get('/api/topology');
  const topology = await response.json() as { volumes: Array<{ id: string; name: string }>; containers: Array<{ id: string; state: string; mounts: Array<{ kind: string; destination: string; read_only: boolean | null }> }>; networks: Array<{ id: string }>; edges: Array<{ source: string; target: string; kind: string; destination: string }> };

  // THEN verified named-volume edges retain each destination and bind/tmpfs sources stay private details.
  expect(topology.volumes.some((item) => item.name === volume)).toBeTruthy();
  const userIds = new Set([first.id, second.id, stopped.id]);
  const mounts = topology.edges.filter((edge) => edge.kind === 'mount' && edge.target === volume);
  expect(mounts.filter((edge) => userIds.has(edge.source)).map((edge) => edge.destination).sort()).toEqual(['/backup', '/data', '/saved']);
  expect(topology.containers.find((container) => container.id === first.id)?.mounts.map((mount) => mount.kind)).toEqual(expect.arrayContaining(['volume', 'bind', 'tmpfs']));
  expect(JSON.stringify(topology)).not.toContain('/var/lib/docker/volumes/');
  expect(topology.containers.find((container) => container.id === first.id)?.mounts[0]).not.toHaveProperty('source');
  expect(topology.containers.find((container) => container.id === first.id)?.mounts[0]).not.toHaveProperty('options');
  const containerIds = new Set(topology.containers.map((container) => container.id));
  const networkIds = new Set(topology.networks.map((network) => network.id));
  const volumeIds = new Set(topology.volumes.map((item) => item.id));
  for (const edge of topology.edges) {
    if (edge.kind === 'mount') { expect(containerIds.has(edge.source)).toBeTruthy(); expect(volumeIds.has(edge.target)).toBeTruthy(); }
    else if (edge.kind === 'membership') { expect(containerIds.has(edge.source) || containerIds.has(edge.target)).toBeTruthy(); expect(networkIds.has(edge.source) || networkIds.has(edge.target)).toBeTruthy(); }
  }
  expect(topology.containers.find((container) => container.id === stopped.id)?.state).toBe('exited');
  await listButton(page, 'container', first.id).click();
  await expect(page.getByTestId('details-container-mounts')).toContainText('/host-data');
  await expect(page.getByTestId('details-container-mounts')).toContainText('Read-only');
  await page.getByTestId(`node-select-volume-${volume}`).click();
  await expect(page.getByTestId('details-panel')).toContainText('/backup');
  await expect(page.getByTestId('details-panel')).toContainText('/saved');
  await page.getByTestId('search-input').fill(volume);
  await expect(page.getByTestId(`node-select-volume-${volume}`)).toBeVisible();
  await expect(page.getByTestId('details-panel')).toContainText('/backup');
  await expect(page.getByTestId('topology-list-containers')).toContainText('volume-reader');
});
