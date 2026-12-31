import { useEffect, useMemo, useRef, useState } from 'react';
import { ApiError, fetchProjectLogsHistory } from '../services/api';
import type { ProjectLogsHistory } from '../types';
import './ProjectLogs.css';

interface ProjectLogsProps {
  engineId: string;
  project: string;
  availableServices: string[];
  onClose: () => void;
}

const MAX_LINES = 1000;
const MAX_TEXT_BYTES = 2 * 1024 * 1024;
const encoder = new TextEncoder();

export default function ProjectLogs({ engineId, project, availableServices, onClose }: ProjectLogsProps) {
  const [history, setHistory] = useState<ProjectLogsHistory | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [sourceLimit, setSourceLimit] = useState<{ selected: number; max: number } | null>(null);
  const [requestedService, setRequestedService] = useState('all');
  const [serviceFilter, setServiceFilter] = useState('all');
  const [sourceFilter, setSourceFilter] = useState('all');
  const [stream, setStream] = useState('all');
  const [search, setSearch] = useState('');
  const requestRef = useRef<AbortController | null>(null);

  const refresh = async () => {
    requestRef.current?.abort();
    const controller = new AbortController();
    requestRef.current = controller;
    setLoading(true);
    setError(null);
    setSourceLimit(null);
    try {
      const result = await fetchProjectLogsHistory(engineId, project, requestedService === 'all' ? [] : [requestedService], controller.signal);
      setHistory(result);
    } catch (caught) {
      if (controller.signal.aborted) return;
      setError(caught instanceof ApiError ? caught.message : 'Project log history could not be loaded.');
      if (caught instanceof ApiError && caught.code === 'project_source_limit' && caught.selected !== undefined && caught.max !== undefined) {
        setSourceLimit({ selected: caught.selected, max: caught.max });
      }
    } finally {
      if (!controller.signal.aborted) setLoading(false);
    }
  };

  useEffect(() => {
    void refresh();
    return () => requestRef.current?.abort();
  }, [engineId, project, requestedService]);

  const display = useMemo(() => {
    if (!history) return { rows: [], dropped: false };
    const sourceById = new Map(history.sources.map((source) => [source.container_id, source]));
    const rows = [...history.entries, ...history.undated_entries]
      .filter((entry) => (serviceFilter === 'all' || sourceById.get(entry.container_id)?.service === serviceFilter)
        && (sourceFilter === 'all' || entry.container_id === sourceFilter)
        && (stream === 'all' || entry.stream === stream)
        && entry.line.toLocaleLowerCase().includes(search.toLocaleLowerCase()))
      .map((entry) => ({ ...entry, source: sourceById.get(entry.container_id) }));
    let bytes = 0;
    let start = rows.length;
    while (start > 0 && start > rows.length - MAX_LINES) {
      const next = bytes + encoder.encode(rows[start - 1].line).length;
      if (next > MAX_TEXT_BYTES) break;
      bytes = next;
      start -= 1;
    }
    return { rows: rows.slice(start), dropped: start > 0 || history.truncated };
  }, [history, search, serviceFilter, sourceFilter, stream]);

  return <section className="project-logs" aria-label={`Project logs for ${project}`} data-testid="project-logs">
    <header className="project-logs-header">
      <div><h2>Project logs</h2><p>{project} · Engine {engineId}</p></div>
      <div className="project-logs-actions">
        <button type="button" onClick={() => void refresh()} disabled={loading}>Refresh history</button>
        <button type="button" onClick={onClose}>Close</button>
      </div>
    </header>
    <p className="project-logs-note">History merges recent per-container tails. Docker logging may leave a gap between history and a future follow session or after reconnecting.</p>
    <div className="project-logs-filters">
      <label>Requested services <select value={requestedService} onChange={(event) => setRequestedService(event.target.value)}><option value="all">All services</option>{availableServices.map((value) => <option key={value} value={value}>{value}</option>)}</select></label>
      <label>Service filter <select value={serviceFilter} onChange={(event) => setServiceFilter(event.target.value)}><option value="all">All services</option>{history?.sources.map((source) => source.service).filter((value, index, all) => all.indexOf(value) === index).sort().map((value) => <option key={value} value={value}>{value}</option>)}</select></label>
      <label>Source <select value={sourceFilter} onChange={(event) => setSourceFilter(event.target.value)}><option value="all">All sources</option>{history?.sources.map((source) => <option key={source.container_id} value={source.container_id}>{source.container_name}</option>)}</select></label>
      <label>Stream <select value={stream} onChange={(event) => setStream(event.target.value)}><option value="all">All streams</option><option value="stdout">stdout</option><option value="stderr">stderr</option></select></label>
      <label>Search <input type="search" value={search} onChange={(event) => setSearch(event.target.value)} placeholder="Search loaded history" /></label>
    </div>
    {loading && <p role="status">Loading project history…</p>}
    {error && <p className="project-logs-error" role="alert">{error}{sourceLimit && <> Selected {sourceLimit.selected} sources; maximum is {sourceLimit.max}. Narrow the requested services above, then refresh history.</>}</p>}
    {history && <>
      <ul className="project-logs-sources" aria-label="History source outcomes">{history.sources.map((source) => <li key={source.container_id}><strong>{source.service}</strong> · {source.container_name} · {source.state}</li>)}</ul>
      {display.dropped && <p className="project-logs-note" role="status">Older rows were omitted to keep the browser log buffer bounded.</p>}
      <div className="project-logs-boundary">History · no live session</div>
      {display.rows.length === 0 ? <p className="project-logs-empty">{history.complete ? 'No matching log lines in the selected tails.' : 'No readable log lines. Check the source outcomes above.'}</p> : <ol className="project-logs-lines">{display.rows.map((entry) => <li key={`${entry.container_id}:${entry.sequence}`}><time>{entry.timestamp ?? 'undated'}</time><span className="project-logs-source">{entry.source?.service ?? 'unknown'} · {entry.source?.container_name ?? entry.container_id}</span>{entry.truncated && <span className="project-logs-badge">truncated</span>}<span className="project-logs-text">{entry.line}</span></li>)}</ol>}
    </>}
  </section>;
}
