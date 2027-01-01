import { useMemo, useState } from "react";
import type { Container, EngineStatus, Exposure, HostListener, Network, NodeSelection, Topology } from "../types";
import {
  exposureContainerId,
  formatHostAddress,
  formatPort,
  getNetworkIpamConfigs,
  isCurrentBindingState,
  containerHealthLabel,
  textOrDash,
} from "../utils/topology";
import { parseIpAddress } from "../utils/ipAddress";
import "./TopologyTable.css";

type SortKey =
  | "host"
  | "name"
  | "state"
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
  exposures: Exposure[];
  hostListeners: HostListener[];
  hostListenerSources: Topology['host_listener_sources'];
  networks: Network[];
  hosts: EngineStatus[];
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

interface IpRank {
  text: string;
  bytes: number[] | null;
}

function ipRank(value: string, cidr = false): IpRank {
  const address = cidr ? value.split("/", 1)[0] ?? value : value;
  return { text: value, bytes: parseIpAddress(address)?.toByteArray() ?? null };
}

function compareIpRanks(left: IpRank, right: IpRank): number {
  if (left.bytes && right.bytes) {
    if (left.bytes.length !== right.bytes.length) {
      return left.bytes.length - right.bytes.length;
    }
    for (let index = 0; index < left.bytes.length; index += 1) {
      const difference = (left.bytes[index] ?? 0) - (right.bytes[index] ?? 0);
      if (difference !== 0) return difference;
    }
  }
  return compareText(left.text, right.text);
}

function sortIpAddresses(addresses: string[], cidr = false): string[] {
  return addresses
    .map((address) => ipRank(address, cidr))
    .sort(compareIpRanks)
    .map((rank) => rank.text);
}

function sortInventory<T>(
  items: T[],
  key: SortKey,
  direction: SortDirection,
  value: (item: T, key: SortKey) => string | number | string[] | null,
  canonical: (item: T) => string[],
): T[] {
  const ranked = items.map((item) => ({
    item,
    value: value(item, key),
    tie: canonical(item),
  }));
  const ipRanks = new Map<string, IpRank>();
  for (const { value: rankValue } of ranked) {
    const addresses = Array.isArray(rankValue)
      ? rankValue
      : key === "subnet" && typeof rankValue === "string"
        ? [rankValue]
        : [];
    for (const address of addresses) {
      if (!ipRanks.has(address)) {
        ipRanks.set(address, ipRank(address, key === "subnet"));
      }
    }
  }
  const compareRankedIp = (left: string, right: string): number => {
    return compareIpRanks(
      ipRanks.get(left) ?? ipRank(left, key === "subnet"),
      ipRanks.get(right) ?? ipRank(right, key === "subnet"),
    );
  };
  return ranked.sort((left, right) => {
    const a = left.value;
    const b = right.value;
    if (a === null || b === null) {
      if (a === null && b !== null) return 1;
      if (b === null && a !== null) return -1;
    } else {
      const result =
        typeof a === "number" && typeof b === "number"
          ? a - b
          : key === "addresses" && Array.isArray(a) && Array.isArray(b)
            ? compareAddressLists(a, b, compareRankedIp)
            : key === "subnet"
              ? compareRankedIp(String(a), String(b))
              : compareText(String(a), String(b));
      if (result !== 0) return direction === "ascending" ? result : -result;
    }
    const leftTie = left.tie;
    const rightTie = right.tie;
    for (
      let index = 0;
      index < Math.max(leftTie.length, rightTie.length);
      index += 1
    ) {
      const result = compareText(leftTie[index] ?? "", rightTie[index] ?? "");
      if (result !== 0) return result;
    }
    return 0;
  }).map(({ item }) => item);
}

function compareAddressLists(
  a: string[],
  b: string[],
  compare: (left: string, right: string) => number,
): number {
  for (let index = 0; index < Math.max(a.length, b.length); index += 1) {
    if (a[index] === undefined) return -1;
    if (b[index] === undefined) return 1;
    const result = compare(a[index] ?? "", b[index] ?? "");
    if (result !== 0) return result;
  }
  return 0;
}

function distinctEndpointAddresses(endpoint: Container["networks"][string]): string[] {
  const seen = new Set<string>();
  return [endpoint.ipv4_address, endpoint.ipv6_address, endpoint.ip_address]
    .filter((address): address is string => Boolean(address))
    .filter((address) => {
      const key = canonicalAddressKey(address);
      if (seen.has(key)) return false;
      seen.add(key);
      return true;
    });
}

function canonicalAddressKey(address: string): string {
  const parsed = parseIpAddress(address);
  return parsed ? `${parsed.kind()}:${parsed.toByteArray().join(".")}` : address;
}

function containerAddressEntries(container: Container): Array<[string, string]> {
  return Object.entries(container.networks).flatMap(([network, endpoint]) =>
    distinctEndpointAddresses(endpoint).map(
      (address): [string, string] => [network, address],
    ),
  );
}

function networkSubnets(network: Network): string[] {
  return sortIpAddresses(
    getNetworkIpamConfigs(network)
    .map((config) => config.subnet)
    .filter((subnet): subnet is string => Boolean(subnet)),
    true,
  );
}

function formatTableBinding(
  port: Container["ports"][number],
  state: string | null | undefined,
): string {
  const host =
    port.host_ip == null || port.host_ip.trim() === ""
      ? "Docker engine (address unknown)"
      : formatHostAddress(port.host_ip);
  const saved = isCurrentBindingState(state) ? "" : "Saved · ";
  return `${saved}${host}:${formatPort(port).replace(":", " → ")}`;
}

function TopologyTable({
  containers,
  exposures,
  hostListeners,
  hostListenerSources,
  networks,
  hosts,
  selection,
  onSelect,
  emptyContainerMessage,
  emptyNetworkMessage,
  networkMemberCounts,
}: TopologyTableProps) {
  const hostLabel = (hostId: string | null | undefined) =>
    hostId
      ? hosts.find((host) => host.id === hostId)?.name ?? hostId
      : "—";
  const containerNameCounts = useMemo(() => {
    const counts = new Map<string, number>();
    for (const container of containers) {
      const name = container.name || container.id;
      counts.set(name, (counts.get(name) ?? 0) + 1);
    }
    return counts;
  }, [containers]);
  const networkNameCounts = useMemo(() => {
    const counts = new Map<string, number>();
    for (const network of networks) {
      const name = network.name || network.id;
      counts.set(name, (counts.get(name) ?? 0) + 1);
    }
    return counts;
  }, [networks]);
  const projectHosts = useMemo(() => {
    const byProject = new Map<string, Set<string | null>>();
    for (const container of containers) {
      if (!container.compose_project) continue;
      const projectHostsForName = byProject.get(container.compose_project) ?? new Set();
      projectHostsForName.add(container.host_id ?? null);
      byProject.set(container.compose_project, projectHostsForName);
    }
    return byProject;
  }, [containers]);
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
            case "host":
              return hostLabel(container.host_id);
            case "name":
              return container.name || container.id;
            case "state":
              return container.state || container.status || null;
            case "project":
              return container.compose_project;
            case "addresses":
              const addresses = sortIpAddresses([
                ...new Map(
                  containerAddressEntries(container).map(([, address]) => [
                    canonicalAddressKey(address),
                    address,
                  ]),
                ).values(),
              ]);
              return addresses.length > 0 ? addresses : null;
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
    [containers, containerSort, hosts],
  );
  const sortedNetworks = useMemo(
    () =>
      sortInventory(
        networks,
        networkSort.key,
        networkSort.direction,
        (network, key) => {
          switch (key) {
            case "host":
              return hostLabel(network.host_id);
            case "name":
              return network.name || network.id;
            case "driver":
              return network.driver || null;
            case "subnet":
              return networkSubnets(network)[0] ?? null;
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
    [networks, networkSort, networkMemberCounts, hosts],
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
              {header("host", "Host", "container")}
              {header("state", "State", "container")}
              <th scope="col">Health</th>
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
                    aria-label={
                      (containerNameCounts.get(container.name || container.id) ?? 0) > 1
                        ? `Select container ${container.name || container.id} on ${hostLabel(container.host_id)}`
                        : undefined
                    }
                    onClick={() =>
                      onSelect({ kind: "container", id: container.id })
                    }
                  >
                    {textOrDash(container.name || container.id)}
                  </button>
                </th>
                <td>{hostLabel(container.host_id)}</td>
                <td>{textOrDash(container.state || container.status)}</td>
                <td data-testid={`container-health-${container.id}`} className={container.health === 'unhealthy' ? 'health-unhealthy' : undefined}>{containerHealthLabel(container.health)}</td>
                <td>
                  {container.compose_project
                    ? (projectHosts.get(container.compose_project)?.size ?? 0) > 1
                      ? `${container.compose_project} · ${hostLabel(container.host_id)}`
                      : container.compose_project
                    : "—"}
                </td>
                <td>
                  {containerAddressEntries(container)
                    .map(([network, address]) => `${network}: ${address}`)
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
                        {formatTableBinding(port, container.state)}
                      </span>
                    ))}
                </td>
                <td data-testid={`table-exposure-${container.id}`}>
                  {[...new Set(exposures.filter((row) => exposureContainerId(row) === container.id).map((row) => row.classification))].join(', ') || 'No exposure rows'}
                </td>
                <td data-testid={`table-host-listeners-${container.id}`}>{container.network_mode === 'host' ? hostListeners.filter((listener) => listener.container_id === container.id).map((listener) => `${listener.provenance} · ${listener.address ?? 'bind unknown'}:${listener.port}/${listener.protocol} · ${listener.socket_state ?? listener.attribution}`).join('; ') || hostListenerSources.filter((source) => source.engine_id === container.host_id).map((source) => `${source.engine_id}: ${source.state}`).join('; ') || 'No listener rows' : 'Host networking not configured'}</td>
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
              {header("host", "Host", "network")}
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
                    aria-label={
                      (networkNameCounts.get(network.name || network.id) ?? 0) > 1
                        ? `Select network ${network.name || network.id} on ${hostLabel(network.host_id)}`
                        : undefined
                    }
                    onClick={() =>
                      onSelect({ kind: "network", id: network.id })
                    }
                  >
                    {textOrDash(network.name || network.id)}
                  </button>
                </th>
                <td>{hostLabel(network.host_id)}</td>
                <td>{textOrDash(network.driver)}</td>
                <td>
                  {networkSubnets(network).join(", ") || "—"}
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
