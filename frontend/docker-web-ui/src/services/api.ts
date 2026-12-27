import * as v from 'valibot';
import {
  alertsSchema,
  authStatusSchema,
  containerMetricsSchema,
  runtimeConfigSchema,
  topologySchema,
  validationMessage,
} from '../apiSchemas';
import type { AlertsSnapshot, AuthStatus, ContainerMetrics, RuntimeConfig, Topology } from '../types';

const REQUEST_TIMEOUT_MS = 10_000;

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

export class ApiError extends Error {
  readonly status?: number;

  constructor(message: string, status?: number) {
    super(message);
    this.name = 'ApiError';
    this.status = status;
  }
}

async function fetchJson(path: string, callerSignal?: AbortSignal): Promise<unknown> {
  const controller = new AbortController();
  let timedOut = false;
  const timeoutId = window.setTimeout(() => {
    timedOut = true;
    controller.abort();
  }, REQUEST_TIMEOUT_MS);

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
      throw new ApiError(
        `GET ${path} failed with HTTP ${response.status}${response.statusText ? ` ${response.statusText}` : ''}.`,
        response.status,
      );
    }

    try {
      return await response.json();
    } catch {
      throw new ApiError(`GET ${path} returned invalid JSON.`);
    }
  } catch (error) {
    if (timedOut) {
      throw new ApiError(
        `GET ${path} timed out after ${REQUEST_TIMEOUT_MS / 1000} seconds.`,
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
