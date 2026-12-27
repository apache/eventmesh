# Observability

**Audience:** operators pointing monitoring at EventMesh. Covers the metric
surface, traces, health probes, suggested SLOs, and ready-to-paste alert
rules. Metric names below are read from the running code
(`UniMetrics`, `UniIngressService#registerRuntimeGauges`, and
`UniAdminServer#prometheusMetrics`).

---

## Metrics

Observability is **OpenTelemetry-first**: every metric is an OTel instrument
(`eventmesh-uni` meter) exported through whatever OTel exporter the
deployment configures (OTLP, Prometheus-via-OTel, …). For zero-dependency
scraping the admin server also mirrors the same counters:

- `GET /metrics` — Prometheus text exposition (port 10106)
- `GET /admin/metrics` — JSON snapshot

| Metric (Prometheus name) | Kind | Meaning |
| --- | --- | --- |
| `eventmesh_publish_count` | counter | Events accepted by storage (`storage.send` success) |
| `eventmesh_publish_failed_count` | counter | Publish failures (backend/broker) |
| `eventmesh_rate_limited_count` | counter | Publishes rejected by the token bucket (429) |
| `eventmesh_dispatched_count` | counter | Pulled frames dispatched to subscribers (`pullAndDispatchPartition`) |
| `eventmesh_ack_count` | counter | Subscriber ACKs completed (`ReliableDispatcher#acknowledge`) |
| `eventmesh_redeliveries_count` | counter | Re-deliveries triggered by ACK timeout / nack (`ReliableDispatcher#tick`; fallback recovery channel only when no recovery resolver is wired) |
| `eventmesh_dlq_count` | counter | DLQ submission attempts (`ReliableDispatcher#submitDeadLetter`); also incremented when a stale owner's ACK is fenced (`StaleOwnerException`) |
| `eventmesh_pending_deliveries` | gauge | Unretired records in `DeliveryStateStore` (in-flight deliveries, outbound handoffs, and confirmed-sink DLQ records waiting on `DeadLetterStore`) |

The admin endpoints also mirror A2A gateway counters and gauge
(`eventmesh_a2a_*` from `A2AMetrics`, zero when the gateway is not enabled).

### OpenTelemetry-only instruments (`eventmesh-uni` meter)

The instruments below are registered in `UniMetrics` and
`UniIngressService#registerRuntimeGauges` and exported through the configured
OTel exporter, but are not mirrored on `GET /metrics` or `GET /admin/metrics`:

| Metric (OTel name) | Kind | Meaning |
| --- | --- | --- |
| `eventmesh_dispatch_latency_nanos` | histogram (`ns`) | Per-batch dispatch duration (`pullAndDispatchPartition`) |
| `eventmesh_edge_requests_count` | counter | Requests handled at the transport edge (HTTP endpoints and WebSocket handshakes) |
| `eventmesh_edge_errors_count` | counter | Edge requests ending in a translated failure or saturation rejection |
| `eventmesh_edge_auth_rejected_count` | counter | Requests rejected by an edge authentication or authorization check (HTTP, WebSocket, and gRPC) |
| `eventmesh_edge_request_latency_nanos` | histogram (`ns`) | Edge request handling latency (HTTP endpoints and WebSocket handshakes) |
| `eventmesh_request_reply_count` | counter | Synchronous request-reply calls (ok or timeout) |
| `eventmesh_pop_without_targets_count` | counter | Cluster POP messages filtered out by known subscriptions (broker-ACKed) |
| `eventmesh_pop_deferred_count` | counter | Cluster POP messages deferred (no matching subscription or unknown filter; broker token released) |
| `eventmesh_pending_queue_size` | gauge | Total buffered events across all `PushService` client buffers |
| `eventmesh_slow_consumer_count` | gauge | Clients in `SLOW` or `STALLED` state |
| `eventmesh_active_topics` / `eventmesh_active_subscribers` | gauge | Local active topics and active subscriptions |
| `eventmesh_poll_idle_ratio` | labelled gauge (`topic`) | Empty poll cycles per 1000 polls (0-1000) |
| `eventmesh_partition_owner` | labelled gauge (`topic`, `partition`, `instance="self"`) | `1` for each partition currently owned by this instance; omitted when unowned or Meta lease is invalid (scoped to local `SubscriptionManager.activeTopics()`) |
| `eventmesh_offset_lag` / `eventmesh_push_ack_lag` | labelled gauge (`topic`, `partition`) | Broker `endOffset` minus max subscriber ACK offset (`eventmesh_offset_lag`) or minus physical `__mqcursor__` offset (`eventmesh_push_ack_lag`) |

Additional operational counters and inspection surfaces live close to their
component: `RocksDBOffsetStore.getOffsetWriteFailures()` (offset persistence
failures), `RocksDBDeliveryStateStore.quarantinedRecordCount()` (undecodable
records quarantined on boot), `UniIngressService.dispatcherTickFailures()`
(caught retry/DLQ tick failures), `GET /admin/dlq/browse`, the
`ControlPlaneStore` facades (`DeadLetterLedger` `/em/dlq/`,
`AssignmentStore` `/em/assignments/`, `MembershipLeaseStore`
`/em/instances/`), HTTP `503` on `MetaStoreUnavailableException`, and HTTP
`409` on `StaleOwnerException` (see
[Reliable delivery](delivery-reliability.md) and
[Control plane](control-plane.md)).

## Traces

`UniHttpServer` and `UniWsServer` extract inbound W3C `traceparent`,
`tracestate`, and `baggage` headers via `EdgeTraceContext.extract` into
`RequestContext.traceContext` for `SecurityGate` and audit sinks. On the data
path, `UniTrace` records per-stage OTel spans: `publish` (on
`UniIngressService#publish(String, CloudEvent)`, not the `EventMeshFrame`
overload used by HTTP ingress) and `dispatch` carry `cloudEventId`, `ack` and
`retry` carry `deliveryId`, and `dlq` carries `topic` and `reason`. Cross-stage
`traceId` propagation from publish through broker poll to ACK is not wired yet,
so end-to-end latency and audit correlation pair client or audit timestamps
with CloudEvent `(source, id)` and `deliveryId`.

## Health

`GET /admin/health` (token-exempt) returns `{"status":"UP", "pendingDeliveries": ...}`
and, when `PartitionOwnership` is wired, `partitionOwnership`
(`{<topic>: [<partition>, ...]}` or `"all"` for broker-managed storage; `[]`
when unowned or when the Meta lease is invalid, scoped to local
`SubscriptionManager.activeTopics()`). Wire liveness probes at this endpoint;
the Docker image's `HEALTHCHECK` uses it.

## Suggested SLOs

| SLO | Target | Derived from | Alert / audit threshold |
| --- | --- | --- | --- |
| Publish availability | ≥ 99.9 % | `eventmesh_publish_failed_count` / (`eventmesh_publish_count` + `eventmesh_publish_failed_count`) | failure rate > 0.1 % for 5 min |
| Dispatch latency P99 | ≤ 500 ms | OTel histogram `eventmesh_dispatch_latency_nanos` | P99 > 1 s for 5 min |
| End-to-end latency P99 | ≤ 2 s | Client or audit timestamps correlated by CloudEvent `(source, id)` and `deliveryId` (no built-in end-to-end histogram; `UniTrace` carries `cloudEventId` only on `publish(CloudEvent)` and `dispatch`, and `deliveryId` only on `ack` and `retry`, without cross-stage `traceId` propagation) | P99 > 5 s for 5 min |
| DLQ rate | ≤ 0.01 % | `rate(eventmesh_dlq_count[5m]) / rate(eventmesh_dispatched_count[5m])` | dlq/dispatched > 0.1 % for 5 min |
| Backlog | ≤ 1000 | `eventmesh_pending_deliveries` (`DeliveryStateStore.count()`) | `eventmesh_pending_deliveries` > 5000 for 5 min |
| Availability | ≥ 99.9 % | `GET /admin/health` (`status == "UP"`) / Prometheus `up{job="eventmesh"}` | `/admin/health` not UP for 3 min |
| Message loss (no loss) | 0 unacknowledged losses (0 %) | Per-target conservation audit by CloudEvent `(source, id)` across `eventmesh_publish_count`, `eventmesh_ack_count`, `eventmesh_dlq_count`, `eventmesh_pop_without_targets_count`, `eventmesh_pending_deliveries`, and `<topic>_DLQ` / `DeadLetterStore` | Any `lost > 0` fails release audit; alert on `RocksDBOffsetStore.getOffsetWriteFailures() > 0` or `dispatcherTickFailures() > 0` |
| At-least-once delivery | 100 % of accepted, matched, non-expired events delivered ≥ 1 time (or confirmed in DLQ after retry exhaustion) | `eventmesh_dispatched_count`, `eventmesh_ack_count`, `eventmesh_redeliveries_count`, `OffsetStore` + `DeliveryStateStore` commit ordering, and `BrokerSettlement` state | Any offset advance, or broker POP ACK on a matched non-expired event (excluding `PopResult.FILTERED`), with 0 subscriber deliveries and no confirmed DLQ copy fails release audit |
| Duplicate rate & detectability | Steady-state runtime redelivery rate ≤ 0.1 %; 100 % of duplicates preserve original CloudEvent `(source, id)` | Runtime proxy: `rate(eventmesh_redeliveries_count[5m]) / rate(eventmesh_dispatched_count[5m])`; audit: `(total_deliveries - distinct_(source,id)) / total_deliveries` per `(topic, clientId)` | Runtime redelivery rate > 1 % for 5 min; any duplicate with altered or missing `(source, id)` fails release audit |
| Ownership switch window (`PARTITION_OWNED_PULL`) | Planned rebalance: ≤ 5 s unowned gap (≤ 10 s total convergence); graceful `EventMeshApplication` `leave()`: ≤ 5 s; crash takeover: ≤ 20 s (`EventMeshApplication` 15 s TTL + 5 s refresh) or ≤ 35 s (standalone `UniRuntime` 30 s embedder TTL + 5 s refresh, also applies to `UniRuntime#shutdown()`); 0 concurrent owners | OTel `eventmesh_partition_owner`, `GET /admin/health` `partitionOwnership`, and authoritative `ControlPlaneStore.assignments()` (`/em/assignments/`) | Partition unowned > 15 s (planned rebalance / graceful `leave()`), > 30 s (`EventMeshApplication` 15 s TTL) or > 45 s (standalone `UniRuntime` 30 s embedder TTL) on crash takeover, or > 1 concurrent owner (split-brain) |
| DLQ completion rate | 100 % eventually; ≥ 99.9 % within 60 s under steady state (0 stuck `DLQ_PUBLISHED` records once Meta is healthy) | `eventmesh_dlq_count` paired with `eventmesh_pending_deliveries`, `GET /admin/dlq/browse`, `DeadLetterStore` (`/em/dlq/<deliveryId>` when clustered), `DeliveryStateStore` retirement, and `BrokerSettlement` | Non-draining `eventmesh_pending_deliveries` with rising `eventmesh_dlq_count` or `DLQ ledger retry failed` / `DLQ persist failed` WARN logs > 1 min; < 100 % after recovery fails release audit |
| Meta recovery time | ≤ 15 s steady convergence after Meta returns (≤ 30 s worst case including Nacos client reconnect and TTL expiry) | `GET /admin/health` `partitionOwnership` / OTel `eventmesh_partition_owner` resuming, control-plane HTTP `503` (`MetaStoreUnavailableException`) returning to 0, and `eventmesh_pending_deliveries` draining `DLQ_PUBLISHED` markers | Control-plane HTTP `503` or empty `partitionOwnership` persisting > 30 s after Meta is reachable; any silent absent/empty answer during outage fails release audit |

### Phase 3 SLO definitions and measurement boundaries

The runtime currently exports coarse counters and gauges rather than dedicated
histograms for every Phase 3 target. Production monitoring derives proxies from
the metrics above, while the release invariant audit checks the exact
invariants directly against runtime stores and traces (see
[Reliable delivery → Release invariants and SLO audit targets](delivery-reliability.md#release-invariants-and-slo-audit-targets)):

- **No message loss & at-least-once conservation.** After quiescence
  (`eventmesh_pending_deliveries == 0` and `eventmesh_pending_queue_size == 0`),
  the release audit verifies conservation across every accepted, non-expired,
  non-filtered publish and its matched delivery targets (each matching
  subscriber for `BROADCAST` / `MULTICAST`, or one subscriber for
  `LOAD_BALANCE`):
  `lost = |expected_targets| - |acked_targets ∪ confirmed_dlq_targets| == 0`,
  and verifies that every target in `acked_targets` received the event at least
  once before `OffsetStore` advanced or `BrokerSettlement` acknowledged the
  broker. Aggregate counters alone (`eventmesh_publish_count` vs
  `eventmesh_ack_count`) cannot prove zero loss because fan-out turns one
  publish into multiple ACKs and `emttl` drops expired frames at dispatch.
- **Duplicate rate & detectability.** EventMesh provides at-least-once
  delivery, so faults (ACK timeout, push write nack, crash recovery, takeover)
  produce expected redeliveries bounded by `DEFAULT_MAX_ATTEMPTS` (6) and
  broker POP `invisibleTime` (30 s). Every duplicate must carry the original
  CloudEvent `(source, id)` (`100 %` detectable by idempotent subscribers;
  cross-instance handoffs also deduplicate retries for 24 h in
  `RocksDBDeliveryStateStore#acceptForward`). Note that
  `eventmesh_redeliveries_count` and `UniTrace` `retry` spans cover runtime
  timeout/nack retries from `ReliableDispatcher#tick` only; broker-side replays
  after crashes, takeovers, or `LOCAL_STICKY_PULL` overlap appear as fresh
  `dispatch` spans and are captured by subscriber-side `(source, id)` audit
  counts.
- **Ownership switch window (`PARTITION_OWNED_PULL`).** Applies to
  partition-indexed storage (Kafka, RocketMQ 4.x); on broker-managed POP
  storage (RocketMQ 5.x), `PartitionOwnership#ownedPartitions` returns `null`
  (`"all"` in `/admin/health`) and broker `invisibleTime` (30 s) governs
  redelivery. `PartitionOwnership` refreshes every `5 s`, giving three switch
  paths:
  - *Planned rebalance (live peers)*: the live owner releases moved partitions
    via `releaseStale` (CAS to `RELEASED`) on its next cycle and the new owner
    acquires on its next cycle (`≤ 5 s` unowned gap after release; `≤ 10 s`
    total convergence).
  - *Graceful `EventMeshApplication#shutdown()`*: `PartitionOwnership#stop()`
    stops the scheduler (without writing `RELEASED`) and
    `ClusterMembership#leave()` deletes `/em/instances/<id>`, so survivors see
    `!live.contains(currentOwner)` and take over via `acquireOrFence` CAS on
    their next `5 s` refresh (`≤ 5 s`). Standalone `UniRuntime#shutdown()` does
    not call `leave()`, so its partitions follow the `30 s` embedder TTL path
    (`≤ 35 s`).
  - *Hard crash (no `leave()`)*: survivors wait for `ClusterMembership` TTL
    expiry (`15 s` in `EventMeshApplication#enableCluster`, `30 s` in
    standalone `UniRuntime` embedder wiring) plus up to one `5 s` refresh
    (`≤ 20 s` / `≤ 35 s`).

  No built-in switch-duration histogram exists yet; also note that
  `eventmesh_partition_owner` (which tags `instance="self"`) and
  `/admin/health` `partitionOwnership` iterate local
  `SubscriptionManager.activeTopics()` only, so cluster-wide audits measure
  directly from `ControlPlaneStore.assignments()` (`/em/assignments/`) and
  `PartitionOwnership#ownedPartitions`.
- **DLQ completion rate.** Distinct from DLQ entry rate: a delivery exhausting
  `DEFAULT_MAX_ATTEMPTS` (6) is complete only when (1) `<topic>_DLQ` confirms
  the write (`DeadLetterSink`), (2) `DeadLetterStore` (`/em/dlq/<deliveryId>`)
  records it when clustered, (3) `ReliableDispatcher#retireDeadLetter` removes
  it from `DeliveryStateStore` and drops its `PushService` ACK callback, and
  (4) any `BrokerSettlement` is acknowledged. If `<topic>_DLQ` succeeds while
  Meta is unreachable, `ReliableDispatcher` settles the broker POP token,
  retains a `DLQ_PUBLISHED` (`attempt = -1`) marker in `DeliveryStateStore`,
  and retries only `DeadLetterStore#recordDeadLetter` every `1 s` without
  republishing to `<topic>_DLQ`. Current metric caveats: `UniMetrics` has no
  separate `dlq_completed_count` or `dlq_pending_ledger` instrument yet, and
  `eventmesh_dlq_count` increments on DLQ submission *before* sink/ledger
  confirmation as well as on `StaleOwnerException` fencing in
  `ReliableDispatcher#acknowledge`.
- **Meta recovery time.** Measured as `t_converged - t_meta_reachable`, where
  `t_meta_reachable` is when Meta stops returning errors (`NacosMetaStore`
  per-call timeout `GET_TIMEOUT_MS = 3 000 ms`) and `t_converged` is when
  (1) control-plane and admin routes stop returning HTTP `503`
  (`MetaStoreUnavailableException`), (2) `ClusterMembership` heartbeats (`5 s`
  period) and `PartitionOwnership` (`5 s` refresh) restore `leaseValid = true`
  and full partition coverage, (3) pending `DLQ_PUBLISHED` markers retire on
  the `1 s` ledger retry backoff (`500 ms` dispatcher tick), and (4) watch-backed
  caches (`ClusterSubscriptionStore`, `DynamicConfigWatcher`, and
  `MetaAgentCardRegistry`, which also runs an async read-path `reconcile()`
  every `30 s`) refresh; `SessionRegistry` holds no watch or read cache (only a
  `5 s` `PENDING_WRITE_TTL_MS` local write buffer), so its reads recover
  directly against Meta once reachable (see
  [Control plane → state store failure matrix](control-plane.md#state-store-failure-matrix)).
  `UniMetrics` does not yet emit a `meta_recovery_seconds` metric; operators
  observe convergence via `/admin/health` `partitionOwnership`,
  `eventmesh_partition_owner`, HTTP `503` clearance, and
  `eventmesh_pending_deliveries`.

## Alert rules (Prometheus / Alertmanager)

```yaml
- alert: PublishFailureRateHigh
  expr: rate(eventmesh_publish_failed_count[5m]) / rate(eventmesh_publish_count[5m]) > 0.001
  for: 5m
  labels: { severity: critical }
- alert: RedeliveryRateHigh
  expr: rate(eventmesh_redeliveries_count[5m]) / rate(eventmesh_dispatched_count[5m]) > 0.01
  for: 5m
  labels: { severity: warning }
- alert: DlqRateHigh
  expr: rate(eventmesh_dlq_count[5m]) / rate(eventmesh_dispatched_count[5m]) > 0.001
  for: 5m
  labels: { severity: warning }
- alert: PendingDeliveriesHigh
  expr: eventmesh_pending_deliveries > 5000
  for: 5m
  labels: { severity: warning }
- alert: EventMeshDown
  expr: up{job="eventmesh"} == 0
  for: 3m
  labels: { severity: critical }
```

The rules above use only metrics exposed on `GET /metrics`. Deployments
exporting OpenTelemetry metrics can additionally alert on
`eventmesh_dispatch_latency_nanos` and `eventmesh_partition_owner`, and
ingress/admin proxy metrics can alert on sustained HTTP `503`
(`MetaStoreUnavailableException`) or HTTP `409` (`StaleOwnerException`)
responses.

## Verified test coverage (for the skeptical operator)

The behaviors the metrics reflect are exercised by the runtime's 96 test
classes, including: multi-instance exactly-once-per-partition consumption
(`MultiInstanceRocketMqIntegrationTest`), ACK-timeout redelivery + DLQ
(`AckTimeoutRedeliveryIntegrationTest`), rate limiting 429s
(`RateLimitIntegrationTest`), TLS end-to-end (`TlsIntegrationTest`), and
throughput/loss runs against real multi-broker clusters
(`LoadThroughputIntegrationTest`). Full list:
[architecture review evidence](../architecture/review/evidence.md).
