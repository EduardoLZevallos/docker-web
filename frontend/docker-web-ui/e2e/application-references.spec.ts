import { expect, test } from './support/test';
import { openApp, readGraphSnapshot } from './support/ui';

test('real_declared_application_reference_is_directed_and_respects_visible_target', async ({ page, docker }) => {
  // GIVEN running source and target containers on one isolated user-defined bridge
  const network = await docker.createNetwork('application-reference-network');
  const target = await docker.createContainer('application-reference-db', { networks: [network.name] });
  const source = await docker.createContainer('application-reference-web', {
    networks: [network.name],
    labels: {
      'docker-web.reference.database': JSON.stringify({ host: 'db', port: 5432, network: network.name, target_container: target.name }),
    },
  });

  // WHEN the real backend topology is rendered and its reference layer is enabled
  await openApp(page);
  const toggle = page.getByRole('checkbox', { name: 'Application references' });
  await expect(toggle).toBeVisible();
  await expect(toggle).not.toBeChecked();
  await toggle.check();

  // THEN the directed edge appears, and filtering out the target removes that edge
  await expect.poll(async () => (await readGraphSnapshot(page))?.edges
    .filter((edge) => edge.kind === 'application_reference')
    .map((edge) => `${edge.rawSourceId}->${edge.rawTargetId}`)).toEqual([`${source.id}->${target.id}`]);
  await page.getByTestId('search-input').fill(source.name);
  await expect.poll(async () => (await readGraphSnapshot(page))?.edges
    .filter((edge) => edge.kind === 'application_reference').length).toBe(0);
});
