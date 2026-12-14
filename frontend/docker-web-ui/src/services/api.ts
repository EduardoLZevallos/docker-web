import * as v from 'valibot';
import {
  runtimeConfigSchema,
  authStatusSchema,
  topologySchema,
  validationMessage,
} from '../apiSchemas';
import type { RuntimeConfig, Topology } from '../types';

const REQUEST_TIMEOUT_MS = 10_000;

export type AuthStatus = v.InferOutput<typeof authStatusSchema>;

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
