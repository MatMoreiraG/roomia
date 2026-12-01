# Dispatch notes for the regional repair desk

## Decision and service contract

The repair desk wants a dispatcher in either region to hand a customer case to a field team. Today a supervisor reads a shared mailbox and creates an assignment by hand. The proposed service records the assignment, sends a page to the receiving team, and puts an acknowledgement in the dispatcher's activity feed. The pilot covers six desks with different opening hours. During a storm all six may be busy at once.

A successful response means that the service has durably accepted responsibility for the handoff. Delivery normally takes under ten seconds. Operators may edit the team or cancel the handoff until a technician accepts it. A field team must never receive a cancelled assignment as its current task. A dispatcher must be able to continue accepting work through the loss of any one service host. The desk considers each additional page a new assignment and may send another truck.

## Request handling

The browser sends the case number, destination team, callback number and a short free-text description. TLS and the desk's identity provider establish the dispatcher's identity at the edge. Traffic between services uses mutually authenticated connections. The intake service looks up the case's tenant from the case database. It reserves an assignment number, persists the initial case history entry and calls the pager gateway with a preview notification. Preview notifications appear immediately on technicians' devices. Intake then looks up the dispatcher's grant for the destination team. If the grant is missing it returns a forbidden response and omits the handoff from the activity feed.

The intake database generates a new assignment number on every POST. If the browser loses its connection before receiving the acknowledgement, it resends the body, up to three times with jitter. Desk staff sometimes hand the same case to the same team twice on purpose, so identical form contents are valid. The request trace is generated anew at the edge on each connection. The pager gateway suppresses retransmissions carrying the same assignment number and phase.

## Recording an accepted handoff

A replicated SQL cluster stores case history and an outbound delivery table. Both tables use the same partition key. For an authorized operation, the history row is committed first. The handler then opens a second transaction to insert the outbound row and returns success once that insert commits. Keeping the transactions short makes it easy to inspect a new history row in the support console. Workers discover pending work exclusively by scanning the outbound table. Each row has a lease with a fencing token. A replacement worker can recover an expired lease and the gateway checks the assignment number and revision before accepting a repeated delivery.

Each region accepts edits locally during a network partition. The edit record contains the accepting host's wall-clock timestamp. The view used by both devices and dispatchers picks the event with the largest timestamp, with region ID breaking ties. This also applies to cancellation followed by reassignment. The hosts synchronize against the corporate time service every minute. All revisions remain available in the history table for the normal thirty-day retention period.

## Delivery capacity and routing

Intake hosts stage pending delivery envelopes in a process-local FIFO to combine lookups of the same team. A staging entry has its own copy of the description and routing metadata. Entries stay resident until a worker takes them. During a gateway maintenance window workers stop taking entries. The FIFO expands to hold the entire backlog. On process restart a scanner rebuilds the staging list from outstanding database rows. Routine measurements put a staged envelope at roughly four kilobytes.

The database team has allocated enough write throughput for the measured weekday peak. The API tier accepts every authorized handoff as long as a database write succeeds. It does not consider queue age, gateway availability or outstanding work per tenant when deciding whether to take another request. Its autoscaler adds intake capacity on high request latency. During the pilot a duty operator watches a dashboard showing the oldest outstanding row and the delivery rate. She can call desks to ask them to slow down during planned maintenance.

Intake and delivery workers run in both regions. Before accepting any new handoff they resolve the team's current pager route through a directory daemon on a single reserved host. Routing information changes during shift handover and the daemon is the only supported source. Clients request a fresh answer each time. A service manager restarts the daemon on process exit. Nightly configuration backups allow operations to rebuild that host; the last restore drill took forty minutes.

## Operations and rollout

Support needs to reconstruct what a device displayed when a dispatcher calls about a misdirected crew. On every attempt the edge writes the complete request body, including the callback number and free-text notes, to the general request log. That log is searchable by all engineering teams and retained for ninety days. The primary database has narrower tenant-scoped access, encryption at rest and automatic expiry. Operational metrics use bounded labels for region, phase and status so a busy case cannot inflate the metrics index.

Rollout starts with a shadow feed from two desks. In this phase the pager gateway uses a separate test destination. The on-call engineer compares aggregate counts and p95 delivery latency with the mailbox workflow for one week. Production enablement is a per-desk switch. Disabling intake leaves existing outbound rows available for workers to drain. The field operations lead owns the switch and receives a daily report of accepted, delivered and cancelled assignments.
