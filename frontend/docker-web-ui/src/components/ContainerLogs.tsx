import { useCallback, useEffect, useId, useRef, useState } from 'react';
import {
  ApiError,
  fetchContainerLogs,
  streamContainerLogs,
} from '../services/api';
import type { LogEntry, LogStreamEvent, LogsHistory } from '../types';
import './ContainerLogs.css';

const MAX_ENTRIES = 1000;
const MAX_TOTAL_BYTES = 256 * 1024;
const MAX_LINE_BYTES = 8 * 1024;
const MAX_PENDING_ENTRIES = 2000;
const MAX_PENDING_BYTES = 512 * 1024;
const FLUSH_INTERVAL_MS = 100;
const CONNECT_TIMEOUT_MS = 35_000;
const INACTIVITY_TIMEOUT_MS = 45_000;
const STREAM_TAIL = 200;
const BOTTOM_THRESHOLD_PX = 24;

const CONNECT_TIMEOUT_MESSAGE =
  'Live logs did not connect within 35 seconds. The follow request was stopped.';
const INACTIVITY_TIMEOUT_MESSAGE =
  'Live logs stopped responding. No output or heartbeat was received for 45 seconds.';

const encoder = new TextEncoder();
const decoder = new TextDecoder();

interface ContainerLogsProps {
  engineId: string;
  containerId: string;
  canFollow: boolean;
}

type HistoryStatus = 'idle' | 'loading' | 'loaded' | 'error';
type FollowState =
  | 'off'
  | 'connecting'
  | 'following'
  | 'stopped'
  | 'ended'
  | 'error';

type FollowOutcome =
  | { kind: 'off' }
  | { kind: 'stopped'; message: string }
  | { kind: 'ended'; message: string }
  | { kind: 'error'; message: string };

interface DisplayLogEntry extends LogEntry {
  id: number;
  byteLength: number;
}

interface LogErrorSource {
  status?: number;
  code?: string;
  message?: string;
}

function utf8Length(value: string): number {
  return encoder.encode(value).length;
}

function truncateLine(value: string): { line: string; truncated: boolean } {
  const encoded = encoder.encode(value);
  if (encoded.length <= MAX_LINE_BYTES) {
    return { line: value, truncated: false };
  }

  let end = MAX_LINE_BYTES;
  while (end > 0 && (encoded[end] & 0xc0) === 0x80) {
    end -= 1;
  }
  return {
    line: decoder.decode(encoded.subarray(0, end)),
    truncated: true,
  };
}

function trimEntries(input: DisplayLogEntry[]): {
  entries: DisplayLogEntry[];
  dropped: boolean;
} {
  let totalBytes = input.reduce((sum, entry) => sum + entry.byteLength, 0);
  let start = 0;

  while (
    input.length - start > MAX_ENTRIES ||
    (totalBytes > MAX_TOTAL_BYTES && start < input.length - 1)
  ) {
    totalBytes -= input[start].byteLength;
    start += 1;
  }

  if (start === 0) {
    return { entries: input, dropped: false };
  }
  return { entries: input.slice(start), dropped: true };
}

function pad(value: number, length = 2): string {
  return String(value).padStart(length, '0');
}

function formatLogTime(timestamp: string): string {
  const date = new Date(timestamp);
  if (Number.isNaN(date.getTime())) {
    return timestamp;
  }
  return `${pad(date.getHours())}:${pad(date.getMinutes())}:${pad(
    date.getSeconds(),
  )}.${pad(date.getMilliseconds(), 3)}`;
}

function describeLogError(source: LogErrorSource, fallback: string): string {
  const message = source.message?.trim();
  if (source.status === 404 || source.code === 'container_not_found') {
    return 'The container is no longer present.';
  }
  if (source.status === 501 || source.code === 'logs_unsupported') {
    return "This container's logging driver does not support reading logs.";
  }
  if (source.code === 'too_many_streams') {
    return 'Too many log streams are open. Close another viewer and retry.';
  }
  if (source.code === 'docker_rate_limited') {
    return 'Docker is rate limiting log requests. Try again shortly.';
  }
  if (source.status === 503 || source.code === 'docker_unavailable') {
    return 'Docker is unavailable.';
  }
  if (source.status === 400 || source.code === 'invalid_request') {
    return message || fallback;
  }
  return message || fallback;
}

function describeUnknownLogError(error: unknown, fallback: string): string {
  if (error instanceof ApiError) {
    return describeLogError(
      { status: error.status, code: error.code, message: error.message },
      fallback,
    );
  }
  if (error instanceof Error && error.message.trim().length > 0) {
    return error.message;
  }
  return fallback;
}

function followEndMessage(
  reason: 'stream_closed' | 'duration_limit' | 'server_shutdown',
): string {
  switch (reason) {
    case 'stream_closed':
      return 'The log stream ended.';
    case 'duration_limit':
      return 'Follow ended after 30 minutes. Resume to continue.';
    case 'server_shutdown':
      return 'The server is shutting down.';
  }
}

export default function ContainerLogs({
  engineId,
  containerId,
  canFollow,
}: ContainerLogsProps) {
  const [open, setOpen] = useState(false);
  const [historyStatus, setHistoryStatus] = useState<HistoryStatus>('idle');
  const [historyError, setHistoryError] = useState<string | null>(null);
  const [entries, setEntries] = useState<DisplayLogEntry[]>([]);
  const [dropped, setDropped] = useState(false);
  const [followState, setFollowState] = useState<FollowState>('off');
  const [followError, setFollowError] = useState<string | null>(null);
  const [followMessage, setFollowMessage] = useState<string | null>(null);
  const [waitingForOutput, setWaitingForOutput] = useState(false);
  const [showJump, setShowJump] = useState(false);

  const panelId = useId();
  const scrollRef = useRef<HTMLDivElement | null>(null);
  const atBottomRef = useRef(true);

  const openRef = useRef(open);
  openRef.current = open;
  const canFollowRef = useRef(canFollow);
  canFollowRef.current = canFollow;
  const historyStatusRef = useRef<HistoryStatus>(historyStatus);
  historyStatusRef.current = historyStatus;
  const followStateRef = useRef<FollowState>(followState);
  followStateRef.current = followState;
  const waitingForOutputRef = useRef(waitingForOutput);
  waitingForOutputRef.current = waitingForOutput;

  const historyAbortRef = useRef<AbortController | null>(null);
  const entriesRef = useRef<DisplayLogEntry[]>([]);
  const droppedRef = useRef(false);
  const nextEntryIdRef = useRef(0);

  const streamAbortRef = useRef<AbortController | null>(null);
  const streamGenerationRef = useRef(0);
  const pendingEntriesRef = useRef<DisplayLogEntry[]>([]);
  const pendingBytesRef = useRef(0);
  const replaceOnFirstFlushRef = useRef(false);
  const followOutputFlushedRef = useRef(false);
  const flushTimerRef = useRef<number | null>(null);
  const watchdogTimerRef = useRef<number | null>(null);

  const applyFollowState = (next: FollowState) => {
    followStateRef.current = next;
    setFollowState(next);
  };

  const markDropped = () => {
    if (!droppedRef.current) {
      droppedRef.current = true;
      setDropped(true);
    }
  };

  const createDisplayEntry = (
    entry: Pick<LogEntry, 'timestamp' | 'stream' | 'line' | 'truncated'>,
  ): DisplayLogEntry => {
    const truncatedLine = truncateLine(entry.line);
    nextEntryIdRef.current += 1;
    return {
      id: nextEntryIdRef.current,
      timestamp: entry.timestamp,
      stream: entry.stream,
      line: truncatedLine.line,
      truncated: entry.truncated || truncatedLine.truncated,
      byteLength: utf8Length(truncatedLine.line),
    };
  };

  const applyHistory = (history: LogsHistory) => {
    const mapped = history.entries.map((entry) => createDisplayEntry(entry));
    const retained = trimEntries(mapped);
    entriesRef.current = retained.entries;
    setEntries(retained.entries);
    if (retained.dropped || history.truncated) {
      droppedRef.current = true;
      setDropped(true);
    } else {
      droppedRef.current = false;
      setDropped(false);
    }
  };

  const cancelHistory = useCallback(() => {
    const controller = historyAbortRef.current;
    historyAbortRef.current = null;
    controller?.abort();
  }, []);

  const loadHistory = useCallback(async () => {
    if (!openRef.current) {
      return;
    }

    const controller = new AbortController();
    historyAbortRef.current?.abort();
    historyAbortRef.current = controller;
    historyStatusRef.current = 'loading';
    setHistoryStatus('loading');
    setHistoryError(null);

    try {
      const history = await fetchContainerLogs(engineId, containerId, controller.signal);
      if (controller.signal.aborted || historyAbortRef.current !== controller) {
        return;
      }
      applyHistory(history);
      historyStatusRef.current = 'loaded';
      setHistoryStatus('loaded');
    } catch (error) {
      if (controller.signal.aborted || historyAbortRef.current !== controller) {
        return;
      }
      historyStatusRef.current = 'error';
      setHistoryStatus('error');
      setHistoryError(describeUnknownLogError(error, 'The log request failed.'));
    } finally {
      if (historyAbortRef.current === controller) {
        historyAbortRef.current = null;
      }
    }
  }, [engineId, containerId]);

  const clearWatchdogTimer = () => {
    if (watchdogTimerRef.current !== null) {
      window.clearTimeout(watchdogTimerRef.current);
      watchdogTimerRef.current = null;
    }
  };

  const clearFlushTimer = () => {
    if (flushTimerRef.current !== null) {
      window.clearTimeout(flushTimerRef.current);
      flushTimerRef.current = null;
    }
  };

  const flushPendingBatch = (generation: number) => {
    if (generation !== streamGenerationRef.current) {
      return;
    }

    clearFlushTimer();
    const pending = pendingEntriesRef.current;
    pendingEntriesRef.current = [];
    pendingBytesRef.current = 0;

    if (pending.length === 0) {
      return;
    }

    const replaceSnapshot = replaceOnFirstFlushRef.current;
    replaceOnFirstFlushRef.current = false;
    const base = replaceSnapshot ? [] : entriesRef.current;
    const retained = trimEntries(base.concat(pending));
    entriesRef.current = retained.entries;
    setEntries(retained.entries);
    if (retained.dropped || droppedRef.current) {
      markDropped();
    }

    followOutputFlushedRef.current = true;
    if (waitingForOutputRef.current) {
      waitingForOutputRef.current = false;
      setWaitingForOutput(false);
    }
  };

  const finishFollow = (
    generation: number,
    outcome: FollowOutcome,
    flushPending: boolean,
  ) => {
    if (generation !== streamGenerationRef.current) {
      return;
    }

    if (flushPending) {
      flushPendingBatch(generation);
    }
    streamGenerationRef.current += 1;
    clearWatchdogTimer();
    clearFlushTimer();
    pendingEntriesRef.current = [];
    pendingBytesRef.current = 0;
    replaceOnFirstFlushRef.current = false;
    waitingForOutputRef.current = false;
    setWaitingForOutput(false);

    const controller = streamAbortRef.current;
    streamAbortRef.current = null;
    controller?.abort();

    switch (outcome.kind) {
      case 'off':
        applyFollowState('off');
        setFollowError(null);
        setFollowMessage(null);
        break;
      case 'stopped':
        applyFollowState('stopped');
        setFollowError(null);
        setFollowMessage(outcome.message);
        break;
      case 'ended':
        applyFollowState('ended');
        setFollowError(null);
        setFollowMessage(outcome.message);
        break;
      case 'error':
        applyFollowState('error');
        setFollowError(outcome.message);
        setFollowMessage(null);
        break;
    }
  };

  const armWatchdog = (
    generation: number,
    delay: number,
    message: string,
  ) => {
    clearWatchdogTimer();
    watchdogTimerRef.current = window.setTimeout(() => {
      watchdogTimerRef.current = null;
      if (generation !== streamGenerationRef.current) {
        return;
      }
      finishFollow(generation, { kind: 'error', message }, true);
    }, delay);
  };

  const scheduleFlush = (generation: number) => {
    if (flushTimerRef.current !== null) {
      return;
    }
    flushTimerRef.current = window.setTimeout(() => {
      flushTimerRef.current = null;
      flushPendingBatch(generation);
    }, FLUSH_INTERVAL_MS);
  };

  const appendPending = (entry: DisplayLogEntry, generation: number) => {
    pendingEntriesRef.current.push(entry);
    pendingBytesRef.current += entry.byteLength;

    while (
      pendingEntriesRef.current.length > MAX_PENDING_ENTRIES ||
      pendingBytesRef.current > MAX_PENDING_BYTES
    ) {
      const removed = pendingEntriesRef.current.shift();
      if (!removed) {
        break;
      }
      pendingBytesRef.current -= removed.byteLength;
      markDropped();
    }

    scheduleFlush(generation);
  };

  const handleStreamEvent = (generation: number, event: LogStreamEvent) => {
    if (generation !== streamGenerationRef.current) {
      return;
    }

    switch (event.type) {
      case 'line':
        armWatchdog(generation, INACTIVITY_TIMEOUT_MS, INACTIVITY_TIMEOUT_MESSAGE);
        if (followStateRef.current === 'connecting') {
          applyFollowState('following');
        }
        if (!followOutputFlushedRef.current && !waitingForOutputRef.current) {
          waitingForOutputRef.current = true;
          setWaitingForOutput(true);
        }
        appendPending(
          createDisplayEntry({
            timestamp: event.timestamp,
            stream: event.stream,
            line: event.line,
            truncated: event.truncated,
          }),
          generation,
        );
        break;
      case 'heartbeat':
        armWatchdog(generation, INACTIVITY_TIMEOUT_MS, INACTIVITY_TIMEOUT_MESSAGE);
        if (followStateRef.current === 'connecting') {
          applyFollowState('following');
        }
        if (!followOutputFlushedRef.current && !waitingForOutputRef.current) {
          waitingForOutputRef.current = true;
          setWaitingForOutput(true);
        }
        break;
      case 'end':
        finishFollow(
          generation,
          { kind: 'ended', message: followEndMessage(event.reason) },
          true,
        );
        break;
      case 'error':
        finishFollow(
          generation,
          {
            kind: 'error',
            message: describeLogError(
              { code: event.code, message: event.message },
              'The log request failed.',
            ),
          },
          true,
        );
        break;
    }
  };

  const startFollow = () => {
    if (
      !openRef.current ||
      historyStatusRef.current !== 'loaded' ||
      !canFollowRef.current
    ) {
      return;
    }

    streamGenerationRef.current += 1;
    const generation = streamGenerationRef.current;
    const controller = new AbortController();
    streamAbortRef.current?.abort();
    streamAbortRef.current = controller;
    clearWatchdogTimer();
    clearFlushTimer();
    pendingEntriesRef.current = [];
    pendingBytesRef.current = 0;
    replaceOnFirstFlushRef.current = true;
    followOutputFlushedRef.current = false;
    waitingForOutputRef.current = false;
    setWaitingForOutput(false);
    setFollowError(null);
    setFollowMessage(null);
    applyFollowState('connecting');
    armWatchdog(generation, CONNECT_TIMEOUT_MS, CONNECT_TIMEOUT_MESSAGE);

    void streamContainerLogs(engineId, containerId, {
      tail: STREAM_TAIL,
      signal: controller.signal,
      onEvent: (event) => handleStreamEvent(generation, event),
    })
      .then(() => {
        if (generation !== streamGenerationRef.current) {
          return;
        }
        finishFollow(
          generation,
          { kind: 'ended', message: 'The log stream ended.' },
          true,
        );
      })
      .catch((error: unknown) => {
        if (generation !== streamGenerationRef.current) {
          return;
        }
        if (controller.signal.aborted) {
          return;
        }
        finishFollow(
          generation,
          {
            kind: 'error',
            message: describeUnknownLogError(error, 'The log request failed.'),
          },
          true,
        );
      });
  };

  const abortFollowSilently = () => {
    streamGenerationRef.current += 1;
    clearWatchdogTimer();
    clearFlushTimer();
    pendingEntriesRef.current = [];
    pendingBytesRef.current = 0;
    replaceOnFirstFlushRef.current = false;
    const controller = streamAbortRef.current;
    streamAbortRef.current = null;
    controller?.abort();
  };

  const handleFollowToggle = () => {
    const active =
      followStateRef.current === 'connecting' ||
      followStateRef.current === 'following';
    if (active) {
      finishFollow(
        streamGenerationRef.current,
        { kind: 'stopped', message: 'Follow stopped.' },
        true,
      );
      return;
    }
    startFollow();
  };

  const handleRetry = () => {
    if (historyStatusRef.current === 'error') {
      void loadHistory();
      return;
    }
    if (followStateRef.current === 'error') {
      startFollow();
    }
  };

  const handleScroll = () => {
    const element = scrollRef.current;
    if (!element) {
      return;
    }
    const atBottom =
      element.scrollHeight - element.scrollTop - element.clientHeight <=
      BOTTOM_THRESHOLD_PX;
    atBottomRef.current = atBottom;
    setShowJump(!atBottom);
  };

  const jumpToLatest = () => {
    const element = scrollRef.current;
    if (!element) {
      return;
    }
    element.scrollTop = element.scrollHeight;
    atBottomRef.current = true;
    setShowJump(false);
  };

  useEffect(() => {
    if (!open) {
      cancelHistory();
      // A reopened viewer should include output emitted while it was hidden.
      // Mark history for a fresh request on open.
      if (historyStatusRef.current !== 'idle') {
        historyStatusRef.current = 'idle';
        setHistoryStatus('idle');
      }
      setHistoryError(null);
      if (
        followStateRef.current !== 'off' ||
        streamAbortRef.current !== null
      ) {
        finishFollow(streamGenerationRef.current, { kind: 'off' }, false);
      }
      return;
    }

    if (historyStatusRef.current === 'idle') {
      void loadHistory();
    }

    return () => {
      cancelHistory();
      abortFollowSilently();
    };
  }, [open, containerId, loadHistory, cancelHistory]);

  useEffect(() => {
    if (!canFollow) {
      const active =
        followStateRef.current === 'connecting' ||
        followStateRef.current === 'following';
      if (active) {
        finishFollow(
          streamGenerationRef.current,
          {
            kind: 'ended',
            message:
              'Live follow stopped because the container is no longer running, paused, or restarting.',
          },
          true,
        );
      }
    }
  }, [canFollow]);

  useEffect(() => {
    const element = scrollRef.current;
    if (!element || !atBottomRef.current) {
      return;
    }
    element.scrollTop = element.scrollHeight;
    setShowJump(false);
  }, [entries, open]);

  const historyLoading =
    historyStatus === 'idle' || historyStatus === 'loading';
  const followActive =
    followState === 'connecting' || followState === 'following';
  const followAvailable = historyStatus === 'loaded' && canFollow;
  const displayError =
    historyStatus === 'error'
      ? historyError
      : followState === 'error'
        ? followError
        : null;

  let followButtonLabel = 'Follow';
  if (followActive) {
    followButtonLabel = 'Stop following';
  } else if (followState === 'ended') {
    followButtonLabel = 'Resume';
  } else if (followState === 'error') {
    followButtonLabel = 'Retry follow';
  }

  let statusText: string | null = null;
  if (historyStatus === 'loaded') {
    if (followState === 'connecting') {
      statusText = 'Connecting to live logs…';
    } else if (followState === 'following') {
      statusText = waitingForOutput
        ? 'Following. Waiting for new output.'
        : 'Following live logs.';
    } else if (followState === 'stopped' || followState === 'ended') {
      statusText = followMessage;
    }
  }

  return (
    <section className="container-logs" data-testid="container-logs">
      <button
        type="button"
        className="container-logs-toggle"
        aria-expanded={open}
        aria-controls={panelId}
        onClick={() => setOpen((value) => !value)}
        data-testid="container-logs-toggle"
      >
        {open ? 'Hide logs' : 'View logs'}
      </button>
      {open && (
        <div
          className="container-logs-panel"
          id={panelId}
          data-testid="container-logs-panel"
        >
          <div className="container-logs-controls">
            <button
              type="button"
              className="container-logs-button container-logs-follow-button"
              onClick={handleFollowToggle}
              disabled={!followAvailable}
              aria-pressed={followActive}
              data-testid="container-logs-follow-toggle"
            >
              {followButtonLabel}
            </button>
            {statusText && (
              <p
                className="container-logs-status"
                role="status"
                data-testid="container-logs-status"
              >
                {statusText}
              </p>
            )}
          </div>
          {!canFollow && (
            <p
              className="container-logs-note"
              data-testid="container-logs-follow-disabled"
            >
              Follow is available while the container is running, paused, or
              restarting. History remains visible.
            </p>
          )}
          {dropped && (
            <p
              className="container-logs-dropped"
              data-testid="container-logs-dropped"
            >
              Older output was dropped or truncated; showing the most recent
              entries.
            </p>
          )}
          {historyLoading && (
            <p
              className="container-logs-loading"
              role="status"
              data-testid="container-logs-loading"
            >
              Loading recent logs…
            </p>
          )}
          {displayError && (
            <div
              className="container-logs-error"
              role="alert"
              data-testid="container-logs-error"
            >
              <p className="container-logs-error-message">{displayError}</p>
              <button
                type="button"
                className="container-logs-button"
                onClick={handleRetry}
                data-testid="container-logs-retry"
              >
                Retry
              </button>
            </div>
          )}
          {historyStatus === 'loaded' && (
            <>
              {entries.length === 0 && (
                <p
                  className="container-logs-empty"
                  data-testid="container-logs-empty"
                >
                  No recent output.
                </p>
              )}
              <div
                className="container-logs-scroll"
                role="region"
                aria-label="Container log output"
                ref={scrollRef}
                onScroll={handleScroll}
              >
                <ol
                  className="container-logs-list"
                  data-testid="container-logs-list"
                >
                  {entries.map((entry) => (
                    <li
                      key={entry.id}
                      className={`container-log-line${
                        entry.stream === 'stderr'
                          ? ' container-log-line-stderr'
                          : ''
                      }`}
                      data-testid="container-log-line"
                      data-stream={entry.stream}
                    >
                      {entry.timestamp ? (
                        <time
                          className="container-log-time"
                          dateTime={entry.timestamp}
                          title={entry.timestamp}
                        >
                          {formatLogTime(entry.timestamp)}
                        </time>
                      ) : (
                        <span className="container-log-time">—</span>
                      )}
                      {entry.stream === 'stderr' && (
                        <span className="container-log-stream-tag">stderr</span>
                      )}
                      <span className="container-log-text">{entry.line}</span>
                      {entry.truncated && (
                        <span
                          className="container-log-line-truncated"
                          data-testid="container-logs-line-truncated"
                        >
                          {' '}
                          (truncated)
                        </span>
                      )}
                    </li>
                  ))}
                </ol>
              </div>
              {showJump && (
                <button
                  type="button"
                  className="container-logs-jump"
                  onClick={jumpToLatest}
                  data-testid="container-logs-jump-latest"
                >
                  Jump to latest
                </button>
              )}
            </>
          )}
        </div>
      )}
    </section>
  );
}
