import { useMemo, useState } from "react";
import type { Container, HostListener, Network, NodeSelection, Topology } from "../types";
import {
  formatHostAddress,
  containerHealthLabel,
  getNetworkIpamConfigs,
  isCurrentBindingState,
  textOrDash,
} from "../utils/topology";
import { parseIpAddress } from "../utils/ipAddress";
import "./TopologyTable.css";

type SortKey =
  | "name"
  | "state"
  | "health"
  | "project"
  | "addresses"
  | "ports"
  | "driver"
  | "subnet"
  | "id"
  | "scope"
  | "members";
type SortDirection = "ascending" | "descending";
interface TopologyTableProps {
  containers: Container[];
  exposures: Topology['exposures'];
  hostListeners: HostListener[];
  hostListenerSources: Topology['host_listener_sources'];
  networks: Network[];
  selection: NodeSelection | null;
  onSelect: (selection: NodeSelection) => void;
  emptyContainerMessage: string;
  emptyNetworkMessage: string;
  networkMemberCounts: Record<string, number>;
}

function compareText(left: string, right: string): number {
  return left.localeCompare(right, undefined, {
    numeric: true,
    sensitivity: "base",
  });
}

function compareIp(left: string, right: string): number {
  const a = parseIpAddress(left);
  const b = parseIpAddress(right);
  if (a && b) {
    const aa = a.toByteArray();
    const bb = b.toByteArray();
    if (aa.length !== bb.length) return aa.length - bb.length;
    for (let index = 0; index < aa.length; index += 1) {
      const difference = (aa[index] ?? 0) - (bb[index] ?? 0);
      if (difference !== 0) return difference;
    }
  }
  return compareText(left, right);
}

function compareAddressLists(left: string, right: string): number {
  const a = left.split("|");
  const b = right.split("|");
  for (let index = 0; index < Math.max(a.length, b.length); index += 1) {
    if (!a[index]) return -1;
    if (!b[index]) return 1;
    const result = compareIp(a[index] ?? "", b[index] ?? "");
    if (result !== 0) return result;
  }
  return 0;
}

function sortInventory<T>(
  items: T[],
  key: SortKey,
  direction: SortDirection,
  value: (item: T, key: SortKey) => string | number | null,
  canonical: (item: T) => string[],
): T[] {
  return [...items].sort((left, right) => {
    const a = value(left, key);
    const b = value(right, key);
    if (a === null || b === null) {
      if (a === null && b !== null) return 1;
      if (b === null && a !== null) return -1;
    } else {
      const result =
        typeof a === "number" && typeof b === "number"
          ? a - b
          : key === "addresses"
            ? compareAddressLists(String(a), String(b))
            : compareText(String(a), String(b));
      if (result !== 0) return direction === "ascending" ? result : -result;
    }
    const leftTie = canonical(left);
    const rightTie = canonical(right);
    for (
      let index = 0;
      index < Math.max(leftTie.length, rightTie.length);
      index += 1
    ) {
      const result = compareText(leftTie[index] ?? "", rightTie[index] ?? "");
      if (result !== 0) return result;
    }
    return 0;
  });
}

function TopologyTable({
  containers,
  exposures,
  hostListeners,
  hostListenerSources,
  networks,
  selection,
  onSelect,
  emptyContainerMessage,
  emptyNetworkMessage,
  networkMemberCounts,
}: TopologyTableProps) {
  const [containerSort, setContainerSort] = useState<{
    key: SortKey;
    direction: SortDirection;
  }>({ key: "name", direction: "ascending" });
  const [networkSort, setNetworkSort] = useState<{
    key: SortKey;
    direction: SortDirection;
  }>({ key: "name", direction: "ascending" });
  const requestSort = (key: SortKey, group: "container" | "network") => {
    const current = group === "container" ? containerSort : networkSort;
    const update = group === "container" ? setContainerSort : setNetworkSort;
    update(
      key === current.key
        ? {
            key,
            direction:
              current.direction === "ascending" ? "descending" : "ascending",
          }
        : { key, direction: "ascending" },
    );
  };
  const sortedContainers = useMemo(
    () =>
      sortInventory(
        containers,
        containerSort.key,
        containerSort.direction,
        (container, key) => {
          switch (key) {
            case "name":
              return container.name || container.id;
            case "state":
              return container.state || container.status || null;
            case "health":
              return container.health;
            case "project":
              return container.compose_project;
            case "addresses":
              return (
                [
                  ...new Set(
                    Object.values(container.networks)
                      .flatMap((endpoint) => [
                        endpoint.ipv4_address,
                        endpoint.ipv6_address,
                        endpoint.ip_address,
                      ])
                      .filter((address): address is string => Boolean(address)),
                  ),
                ]
                  .sort(compareIp)
                  .join("|") || null
              );
            case "ports":
              return (
                container.ports
                  .filter((port) => port.public !== null)
                  .map((port) => port.public as number)
                  .sort((a, b) => a - b)[0] ?? null
              );
            default:
              return null;
          }
        },
        (container) => [
          container.compose_project ?? "",
          container.name,
          container.id,
        ],
      ),
    [containers, containerSort],
  );
  const sortedNetworks = useMemo(
    () =>
      sortInventory(
        networks,
        networkSort.key,
        networkSort.direction,
        (network, key) => {
          switch (key) {
            case "name":
              return network.name || network.id;
            case "driver":
              return network.driver || null;
            case "subnet":
              return (
                network.subnet ||
                network.ipam_configs?.find((config) => config.subnet)?.subnet ||
                null
              );
            case "id":
              return network.id;
            case "scope":
              return network.scope;
            case "members":
              return networkMemberCounts[network.id] ?? 0;
            default:
              return null;
          }
        },
        (network) => [network.scope, network.name, network.id],
      ),
    [networks, networkSort, networkMemberCounts],
  );
  const header = (
    key: SortKey,
    label: string,
    group: "container" | "network",
  ) => {
    const active = group === "container" ? containerSort : networkSort;
    return (
      <th
        scope="col"
        aria-sort={active.key === key ? active.direction : "none"}
      >
        <button type="button" onClick={() => requestSort(key, group)}>
          {label}
          {active.key === key
            ? active.direction === "ascending"
              ? " ▲"
              : " ▼"
            : ""}
        </button>
      </th>
    );
  };

  return (
    <section
      className="topology-table"
      aria-label="Topology inventory"
      data-testid="topology-table"
    >
      <h2>Containers</h2>
      <div
        className="topology-table-scroll"
        tabIndex={0}
        aria-label="Container inventory; scroll horizontally to see all columns"
      >
        <table aria-label="Container inventory">
          <thead>
            <tr>
              {header("name", "Name", "container")}
              {header("state", "State", "container")}
              {header("health", "Health", "container")}
              {header("project", "Project", "container")}
              {header("addresses", "IP addresses", "container")}
              {header("ports", "Published bindings", "container")}
              <th scope="col">Exposure</th>
              <th scope="col">Host listeners</th>
            </tr>
          </thead>
          <tbody>
            {sortedContainers.map((container) => (
              <tr
                key={container.id}
                className={
                  selection?.kind === "container" &&
                  selection.id === container.id
                    ? "is-selected"
                    : ""
                }
              >
                <th scope="row">
                  <button
                    type="button"
                    className="table-row-action"
                    aria-pressed={
                      selection?.kind === "container" &&
                      selection.id === container.id
                    }
                    onClick={() =>
                      onSelect({ kind: "container", id: container.id })
                    }
                  >
                    {textOrDash(container.name || container.id)}
                  </button>
                </th>
                <td>{textOrDash(container.state || container.status)}</td>
                <td className={container.health === "unhealthy" ? "health-unhealthy" : undefined} data-testid="container-health">{containerHealthLabel(container.health)}</td>
                <td>{textOrDash(container.compose_project)}</td>
                <td>
                  {Object.entries(container.networks)
                    .flatMap(([network, endpoint]) =>
                      [
                        endpoint.ipv4_address,
                        endpoint.ipv6_address,
                        endpoint.ip_address,
                      ]
                        .filter((address): address is string =>
                          Boolean(address),
                        )
                        .map((address) => `${network}: ${address}`),
                    )
                    .join(", ") || "—"}
                </td>
                <td>
                  {container.ports
                    .filter((port) => port.public !== null)
                    .map((port, index) => (
                      <span
                        className="table-binding"
                        key={`${port.host_ip ?? "missing"}-${port.public}-${port.private}-${port.protocol}-${index}`}
                      >
                        {isCurrentBindingState(container.state)
                          ? port.host_ip == null || port.host_ip.trim() === ""
                            ? "Docker engine (address unknown)"
                            : formatHostAddress(port.host_ip)
                          : `Saved · ${port.host_ip == null || port.host_ip.trim() === "" ? "Docker engine (address unknown)" : formatHostAddress(port.host_ip)}`}
                        :{port.public} → {port.private}/{port.protocol}
                      </span>
                    ))}
                </td>
                <td data-testid={`table-exposure-${container.id}`}>
                  {([...new Set(exposures.filter((row) => row.container_id === container.id).map((row) => row.classification))]).join(', ') || 'No exposure rows'}
                </td>
                <td data-testid={`table-host-listeners-${container.id}`}>{container.network_mode === 'host' ? hostListeners.filter((listener) => listener.container_id === container.id).map((listener) => `${listener.provenance} · ${listener.address ?? 'bind unknown'}:${listener.port}/${listener.protocol} · ${listener.socket_state ?? listener.attribution}`).join('; ') || hostListenerSources.map((source) => `${source.engine_id}: ${source.state}`).join('; ') || 'No listener rows' : 'Host networking not configured'}</td>
              </tr>
            ))}
          </tbody>
        </table>
        {containers.length === 0 && <p>{emptyContainerMessage}</p>}
      </div>
      <h2>Networks</h2>
      <div
        className="topology-table-scroll"
        tabIndex={0}
        aria-label="Network inventory; scroll horizontally to see all columns"
      >
        <table aria-label="Network inventory">
          <thead>
            <tr>
              {header("name", "Name", "network")}
              {header("driver", "Driver", "network")}
              {header("subnet", "Subnet", "network")}
              {header("id", "Network ID", "network")}
              {header("scope", "Scope", "network")}
              {header("members", "Members", "network")}
            </tr>
          </thead>
          <tbody>
            {sortedNetworks.map((network) => (
              <tr
                key={network.id}
                className={
                  selection?.kind === "network" && selection.id === network.id
                    ? "is-selected"
                    : ""
                }
              >
                <th scope="row">
                  <button
                    type="button"
                    className="table-row-action"
                    aria-pressed={
                      selection?.kind === "network" &&
                      selection.id === network.id
                    }
                    onClick={() =>
                      onSelect({ kind: "network", id: network.id })
                    }
                  >
                    {textOrDash(network.name || network.id)}
                  </button>
                </th>
                <td>{textOrDash(network.driver)}</td>
                <td>
                  {getNetworkIpamConfigs(network)
                    .map((config) => config.subnet)
                    .filter((subnet): subnet is string => Boolean(subnet))
                    .join(", ") || "—"}
                </td>
                <td>{network.id}</td>
                <td>{network.scope}</td>
                <td>{networkMemberCounts[network.id] ?? 0}</td>
              </tr>
            ))}
          </tbody>
        </table>
        {networks.length === 0 && <p>{emptyNetworkMessage}</p>}
      </div>
    </section>
  );
}

export default TopologyTable;
