export const MAX_NDJSON_LINE_LENGTH = 128 * 1024;

export class ApiError extends Error {
  readonly status?: number;
  readonly code?: string;
  readonly selected?: number;
  readonly max?: number;

  constructor(message: string, status?: number, code?: string, selected?: number, max?: number) {
    super(message);
    this.name = 'ApiError';
    this.status = status;
    this.code = code;
    this.selected = selected;
    this.max = max;
  }
}

function exceedsLineLengthLimit(line: string): boolean {
  if (line.length > MAX_NDJSON_LINE_LENGTH) {
    return true;
  }
  if (line.length <= MAX_NDJSON_LINE_LENGTH / 3) {
    return false;
  }
  return new TextEncoder().encode(line).length > MAX_NDJSON_LINE_LENGTH;
}

function assertLineLength(line: string): void {
  if (exceedsLineLengthLimit(line)) {
    throw new ApiError(
      `An NDJSON line exceeded the maximum allowed length of ${MAX_NDJSON_LINE_LENGTH / 1024} KiB.`,
    );
  }
}

export function consumeNdjsonLines<T>(
  remainder: string,
  chunk: string,
  parseLine: (line: string) => T,
): { events: T[]; remainder: string } {
  const combined = remainder + chunk;
  const events: T[] = [];
  let start = 0;

  for (;;) {
    const newlineIndex = combined.indexOf('\n', start);
    if (newlineIndex === -1) {
      break;
    }
    const rawLine = combined.slice(start, newlineIndex);
    const line = rawLine.endsWith('\r') ? rawLine.slice(0, -1) : rawLine;
    start = newlineIndex + 1;
    assertLineLength(line);
    if (line.length > 0) {
      events.push(parseLine(line));
    }
  }

  const nextRemainder = combined.slice(start);
  assertLineLength(nextRemainder);
  return { events, remainder: nextRemainder };
}
