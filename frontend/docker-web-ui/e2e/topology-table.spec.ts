import { expect, test } from "./support/test";
import { openApp } from "./support/ui";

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
