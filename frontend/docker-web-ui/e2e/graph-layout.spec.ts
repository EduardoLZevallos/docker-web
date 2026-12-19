import type { Page } from '@playwright/test';
import { expect, test } from './support/test';
import type { FixtureContainer, FixtureNetwork } from './support/fixtures';
import { filterExpectedTopology } from './support/fixtures';
import {
  expectGraph,
  graphNode,
  openApp,
  readGraphSnapshot,
  type GraphEdgeSnapshot,
  type GraphNodeSnapshot,
  type GraphSnapshot,
} from './support/ui';

function modelBounds(nodes: GraphNodeSnapshot[]) {
  return nodes.reduce(
    (bounds, node) => ({
      minX: Math.min(bounds.minX, node.modelPosition.x),
      minY: Math.min(bounds.minY, node.modelPosition.y),
      maxX: Math.max(bounds.maxX, node.modelPosition.x),
      maxY: Math.max(bounds.maxY, node.modelPosition.y),
    }),
    { minX: Infinity, minY: Infinity, maxX: -Infinity, maxY: -Infinity },
  );
}

function modelBoundsArea(bounds: ReturnType<typeof modelBounds>): number {
  return (bounds.maxX - bounds.minX) * (bounds.maxY - bounds.minY);
}

function positionsByNodeId(nodes: GraphNodeSnapshot[]): Record<string, { x: number; y: number }> {
  return Object.fromEntries(
    [...nodes]
      .sort((left, right) => left.rawId.localeCompare(right.rawId))
      .map((node) => [node.rawId, node.modelPosition]),
  );
}

type Point = GraphNodeSnapshot['renderedPosition'];
type Box = GraphNodeSnapshot['renderedBodyBounds'];

function edgeRoute(edge: GraphEdgeSnapshot): Point[] {
  return [edge.renderedSourceEndpoint, ...(edge.renderedBendPoints ?? []), edge.renderedTargetEndpoint];
}

function edgeRoutes(graph: GraphSnapshot) {
  return Object.fromEntries(graph.edges.map((edge) => [edge.internalId, edgeRoute(edge)]));
}

function finitePoint(point: Point): boolean {
  return Number.isFinite(point?.x) && Number.isFinite(point?.y);
}

function boundsOverlap(first: Box, second: Box): boolean {
  return first.x1 <= second.x2 && first.x2 >= second.x1
    && first.y1 <= second.y2 && first.y2 >= second.y1;
}

function segmentIntersectsBody(a: Point, b: Point, box: Box): boolean {
  const bounds = {
    x1: Math.min(a.x, b.x), x2: Math.max(a.x, b.x),
    y1: Math.min(a.y, b.y), y2: Math.max(a.y, b.y),
  };
  if (!boundsOverlap(bounds, box)) return false;

  // After testing the x and y projections, the only remaining separating
  // axis is perpendicular to the segment.
  const cross = (x: number, y: number) => (b.x - a.x) * (y - a.y) - (b.y - a.y) * (x - a.x);
  const sides = [cross(box.x1, box.y1), cross(box.x1, box.y2), cross(box.x2, box.y1), cross(box.x2, box.y2)];
  return Math.min(...sides) <= 0 && Math.max(...sides) >= 0;
}

function routeIntersectsBody(route: Point[], box: Box): boolean {
  return route.slice(1).some((end, index) => segmentIntersectsBody(route[index], end, box));
}

function blockedMembershipEdges(graph: GraphSnapshot): string[] {
  return graph.edges.filter((edge) => edge.kind === 'membership').flatMap((edge) => {
    const route = edgeRoute(edge);
    if (!route.every(finitePoint)) return [`${edge.internalId} lacks rendered geometry`];
    return graph.nodes.filter((node) =>
      node.internalId !== edge.sourceInternalId && node.internalId !== edge.targetInternalId
      && routeIntersectsBody(route, node.renderedBodyBounds),
    ).map((node) => `${edge.internalId} intersects ${node.rawId}`);
  });
}

async function expectMembershipClearance(page: Page): Promise<void> {
  await expect.poll(async () => {
    const graph = await readGraphSnapshot(page);
    return graph?.edges.length ? blockedMembershipEdges(graph) : ['membership geometry unavailable'];
  }).toEqual([]);
}

test('membership_edge_with_an_intervening_container_clears_its_body', async ({ page, docker }) => {
  // GIVEN one isolated Docker network with three attached containers.
  const network = await docker.createNetwork('edge-obstacle');
  await docker.createContainer('edge-obstacle-a', { networks: [network.name] });
  await docker.createContainer('edge-obstacle-b', { networks: [network.name] });
  await docker.createContainer('edge-obstacle-c', { networks: [network.name] });

  // WHEN the default layout places two of the containers in the same column.
  await openApp(page);
  const graph = await expectGraph(page, docker.expectedTopology());
  const containers = graph.nodes.filter((node) => node.kind === 'container');
  const lower = [...containers].sort((a, b) => b.modelPosition.y - a.modelPosition.y)[0];
  const blocker = containers.find((node) => node !== lower && node.modelPosition.x === lower.modelPosition.x);
  if (!blocker) throw new Error('the fixture did not place a blocker in the same column');
  const networkNode = graphNode(graph, network.id);
  expect(segmentIntersectsBody(lower.renderedPosition, networkNode.renderedPosition, blocker.renderedBodyBounds))
    .toBe(true);

  // THEN the actual rendered membership edges clear the unrelated nodes.
  await expectMembershipClearance(page);
});

test('namespace_edge_when_an_unrelated_node_is_dragged_across_it_detours_and_returns', async ({ page, docker }) => {
  // GIVEN an isolated Docker namespace-sharing pair and an unrelated container.
  const peer = await docker.createContainer('namespace-drag-peer', { publishPort: 80 });
  const shortParentId = docker.inspectContainer(peer.id).Id.slice(0, 12);
  const companion = await docker.createContainer('namespace-drag-companion', {
    networks: [`container:${shortParentId}`],
  });
  const blocker = await docker.createContainer('namespace-drag-blocker', { start: false });
  await page.setViewportSize({ width: 1440, height: 1280 });
  await openApp(page);
  const initial = await expectGraph(page, docker.expectedTopology());
  const canvas = page.getByTestId('topology-graph');
  await canvas.scrollIntoViewIfNeeded();
  const canvasBox = await canvas.boundingBox();
  if (!canvasBox) throw new Error('graph canvas has no bounds');

  const drag = async (id: string, to: Point) => {
    const graph = await readGraphSnapshot(page);
    if (!graph) throw new Error('graph snapshot unavailable before drag');
    const from = graphNode(graph, id).renderedPosition;
    await page.mouse.move(canvasBox.x + from.x, canvasBox.y + from.y);
    await page.mouse.down();
    const laneX = canvasBox.x + canvasBox.width * 0.72;
    await page.mouse.move(laneX, canvasBox.y + from.y, { steps: 4 });
    await page.mouse.move(laneX, canvasBox.y + to.y, { steps: 4 });
    await page.mouse.move(canvasBox.x + to.x, canvasBox.y + to.y, { steps: 4 });
    await page.mouse.up();
    await expect.poll(async () => {
      const current = await readGraphSnapshot(page);
      if (!current) return Infinity;
      const position = graphNode(current, id).renderedPosition;
      return Math.hypot(position.x - to.x, position.y - to.y);
    }).toBeLessThan(2);
  };
  const namespaceEdge = (graph: GraphSnapshot) => graph.edges.find((edge) =>
    edge.rawSourceId === companion.id && edge.rawTargetId === peer.id);
  const x = canvasBox.width / 2;
  const y = canvasBox.height * 0.65;
  const outside = { x: canvasBox.width * 0.72, y: canvasBox.height * 0.25 };
  const peerStartsOnLeft = graphNode(initial, peer.id).renderedPosition.x
    <= graphNode(initial, companion.id).renderedPosition.x;
  await drag(blocker.id, outside);
  await drag(peer.id, { x: canvasBox.width * (peerStartsOnLeft ? 0.18 : 0.82), y });
  await drag(companion.id, { x: canvasBox.width * (peerStartsOnLeft ? 0.82 : 0.18), y });
  const ready = await readGraphSnapshot(page);
  if (!ready) throw new Error('graph snapshot unavailable after positioning the nodes');
  const direct = namespaceEdge(ready);
  if (!direct) throw new Error('namespace edge unavailable before moving the blocker');
  expect(edgeRoute(direct)).toHaveLength(2);

  // WHEN the unrelated node is dropped in the middle of the direct route.
  await drag(blocker.id, { x, y });

  // THEN the rendered edge detours with its label clear of the blocker and its arrow at the peer.
  await expect.poll(async () => {
    const graph = await readGraphSnapshot(page);
    const edge = graph && namespaceEdge(graph);
    if (!graph || !edge || !edgeRoute(edge).every(finitePoint)) return null;
    const body = graphNode(graph, blocker.id).renderedBodyBounds;
    const label = edge.renderedLabelBounds;
    const target = graphNode(graph, peer.id).renderedPosition;
    const source = graphNode(graph, companion.id).renderedPosition;
    return {
      detour: edgeRoute(edge).length > 2,
      directBlocked: segmentIntersectsBody(source, target, body),
      strokeClear: !routeIntersectsBody(edgeRoute(edge), body),
      labelClear: label.x2 > label.x1 && label.y2 > label.y1 && !boundsOverlap(label, body),
      towardPeer: Math.hypot(edge.renderedTargetEndpoint.x - target.x, edge.renderedTargetEndpoint.y - target.y)
        < Math.hypot(edge.renderedSourceEndpoint.x - target.x, edge.renderedSourceEndpoint.y - target.y),
      label: edge.label,
      lineStyle: edge.lineStyle,
      arrow: edge.targetArrowShape,
      pan: graph.pan,
      zoom: graph.zoom,
    };
  }).toEqual({
    detour: true,
    directBlocked: true,
    strokeClear: true,
    labelClear: true,
    towardPeer: true,
    label: 'Configured to share namespace',
    lineStyle: 'dashed',
    arrow: 'triangle',
    pan: initial.pan,
    zoom: initial.zoom,
  });

  // WHEN the blocker is moved back out of the path.
  await drag(blocker.id, outside);

  // THEN the namespace edge returns to its original direct route.
  await expect.poll(async () => {
    const graph = await readGraphSnapshot(page);
    const edge = graph && namespaceEdge(graph);
    return edge ? edgeRoute(edge) : null;
  }).toEqual(edgeRoute(direct));
});

test('graph_initial_load_with_unmeasurable_canvas_fits_when_visible', async ({
  page,
  docker,
}) => {
  // GIVEN a real topology and a canvas with no height when the first snapshot arrives.
  const network = await docker.createNetwork('initial-fit');
  await docker.createContainer('initial-fit-member', { networks: [network.name] });
  const expected = docker.expectedTopology();
  const { promise: canvasPrepared, resolve: canvasIsPrepared } = Promise.withResolvers<void>();
  await page.route('**/api/topology', async (route) => {
    await canvasPrepared;
    await route.continue();
  });
  await page.goto('/');
  const sizeOverride = await page.addStyleTag({
    content: '[data-testid="topology-graph"] { height: 0 !important; }',
  });
  canvasIsPrepared();
  await expectGraph(page, expected);
  const canvas = page.getByTestId('topology-graph');
  await expect(canvas).toHaveCSS('height', '0px');

  // WHEN the canvas gains its normal height, without pressing Fit graph
  await sizeOverride.evaluate((style) => style.remove());

  // THEN all nodes are framed and centered in the measured canvas.
  await expect.poll(async () => {
    const graph = await readGraphSnapshot(page);
    if (!graph?.nodes.length || graph.canvas.height === 0) return false;
    const bounds = graph.nodes.map((node) => node.renderedBounds);
    const left = Math.min(...bounds.map((box) => box.x1));
    const right = Math.max(...bounds.map((box) => box.x2));
    const top = Math.min(...bounds.map((box) => box.y1));
    const bottom = Math.max(...bounds.map((box) => box.y2));
    return left > 0 && top > 0 &&
      right < graph.canvas.width && bottom < graph.canvas.height &&
      Math.abs(left + right - graph.canvas.width) < 2 &&
      Math.abs(top + bottom - graph.canvas.height) < 2;
  }).toBe(true);

  // WHEN the user zooms and the page layout changes again
  await page.getByRole('button', { name: 'Zoom out' }).click();
  const manualView = await expectGraph(page, expected);
  await page.addStyleTag({
    content: '[data-testid="topology-graph"] { height: 280px !important; }',
  });

  // THEN the canvas resizes without resetting the manually chosen viewport.
  await expect.poll(async () => (await readGraphSnapshot(page))?.canvas.height).toBe(280);
  const resized = await expectGraph(page, expected);
  expect(resized.zoom).toBe(manualView.zoom);
  expect(resized.pan).toEqual(manualView.pan);
});

test('packs_dense_real_membership_filters_and_preserves_panned_view_on_poll', async ({
  page,
  docker,
}, testInfo) => {
  // GIVEN an isolated Docker daemon with baseline networks, fixture networks, attached and unattached containers.
  const baselineNetworkCount = docker.expectedTopology().networks.length;
  const networks: FixtureNetwork[] = [];
  for (let index = 0; index < 9; index += 1) {
    networks.push(await docker.createNetwork(`layout-net-${index}`));
  }
  const networkAt = (index: number): FixtureNetwork => {
    const network = networks[index];
    if (!network) throw new Error(`fixture network ${index} was not created`);
    return network;
  };
  const containers: FixtureContainer[] = [];
  for (let index = 0; index < 23; index += 1) {
    const attachments = index < 4
      ? [networkAt(index).name, networkAt(index + 1).name]
      : [networkAt(index === 5 ? 0 : index % 9).name];
    containers.push(await docker.createContainer(`layout-container-${index}`, {
      networks: attachments,
      ...(index < 6 ? { publishPort: 8000 + index } : {}),
    }));
  }
  for (let index = 0; index < 12; index += 1) {
    containers.push(await docker.createContainer(`layout-unattached-${index}`, { start: false }));
  }

  const expected = docker.expectedTopology();
  const publishedIds = containers.slice(0, 6).map((container) => container.id).sort();
  const publishedNetworks = new Set(
    expected.edgePairs
      .filter((edge) => publishedIds.includes(edge.containerId))
      .map((edge) => edge.networkId),
  );
  expect(expected.containers).toHaveLength(35);
  expect(expected.networks).toHaveLength(baselineNetworkCount + networks.length);
  expect(expected.edges).toHaveLength(27);
  expect(publishedIds).toHaveLength(6);
  expect(publishedNetworks.size).toBe(5);

  // WHEN the graph renders at the 1440x1280 review viewport.
  await page.setViewportSize({ width: 1440, height: 1280 });
  await openApp(page);
  const initialGraph = await expectGraph(page, expected);
  await expectMembershipClearance(page);
  await expect(page.getByTestId('graph-no-membership')).toHaveText('No current membership shown (12)');
  await page.screenshot({ path: testInfo.outputPath('dense-topology.png'), fullPage: true });

  // THEN labels fit inside their nodes and the nodes are readable, in frame, and non-overlapping.
  const minimumRenderedFontPx = Math.min(
    ...initialGraph.nodes.map((node) => node.labelFontSize * initialGraph.zoom),
  );
  console.log(`dense layout: ${initialGraph.nodeCount} nodes, ${initialGraph.edgeCount} edges, canvas ${initialGraph.canvas.width}x${initialGraph.canvas.height}, zoom ${initialGraph.zoom.toFixed(3)}, rendered font min ${minimumRenderedFontPx.toFixed(1)}px`);
  expect(minimumRenderedFontPx).toBeGreaterThanOrEqual(11);
  for (const [firstIndex, firstNode] of initialGraph.nodes.entries()) {
    const a = firstNode.renderedBounds;
    const label = firstNode.renderedLabelBounds;
    const body = firstNode.renderedBodyBounds;
    expect(label.x2 - label.x1).toBeGreaterThan(0);
    expect(label.y2 - label.y1).toBeGreaterThan(0);
    // Allow for the clipped corners on network nodes, not just their outer AABB.
    const inset = 6 * initialGraph.zoom;
    expect(label.x1, firstNode.label).toBeGreaterThanOrEqual(body.x1 + inset);
    expect(label.x2, firstNode.label).toBeLessThanOrEqual(body.x2 - inset);
    expect(label.y1, firstNode.label).toBeGreaterThanOrEqual(body.y1 + inset);
    expect(label.y2, firstNode.label).toBeLessThanOrEqual(body.y2 - inset);
    expect(a.x1).toBeGreaterThanOrEqual(-1);
    expect(a.y1).toBeGreaterThanOrEqual(-1);
    expect(a.x2).toBeLessThanOrEqual(initialGraph.canvas.width + 1);
    expect(a.y2).toBeLessThanOrEqual(initialGraph.canvas.height + 1);
    for (const secondNode of initialGraph.nodes.slice(firstIndex + 1)) {
      const b = secondNode.renderedBounds;
      expect(a.x2 <= b.x1 || b.x2 <= a.x1 || a.y2 <= b.y1 || b.y2 <= a.y1,
        `rendered node labels overlap: ${firstNode.rawId}, ${secondNode.rawId}`,
      ).toBe(true);
    }
  }

  // WHEN the actual Published host ports checkbox is enabled.
  const beforeFilter = await readGraphSnapshot(page);
  await page.getByTestId('published-filter').check();
  const filteredExpected = filterExpectedTopology(expected, '', { publishedOnly: true });
  const filtered = await expectGraph(page, filteredExpected);
  await expectMembershipClearance(page);
  await page.screenshot({ path: testInfo.outputPath('dense-published-filter.png'), fullPage: true });
  expect(filtered.nodes.filter((node) => node.kind === 'container').map((node) => node.rawId).sort())
    .toEqual(publishedIds);
  for (const node of filtered.nodes) {
    const bounds = node.renderedBounds;
    expect(bounds.x1).toBeGreaterThanOrEqual(-1);
    expect(bounds.y1).toBeGreaterThanOrEqual(-1);
    expect(bounds.x2).toBeLessThanOrEqual(filtered.canvas.width + 1);
    expect(bounds.y2).toBeLessThanOrEqual(filtered.canvas.height + 1);
  }
  if (!beforeFilter) throw new Error('graph snapshot was unavailable before filtering');
  const beforeFilteredBounds = modelBounds(beforeFilter.nodes.filter((node) =>
    filtered.nodes.some((visible) => visible.rawId === node.rawId),
  ));
  const filteredBounds = modelBounds(filtered.nodes);
  expect(modelBoundsArea(filteredBounds)).toBeLessThan(modelBoundsArea(beforeFilteredBounds));

  // WHEN filters are cleared and the user pans from empty canvas padding.
  await page.getByTestId('filter-reset').click();
  const fullAgain = await expectGraph(page, expected);
  await expectMembershipClearance(page);
  const canvas = page.getByTestId('topology-graph');
  const canvasBox = await canvas.boundingBox();
  if (!canvasBox) throw new Error('graph canvas has no bounds');
  await page.mouse.move(canvasBox.x + 8, canvasBox.y + 8);
  await page.mouse.down();
  await page.mouse.move(canvasBox.x + 88, canvasBox.y + 58, { steps: 4 });
  await page.mouse.up();
  const panned = await readGraphSnapshot(page);
  if (!panned) throw new Error('graph snapshot was unavailable after panning');
  expect(panned.pan).not.toEqual(fullAgain.pan);
  const routesBeforePoll = edgeRoutes(panned);

  // WHEN automatic polling completes with unchanged graph structure (no manual refresh).
  const previousTimestamp = await page.locator('[data-testid="last-success-timestamp"] time').getAttribute('datetime');
  await expect
    .poll(
      async () =>
        page
          .locator('[data-testid="last-success-timestamp"] time')
          .getAttribute('datetime'),
      { timeout: 20_000 },
    )
    .not.toBe(previousTimestamp);
  const polled = await expectGraph(page, expected);

  // THEN polling preserves the same survivors' model bounds and user's exact viewport without a Fit click.
  expect(polled.pan).toEqual(panned.pan);
  expect(polled.zoom).toBe(panned.zoom);
  expect(positionsByNodeId(polled.nodes)).toEqual(positionsByNodeId(panned.nodes));
  expect(edgeRoutes(polled)).toEqual(routesBeforePoll);
});
