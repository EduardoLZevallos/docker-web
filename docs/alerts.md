# Alert behavior

The backend runs one ordered reconciler every three seconds, whether or not a
browser is connected. Sanitized container and health events from the default
Engine also trigger a coalesced inventory check; events from other Engines do
not affect its alert state. The first configured Engine is the default, and an
implicit local Engine uses the ID `local`. Each check pings and reads only that
Engine, so another reachable Engine cannot make an offline default Engine look
healthy or resolve its container alerts. Browser requests only read the
resulting alert snapshot. Before the first successful inventory, the snapshot
is marked stale and contains no inferred incidents.

The first successful container inventory is a baseline. A container already
unhealthy in that inventory is represented as an active alert with `baseline`
set to `true`; later unhealthy observations create normal alerts. Healthy is
authoritative recovery. Unknown, starting, stopped, no-check, configured
missing, or unavailable health data never resolves an active incident and marks
it stale until health can be confirmed. The engine offline alert is only
resolved after ping and inventory both succeed. A successful inventory that
omits a previously alerted container resolves it with `resource_removed`.
An unknown-health container in the first inventory remains a baseline candidate
until its first concrete health result: an initial unhealthy result is baseline,
while healthy clears the candidate. Concrete starting, stopped, or no-check
observations clear it so a later unhealthy transition is treated as new.

Alert state is in memory. The service retains up to 5,000 active conditions and
the 500 most recently resolved alerts. Conditions beyond the active limit are
not added. A restart discards history and uses the first successful observation
as a new baseline; no prior alert IDs or recovery history survive restart.

The authenticated, read-only `GET /api/alerts` response contains stable alert
IDs for the current process, resource references, timestamps, resolution reason,
and stale flags. `updated_at` changes when an incident resolves; repeated
observations do not change the incident ID or timestamp. Docker error strings
and configuration values are not included.
