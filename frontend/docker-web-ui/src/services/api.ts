import * as v from 'valibot';
import {
  alertsSchema,
  authStatusSchema,
  containerMetricsSchema,
  logsHistorySchema,
  projectLogsHistorySchema,
  projectFollowEventSchema,
  logStreamEventSchema,
  runtimeConfigSchema,
  topologySchema,
  validationMessage,
} from '../apiSchemas';
import type {
  AlertsSnapshot,
  AuthStatus,
  ContainerMetrics,
  LogStreamEvent,
  LogsHistory,
  ProjectLogsHistory,
  ProjectFollowEvent,
  RuntimeConfig,
  Topology,
} from '../types';
import {
  ApiError,
  MAX_NDJSON_LINE_LENGTH,
  consumeNdjsonLines,
} from '../utils/ndjson';

export { ApiError, MAX_NDJSON_LINE_LENGTH, consumeNdjsonLines };

const REQUEST_TIMEOUT_MS = 10_000;
const LOGS_TIMEOUT_MS = 35_000;

export async function fetchAuthStatus(signal?: AbortSignal): Promise<AuthStatus> {
  return parseResponse(authStatusSchema, await fetchJson('/api/auth/status', signal), 'auth status');
}

export async function signIn(password: string): Promise<void> {
  const response = await fetch('/api/auth/login', { method: 'POST', credentials: 'same-origin', cache: 'no-store', headers: { 'Content-Type': 'application/json', Accept: 'application/json' }, body: JSON.stringify({ password }) });
  if (!response.ok) throw new ApiError(response.status === 401 ? 'Incorrect password.' : `Sign in failed with HTTP ${response.status}.`, response.status);
}

export async function signOut(): Promise<void> {
  const response = await fetch('/api/auth/logout', { method: 'POST', credentials: 'same-origin', cache: 'no-store' });
  if (!response.ok) throw new ApiError(`Sign out failed with HTTP ${response.status}.`, response.status);
}

/** Own the single topology invalidation stream and recover terminal EventSource failures. */
export function openTopologyEventStream(onInvalidate: () => void): () => void {
  let source: EventSource | null = null;
  let retryTimer: number | null = null;
  let invalidationTimer: number | null = null;
  let attempts = 0;
  let closed = false;
  const connect = () => {
    if (closed) return;
    source = new EventSource('/api/topology/events', { withCredentials: true });
    source.onopen = () => { attempts = 0; };
    source.addEventListener('invalidate', () => {
      if (closed || invalidationTimer !== null) return;
      invalidationTimer = window.setTimeout(() => {
        invalidationTimer = null;
        if (!closed) onInvalidate();
      }, 75);
    });
    source.onerror = () => {
      if (closed || source?.readyState !== EventSource.CLOSED || retryTimer !== null) return;
      source.close();
      source = null;
      const delay = Math.min(1000 * 2 ** attempts, 15_000);
      const scheduleReconnect = () => {
        if (closed || retryTimer !== null) return;
        retryTimer = window.setTimeout(() => {
          retryTimer = null;
          attempts = Math.min(attempts + 1, 4);
          connect();
        }, delay);
      };
      void fetchAuthStatus().then((status) => {
        if (closed) return;
        if (status.enabled && !status.authenticated) {
          window.dispatchEvent(new Event('docker-web-auth-required'));
          return;
        }
        scheduleReconnect();
      }).catch(() => {
        attempts = Math.min(attempts + 1, 4);
        scheduleReconnect();
      });
    };
  };
  connect();
  return () => {
    closed = true;
    if (retryTimer !== null) window.clearTimeout(retryTimer);
    if (invalidationTimer !== null) window.clearTimeout(invalidationTimer);
    retryTimer = null;
    invalidationTimer = null;
    source?.close();
    source = null;
  };
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

async function createResponseError(response: Response, path: string): Promise<ApiError> {
  const fallback = `GET ${path} failed with HTTP ${response.status}${response.statusText ? ` ${response.statusText}` : ''}.`;
  let body: unknown;
  try {
    body = await response.json();
  } catch {
    return new ApiError(fallback, response.status);
  }
  if (!isRecord(body)) {
    return new ApiError(fallback, response.status);
  }
  const code = typeof body.code === 'string' && body.code.length > 0
    ? body.code
    : undefined;
  const serverMessage = typeof body.message === 'string' && body.message.trim().length > 0
    ? body.message
    : typeof body.error === 'string' && body.error.trim().length > 0
      ? body.error
      : fallback;
  const selected = typeof body.selected === 'number' ? body.selected : undefined;
  const max = typeof body.max === 'number' ? body.max : undefined;
  return new ApiError(serverMessage, response.status, code, selected, max);
}

async function fetchJson(
  path: string,
  callerSignal?: AbortSignal,
  timeoutMs = REQUEST_TIMEOUT_MS,
): Promise<unknown> {
  const controller = new AbortController();
  let timedOut = false;
  const timeoutId = window.setTimeout(() => {
    timedOut = true;
    controller.abort();
  }, timeoutMs);

  const forwardCallerAbort = () => controller.abort();
  if (callerSignal) {
    if (callerSignal.aborted) {
      controller.abort();
    } else {
      callerSignal.addEventListener('abort', forwardCallerAbort, { once: true });
    }
  }

  try {
    const response = await fetch(path, {
      method: 'GET',
      headers: { Accept: 'application/json' },
      cache: 'no-store',
      signal: controller.signal,
    });

    if (!response.ok) {
      throw await createResponseError(response, path);
    }

    try {
      return await response.json();
    } catch {
      throw new ApiError(`GET ${path} returned invalid JSON.`);
    }
  } catch (error) {
    if (timedOut) {
      throw new ApiError(
        `GET ${path} timed out after ${timeoutMs / 1000} seconds.`,
      );
    }
    if (error instanceof ApiError) {
      throw error;
    }
    if (callerSignal?.aborted) {
      throw error;
    }
    const message = error instanceof Error ? error.message : String(error);
    throw new ApiError(`GET ${path} failed: ${message}`);
  } finally {
    window.clearTimeout(timeoutId);
    callerSignal?.removeEventListener('abort', forwardCallerAbort);
  }
}

function parseResponse<TOutput>(
  schema: v.BaseSchema<unknown, TOutput, v.BaseIssue<unknown>>,
  value: unknown,
  context: string,
): TOutput {
  const result = v.safeParse(schema, value, { abortEarly: true });
  if (result.success) {
    return result.output;
  }
  throw new ApiError(validationMessage(result.issues[0], context));
}

export async function fetchRuntimeConfig(
  signal?: AbortSignal,
): Promise<RuntimeConfig> {
  return parseResponse(runtimeConfigSchema, await fetchJson('/api/config', signal), 'config');
}

export async function fetchTopology(signal?: AbortSignal): Promise<Topology> {
  return parseResponse(topologySchema, await fetchJson('/api/topology', signal), 'topology');
}

export async function fetchContainerLogs(
  engineId: string,
  containerId: string,
  signal?: AbortSignal,
): Promise<LogsHistory> {
  const query = new URLSearchParams({ engine_id: engineId, tail: '200' });
  const path = `/api/containers/${encodeURIComponent(containerId)}/logs?${query}`;
  return parseResponse(
    logsHistorySchema,
    await fetchJson(path, signal, LOGS_TIMEOUT_MS),
    'logs',
  );
}

export async function fetchProjectLogsHistory(
  engineId: string,
  project: string,
  services: string[],
  signal?: AbortSignal,
): Promise<ProjectLogsHistory> {
  const query = new URLSearchParams({ engine_id: engineId, project, limit: '200' });
  if (services.length > 0) query.set('services', services.join(','));
  const path = `/api/project-logs?${query}`;
  return parseResponse(
    projectLogsHistorySchema,
    await fetchJson(path, signal, LOGS_TIMEOUT_MS),
    'project logs',
  );
}

export interface StreamProjectLogsOptions {
  services: string[];
  signal: AbortSignal;
  onEvent: (event: ProjectFollowEvent) => void;
}

/** Open a scoped project log stream and decode its validated NDJSON frames. */
export async function streamProjectLogs(engineId: string, project: string, options: StreamProjectLogsOptions): Promise<void> {
  const query = new URLSearchParams({ engine_id: engineId, project });
  if (options.services.length > 0) query.set('services', options.services.join(','));
  const path = `/api/project-logs/stream?${query}`;
  let response: Response;
  try {
    response = await fetch(path, { method: 'GET', headers: { Accept: 'application/x-ndjson' }, cache: 'no-store', signal: options.signal });
  } catch (error) {
    if (options.signal.aborted) throw error;
    throw new ApiError(`GET ${path} failed: ${error instanceof Error ? error.message : String(error)}`);
  }
  if (!response.ok) throw await createResponseError(response, path);
  if (!response.body) throw new ApiError(`GET ${path} returned no response body.`);
  const reader = response.body.getReader();
  const decoder = new TextDecoder();
  let remainder = '';
  let ended = false;
  const parseLine = (line: string): ProjectFollowEvent => {
    let value: unknown;
    try { value = JSON.parse(line); } catch { throw new ApiError('The project log stream returned malformed NDJSON.'); }
    return parseResponse(projectFollowEventSchema, value, 'project log stream event');
  };
  try {
    for (;;) {
      const { done, value } = await reader.read();
      if (done) { ended = true; break; }
      const parsed = consumeNdjsonLines(remainder, decoder.decode(value, { stream: true }), parseLine);
      remainder = parsed.remainder;
      parsed.events.forEach(options.onEvent);
    }
    const parsed = consumeNdjsonLines(remainder, decoder.decode(), parseLine);
    remainder = parsed.remainder;
    parsed.events.forEach(options.onEvent);
    if (remainder) options.onEvent(parseLine(remainder));
  } catch (error) {
    if (!ended) await reader.cancel().catch(() => undefined);
    if (error instanceof ApiError || options.signal.aborted) throw error;
    throw new ApiError(`GET ${path} failed while reading the response: ${error instanceof Error ? error.message : String(error)}`);
  } finally { reader.releaseLock(); }
}

export interface StreamContainerLogsOptions {
  tail?: number;
  signal: AbortSignal;
  onEvent: (event: LogStreamEvent) => void;
}

function parseLogStreamLine(line: string): LogStreamEvent {
  let value: unknown;
  try {
    value = JSON.parse(line);
  } catch {
    throw new ApiError('The container log stream returned a malformed NDJSON line.');
  }
  return parseResponse(logStreamEventSchema, value, 'log stream event');
}

export async function streamContainerLogs(
  engineId: string,
  containerId: string,
  options: StreamContainerLogsOptions,
): Promise<void> {
  const query = new URLSearchParams({ engine_id: engineId, tail: String(options.tail ?? 200) });
  const path = `/api/containers/${encodeURIComponent(containerId)}/logs/stream?${query}`;

  let response: Response;
  try {
    response = await fetch(path, {
      method: 'GET',
      headers: { Accept: 'application/x-ndjson' },
      cache: 'no-store',
      signal: options.signal,
    });
  } catch (error) {
    if (options.signal.aborted) {
      throw error;
    }
    const message = error instanceof Error ? error.message : String(error);
    throw new ApiError(`GET ${path} failed: ${message}`);
  }

  if (!response.ok) {
    throw await createResponseError(response, path);
  }
  if (response.body === null) {
    throw new ApiError(`GET ${path} returned no response body.`);
  }

  const reader = response.body.getReader();
  const decoder = new TextDecoder();
  let remainder = '';
  let reachedEnd = false;

  const consume = (chunk: string) => {
    const parsed = consumeNdjsonLines(remainder, chunk, parseLogStreamLine);
    remainder = parsed.remainder;
    for (const event of parsed.events) {
      options.onEvent(event);
    }
  };

  try {
    for (;;) {
      const { done, value } = await reader.read();
      if (done) {
        reachedEnd = true;
        break;
      }
      consume(decoder.decode(value, { stream: true }));
    }
    consume(decoder.decode());
    if (remainder.length > 0) {
      consume('\n');
    }
  } catch (error) {
    if (!reachedEnd) {
      await reader.cancel().catch(() => undefined);
    }
    if (error instanceof ApiError || options.signal.aborted) {
      throw error;
    }
    const message = error instanceof Error ? error.message : String(error);
    throw new ApiError(`GET ${path} failed while reading the response: ${message}`);
  } finally {
    reader.releaseLock();
  }
}

export async function fetchAlerts(signal?: AbortSignal): Promise<AlertsSnapshot> {
  return parseResponse(alertsSchema, await fetchJson('/api/alerts', signal), 'alerts');
}

/** Read one fresh stats sample from a selected container's configured engine. */
export async function fetchContainerMetrics(
  engineId: string,
  containerId: string,
  signal?: AbortSignal,
): Promise<ContainerMetrics> {
  const path = `/api/engines/${encodeURIComponent(engineId)}/containers/${encodeURIComponent(containerId)}/metrics`;
  return parseResponse(containerMetricsSchema, await fetchJson(path, signal), 'container metrics');
}
