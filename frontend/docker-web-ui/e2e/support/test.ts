import { test as base, expect } from '@playwright/test';
import type { E2EEnvironment } from './env';
import { e2eEnvironment } from './env';
import { DockerFixture } from './fixtures';
import { mkdir, writeFile } from 'node:fs/promises';
import { resolve } from 'node:path';

interface BrowserE2EFixtures {
  e2eEnvironment: E2EEnvironment;
  docker: DockerFixture;
}

export const test = base.extend<BrowserE2EFixtures>({
  page: async ({ page, context }, use, testInfo) => {
    if (process.env.E2E_COVERAGE !== 'true') {
      await use(page);
      return;
    }
    const session = await context.newCDPSession(page);
    await session.send('Profiler.enable');
    await session.send('Profiler.startPreciseCoverage', {
      callCount: false,
      detailed: true,
    });
    try {
      await use(page);
    } finally {
      const { result } = await session.send('Profiler.takePreciseCoverage');
      const dir = resolve(process.env.E2E_COVERAGE_RAW_DIR ?? 'coverage/raw');
      await mkdir(dir, { recursive: true });
      const mode = process.env.E2E_HOST_MODE ?? 'single';
      await writeFile(
        resolve(dir, `${mode}-${testInfo.workerIndex}-${testInfo.retry}-${testInfo.testId.replace(/[^a-zA-Z0-9_-]/g, '_')}.json`),
        JSON.stringify(result),
      );
      await session.send('Profiler.stopPreciseCoverage');
      await session.detach();
    }
  },
  e2eEnvironment: async ({}, use) => {
    await use(e2eEnvironment());
  },
  docker: async ({ e2eEnvironment }, use, testInfo) => {
    const fixture = new DockerFixture(e2eEnvironment, testInfo.title);
    try {
      await use(fixture);
    } finally {
      await fixture.cleanup();
    }
  },
});

export { expect };
export type { E2EEnvironment };
