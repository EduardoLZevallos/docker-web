import { expect, test } from "@playwright/test";

const ids = {
  alpha: "1".repeat(64),
  beta: "2".repeat(64),
  network: "a".repeat(64),
};
const topology = {
  containers: [
    {
      id: ids.beta,
      name: "beta",
      image: "alpine",
      status: "Up",
      state: "running",
      created: 2,
      ports: [
        { private: 80, public: 10000, protocol: "tcp", host_ip: "0.0.0.0" },
        { private: 81, public: 9000, protocol: "tcp", host_ip: null },
      ],
      networks: {
        web: {
          network_id: ids.network,
          ipv4_address: "10.0.0.2",
          ipv6_address: null,
          ip_address: "10.0.0.2",
          mac_address: null,
        },
      },
    },
    {
      id: ids.alpha,
      name: "alpha",
      image: "alpine",
      status: "Exited",
      state: "exited",
      created: 1,
      ports: [],
      networks: {
        web: {
          network_id: ids.network,
          ipv4_address: "10.0.0.10",
          ipv6_address: null,
          ip_address: "10.0.0.10",
          mac_address: null,
        },
      },
    },
  ],
  networks: [
    {
      id: ids.network,
      name: "web",
      driver: "bridge",
      scope: "local",
      subnet: "10.99.0.0/24",
      ipam_configs: [
        { subnet: "2001:db8::/64", gateway: null },
        { subnet: "10.0.0.0/24", gateway: null },
      ],
      internal: false,
      containers: [],
    },
    {
      id: "b".repeat(64),
      name: "vlan",
      driver: "bridge",
      scope: "local",
      subnet: "10.1.0.0/24",
      ipam_configs: [
        { subnet: "10.20.0.0/24", gateway: null },
        { subnet: "2001:db8:20::/64", gateway: null },
      ],
      internal: false,
      containers: [],
    },
  ],
  edges: [],
  timestamp: "2026-12-11T00:00:00Z",
};

test("topology_table_reuses_filtered_inventory_and_keeps_bindings_intact", async ({
  page,
}) => {
  // GIVEN an inventory containing a wildcard host, an absent host address, and an unpublished container.
  await page.route("**/api/**", async (route) => {
    const path = new URL(route.request().url()).pathname;
    const body =
      path === "/api/auth/status"
        ? { enabled: false, authenticated: true }
        : path === "/api/config"
          ? { theme: "light", demo_mode: false, discovery_interval: 30 }
          : path === "/api/topology"
            ? topology
            : null;
    if (body === null) {
      await route.abort();
      return;
    }
    await route.fulfill({
      status: 200,
      contentType: "application/json",
      body: JSON.stringify(body),
    });
  });
  await page.goto("/");
  await page.getByRole("button", { name: "Table" }).click();

  // WHEN the IP address list and mixed-family subnet lists are sorted.
  const containers = page
    .getByTestId("topology-table")
    .locator("tbody")
    .first();
  await expect(containers.getByRole("row")).toHaveCount(2);
  await expect(containers.getByRole("row").first()).toContainText("alpha");
  const addressesSort = page
    .getByRole("table", { name: "Container inventory" })
    .getByRole("columnheader", { name: /IP addresses/ })
    .getByRole("button");
  await addressesSort.click();
  await expect(containers.getByRole("row").first()).toContainText("beta");
  const subnetSort = page
    .getByRole("table", { name: "Network inventory" })
    .getByRole("columnheader", { name: "Subnet" })
    .getByRole("button");
  await subnetSort.click();
  await expect(
    page.getByRole("table", { name: "Network inventory" }).locator("tbody tr").first(),
  ).toContainText("web");
  await expect(
    page.getByRole("table", { name: "Network inventory" }).locator("tbody tr").last(),
  ).toContainText("vlan");
  await expect(page.getByText("10.0.0.0/24, 2001:db8::/64")).toBeVisible();
  await expect(page.getByText("10.20.0.0/24, 2001:db8:20::/64")).toBeVisible();

  // WHEN the table is sorted by published bindings.
  const portSort = page
    .getByRole("table", { name: "Container inventory" })
    .getByRole("columnheader", { name: /Published bindings/ })
    .getByRole("button");
  await portSort.click();
  await expect(containers.getByRole("row").first()).toContainText("beta");
  await expect(containers.getByRole("row").last()).toContainText("alpha");
  await portSort.click();
  await expect(containers.getByRole("row").last()).toContainText("alpha");
  await expect(page.getByText("0.0.0.0:10000 → 80/tcp")).toBeVisible();
  await expect(page.getByText("web: 10.0.0.2", { exact: true })).toHaveCount(1);
  await expect(
    page.getByText("Docker engine (address unknown):9000 → 81/tcp"),
  ).toBeVisible();
  await page.getByRole("searchbox").fill("beta");

  // THEN the table shows only the matching container and row selection opens shared details.
  await expect(containers.getByRole("row")).toHaveCount(1);
  await containers.getByRole("button", { name: "beta" }).click();
  await expect(page.getByTestId("details-panel")).toBeVisible();
});
