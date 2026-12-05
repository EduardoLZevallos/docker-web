import { expect, test } from './support/test';
import { expectedGraphEdgeInternalIds } from './support/fixtures';
import {
  expectGraph,
  expectNoHorizontalOverflow,
  expectSelection,
  listButton,
  openApp,
  readGraphSnapshot,
} from './support/ui';

test.describe('theme, keyboard, fit, and responsive behavior', () => {
  test('persists a keyboard-toggled theme across a reload', async ({
    page,
    docker,
  }) => {
    await docker.createNetwork('theme');
    const app = page.getByTestId('app-root');
    const toggle = page.getByTestId('theme-toggle');

    await openApp(page);
    const initialTheme = await app.getAttribute('data-theme');
    expect(initialTheme === 'light' || initialTheme === 'dark').toBe(true);
    const toggledTheme = initialTheme === 'dark' ? 'light' : 'dark';

    await expect(toggle).toHaveAttribute(
      'aria-pressed',
      initialTheme === 'dark' ? 'true' : 'false',
    );

    await toggle.focus();
    await page.keyboard.press('Space');
    await expect(app).toHaveAttribute('data-theme', toggledTheme);
    await expect(toggle).toHaveAttribute(
      'aria-pressed',
      toggledTheme === 'dark' ? 'true' : 'false',
    );
    await expect
      .poll(async () =>
        page.evaluate(() => window.localStorage.getItem('docker-web-theme')),
      )
      .toBe(toggledTheme);

    await page.reload();
    await expect(app).toBeVisible();
    await expect(app).toHaveAttribute('data-theme', toggledTheme);
    await expect(toggle).toHaveAttribute(
      'aria-pressed',
      toggledTheme === 'dark' ? 'true' : 'false',
    );
    await expect
      .poll(async () =>
        page.evaluate(() => window.localStorage.getItem('docker-web-theme')),
      )
      .toBe(toggledTheme);
  });

  test('supports keyboard list selection and the fit control', async ({
    page,
    docker,
  }) => {
    const network = await docker.createNetwork('keyboard');
    const container = await docker.createContainer('keyboard-container', {
      networks: [network.name],
    });

    const expected = docker.expectedTopology();
    const snapshot = await openApp(page);
    await expectGraph(page, expected);

    const button = listButton(page, 'container', container.id);
    await button.focus();
    await page.keyboard.press('Enter');
    await expect(button).toHaveAttribute('aria-pressed', 'true');
    await expectSelection(page, {
      selected: [container.id],
      highlighted: [container.id, network.id],
      highlightedEdges: expectedGraphEdgeInternalIds(expected),
    });
    await expect(page.getByTestId('details-container-id')).toHaveText(
      container.id,
    );

    const canvas = page.getByTestId('topology-graph');
    const box = await canvas.boundingBox();
    if (!box) {
      throw new Error('topology graph canvas has no bounding box');
    }
    const initialViewport = { zoom: snapshot.zoom, pan: snapshot.pan };
    const panStartX = box.x + 12;
    const panStartY = box.y + 12;
    await page.mouse.move(panStartX, panStartY);
    await page.mouse.down();
    await page.mouse.move(panStartX + 140, panStartY + 70, { steps: 10 });
    await page.mouse.up();

    await expect
      .poll(async () => (await readGraphSnapshot(page))?.pan, {
        timeout: 10_000,
      })
      .not.toEqual(initialViewport.pan);
    const pannedViewport = await readGraphSnapshot(page);
    if (!pannedViewport) throw new Error('graph snapshot unavailable after panning');

    const fit = page.getByTestId('fit-graph-button');
    await fit.focus();
    await page.keyboard.press('Enter');
    await expect
      .poll(
        async () => {
          const current = await readGraphSnapshot(page);
          if (!current) {
            return false;
          }
          const boundsInsideCanvas = current.nodes.every(
            (node) => node.renderedBounds.x1 >= -1 &&
              node.renderedBounds.y1 >= -1 &&
              node.renderedBounds.x2 <= current.canvas.width + 1 &&
              node.renderedBounds.y2 <= current.canvas.height + 1,
          );
          const returnedToFit = Math.abs(current.pan.x - pannedViewport.pan.x) > 0.5 ||
            Math.abs(current.pan.y - pannedViewport.pan.y) > 0.5;
          return boundsInsideCanvas && returnedToFit;
        },
        { timeout: 10_000 },
      )
      .toBe(true);
    await expect(button).toHaveAttribute('aria-pressed', 'true');
  });

  test(
    'zoom_controls_and_wheel_anchor_preserve_selection_and_respect_limits',
    async ({ page, docker }) => {
      // GIVEN a real graph with one selected container at a desktop viewport.
      const network = await docker.createNetwork('zoom-controls');
      const container = await docker.createContainer('zoom-controls-container', {
        networks: [network.name],
      });
      const expected = docker.expectedTopology();
      await page.setViewportSize({ width: 900, height: 700 });
      await openApp(page);
      await expectGraph(page, expected);
      await listButton(page, 'container', container.id).click();
      const canvas = page.getByTestId('topology-graph');
      const before = await readGraphSnapshot(page);
      if (!before) throw new Error('graph snapshot unavailable');
      const center = { x: before.canvas.width / 2, y: before.canvas.height / 2 };
      const nodeBefore = before.nodes[0];
      if (!nodeBefore) throw new Error('graph has no nodes');

      // WHEN keyboard zoom increases the scale around the canvas center.
      const zoomIn = page.getByRole('button', { name: 'Zoom in', exact: true });
      await zoomIn.focus();
      await zoomIn.press('Enter');
      const zoomed = await readGraphSnapshot(page);
      if (!zoomed) throw new Error('graph snapshot unavailable after zoom');
      expect(zoomed.zoom).toBeGreaterThan(before.zoom);
      const nodeAfter = zoomed.nodes.find((node) => node.rawId === nodeBefore.rawId);
      if (!nodeAfter) throw new Error('graph node disappeared');
      expect(nodeAfter.renderedPosition.x).toBeCloseTo(
        center.x + (nodeBefore.renderedPosition.x - center.x) * (zoomed.zoom / before.zoom), 1,
      );
      expect(nodeAfter.renderedPosition.y).toBeCloseTo(
        center.y + (nodeBefore.renderedPosition.y - center.y) * (zoomed.zoom / before.zoom), 1,
      );
      expect(zoomed.selectedNodeRawIds).toContain(container.id);

      // WHEN repeated pointer zoom reaches the maximum and further zoom is held there.
      for (let count = 0; count < 25; count += 1) {
        const current = await readGraphSnapshot(page);
        if (current?.zoom === 4) break;
        await zoomIn.click();
      }
      const maxed = await readGraphSnapshot(page);
      expect(maxed?.zoom).toBe(4);
      await zoomIn.click();
      expect((await readGraphSnapshot(page))?.zoom).toBe(4);
      const zoomOut = page.getByRole('button', { name: 'Zoom out', exact: true });
      await zoomOut.click();
      expect((await readGraphSnapshot(page))?.zoom).toBeLessThan(maxed?.zoom ?? 4);

      // WHEN repeated pointer zoom reaches the minimum and further zoom is held there.
      for (let count = 0; count < 25; count += 1) {
        const current = await readGraphSnapshot(page);
        if (current?.zoom === 0.1) break;
        await zoomOut.click();
      }
      expect((await readGraphSnapshot(page))?.zoom).toBe(0.1);
      await zoomOut.click();
      expect((await readGraphSnapshot(page))?.zoom).toBe(0.1);

      // THEN selection remains present and Fit restores all rendered bounds.
      await page.getByTestId('fit-graph-button').click();
      const fitted = await readGraphSnapshot(page);
      if (!fitted) throw new Error('graph snapshot unavailable after fit');
      expect(fitted.nodes.every((node) =>
        node.renderedBounds.x1 >= -1 && node.renderedBounds.y1 >= -1 &&
        node.renderedBounds.x2 <= fitted.canvas.width + 1 &&
        node.renderedBounds.y2 <= fitted.canvas.height + 1,
      )).toBe(true);
      expect(fitted.selectedNodeRawIds).toContain(container.id);

      // WHEN the mouse wheel is used over the graph away from the center.
      const pointer = { x: 102, y: 84 };
      await canvas.hover({ position: pointer });
      const pageScrollBefore = await page.evaluate(() => window.scrollY);
      const modelAtPointer = (graph: typeof fitted) => ({
        x: (pointer.x - graph.pan.x) / graph.zoom,
        y: (pointer.y - graph.pan.y) / graph.zoom,
      });
      const anchorBefore = modelAtPointer(fitted);
      await page.mouse.wheel(0, -100);
      await expect.poll(async () => (await readGraphSnapshot(page))?.zoom)
        .toBeGreaterThan(fitted.zoom);
      const wheelZoomed = await readGraphSnapshot(page);
      if (!wheelZoomed) throw new Error('graph snapshot unavailable after wheel zoom');

      // THEN the graph zooms around the pointer; reversing the wheel zooms out.
      const anchorAfter = modelAtPointer(wheelZoomed);
      expect(anchorAfter.x).toBeCloseTo(anchorBefore.x, 1);
      expect(anchorAfter.y).toBeCloseTo(anchorBefore.y, 1);
      await page.mouse.wheel(0, 100);
      await expect.poll(async () => (await readGraphSnapshot(page))?.zoom)
        .toBeLessThan(wheelZoomed.zoom);
      expect(await page.evaluate(() => window.scrollY)).toBe(pageScrollBefore);

      await page.setViewportSize({ width: 390, height: 844 });
      await expectNoHorizontalOverflow(page);
      await expect(zoomIn).toBeVisible();
      await expect(zoomIn).toBeEnabled();
      const narrowBefore = await readGraphSnapshot(page);
      if (!narrowBefore) throw new Error('graph snapshot unavailable at narrow width');
      await zoomIn.focus();
      await zoomIn.press('Enter');
      expect((await readGraphSnapshot(page))?.zoom).toBeGreaterThan(narrowBefore.zoom);
      expect((await readGraphSnapshot(page))?.selectedNodeRawIds).toContain(container.id);
      await expectNoHorizontalOverflow(page);
    },
  );

  test('keeps the graph, list, and details usable at a narrow viewport width', async ({
    page,
    docker,
  }) => {
    const network = await docker.createNetwork('responsive');
    const container = await docker.createContainer('responsive-container', {
      networks: [network.name],
    });
    const expected = docker.expectedTopology();

    await page.setViewportSize({ width: 390, height: 844 });
    await openApp(page);
    await expectGraph(page, expected);
    await expectNoHorizontalOverflow(page);

    const graphBox = await page.getByTestId('topology-graph').boundingBox();
    expect(graphBox).not.toBeNull();
    expect(graphBox!.width).toBeGreaterThan(250);
    expect(graphBox!.width).toBeLessThanOrEqual(390);

    const aside = page.locator('aside[aria-label="Topology browser"]');
    const asideBox = await aside.boundingBox();
    expect(asideBox).not.toBeNull();
    expect(asideBox!.y).toBeGreaterThan(graphBox!.y + graphBox!.height);

    await expect(page.getByTestId('search-input')).toBeVisible();
    await expect(page.getByTestId('theme-toggle')).toBeVisible();
    await expect(page.getByTestId('details-panel')).toHaveCount(0);

    await listButton(page, 'container', container.id).click();
    await expect(page.getByTestId('details-panel')).toBeVisible();
    await expect(listButton(page, 'container', container.id)).toHaveAttribute(
      'aria-pressed',
      'true',
    );
    await expect(page.getByTestId('details-container-id')).toHaveText(
      container.id,
    );
    await expectNoHorizontalOverflow(page);
  });
});
