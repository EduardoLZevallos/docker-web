//! Container log DTOs, parsing helpers, and shared stream state.

use std::sync::Arc;

use serde::Serialize;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, TryAcquireError};
use tokio_util::sync::CancellationToken;

/// Maximum number of bytes retained for a single rendered log line.
pub const MAX_LINE_BYTES: usize = 64 * 1024;

/// Number of concurrent follow streams the backend allows.
pub const MAX_CONCURRENT_LOG_STREAMS: usize = 4;

/// A single parsed container log line.
#[derive(Debug, Clone, Serialize)]
pub struct LogEntry {
    /// Docker-provided RFC3339 timestamp, when the chunk started with one.
    pub timestamp: Option<String>,
    /// Source stream: `stdout`, `stderr`, `stdin`, or `console`.
    pub stream: String,
    /// Parsed line content, truncated to [`MAX_LINE_BYTES`].
    pub line: String,
    /// Whether `line` was truncated to fit the line-size cap.
    pub truncated: bool,
}

/// Response body for the finite log-history endpoint.
#[derive(Debug, Serialize)]
pub struct LogsHistoryResponse {
    /// Full container ID requested by the client.
    pub container_id: String,
    /// Parsed log entries in Docker stream order.
    pub entries: Vec<LogEntry>,
    /// Whether any entry in `entries` was truncated.
    pub truncated: bool,
    /// Time at which the response was produced.
    pub fetched_at: String,
}

/// A Compose container selected for one project log request.
#[derive(Debug, Clone, Serialize)]
pub struct ProjectLogSource {
    /// Topology-scoped container identifier.
    pub container_id: String,
    /// Docker container name without its leading slash.
    pub container_name: String,
    /// Compose service label.
    pub service: String,
    /// Docker lifecycle state.
    pub state: String,
}

/// One project log line with source identity and request-local sequence.
#[derive(Debug, Clone, Serialize)]
pub struct ProjectLogEntry {
    /// Topology-scoped container identifier.
    pub container_id: String,
    /// Sequence number within this source, starting at zero.
    pub sequence: usize,
    /// RFC3339 timestamp, or null when Docker did not provide a valid instant.
    pub timestamp: Option<String>,
    /// Source stream.
    pub stream: String,
    /// Rendered line.
    pub line: String,
    /// Whether the line was shortened to fit the per-line limit.
    pub truncated: bool,
}

/// Project source selected at the start of a live follow.
#[derive(Debug, Clone, Serialize)]
pub struct ProjectFollowSource {
    /// Topology-scoped container identifier.
    pub container_id: String,
    /// Docker container name.
    pub container_name: String,
    /// Compose service label.
    pub service: String,
}

/// NDJSON event for a project-wide log follow.
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ProjectFollowEvent {
    /// Initial scope and source membership.
    Start {
        engine_id: String,
        project: String,
        sources: Vec<ProjectFollowSource>,
    },
    /// One live log line.
    Line {
        container_id: String,
        sequence: usize,
        timestamp: Option<String>,
        stream: String,
        line: String,
        truncated: bool,
        late: bool,
    },
    /// State of one source follower.
    SourceStatus {
        container_id: String,
        state: &'static str,
        code: Option<&'static str>,
    },
    /// Keepalive event.
    Heartbeat { at: String },
    /// End of the overall follow.
    End { reason: &'static str },
}

/// Finite recent-tail merge for a Compose project on one Engine.
#[derive(Debug, Serialize)]
pub struct ProjectLogsHistoryResponse {
    /// Selected Docker Engine identifier.
    pub engine_id: String,
    /// Exact Compose project name.
    pub project: String,
    /// RFC3339 response time.
    pub fetched_at: String,
    /// Whether every selected source was read to its requested tail or EOF.
    pub complete: bool,
    /// Whether lines or records were shortened or discarded by a cap.
    pub truncated: bool,
    /// Selected sources, including sources with no log lines.
    pub sources: Vec<ProjectLogSourceStatus>,
    /// Dated entries sorted in ascending instant order.
    pub entries: Vec<ProjectLogEntry>,
    /// Undated entries grouped by source and kept in local sequence order.
    pub undated_entries: Vec<ProjectLogEntry>,
}

/// A source and its finite history outcome.
#[derive(Debug, Clone, Serialize)]
pub struct ProjectLogSourceStatus {
    /// Topology-scoped container identifier.
    pub container_id: String,
    /// Docker container name without its leading slash.
    pub container_name: String,
    /// Compose service label.
    pub service: String,
    /// Source state: ok, truncated, unavailable, unsupported, timeout, or rate_limited.
    pub state: &'static str,
}

/// One NDJSON event emitted by the follow endpoint.
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum LogStreamEvent {
    /// A parsed log line.
    Line(LogEntry),
    /// Keep-alive event emitted while no lines are available.
    Heartbeat {
        /// RFC3339 time at which the heartbeat was emitted.
        at: String,
    },
    /// Terminal event describing why the stream closed.
    End {
        /// One of `stream_closed`, `duration_limit`, or `server_shutdown`.
        reason: &'static str,
    },
    /// Terminal event emitted when the stream failed.
    Error {
        /// One of `stream_failed` or `docker_unavailable`.
        code: &'static str,
        /// Generic error text safe to show to clients.
        message: String,
    },
}

/// Shared state for log-follow requests.
#[derive(Clone)]
pub struct LogStreamState {
    permits: Arc<Semaphore>,
    shutdown: CancellationToken,
}

impl LogStreamState {
    /// Create log-stream state with the fixed concurrency budget.
    pub fn new(shutdown: CancellationToken) -> Self {
        Self {
            permits: Arc::new(Semaphore::new(MAX_CONCURRENT_LOG_STREAMS)),
            shutdown,
        }
    }

    /// Try to reserve one follow-stream slot without waiting.
    pub fn try_acquire(&self) -> Result<OwnedSemaphorePermit, TryAcquireError> {
        self.permits.clone().try_acquire_owned()
    }

    /// Atomically reserve a number of upstream Docker follower slots.
    pub fn try_acquire_many(&self, count: u32) -> Result<OwnedSemaphorePermit, TryAcquireError> {
        self.permits.clone().try_acquire_many_owned(count)
    }

    /// Get a handle that is cancelled when the server begins shutdown.
    pub fn shutdown_token(&self) -> CancellationToken {
        self.shutdown.clone()
    }
}

/// Return whether a token has the shape of an RFC3339 timestamp.
///
/// Full calendar validation is unnecessary here: Docker prefixes timestamps
/// only when the corresponding option is enabled, so the shape check is enough
/// to separate timestamps from ordinary log text.
fn looks_like_rfc3339(token: &str) -> bool {
    let bytes = token.as_bytes();
    if bytes.len() < 20
        || !bytes[..4].iter().all(u8::is_ascii_digit)
        || bytes[4] != b'-'
        || !token.contains('T')
    {
        return false;
    }
    if token.ends_with('Z') {
        return true;
    }
    let len = bytes.len();
    matches!(bytes[len - 6], b'+' | b'-')
        && bytes[len - 5..len - 3].iter().all(u8::is_ascii_digit)
        && bytes[len - 3] == b':'
        && bytes[len - 2..].iter().all(u8::is_ascii_digit)
}

/// Split the optional leading timestamp from a decoded Docker log chunk.
fn split_timestamp(chunk: &str) -> (Option<&str>, &str) {
    if let Some((first, rest)) = chunk.split_once(char::is_whitespace) {
        if looks_like_rfc3339(first) {
            return (Some(first), rest);
        }
        return (None, chunk);
    }
    if looks_like_rfc3339(chunk) {
        (Some(chunk), "")
    } else {
        (None, chunk)
    }
}

/// Truncate a line to [`MAX_LINE_BYTES`] without splitting a UTF-8 character.
fn truncate_line(line: &str) -> (String, bool) {
    if line.len() <= MAX_LINE_BYTES {
        return (line.to_owned(), false);
    }
    let mut end = MAX_LINE_BYTES;
    while end > 0 && !line.is_char_boundary(end) {
        end -= 1;
    }
    (line[..end].to_owned(), true)
}

/// Parse one decoded Docker log chunk into rendered entries.
///
/// Empty lines are skipped and a single trailing newline does not produce an
/// extra entry. All lines in a chunk share the chunk's leading timestamp.
#[cfg(test)]
fn parse_log_chunk(chunk: &str, stream: &str) -> Vec<LogEntry> {
    parse_log_chunk_iter(chunk, stream).collect::<Vec<_>>()
}

/// Lazily decode lines from one Docker frame so bounded consumers can apply
/// backpressure without materializing every split line in the frame.
pub(crate) fn parse_log_chunk_iter<'a>(
    chunk: &'a str,
    stream: &'a str,
) -> impl Iterator<Item = LogEntry> + 'a {
    let (timestamp, text) = split_timestamp(chunk);
    let timestamp = timestamp
        .filter(|value| value.len() <= 512)
        .map(str::to_owned);
    text.split('\n')
        .filter(|line| !line.is_empty())
        .map(move |line| {
            let (line, truncated) = truncate_line(line);
            LogEntry {
                timestamp: timestamp.clone(),
                stream: stream.to_owned(),
                line,
                truncated,
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_log_chunk_rfc3339_first_token_becomes_timestamp() {
        // GIVEN chunks whose first token uses UTC, offset, and non-timestamp shapes.
        let utc = parse_log_chunk("2024-05-01T12:00:00.123456789Z hello world\n", "stdout");
        let offset = parse_log_chunk("2024-05-01T12:00:00+02:00 second line\n", "stderr");
        let plain = parse_log_chunk("2024-05-01 is not a timestamp\n", "stdout");

        // WHEN the chunks are parsed.
        // THEN shaped timestamps are extracted and ordinary text is preserved.
        assert_eq!(
            utc[0].timestamp.as_deref(),
            Some("2024-05-01T12:00:00.123456789Z")
        );
        assert_eq!(utc[0].line, "hello world");
        assert_eq!(
            offset[0].timestamp.as_deref(),
            Some("2024-05-01T12:00:00+02:00")
        );
        assert_eq!(offset[0].line, "second line");
        assert_eq!(plain[0].timestamp, None);
        assert_eq!(plain[0].line, "2024-05-01 is not a timestamp");
    }

    #[test]
    fn parse_log_chunk_multiple_lines_share_timestamp_and_skip_empties() {
        // GIVEN a timestamped chunk with an interior empty line and trailing newline.
        let entries = parse_log_chunk("2024-05-01T12:00:00Z first\n\nthird\n", "stdout");

        // WHEN the chunk is parsed.
        // THEN only non-empty lines survive with the shared timestamp and stream.
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].line, "first");
        assert_eq!(entries[1].line, "third");
        for entry in &entries {
            assert_eq!(entry.timestamp.as_deref(), Some("2024-05-01T12:00:00Z"));
            assert_eq!(entry.stream, "stdout");
            assert!(!entry.truncated);
        }
    }

    #[test]
    fn parse_log_chunk_oversized_line_truncates_on_utf8_boundary() {
        // GIVEN an oversized line whose byte cap falls inside a multibyte character.
        let mut oversized = "a".repeat(MAX_LINE_BYTES - 1);
        oversized.push('é');
        let entries = parse_log_chunk(&format!("{oversized}\n"), "stdout");
        // AND a line exactly at the cap.
        let exact = parse_log_chunk(&format!("{}\n", "b".repeat(MAX_LINE_BYTES)), "stdout");

        // WHEN both chunks are parsed.
        // THEN the oversized line is marked truncated at a valid boundary and the exact line is untouched.
        assert!(entries[0].truncated);
        assert_eq!(entries[0].line.len(), MAX_LINE_BYTES - 1);
        assert!(entries[0].line.is_char_boundary(entries[0].line.len()));
        assert!(!exact[0].truncated);
        assert_eq!(exact[0].line.len(), MAX_LINE_BYTES);
    }

    #[test]
    fn log_stream_event_serializes_as_flat_tagged_json() {
        // GIVEN a line event and an end event.
        let line = LogStreamEvent::Line(LogEntry {
            timestamp: None,
            stream: "stderr".to_owned(),
            line: "failure".to_owned(),
            truncated: false,
        });
        let end = LogStreamEvent::End {
            reason: "stream_closed",
        };

        // WHEN the events are serialized.
        // THEN the variant name is the `type` tag and fields stay at the top level.
        let line = serde_json::to_value(&line).expect("line event serializes");
        assert_eq!(line["type"], "line");
        assert_eq!(line["stream"], "stderr");
        assert_eq!(line["line"], "failure");
        assert!(line["timestamp"].is_null());

        let end = serde_json::to_value(&end).expect("end event serializes");
        assert_eq!(end["type"], "end");
        assert_eq!(end["reason"], "stream_closed");
    }

    #[tokio::test]
    async fn log_stream_state_try_acquire_returns_permits_until_budget_exhausted() {
        // GIVEN log-stream state with the documented four-permit budget.
        let state = LogStreamState::new(CancellationToken::new());

        // WHEN four permits are reserved and a fifth is attempted.
        let mut permits = Vec::new();
        for _ in 0..MAX_CONCURRENT_LOG_STREAMS {
            permits.push(state.try_acquire().expect("permit is available"));
        }
        let fifth = state.try_acquire();

        // THEN the fifth attempt fails until a permit is released.
        assert!(fifth.is_err());
        drop(permits.pop());
        assert!(state.try_acquire().is_ok());
    }
}
