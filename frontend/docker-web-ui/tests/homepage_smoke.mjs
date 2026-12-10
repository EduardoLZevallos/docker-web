import { chromium, expect } from '@playwright/test';

const [port, mode, runId, containerId, networkId, tracePath] = process.argv.slice(2);
const homepageUrl = `https://homepage.localhost:${port}`;
const deniedUrl = `https://unlisted.localhost:${port}`;
const appUrl = `https://docker-web.localhost:${port}`;
const widgetSelector = `iframe[src^="${appUrl}"]`;
const browser = await chromium.launch({
  headless: true,
  args: ['--host-resolver-rules=MAP *.localhost 127.0.0.1'],
});
const context = await browser.newContext({ ignoreHTTPSErrors: true, viewport: { width: 1440, height: 1000 } });
const trace = await context.tracing.start({ screenshots: true, snapshots: true, sources: true });
const diagnostics = [];

async function readGraphViewport(frame, rawId, kind = 'container') {
  const graph = frame.getByTestId('topology-graph');
  const viewport = await graph.evaluate((element, { rawId, kind }) => {
    // Cytoscape exposes its production core on the graph container; use it only
    // to locate the rendered node and observe the real viewport state.
    const cy = element._cyreg?.cy;
    if (!cy) throw new Error('Cytoscape core is not attached to the graph container');
    const node = cy.getElementById(`${kind}:${rawId}`);
    if (node.empty()) throw new Error(`Rendered ${kind} node ${rawId} is missing`);
    return { zoom: cy.zoom(), position: node.renderedPosition() };
  }, { rawId, kind });

  return { graph, ...viewport };
}

try {
  // GIVEN an isolated browser context and a real Homepage widget URL
  const page = await context.newPage();
  page.on('console', (message) => diagnostics.push(message.text()));
  page.on('requestfailed', (request) => diagnostics.push(`${request.url()} ${request.failure()?.errorText ?? ''}`));

  // WHEN Homepage is opened through the private TLS gateway
  const homepageResponse = await page.goto(homepageUrl, { waitUntil: 'domcontentloaded' });
  expect(homepageResponse?.ok(), 'Homepage itself must load successfully').toBeTruthy();
  const widget = page.locator(widgetSelector);
  await expect(widget, 'Homepage iframe widget must exist').toHaveAttribute('src', appUrl);
  expect(await widget.evaluate((element) => element.clientHeight)).toBeGreaterThan(500);
  const frame = page.frameLocator(widgetSelector);

  // THEN the iframe policy result is distinguished from a reachability failure
  if (mode === 'default') {
    const directPage = await context.newPage();
    const directResponse = await directPage.goto(appUrl);
    expect(directResponse?.ok(), 'Docker Web must be reachable outside the iframe').toBeTruthy();
    expect(directResponse?.headers()['x-frame-options']).toBe('DENY');
    await expect(frame.getByTestId('app-root')).toHaveCount(0);
    await expect.poll(() => diagnostics.join('\n')).toMatch(/X-Frame-Options|frame-ancestors/i);
    await directPage.close();
  } else {
    if (mode === 'auth') {
      await frame.getByLabel('Password').fill('isolated-smoke-password');
      await frame.getByRole('button', { name: 'Sign in' }).click();
    }
    await expect(frame.getByTestId('app-root')).toBeVisible({ timeout: 30000 });
    await expect(frame.getByTestId('topology-graph')).toBeVisible();
    await expect(frame.getByTestId('node-select-container-' + containerId)).toBeVisible();
    await expect(frame.getByTestId('node-select-network-' + networkId)).toBeVisible();

    // WHEN a user searches and selects the seeded fixture container
    await frame.getByTestId('search-input').fill(`docker-web-smoke-container-${runId}`);
    const containerNode = frame.getByTestId(`node-select-container-${containerId}`);
    await expect(containerNode).toBeVisible();
    await frame.getByTestId('search-input').fill('no-such-docker-web-fixture');
    await expect(frame.getByTestId('container-list-empty')).toBeVisible();
    await frame.getByTestId('search-input').fill(`docker-web-smoke-container-${runId}`);
    await expect(containerNode).toBeVisible();

    // WHEN a user clicks the rendered Cytoscape node with a real pointer
    const rendered = await readGraphViewport(frame, containerId);
    await rendered.graph.click({ position: rendered.position });
    await expect(frame.getByTestId('details-container')).toBeVisible();
    await expect(frame.getByTestId('details-container-id')).toContainText(containerId.slice(0, 12));

    // THEN the graph zoom control changes the production iframe viewport
    const initialZoom = (await readGraphViewport(frame, containerId)).zoom;
    await frame.getByTestId('zoom-in-button').click();
    await expect.poll(async () => (await readGraphViewport(frame, containerId)).zoom).toBeGreaterThan(initialZoom);
    const zoomedIn = (await readGraphViewport(frame, containerId)).zoom;
    await frame.getByTestId('zoom-out-button').click();
    await expect.poll(async () => (await readGraphViewport(frame, containerId)).zoom).toBeLessThan(zoomedIn);

    // WHEN the user selects the seeded network
    await frame.getByTestId('search-clear').click();
    const renderedNetwork = await readGraphViewport(frame, networkId, 'network');
    await renderedNetwork.graph.click({ position: renderedNetwork.position });

    // THEN the network details are available in the same iframe
    await expect(frame.getByTestId('details-network')).toBeVisible();
    await expect(frame.getByTestId('details-network-id')).toContainText(networkId.slice(0, 12));
    await page.screenshot({ path: 'test-results/homepage-demo.png', fullPage: true });

    // GIVEN a valid but unlisted Homepage origin
    const deniedPage = await context.newPage();
    const deniedDiagnostics = [];
    deniedPage.on('console', (message) => deniedDiagnostics.push(message.text()));
    deniedPage.on('requestfailed', (request) => deniedDiagnostics.push(`${request.url()} ${request.failure()?.errorText ?? ''}`));

    // WHEN that Homepage attempts to load the otherwise reachable Docker Web app
    const deniedHomepage = await deniedPage.goto(deniedUrl, { waitUntil: 'domcontentloaded' });
    expect(deniedHomepage?.ok(), 'Unlisted Homepage itself must load').toBeTruthy();
    const deniedWidget = deniedPage.locator(widgetSelector);
    await expect(deniedWidget).toHaveAttribute('src', appUrl);
    const directDeniedCheck = await context.newPage();
    const directAllowed = await directDeniedCheck.goto(appUrl);
    expect(directAllowed?.ok(), 'Docker Web app must remain reachable directly').toBeTruthy();
    await expect(deniedPage.frameLocator(widgetSelector).getByTestId('app-root')).toHaveCount(0);
    await expect.poll(() => deniedDiagnostics.join('\n')).toMatch(/frame-ancestors|Content Security Policy/i);
    await directDeniedCheck.close();
    await deniedPage.close();
  }
} catch (error) {
  console.error(`Homepage ${mode} smoke failed. Browser policy diagnostics: ${diagnostics.join(' | ')}`);
  throw error;
} finally {
  await context.tracing.stop({ path: tracePath });
  await context.close();
  await browser.close();
}
