import { execFileSync } from 'node:child_process';
import { readFile, rename, unlink, writeFile } from 'node:fs/promises';
import type { APIRequestContext } from '@playwright/test';
import { innerDocker, innerDockerJson } from './support/docker';
import type { DockerFixture, FixtureContainer } from './support/fixtures';
import { expect, test } from './support/test';
import { openApp } from './support/ui';

type SocketRecord = {
  protocol: 'tcp' | 'udp';
  address: string;
  address_family: 'ipv4' | 'ipv6';
  port: number;
  socket_state: 'tcp_listen' | 'udp_bound';
};

type SocketOwner = {
  process_started_at: string;
  namespace_id: string;
  sockets: SocketRecord[];
};

type ObservedSocket = SocketRecord & {
  container_id: string | null;
  container_started_at: string | null;
  pid: number;
  process_started_at: string;
  namespace_id: string;
};

type ListenerRow = {
  container_id: string | null;
  provenance: 'observed' | 'configured' | 'estimated';
  protocol: string;
  address: string | null;
  port: number;
};

type TopologyResponse = {
  host_listener_sources: { engine_id: string; state: string }[];
  host_listeners: ListenerRow[];
  containers: { id: string; ports: { public: number | null }[] }[];
  exposures: { container_id: string | null; kind: string }[];
};

// The process holds actual TCP LISTEN and UDP-bound sockets for its entire
// lifetime. It emits the kernel-derived start identity and socket addresses.
const listenerProcess = `
import datetime
import json
import os
import socket
import time

stat = open("/proc/self/stat", encoding="utf8").read().rsplit(") ", 1)[1].split()
start_ticks = int(stat[19])
boot_time = time.time() - time.clock_gettime(time.CLOCK_BOOTTIME)
started = datetime.datetime.fromtimestamp(
    boot_time + start_ticks / os.sysconf("SC_CLK_TCK"), datetime.timezone.utc
)
sockets = []
records = []
for protocol, kind in (("tcp", socket.SOCK_STREAM), ("udp", socket.SOCK_DGRAM)):
    sock = socket.socket(socket.AF_INET, kind)
    sock.bind(("127.0.0.1", 0))
    if protocol == "tcp":
        sock.listen()
    address, port = sock.getsockname()
    sockets.append(sock)
    records.append({
        "protocol": protocol, "address": address, "address_family": "ipv4",
        "port": port, "socket_state": "tcp_listen" if protocol == "tcp" else "udp_bound",
    })

print(json.dumps({
    "namespace_id": os.readlink("/proc/self/ns/pid"),
    "process_started_at": started.isoformat(),
    "sockets": records,
}), flush=True)
time.sleep(3600)
`;

const snapshot = (listeners: ObservedSocket[], extra: Record<string, unknown> = {}) => ({
  schema_version: 1,
  engine_id: process.env.E2E_HOST_LISTENER_ENGINE_ID ?? 'local',
  generated_at: new Date().toISOString(),
  status: 'available',
  listeners,
  ...extra,
});

function fixturePaths() {
  const path = process.env.E2E_HOST_LISTENER_SNAPSHOT_FILE;
  const hintName = process.env.E2E_HOST_LISTENER_HINT_NAME;
  if (!path || !hintName) throw new Error('Run host listener tests through the managed frontend runner');
  const replace = async (contents: string) => {
    const next = `${path}.next`;
    await writeFile(next, contents);
    await rename(next, path);
  };
  return { path, hintName, replace };
}

async function getTopology(request: APIRequestContext, backendUrl: string): Promise<TopologyResponse> {
  const response = await request.get(new URL('/api/topology', backendUrl).href, { timeout: 10_000 });
  expect(response.ok()).toBe(true);
  return response.json();
}

function inspectedState(docker: DockerFixture, container: FixtureContainer) {
  return innerDockerJson<{ StartedAt: string; Pid: number }>(docker.env, [
    'inspect', '--format', '{{json .State}}', container.id,
  ]);
}

async function readObservedSockets(docker: DockerFixture, container: FixtureContainer) {
  const state = inspectedState(docker, container);
  const logLine = () => innerDocker(docker.env, ['logs', container.id])
    .split('\n').findLast((line) => line.startsWith('{'));
  await expect.poll(logLine).toBeTruthy();
  const record = logLine();
  if (!record) throw new Error('Host-listener process did not report socket identity');
  const owned = JSON.parse(record) as SocketOwner;
  expect(state.Pid).toBeGreaterThan(0);
  expect(owned.sockets).toHaveLength(2);
  return owned.sockets.map((socket): ObservedSocket => ({
    ...socket,
    container_id: container.id,
    container_started_at: state.StartedAt,
    pid: state.Pid,
    process_started_at: owned.process_started_at,
    namespace_id: owned.namespace_id,
  }));
}

const source = (state: string) => expect.objectContaining({
  engine_id: process.env.E2E_HOST_LISTENER_ENGINE_ID ?? 'local',
  state,
});

test('host_listeners_two_real_owners_attribute_tcp_and_udp_and_invalidate_restarts', async ({
  page, docker, request, e2eEnvironment,
}) => {
  test.setTimeout(150_000);
  // GIVEN two host-network containers which each own real TCP and UDP sockets
  const { path, hintName, replace } = fixturePaths();
  const original = await readFile(path, 'utf8');
  innerDocker(docker.env, ['pull', 'python:3.12-alpine'], { timeoutMs: 90_000 });
  const project = 'host-listeners-fixture';
  const first = await docker.createContainer('listener-one', {
    name: hintName,
    image: 'python:3.12-alpine',
    networks: ['host'],
    command: ['python3', '-u', '-c', listenerProcess],
    exposePorts: [26002, '26003/sctp'],
    composeProject: project,
    composeService: 'listener-one',
  });
  const second = await docker.createContainer('listener-two', {
    image: 'python:3.12-alpine',
    networks: ['host'],
    command: ['python3', '-u', '-c', listenerProcess],
    composeProject: 'other-listener-project',
    composeService: 'listener-two',
  });
  const firstSockets = await readObservedSockets(docker, first);
  const secondSockets = await readObservedSockets(docker, second);
  expect(firstSockets[0].namespace_id).not.toBe(secondSockets[0].namespace_id);
  expect(firstSockets[0].port).not.toBe(secondSockets[0].port);
  expect(firstSockets[1].port).not.toBe(secondSockets[1].port);

  try {
    // WHEN the external fixture atomically publishes the recorded observation
    await replace(JSON.stringify(snapshot([...firstSockets, ...secondSockets])));
    const load = () => getTopology(request, e2eEnvironment.backendUrl);
    const expected = [...firstSockets, ...secondSockets].map((row) => expect.objectContaining({
      container_id: row.container_id,
      provenance: 'observed',
      protocol: row.protocol,
      address: row.address,
      port: row.port,
      socket_state: row.socket_state,
    }));

    // THEN the API and UI show individually attributed listeners separately from Docker bindings
    await expect.poll(async () => (await load()).host_listeners).toEqual(expect.arrayContaining(expected));
    const live = await load();
    expect(live.host_listener_sources).toContainEqual(source('observed'));
    expect(live.host_listeners.filter((row) => row.provenance === 'observed')).toHaveLength(4);
    expect(live.host_listeners).toContainEqual(expect.objectContaining({
      container_id: first.id, provenance: 'configured', port: 26001, address: '127.0.0.1',
    }));
    const estimatesEnabled = process.env.E2E_HOST_LISTENER_ESTIMATES_ENABLED === 'true';
    const estimates = live.host_listeners.filter((row) => row.provenance === 'estimated');
    if (estimatesEnabled) {
      expect(estimates).toContainEqual(expect.objectContaining({
        container_id: first.id, provenance: 'estimated', port: 26002, address: null,
      }));
      expect(estimates.some((row) => row.port === 26003)).toBe(false);
    } else {
      expect(estimates).toHaveLength(0);
    }
    expect(live.containers.find((container) => container.id === first.id)?.ports.some(
      (port) => port.public !== null,
    )).toBe(false);
    expect(live.exposures.some((row) => row.container_id === first.id && row.kind === 'binding')).toBe(false);

    // A browser clock ahead of the Docker Web server still gets the sample's remaining lifetime.
    await page.clock.install({ time: new Date(Date.now() + 60 * 60 * 1000) });
    await openApp(page);
    await page.getByTestId('project-filter').selectOption(project);
    await page.getByTestId('network-filter').selectOption({ label: 'host' });
    const listSummary = page.getByTestId(`container-host-listeners-${first.id}`);
    await expect(listSummary).toContainText(String(firstSockets[0].port));
    await expect(page.getByTestId(`container-host-listeners-${second.id}`)).toHaveCount(0);
    await expect(page.getByTestId('host-listener-exposure-view')).toBeVisible();
    await page.getByTestId(`node-select-container-${first.id}`).click();
    const details = page.getByTestId('details-host-listeners');
    for (const row of firstSockets) {
      await expect(details).toContainText(String(row.port));
    }
    for (const row of secondSockets) {
      await expect(details).not.toContainText(String(row.port));
    }
    await expect(details).toContainText(/observed/i);
    await expect(details).toContainText(/configured/i);
    if (estimatesEnabled) await expect(details).toContainText(/estimated/i);
    await page.getByRole('button', { name: 'Table', exact: true }).click();
    const firstRow = page.getByRole('row', { name: new RegExp(first.name) });
    await expect(page.getByTestId(`table-host-listeners-${first.id}`)).toContainText(
      String(firstSockets[0].port),
    );
    await expect(page.getByRole('row', { name: new RegExp(second.name) })).toHaveCount(0);
    await page.getByTestId('published-filter').check();
    await expect(firstRow).toHaveCount(0);
    await page.getByTestId('published-filter').uncheck();
    await firstRow.getByRole('button', { name: first.name }).click();

    // The browser expires the observation even when it cannot get a fresher producer sample
    await page.clock.fastForward(130_000);
    for (const row of firstSockets) {
      await expect(details).not.toContainText(String(row.port));
    }
    await expect(details).toContainText(/configured/i);

    // WHEN that exact Docker ID stops and restarts, its old process evidence is discarded
    docker.stop(first);
    await docker.waitForState(first.id, 'exited');
    const firstObserved = (rows: ListenerRow[]) => rows.filter((row) =>
      row.provenance === 'observed' && row.container_id === first.id,
    );
    await expect.poll(async () => firstObserved((await load()).host_listeners)).toHaveLength(0);
    docker.start(first);
    await docker.waitForState(first.id, 'running');
    await expect.poll(async () => firstObserved((await load()).host_listeners)).toHaveLength(0);
    expect((await load()).host_listeners.filter(
      (row) => row.provenance === 'observed' && row.container_id === second.id,
    )).toHaveLength(2);
  } finally {
    await replace(original);
  }
});

test('host_listeners_snapshot_failures_preserve_inventory_and_report_empty_or_unknown', async ({
  page, docker, request, e2eEnvironment,
}) => {
  // GIVEN a private host-network container with a configured hint and an empty observer export
  const { path, hintName, replace } = fixturePaths();
  const original = await readFile(path, 'utf8');
  const container = await docker.createContainer('snapshot-states', { name: hintName, networks: ['host'] });
  const other = await docker.createContainer('conflicting-owner', { networks: ['host'] });
  const load = () => getTopology(request, e2eEnvironment.backendUrl);
  const verify = async (state: string) => {
    const topology = await load();
    expect(topology.host_listener_sources).toContainEqual(source(state));
    expect(topology.containers).toContainEqual(expect.objectContaining({ id: container.id }));
    expect(topology.host_listeners).toContainEqual(expect.objectContaining({
      container_id: container.id, provenance: 'configured', port: 26001,
    }));
    return topology;
  };
  try {
    await replace(JSON.stringify(snapshot([])));
    const empty = await verify('observed');
    expect(empty.host_listeners.filter((row) => row.provenance === 'observed')).toHaveLength(0);

    // WHEN the source reports an unclaimed owner, the evidence cannot enter any container's rows
    const unclaimed: ObservedSocket = {
      container_id: null,
      container_started_at: null,
      pid: 119,
      process_started_at: new Date().toISOString(),
      namespace_id: 'pid:[123456]',
      protocol: 'udp',
      address: '::1',
      address_family: 'ipv6',
      port: 46101,
      socket_state: 'udp_bound',
    };
    await replace(JSON.stringify(snapshot([unclaimed])));
    const unknown = await verify('unknown');
    expect(unknown.host_listeners).toContainEqual(expect.objectContaining({
      container_id: null, provenance: 'observed', protocol: 'udp', port: 46101,
    }));
    await openApp(page);
    const listenerView = page.getByTestId('host-listener-exposure-view');
    await expect(listenerView.getByText(/46101/)).toBeVisible();
    await page.getByTestId('host-filter').selectOption(
      process.env.E2E_HOST_LISTENER_ENGINE_ID ?? 'local',
    );
    await expect(listenerView.getByText(/46101/)).toBeVisible();

    // Conflicting claims using current Docker lifecycle stamps never inherit either owner
    const firstState = inspectedState(docker, container);
    const secondState = inspectedState(docker, other);
    const claimed = { ...unclaimed, pid: firstState.Pid, container_id: container.id,
      container_started_at: firstState.StartedAt };
    const nearMiss = {
      ...claimed,
      container_started_at: new Date(Date.parse(firstState.StartedAt) - 250).toISOString(),
    };
    await replace(JSON.stringify(snapshot([nearMiss])));
    const mismatchedLifecycle = await verify('unknown');
    expect(mismatchedLifecycle.host_listeners).toContainEqual(expect.objectContaining({
      container_id: null, provenance: 'observed', port: 46101,
    }));

    // An exact Docker lifecycle stamp cannot make a process from an earlier run current.
    await replace(JSON.stringify(snapshot([{ ...claimed, process_started_at: '2000-01-01T00:00:00Z' }])));
    const staleProcess = await verify('unknown');
    expect(staleProcess.host_listeners).toContainEqual(expect.objectContaining({
      container_id: null, provenance: 'observed', port: 46101,
    }));

    const conflicting = {
      ...claimed,
      address: '0:0:0:0:0:0:0:1',
      container_id: other.id,
      container_started_at: secondState.StartedAt,
    };
    await replace(JSON.stringify(snapshot([claimed, conflicting])));
    const conflict = await verify('unknown');
    expect(conflict.host_listeners).toContainEqual(expect.objectContaining({
      container_id: null, provenance: 'observed', port: 46101,
    }));
    expect(conflict.host_listeners.filter((row) => row.provenance === 'observed' &&
      row.container_id !== null)).toHaveLength(0);

    // Even different socket tuples cannot resolve the same process to two owners
    await replace(JSON.stringify(snapshot([
      claimed,
      { ...claimed, port: 46102 },
      { ...conflicting, port: 46103 },
    ])));
    const splitClaim = await verify('unknown');
    expect(splitClaim.host_listeners.filter((row) => row.provenance === 'observed' &&
      row.container_id !== null)).toHaveLength(0);

    // THEN stale, mismatched, malformed, and missing sources leave the independent hint intact
    for (const payload of [
      JSON.stringify(snapshot([], { status: 'unavailable' })),
      JSON.stringify(snapshot([], { generated_at: '2000-01-01T00:00:00Z' })),
      JSON.stringify(snapshot([], { engine_id: 'foreign-engine' })),
      JSON.stringify(snapshot([{ ...unclaimed, address_family: 'ipv4' }])),
      '{invalid',
      ' '.repeat(256 * 1024 + 1),
    ]) {
      await replace(payload);
      const unavailable = await verify('unavailable');
      expect(unavailable.host_listeners.filter((row) => row.provenance === 'observed')).toHaveLength(0);
    }
    await unlink(path);
    await verify('unavailable');

    // A path replaced by a FIFO must not block the real topology endpoint.
    execFileSync('mkfifo', [path]);
    await verify('unavailable');

    docker.removeContainer(container);
    const bridgeContainer = await docker.createContainer('hint-name-on-bridge', {
      name: hintName,
      networks: ['bridge'],
    });
    const bridgeTopology = await load();
    expect(bridgeTopology.containers).toContainEqual(expect.objectContaining({ id: bridgeContainer.id }));
    expect(bridgeTopology.host_listeners.some((row) => row.container_id === bridgeContainer.id)).toBe(false);
    await openApp(page);
    await expect(page.getByTestId('host-listener-exposure-view')).toContainText(/unavailable/i);
    await page.getByTestId(`node-select-container-${bridgeContainer.id}`).click();
    await expect(page.getByTestId('details-panel')).toBeVisible();
    await expect(page.getByTestId('details-host-listeners').getByText(/26001\/tcp/)).toHaveCount(0);
  } finally {
    await replace(original);
  }
});
