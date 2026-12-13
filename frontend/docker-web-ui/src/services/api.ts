import * as v from 'valibot';
import {
  logsHistorySchema,
  logStreamEventSchema,
  runtimeConfigSchema,
  topologySchema,
  validationMessage,
} from '../apiSchemas';
import type {
  LogStreamEvent,
  LogsHistory,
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
  return new ApiError(serverMessage, response.status, code);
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
  containerId: string,
  signal?: AbortSignal,
): Promise<LogsHistory> {
  const path = `/api/containers/${encodeURIComponent(containerId)}/logs?tail=200`;
  return parseResponse(
    logsHistorySchema,
    await fetchJson(path, signal, LOGS_TIMEOUT_MS),
    'logs',
  );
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
  containerId: string,
  options: StreamContainerLogsOptions,
): Promise<void> {
  const tail = options.tail ?? 200;
  const path = `/api/containers/${encodeURIComponent(containerId)}/logs/stream?tail=${tail}`;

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
