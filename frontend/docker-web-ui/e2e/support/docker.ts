import { spawnSync } from 'node:child_process';
import type { E2EEnvironment } from './env';

const DOCKER_BINARY = process.env.DOCKER_BIN?.trim() || 'docker';
const DEFAULT_TIMEOUT_MS = 60_000;
const MAX_BUFFER_BYTES = 32 * 1024 * 1024;

export interface DockerRunOptions {
  timeoutMs?: number;
}

const HOST_SCOPED_DOCKER_ID = /^(?:alpha|beta|gamma):([a-z0-9]{12,64})$/i;

export function dockerIdForHost(env: E2EEnvironment, id: string, host = 'alpha'): string {
  return env.secondDockerHost ? `${host}:${id}` : id;
}

function unscopedDockerArgument(argument: string): string {
  const namespace = argument.match(/^container:((?:alpha|beta|gamma):[a-z0-9]{12,64})$/i);
  if (namespace) return `container:${namespace[1].split(':', 2)[1]}`;
  return argument.replace(HOST_SCOPED_DOCKER_ID, '$1');
}

function displayCommand(host: string | null, args: string[]): string {
  return [DOCKER_BINARY, ...(host ? ['--host', host] : []), ...args].join(' ');
}

export function runDocker(
  host: string | null,
  args: string[],
  options: DockerRunOptions = {},
): string {
  const env = { ...process.env };
  if (host) {
    delete env.DOCKER_HOST;
  }

  const command = host ? ['--host', host, ...args] : args;
  const result = spawnSync(DOCKER_BINARY, command, {
    encoding: 'utf8',
    env,
    maxBuffer: MAX_BUFFER_BYTES,
    timeout: options.timeoutMs ?? DEFAULT_TIMEOUT_MS,
  });

  if (result.error) {
    throw new Error(
      `docker ${displayCommand(host, args)} failed: ${result.error.message}`,
    );
  }
  if (result.signal) {
    throw new Error(
      `docker ${displayCommand(host, args)} was terminated by ${result.signal}`,
    );
  }
  if (result.status !== 0) {
    const stderr = (result.stderr || '').trim();
    const stdout = (result.stdout || '').trim();
    throw new Error(
      `docker ${displayCommand(host, args)} exited ${result.status}: ` +
        `${stderr || stdout || 'no output'}`,
    );
  }
  return (result.stdout || '').trim();
}

export function innerDocker(
  env: E2EEnvironment,
  args: string[],
  options?: DockerRunOptions,
): string {
  return innerDockerOnHost(env, 'alpha', args, options);
}

export function innerDockerOnHost(
  env: E2EEnvironment,
  hostId: 'alpha' | 'beta',
  args: string[],
  options?: DockerRunOptions,
): string {
  const host = hostId === 'alpha' ? env.innerDockerHost : env.secondDockerHost;
  if (!host) {
    throw new Error(`Docker host ${hostId} is not configured in this E2E mode.`);
  }
  return runDocker(
    host,
    env.secondDockerHost ? args.map(unscopedDockerArgument) : args,
    options,
  );
}

export function innerDockerJsonOnHost<T>(
  env: E2EEnvironment,
  hostId: 'alpha' | 'beta',
  args: string[],
  options?: DockerRunOptions,
): T {
  const output = innerDockerOnHost(env, hostId, args, options);
  try {
    return JSON.parse(output) as T;
  } catch (error) {
    throw new Error(
      `docker ${args.join(' ')} returned invalid JSON: ${
        error instanceof Error ? error.message : String(error)
      }; output=${output.slice(0, 2000)}`,
    );
  }
}

export function dockerLinesOnHost(
  env: E2EEnvironment,
  hostId: 'alpha' | 'beta',
  args: string[],
  options?: DockerRunOptions,
): string[] {
  return splitDockerLines(innerDockerOnHost(env, hostId, args, options));
}

function splitDockerLines(output: string): string[] {
  return output
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter((line) => line.length > 0);
}

export function outerDocker(
  env: E2EEnvironment,
  args: string[],
  options?: DockerRunOptions,
): string {
  return runDocker(
    env.outerDockerHost ?? process.env.DOCKER_HOST?.trim() ?? null,
    args,
    options,
  );
}

export function innerDockerJson<T>(
  env: E2EEnvironment,
  args: string[],
  options?: DockerRunOptions,
): T {
  return innerDockerJsonOnHost(env, 'alpha', args, options);
}

export function dockerLines(
  env: E2EEnvironment,
  args: string[],
  options?: DockerRunOptions,
): string[] {
  return dockerLinesOnHost(env, 'alpha', args, options);
}

export function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}
