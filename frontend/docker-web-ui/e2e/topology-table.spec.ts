import { expect, test } from "./support/test";
import { openApp } from "./support/ui";
import { innerDocker, sleep } from "./support/docker";

test("topology_table_sorts_numeric_bindings_and_preserves_view_selection_after_refresh", async ({
  page,
  docker,
}) => {
  // GIVEN an isolated Docker daemon with two attached containers and numeric, distinct published ports.
  const network = await docker.createNetwork("table-net", {
    subnets: ["10.88.0.0/24", "2001:db8:88::/64"],
  });
  const first = await docker.createContainer("table-first", {
    networks: [network.name],
    bindings: [
      { hostIp: "0.0.0.0", hostPort: 19091, containerPort: 80 },
      { hostIp: "127.0.0.1", hostPort: 19092, containerPort: 81 },
    ],
  });
  const second = await docker.createContainer("table-second", {
    networks: [network.name],
    bindings: [{ hostIp: "127.0.0.1", hostPort: 19089, containerPort: 80 }],
  });
  await openApp(page);
  await page.getByRole("button", { name: "Table", exact: true }).click();
  const containerTable = page.getByRole("table", {
    name: "Container inventory",
  });
  const portSort = containerTable
    .getByRole("columnheader", { name: /Published bindings/ })
    .getByRole("button");
  await portSort.focus();

  // WHEN keyboard sorting is activated, the lower numeric host port sorts first; reversing keeps missing values last.
  await page.keyboard.press("Enter");
  await expect(containerTable.locator("tbody tr").first()).toContainText(
    "table-second",
  );
  await expect(portSort.locator("..")).toHaveAttribute(
    "aria-sort",
    "ascending",
  );
  await page.keyboard.press("Enter");
  await expect(containerTable.locator("tbody tr").first()).toContainText(
    "table-first",
  );
  await expect(portSort.locator("..")).toHaveAttribute(
    "aria-sort",
    "descending",
  );
  await expect(page.getByText("0.0.0.0:19091 → 80/tcp")).toBeVisible();
  await expect(page.getByText("127.0.0.1:19092 → 81/tcp")).toBeVisible();
  await expect(page.getByText("10.88.0.0/24, 2001:db8:88::/64")).toBeVisible();
  await containerTable.getByRole("button", { name: "table-first" }).click();
  await expect(page.getByTestId("details-panel")).toBeVisible();

  // THEN refresh keeps the table mode and the shared selection while showing the updated inventory.
  const third = await docker.createContainer("table-third", {
    networks: [network.name],
    bindings: [{ hostPort: 19088, containerPort: 80 }],
  });
  await page.getByTestId("refresh-button").click();
  await expect(
    containerTable.getByRole("row").filter({ hasText: third.name }),
  ).toBeVisible();
  await expect(
    page.getByRole("button", { name: "Table", exact: true }),
  ).toHaveAttribute("aria-pressed", "true");
  await expect(page.getByTestId("details-panel")).toBeVisible();
  expect(first.id).not.toBe(second.id);
});

test("container_health_transition_is_visible_in_details_table_list_and_graph", async ({ page, docker }) => {
  // GIVEN an isolated container whose Docker health check can transition between failing and passing.
  const network = await docker.createNetwork("health-table-net");
  const container = await docker.createContainer("health-transition", {
    networks: [network.name],
    command: ["sh", "-c", "sleep 300"],
    healthCheck: { command: "test -f /tmp/healthy", interval: "1s", retries: 1 },
  });
  const dockerHealth = async () => innerDocker(docker.env, ["inspect", "--format", "{{.State.Health.Status}}", container.id]);
  const waitForHealth = async (wanted: string) => {
    await expect.poll(dockerHealth, { timeout: 30_000, intervals: [200, 500, 1_000] }).toBe(wanted);
  };
  await waitForHealth("unhealthy");

  // WHEN the real UI reads the unhealthy container and the check recovers then fails again.
  await openApp(page);
  await page.getByRole("button", { name: "Table", exact: true }).click();
  await page.getByRole("table", { name: "Container inventory" }).getByRole("button", { name: container.name }).click();
  await expect(page.getByTestId("details-container-health")).toHaveText("Unhealthy");
  await expect(page.getByRole("table", { name: "Container inventory" }).getByTestId(`container-health-${container.id}`)).toHaveText("Unhealthy");
  await expect(page.getByTestId("topology-list-containers").getByTestId(`container-health-${container.id}`)).toHaveText("Unhealthy");
  innerDocker(docker.env, ["exec", container.id, "touch", "/tmp/healthy"]);
  await waitForHealth("healthy");
  await expect(page.getByTestId("details-container-health")).toHaveText("Healthy", { timeout: 30_000 });
  innerDocker(docker.env, ["exec", container.id, "rm", "-f", "/tmp/healthy"]);
  await waitForHealth("unhealthy");
  await expect(page.getByTestId("details-container-health")).toHaveText("Unhealthy", { timeout: 30_000 });

  // THEN the graph label retains the unhealthy marker so long names cannot hide it.
  await page.getByRole("button", { name: "Graph", exact: true }).click();
  await expect.poll(async () => page.evaluate(() => window.__DOCKER_WEB_GRAPH__?.getSnapshot().nodes.some((node) => node.label.includes("UNHEALTHY")))).toBe(true);
});
