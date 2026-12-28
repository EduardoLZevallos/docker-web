import type { AlertItem } from '../types';
import './AlertsPanel.css';

type Props = {
  alerts: AlertItem[];
  stale: boolean;
  loading: boolean;
  error: string | null;
  currentContainerIds: ReadonlySet<string> | null;
  onSelect: (alert: AlertItem) => void;
};

export default function AlertsPanel({ alerts, stale, loading, error, currentContainerIds, onSelect }: Props) {
  const activeCount = alerts.filter((alert) => alert.status === 'active').length;

  return (
    <section className="alerts-panel" aria-labelledby="alerts-heading" data-testid="alerts-panel">
      <h2 id="alerts-heading">
        Alerts <span className="alerts-count" aria-label={`${activeCount} active alerts`}>{activeCount}</span>
      </h2>
      {loading && <p role="status">Loading alerts…</p>}
      {error && <p className="alerts-error" role="alert">Alerts could not be loaded. {error}</p>}
      {stale && <p className="alerts-stale" role="status">Container alert status is stale while Docker inventory is unavailable.</p>}
      {!loading && !stale && !error && alerts.length === 0 && <p className="alerts-empty">No alerts yet.</p>}
      {alerts.length > 0 && (
        <ul className="alerts-list" aria-label="Recent alerts" tabIndex={alerts.length > 4 ? 0 : undefined}>
          {alerts.map((alert) => {
            const isContainer = alert.resource_kind === 'container';
            const name = alert.resource_name || (isContainer ? 'Container' : 'Docker Engine');
            return (
              <li key={alert.id} className="alert-row">
                <div>
                  <strong>{isContainer ? 'Container is unhealthy' : 'Docker Engine is unavailable'}</strong>
                  <div>
                    {name} <span className="alert-state">{alert.status}</span>
                    {(error || alert.stale) && alert.status === 'active' && ' · Status unconfirmed'}
                  </div>
                  <time dateTime={alert.first_seen}>First seen {new Date(alert.first_seen).toLocaleString()}</time>
                  {alert.resolved_at && (
                    <time dateTime={alert.resolved_at}> · Resolved {new Date(alert.resolved_at).toLocaleString()}</time>
                  )}
                </div>
                {isContainer && (currentContainerIds?.has(alert.resource_id) ? (
                  <button type="button" onClick={() => onSelect(alert)} aria-label={`Show ${name} in topology`}>
                    Show resource
                  </button>
                ) : (
                  <span className="alert-resource-fallback">
                    {currentContainerIds ? 'Container is absent from the current inventory.' : 'Container inventory is unavailable.'}
                  </span>
                ))}
              </li>
            );
          })}
        </ul>
      )}
    </section>
  );
}
