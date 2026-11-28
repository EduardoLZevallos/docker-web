import { expect, test } from './support/test';
import type { FixtureContainer, FixtureNetwork } from './support/fixtures';
import { filterExpectedTopology } from './support/fixtures';
import {
  expectGraph,
  openApp,
  readGraphSnapshot,
  type GraphNodeSnapshot,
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
  expect(expected.networks).toHaveLength(12);
  expect(expected.edges).toHaveLength(27);
  expect(publishedIds).toHaveLength(6);
  expect(publishedNetworks.size).toBe(5);

  // WHEN the graph renders at the 1440x1280 review viewport.
  await page.setViewportSize({ width: 1440, height: 1280 });
  await openApp(page);
  const initialGraph = await expectGraph(page, expected);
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
});
