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
  const [liveRows, setLiveRows] = useState<Array<ProjectLogsHistory['entries'][number] & { late: boolean; session: number }>>([]);
  const [liveStatuses, setLiveStatuses] = useState<Record<string, string>>({});
  const [liveSources, setLiveSources] = useState<ProjectLogsHistory['sources']>([]);
  const [following, setFollowing] = useState(false);
  const [followMessage, setFollowMessage] = useState('');
  const [session, setSession] = useState(0);
  const [evicted, setEvicted] = useState(false);
  const historyRef = useRef<ProjectLogsHistory | null>(null);
  const liveRowsRef = useRef<Array<ProjectLogsHistory['entries'][number] & { late: boolean; session: number }>>([]);

  const refresh = async () => {
    requestRef.current?.abort();
    const controller = new AbortController();
    requestRef.current = controller;
    setLoading(true);
    setError(null);
    setSourceLimit(null);
    try {
      const result = await fetchProjectLogsHistory(engineId, project, requestedService ? [requestedService] : [], controller.signal);
      let retainedHistory = result;
      let retainedLive = liveRowsRef.current;
      const bytes = (line: string) => encoder.encode(line).length;
      const totalCount = () => retainedHistory.entries.length + retainedHistory.undated_entries.length + retainedLive.length;
      const totalBytes = () => retainedHistory.entries.reduce((sum, item) => sum + bytes(item.line), 0)
        + retainedHistory.undated_entries.reduce((sum, item) => sum + bytes(item.line), 0)
        + retainedLive.reduce((sum, item) => sum + bytes(item.line), 0);
      let removed = false;
      while (totalCount() > MAX_LINES || totalBytes() > MAX_TEXT_BYTES) {
        if (retainedHistory.entries.length) retainedHistory = { ...retainedHistory, entries: retainedHistory.entries.slice(1), truncated: true };
        else if (retainedHistory.undated_entries.length) retainedHistory = { ...retainedHistory, undated_entries: retainedHistory.undated_entries.slice(1), truncated: true };
        else if (retainedLive.length) retainedLive = retainedLive.slice(1);
        else break;
        removed = true;
      }
      historyRef.current = retainedHistory;
      liveRowsRef.current = retainedLive;
      setHistory(retainedHistory);
      setLiveRows(retainedLive);
      if (removed) setEvicted(true);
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

  const display = useMemo(() => {
    if (!history) return { rows: [], dropped: false };
    const sourceById = new Map(history.sources.map((source) => [source.container_id, source]));
    const rows = [...history.entries, ...history.undated_entries]
      .filter((entry) => (!serviceFilter || sourceById.get(entry.container_id)?.service === serviceFilter)
        && (!sourceFilter || entry.container_id === sourceFilter)
        && (!stream || entry.stream === stream)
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
        if (event.type === 'start') {
          setFollowMessage('');
          setLiveSources((current) => [
            ...current.filter((source) => !event.sources.some((item) => item.container_id === source.container_id)),
            ...event.sources.map((source) => ({ ...source, state: 'ok' as const })),
          ]);
        }
        else if (event.type === 'source_status') setLiveStatuses((current) => ({ ...current, [event.container_id]: event.state }));
        else if (event.type === 'line') appendLiveRow({ ...event, session: nextSession });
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
  const appendLiveRow = (entry: ProjectLogsHistory['entries'][number] & { late: boolean; session: number }) => {
    let historyNow = historyRef.current;
    let rows = [...liveRowsRef.current, entry];
    const textBytes = (line: string) => encoder.encode(line).length;
    const size = () => (historyNow?.entries.reduce((sum, item) => sum + textBytes(item.line), 0) ?? 0)
      + (historyNow?.undated_entries.reduce((sum, item) => sum + textBytes(item.line), 0) ?? 0)
      + rows.reduce((sum, item) => sum + textBytes(item.line), 0);
    const count = () => (historyNow?.entries.length ?? 0) + (historyNow?.undated_entries.length ?? 0) + rows.length;
    let didEvict = false;
    while (count() > MAX_LINES || size() > MAX_TEXT_BYTES) {
      if (historyNow?.entries.length) historyNow = { ...historyNow, entries: historyNow.entries.slice(1), truncated: true };
      else if (historyNow?.undated_entries.length) historyNow = { ...historyNow, undated_entries: historyNow.undated_entries.slice(1), truncated: true };
      else if (rows.length) rows = rows.slice(1);
      else break;
      didEvict = true;
    }
    historyRef.current = historyNow;
    liveRowsRef.current = rows;
    if (historyNow) setHistory(historyNow);
    setLiveRows(rows);
    if (didEvict) setEvicted(true);
  };
  const sources = [...(history?.sources ?? []), ...liveSources].filter((source, index, all) => all.findIndex((item) => item.container_id === source.container_id) === index);
  const sourceById = new Map(sources.map((source) => [source.container_id, source]));
  const filteredLive = liveRows.filter((entry) => (!serviceFilter || sourceById.get(entry.container_id)?.service === serviceFilter)
    && (!sourceFilter || entry.container_id === sourceFilter) && (!stream || entry.stream === stream)
    && entry.line.toLocaleLowerCase().includes(search.toLocaleLowerCase()));
  let liveBytes = display.rows.reduce((total, entry) => total + encoder.encode(entry.line).length, 0);
  let visibleLiveStart = filteredLive.length;
  while (visibleLiveStart > 0 && display.rows.length + filteredLive.length - visibleLiveStart < MAX_LINES) {
    const next = encoder.encode(filteredLive[visibleLiveStart - 1].line).length;
    if (liveBytes + next > MAX_TEXT_BYTES) break;
    liveBytes += next;
    visibleLiveStart -= 1;
  }
  const visibleLive = filteredLive.slice(visibleLiveStart);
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
      <label>Service filter <select value={serviceFilter} onChange={(event) => setServiceFilter(event.target.value)}><option value="">All services</option>{sources.map((source) => source.service).filter((value, index, all) => all.indexOf(value) === index).sort().map((value) => <option key={value} value={value}>{value}</option>)}</select></label>
      <label>Source <select value={sourceFilter} onChange={(event) => setSourceFilter(event.target.value)}><option value="">All sources</option>{sources.map((source) => <option key={source.container_id} value={source.container_id}>{source.container_name}</option>)}</select></label>
      <label>Stream <select value={stream} onChange={(event) => setStream(event.target.value)}><option value="">All streams</option><option value="stdout">stdout</option><option value="stderr">stderr</option></select></label>
      <label>Search <input type="search" value={search} onChange={(event) => setSearch(event.target.value)} placeholder="Search loaded history" /></label>
    </div>
    {loading && <p role="status">Loading project history…</p>}
    {error && <p className="project-logs-error" role="alert">{error}{sourceLimit && <> Selected {sourceLimit.selected} sources; maximum is {sourceLimit.max}. Narrow the requested services above, then refresh history.</>}</p>}
    {sourceLimit && !error && <p className="project-logs-error" role="alert">Selected {sourceLimit.selected} sources; maximum is {sourceLimit.max}. Narrow the requested services above, then restart follow.</p>}
    {sources.length > 0 && <ul className="project-logs-sources" aria-label="Source outcomes">{sources.map((source) => <li key={source.container_id}><strong>{source.service}</strong> · {source.container_name} · {liveStatuses[source.container_id] ?? source.state}</li>)}</ul>}
    {evicted && <p className="project-logs-note" role="status">Older rows were evicted to keep the in memory browser log buffer bounded.</p>}
    {history && <>
      {display.dropped && <p className="project-logs-note" role="status">Older rows were omitted to keep the browser log buffer bounded.</p>}
      <div className="project-logs-boundary">History · no live session</div>
      {display.rows.length === 0 ? <p className="project-logs-empty">{history.complete ? 'No matching log lines in the selected tails.' : 'No readable log lines. Check the source outcomes above.'}</p> : <ol className="project-logs-lines">{display.rows.map((entry) => <li key={`${entry.container_id}:${entry.sequence}`}><time>{entry.timestamp ?? 'undated'}</time><span className="project-logs-source">{entry.source?.service ?? 'unknown'} · {entry.source?.container_name ?? entry.container_id}</span>{entry.truncated && <span className="project-logs-badge">truncated</span>}<span className="project-logs-text">{entry.line}</span></li>)}</ol>}
    </>}
    {followMessage && <p role="status">{followMessage}</p>}
    {sessionIds.map((sessionId) => <section key={sessionId} aria-label={`Live follow session ${sessionId}`}><div className="project-logs-boundary">Live follow session {sessionId}</div><ol className="project-logs-lines">{visibleLive.filter((entry) => entry.session === sessionId).map((entry) => <li key={`${entry.session}:${entry.container_id}:${entry.sequence}`}><time>{entry.timestamp ?? 'undated'}</time><span className="project-logs-source">{sourceById.get(entry.container_id)?.service} · {sourceById.get(entry.container_id)?.container_name}</span>{entry.late && <span className="project-logs-badge">late</span>}{entry.timestamp === null && <span className="project-logs-badge">undated</span>}<span className="project-logs-text">{entry.line}</span></li>)}</ol></section>)}
  </section>;
}
