import { useEffect, useMemo, useRef, useState } from 'react';
import { ApiError, fetchProjectLogsHistory, streamProjectLogs } from '../services/api';
import type { ProjectFollowEvent, ProjectLogsHistory } from '../types';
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
type LogEntry = ProjectLogsHistory['entries'][number];
type LiveRow = LogEntry & { late: boolean; session: number };

const lineSizes = new WeakMap<LogEntry, number>();

function lineSize(entry: LogEntry): number {
  const size = lineSizes.get(entry) ?? encoder.encode(entry.line).length;
  lineSizes.set(entry, size);
  return size;
}

function retainLogBuffer(history: ProjectLogsHistory | null, live: LiveRow[]) {
  const dated = history?.entries ?? [];
  const undated = history?.undated_entries ?? [];
  const ordered = [...dated, ...undated, ...live];
  let bytes = ordered.reduce((total, entry) => total + lineSize(entry), 0);
  let evicted = 0;
  while (ordered.length - evicted > MAX_LINES || bytes > MAX_TEXT_BYTES) {
    bytes -= lineSize(ordered[evicted]);
    evicted += 1;
  }
  return {
    history: history && evicted > 0 && dated.length + undated.length > 0 ? {
      ...history,
      entries: dated.slice(evicted),
      undated_entries: undated.slice(Math.max(0, evicted - dated.length)),
      truncated: true,
    } : history,
    live: live.slice(Math.max(0, evicted - dated.length - undated.length)),
    evicted: evicted > 0,
  };
}


export default function ProjectLogs({ engineId, project, availableServices, onClose }: ProjectLogsProps) {
  const [history, setHistory] = useState<ProjectLogsHistory | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [sourceLimit, setSourceLimit] = useState<{ selected: number; max: number } | null>(null);
  const [requestedService, setRequestedService] = useState('');
  const [serviceFilter, setServiceFilter] = useState('');
  const [sourceFilter, setSourceFilter] = useState('');
  const [stream, setStream] = useState('');
  const [search, setSearch] = useState('');
  const requestRef = useRef<AbortController | null>(null);
  const followRef = useRef<AbortController | null>(null);
  const [liveRows, setLiveRows] = useState<LiveRow[]>([]);
  const [liveStatuses, setLiveStatuses] = useState<Record<string, string>>({});
  const [liveSources, setLiveSources] = useState<ProjectLogsHistory['sources']>([]);
  const [following, setFollowing] = useState(false);
  const [followMessage, setFollowMessage] = useState('');
  const [session, setSession] = useState(0);
  const [evicted, setEvicted] = useState(false);
  const historyRef = useRef<ProjectLogsHistory | null>(null);
  const liveRowsRef = useRef<LiveRow[]>([]);

  const refresh = async () => {
    requestRef.current?.abort();
    const controller = new AbortController();
    requestRef.current = controller;
    setLoading(true);
    setError(null);
    setSourceLimit(null);
    try {
      const result = await fetchProjectLogsHistory(engineId, project, requestedService ? [requestedService] : [], controller.signal);
      if (!controller.signal.aborted) updateBuffer(result, liveRowsRef.current);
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
    return () => { requestRef.current?.abort(); followRef.current?.abort(); setFollowing(false); };
  }, [engineId, project, requestedService]);

  const sources = useMemo(() => {
    const byId = new Map([...(history?.sources ?? []), ...liveSources].map((source) => [source.container_id, source]));
    return [...byId.values()];
  }, [history?.sources, liveSources]);
  const sourceById = useMemo(() => new Map(sources.map((source) => [source.container_id, source])), [sources]);
  const services = useMemo(() => [...new Set(sources.map((source) => source.service))].sort(), [sources]);
  const visibleService = services.includes(serviceFilter) ? serviceFilter : '';
  const visibleSource = sourceById.has(sourceFilter) ? sourceFilter : '';
  const searchTerm = search.toLocaleLowerCase();
  const matchesFilters = (entry: LogEntry) =>
    (!visibleService || sourceById.get(entry.container_id)?.service === visibleService)
    && (!visibleSource || entry.container_id === visibleSource)
    && (!stream || entry.stream === stream)
    && entry.line.toLocaleLowerCase().includes(searchTerm);
  const historyRows = history ? [...history.entries, ...history.undated_entries].filter(matchesFilters) : [];

  const stopFollow = () => {
    followRef.current?.abort();
    followRef.current = null;
    setFollowing(false);
    setFollowMessage('');
  };
  const startFollow = async () => {
    stopFollow();
    const controller = new AbortController();
    followRef.current = controller;
    const nextSession = session + 1;
    setSession(nextSession); setLiveStatuses({});
    setFollowMessage('Connecting to live project logs…'); setFollowing(true);
    let terminal = false;
    try {
      await streamProjectLogs(engineId, project, { services: requestedService ? [requestedService] : [], signal: controller.signal, onEvent: (event: ProjectFollowEvent) => {
        if (controller.signal.aborted) return;
        if (event.type === 'start') {
          setFollowMessage('');
          const retainedIds = new Set(liveRowsRef.current.map((row) => row.container_id));
          const startingIds = new Set(event.sources.map((source) => source.container_id));
          setLiveSources((current) => [
            ...current.filter((source) => retainedIds.has(source.container_id) && !startingIds.has(source.container_id)),
            ...event.sources.map((source) => ({ ...source, state: 'ok' as const })),
          ]);
        }
        else if (event.type === 'source_status') setLiveStatuses((current) => ({ ...current, [event.container_id]: event.state }));
        else if (event.type === 'line') {
          updateBuffer(historyRef.current, [...liveRowsRef.current, { ...event, session: nextSession }]);
        }
        else if (event.type === 'end') { terminal = true; setFollowMessage(`Follow ended: ${event.reason.replaceAll('_', ' ')}.`); }
      } });
      if (!controller.signal.aborted && !terminal) setFollowMessage('Live stream ended unexpectedly. Restart follow to reconnect; Docker logging may leave a gap.');
    } catch (caught) {
      if (!controller.signal.aborted) {
        setFollowMessage(caught instanceof Error ? caught.message : 'Project log follow failed.');
        if (caught instanceof ApiError && caught.code === 'project_source_limit' && caught.selected !== undefined && caught.max !== undefined) setSourceLimit({ selected: caught.selected, max: caught.max });
      }
    } finally { if (!controller.signal.aborted) setFollowing(false); }
  };
  const updateBuffer = (nextHistory: ProjectLogsHistory | null, live: LiveRow[]) => {
    const retained = retainLogBuffer(nextHistory, live);
    historyRef.current = retained.history;
    liveRowsRef.current = retained.live;
    setHistory(retained.history);
    setLiveRows(retained.live);
    if (retained.evicted) setEvicted(true);
  };
  const visibleLive = liveRows.filter(matchesFilters);
  const sessionIds = [...new Set(visibleLive.map((entry) => entry.session))];

  return <section className="project-logs" aria-label={`Project logs for ${project}`} data-testid="project-logs">
    <header className="project-logs-header">
      <div><h2>Project logs</h2><p>{project} · Engine {engineId}</p></div>
      <div className="project-logs-actions">
        <button type="button" onClick={() => void refresh()} disabled={loading}>Refresh history</button>
        <button type="button" onClick={() => following ? stopFollow() : void startFollow()}>{following ? 'Stop follow' : session === 0 ? 'Start follow' : 'Restart follow'}</button>
        <button type="button" onClick={onClose}>Close</button>
      </div>
    </header>
    <p className="project-logs-note">History merges recent per-container tails. Docker logging may leave a gap between history and a future follow session or after reconnecting.</p>
    <div className="project-logs-filters">
      <label>Requested services <select value={requestedService} onChange={(event) => setRequestedService(event.target.value)}><option value="">All services</option>{availableServices.map((value) => <option key={value} value={value}>{value}</option>)}</select></label>
      <label>Service filter <select value={visibleService} onChange={(event) => setServiceFilter(event.target.value)}><option value="">All services</option>{services.map((value) => <option key={value} value={value}>{value}</option>)}</select></label>
      <label>Source <select value={visibleSource} onChange={(event) => setSourceFilter(event.target.value)}><option value="">All sources</option>{sources.map((source) => <option key={source.container_id} value={source.container_id}>{source.container_name}</option>)}</select></label>
      <label>Stream <select value={stream} onChange={(event) => setStream(event.target.value)}><option value="">All streams</option><option value="stdout">stdout</option><option value="stderr">stderr</option></select></label>
      <label>Search <input type="search" value={search} onChange={(event) => setSearch(event.target.value)} placeholder="Search loaded logs" /></label>
    </div>
    {loading && <p role="status">Loading project history…</p>}
    {error && <p className="project-logs-error" role="alert">{error}{sourceLimit && <> Selected {sourceLimit.selected} sources; maximum is {sourceLimit.max}. Narrow the requested services above, then refresh history.</>}</p>}
    {sourceLimit && !error && <p className="project-logs-error" role="alert">Selected {sourceLimit.selected} sources; maximum is {sourceLimit.max}. Narrow the requested services above, then restart follow.</p>}
    {sources.length > 0 && <ul className="project-logs-sources" aria-label="Source outcomes">{sources.map((source) => <li key={source.container_id}><strong>{source.service}</strong> · {source.container_name} · {liveStatuses[source.container_id] ?? source.state}</li>)}</ul>}
    {evicted && <p className="project-logs-note" role="status">Older rows were evicted to keep the in memory browser log buffer bounded.</p>}
    {history && <>
      {history.truncated && <p className="project-logs-note" role="status">Older rows were omitted to keep the browser log buffer bounded.</p>}
      <div className="project-logs-boundary">History · no live session</div>
      {historyRows.length === 0 ? <p className="project-logs-empty">{history.complete ? 'No matching log lines in the selected tails.' : 'No readable log lines. Check the source outcomes above.'}</p> : <ol className="project-logs-lines">{historyRows.map((entry) => <li key={`${entry.container_id}:${entry.sequence}`}><time>{entry.timestamp ?? 'undated'}</time><span className="project-logs-source">{sourceById.get(entry.container_id)?.service ?? 'unknown'} · {sourceById.get(entry.container_id)?.container_name ?? entry.container_id}</span>{entry.truncated && <span className="project-logs-badge">truncated</span>}<span className="project-logs-text">{entry.line}</span></li>)}</ol>}
    </>}
    {followMessage && <p role="status">{followMessage}</p>}
    {sessionIds.map((sessionId) => <section key={sessionId} aria-label={`Live follow session ${sessionId}`}><div className="project-logs-boundary">Live follow session {sessionId}</div><ol className="project-logs-lines">{visibleLive.filter((entry) => entry.session === sessionId).map((entry) => <li key={`${entry.session}:${entry.container_id}:${entry.sequence}`}><time>{entry.timestamp ?? 'undated'}</time><span className="project-logs-source">{sourceById.get(entry.container_id)?.service} · {sourceById.get(entry.container_id)?.container_name}</span>{entry.truncated && <span className="project-logs-badge">truncated</span>}{entry.late && <span className="project-logs-badge">late</span>}{entry.timestamp === null && <span className="project-logs-badge">undated</span>}<span className="project-logs-text">{entry.line}</span></li>)}</ol></section>)}
  </section>;
}
