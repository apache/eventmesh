# Reliable Delivery

**Audience:** application developers and operators who need to know exactly
what delivery guarantees EventMesh provides — ACK tracking, retries, the
dead-letter queue, and what happens across crashes and restarts.

---

## The contract: at-least-once

Every delivery is tracked by the runtime until the subscriber acknowledges
it:

1. The runtime dispatches an event to a subscriber and records an
   **in-flight delivery** (persisted in a `DeliveryStateStore`, RocksDB by
   default).
2. The subscriber processes it, then **ACKs** (`POST /events/ack` with the
   `deliveryId`, or auto-ACK by returning from an SDK handler).
3. The ACK advances the subscriber's offset — **the only thing that ever
   advances it**.
4. No ACK within the timeout → the runtime **retries** with exponential
   backoff (+ jitter); after the attempt budget the event goes to the
   **dead-letter queue (DLQ)**.

Because an unacknowledged event is re-delivered, each event is delivered
*at least once*; subscribers must be idempotent (dedupe on event id, or use
`LOAD_BALANCE_STICKY`-style ordering per key and business-level idempotency
keys).

## ACK semantics

- `POST /events/ack` body `{"deliveryId": "..."}` → `200 {"status":"acked"}`
  or `404` for an unknown/already-acked id. (The Java SDK long-poll handler
  auto-ACKs on return; `subscribeWithAck(topic, mode, Predicate)` ACKs iff
  the predicate returns `true`.)
- The offset advances on ACK **exactly once**; double-ACK is a no-op.
- The backend broker is ACKed only after the subscriber ACKs
  (RocketMQ 5.x POP "deferred broker ACK"), so a crash between poll and ACK
  is covered by broker-side redelivery — not message loss.

## Cross-instance handoff

For non-POP records the partition owner persists one outbound delivery per
remote subscriber before sending it. For stamped records the topic, subscriber,
physical partition and offset, event source and ID identify a handoff even on
broker replay. Unstamped records reuse a generated ID on ledger recovery only.
An HTTP 200 alone is not a
receipt: the peer must echo the ID in X-EventMesh-Accepted after recording
both the pending delivery and a deduplication receipt in one synchronous
RocksDB write. A missing receipt, timeout or HTTP error retries only that
target and ultimately uses the normal DLQ policy. A handoff receipt is not
a subscriber ACK. The owner saves the physical cursor before retiring an
accepted handoff; the peer never advances that cursor. POP still waits for
all subscriber ACKs.

Use durable local volumes on both sides. The standard launcher wires the
store; embedders can use EventMeshApplication.withDeliveryState before
startup. Upgrade receivers before senders: old receivers may deliver but
cannot confirm persistence. Deduplication covers retries of one handoff on
the same receiver store for 24 hours, not migration to another store.
Consumers still need application-level idempotency.

## Retries and dead-letter

Retry policy per delivery (defaults in `ReliableDispatcher`):

- **Backoff**: exponential from 1 s, capped at 16 s, ±20 % jitter to spread
  retry storms (`DEFAULT_JITTER_RATIO`).
- **Attempt budget**: 6 attempts (initial + 5 retries) by default.
- **Terminal failure** → the event is published to `<topic>_DLQ`
  (`DeadLetterSink`) and, when clustered, recorded in the DLQ *ledger*
  (`DeadLetterStore`, `/em/dlq/<deliveryId>` via idempotent Meta CAS). Only
  after both confirm is the delivery retired from `DeliveryStateStore` (and
  its `PushService` ACK callback removed). If `<topic>_DLQ` succeeds while
  Meta is unreachable, `ReliableDispatcher` settles the broker POP token
  (`BrokerSettlement.acknowledge()`), keeps a `DLQ_PUBLISHED` marker in
  `DeliveryStateStore`, and retries only the ledger write every 1 s (even
  across restarts) without republishing to `<topic>_DLQ`. If `<topic>_DLQ`
  itself fails, the delivery stays pending for retry and its broker POP token
  is released (`BrokerSettlement.release()`) so the broker can redeliver.

Operators inspect and replay the DLQ through the admin plane:
`GET /admin/dlq/browse?topic=…&max=…`, `POST /admin/dlq/replay?topic=…&max=…`
(see [Admin API](admin-api.md)).

## Crash recovery — what restarts guarantee

On boot the runtime replays the persisted in-flight records
(`UniRuntime.alignPullOffsetsToAck` + `ReliableDispatcher.recover()`):

- A record with a decodable event is **re-dispatched** to the subscriber's
  poll buffer with its attempt counter preserved — the client sees the event
  again (at-least-once), and the offset still only moves on a real ACK.
- A record that cannot be decoded (legacy/corrupt) is retired **without**
  advancing the offset; backend redelivery bounds it.
- Recovery is idempotent — records already live on this dispatcher are
  skipped, so calling it twice is safe.

The one thing recovery never does is *pretend the absent client ACKed*:
that would convert an unacknowledged delivery into acknowledged progress and
skip the event (the bug class fixed by issue #5379).

### Storage plugin compatibility

The storage SPI keeps the existing frame attributes, offset keys and primitive
methods. The new default methods delegate to those methods, so plugins compiled
against the previous SPI can run with the updated API without recompilation.

| Value | Scope | Used for |
| --- | --- | --- |
| `PhysicalCursor` | Broker partition and offset | Restart alignment, only from a complete, non-negative `emmqpartition` / `emmqoffset` pair |
| `DispatchCursor` | Logical dispatch sequence | Tracking an in-flight record and explicit dispatch commits |
| `SubscriberAckOffset` | Subscriber and partition | Monotonic subscriber progress; never a broker seek position |
| `DeliveryId` | One Runtime delivery | Matching a subscriber ACK to pending state |
| `BrokerAckToken` | Opaque broker receipt | Deferred POP acknowledgement via `acknowledgeBroker` |

Missing or malformed physical metadata never falls back to a logical offset.
The subscriber ID `__mqcursor__` is reserved for physical recovery positions.
If a required offset write fails, the delivery remains pending and the
broker callback does not run.

## Push transports: one contract, three wires

Long-polling (`GET /events/poll`), SSE (`GET /events/stream`) and WebSocket
(`ws://…/events/stream`) are three *wires* over one *contract*. Every
delivery — regardless of transport — goes through the same pipeline:

```
poll/dispatch → PushService buffer (per clientId, bounded)
            → drained by (a) the client's long-poll, or
                         (b) a per-connection push pump (SSE / WS)
            → ACK (HTTP POST / WS control frame / auto-ACK on handler return)
            → ReliableDispatcher → offset advance / retry / DLQ
```

Because the buffer and the ACK callback are shared, all three transports
inherit the same reliability semantics — none of them can drop an event the
dispatcher has not seen an ACK for. The per-transport differences are
deliberately confined to *how* the bytes reach the subscriber:

| | Long-polling | SSE | WebSocket |
| --- | --- | --- | --- |
| Direction | client pulls | server pushes | server pushes, bi-directional |
| Port | HTTP port (10105) | HTTP port (10105) | separate WS port (10107) |
| ACK channel | handler return / `POST /events/ack` | auto-ACK on handler return (`POST /events/ack`) | auto-ACK on handler return, or the `{"type":"ack","deliveryId":…}` control frame |
| Idle connection | n/a (request scoped) | held open until disconnect | held open until disconnect |
| Frames | JSON array of events | `data: {"deliveryId":…,"event":…}` SSE frames | one text frame per event, same JSON shape |

**Disconnect semantics (identical for SSE and WS, by construction):**

- Events published while the subscriber is disconnected stay in the
  per-client buffer (bounded, default 10 000 pending) and are pushed when
  the client reconnects *with the same clientId*.
- A connection dying **mid-batch** — events already drained from the buffer
  but not yet written to the socket — nacks every undelivered event back to
  the dispatcher, so the retry state machine re-dispatches them promptly
  instead of waiting out the ACK timeout (the failure-matrix row below).
- A full `POST /events/unsubscribe {clientId}` drops the buffer
  (`PushService.removeClient`): there is no stale backlog for a fresh
  subscription of the same clientId.
- A buffer that stays full (slow consumer) degrades the client through
  `HEALTHY → SLOW → STALLED → EVICTED`; eviction nacks all buffered
  deliveries back for retry/DLQ — events are never silently dropped.

**Invariants every transport must preserve:**

- **One bounded buffer per `clientId`.** Default cap 10 000 pending
  (`PushService.DEFAULT_MAX_PENDING_PER_CLIENT`). A full buffer rejects
  `offer()` so the caller nacks and the delivery is retried/DLQ'd rather
  than silently dropped; the overflow policy (`BLOCK` by default, plus
  `DROP_OLDEST`, `DROP_NEWEST`, `TO_DLQ`) only changes the rejection detail
  (`DROP_OLDEST` drops and nacks the oldest entry to admit the new one).
- **ACK callback registered before the event is visible to `poll`.** A
  subscriber woken by the enqueue must never ACK a `deliveryId` whose callback
  is not yet resolvable, or the ACK is lost and the event is redelivered after
  the ACK window.
- **Slow-consumer thresholds.** A buffer at ≥ 80 % of its cap counts as a
  slow sample: 3 consecutive slow samples → `STALLED` (further offers are
  rejected/nacked); 10 stalled samples → `EVICTED`. `EVICTED` is terminal for
  that subscription until the client re-subscribes (`PushService.register`)
  or an admin resets the state.
- **One active drain per `clientId`.** The buffer is a work queue, not a
  fan-out. A subscriber must use one wire per `clientId` at a time: holding
  an SSE/WS pump and long-polling the same `clientId` concurrently makes the
  two drains steal each other's events.
- **Reconnect.** Buffered events stay queued while the connection is down; a
  new SSE/WS connection for the same `clientId` resumes draining them. A WS
  handshake calls `PushService.register`, which also clears stale
  slow-consumer state.

**Extension boundary.** `Connection` and `ConnectionPushPump` belong to the
`@Internal` `push` package and are not part of EventMesh's public plugin/SPI
contract: third-party code must not compile against them, and their shape may
change without a deprecation cycle. A versioned `PushTransport` SPI is
deliberately not extracted yet; extracting one is a mechanical follow-up for
when a concrete fourth wire (e.g. gRPC push) needs to ship as a plugin — see
issue [#5532](https://github.com/apache/eventmesh/issues/5532). For choosing a
transport, see [Streaming & Push Transports](streaming.md).

## Multi-instance fencing

When several instances run with a meta store, each topic partition is owned
by exactly one instance (`PARTITION_OWNED_PULL`). If ownership moves while a
partition-scoped delivery (`partition >= 0`) is in flight, the old owner's
subscriber ACK is fenced: `ReliableDispatcher#acknowledge` raises
`StaleOwnerException` (returned as HTTP `409` on `POST /events/ack`), writes
no offset, and skips any broker callback so the new owner's state stays
authoritative (outbound cross-instance handoffs checked in `completeHandoff`
are dropped silently without throwing, and unscoped `deliverLocal` deliveries
with `partition = -1` are not partition-fenced). `PartitionOwnership` refreshes
every 5 s: planned rebalances release via `releaseStale` (`RELEASED` tombstone)
within 1-2 refresh cycles (≤ 5 s unowned gap after release; ≤ 10 s total
convergence), graceful `EventMeshApplication#shutdown()` deletes the instance
lease via `ClusterMembership#leave()` so survivors take over via CAS on the
next 5 s refresh (≤ 5 s), and hard crashes (or standalone
`UniRuntime#shutdown()`, which does not call `leave()`) wait for
`ClusterMembership` TTL expiry (15 s in `EventMeshApplication`, 30 s in
standalone `UniRuntime`) plus up to one 5 s refresh (≤ 20 s / ≤ 35 s). Details:
[Control plane → delivery topology](control-plane.md#1-deliverytopology).

## Delivery failure matrix (per backend)

| Scenario | Behavior | Visible signal | Recovery |
| --- | --- | --- | --- |
| Local disk full (RocksDB offset/state write fails) | write returns `false` / throws | `offsetWriteFailures` counter; `pendingDeliveries` stops dropping | Free disk; deliveries stay in flight and retry |
| Meta unreachable during DLQ ledger record | `<topic>_DLQ` already confirmed: POP token settled; record kept in `DeliveryStateStore` as `DLQ_PUBLISHED` until ledger write succeeds | `pendingDeliveries` stays > 0; `DLQ ledger failed` / `DLQ ledger retry failed` WARN logs | Ledger-only retry every 1 s succeeds once Meta heals (no duplicate `<topic>_DLQ` write; records are idempotent) |
| Meta unreachable during partition refresh (`PARTITION_OWNED_PULL`) | `PartitionOwnership` invalidates lease (`ownedPartitions == []`, fail-closed) and stops polling; control-plane routes return HTTP `503` (`MetaStoreUnavailableException`) | `/admin/health` `partitionOwnership` empty; OTel `eventmesh_partition_owner` omitted; HTTP `503` + WARN logs | Heartbeat + assignment CAS reconverge within ≤ 15 s (≤ 30 s worst case) once Meta heals |
| Push write failure (SSE/WS) | connection pump **nacks** the dispatcher | re-delivery counter | Event re-dispatched immediately |
| Process kill -9 | WAL + persisted delivery state survive | — | Boot recovery re-dispatches in-flight records |

Full per-store failure behavior:
[Control plane → state store failure matrix](control-plane.md#state-store-failure-matrix).

## Release invariants and SLO audit targets

A release-time invariant audit walks published events end to end across
`publish → delivery → subscriber ACK → broker ACK → DLQ` and checks six
measurable targets against the runtime stores, traces, and counters. Full
metric derivations, instrumentation caveats, and Prometheus alert rules live in
[Observability → Suggested SLOs](observability.md#suggested-slos).

| Audit target | Release pass criterion | Runtime & audit source |
| --- | --- | --- |
| **Message loss (no loss)** | `0` unacknowledged losses (`lost == 0`): after quiescence (`eventmesh_pending_deliveries == 0`, `eventmesh_pending_queue_size == 0`), every accepted publish that is neither `emttl`-expired nor filtered out (`PopResult.FILTERED` / `eventmesh_pop_without_targets_count`) reaches subscriber ACK or confirmed DLQ completion for every matched target (`BROADCAST`/`MULTICAST`: each matching subscriber; `LOAD_BALANCE`: one subscriber) | Per-target conservation by CloudEvent `(source, id)` across `eventmesh_publish_count`, `eventmesh_ack_count`, `eventmesh_dlq_count`, `eventmesh_pop_without_targets_count`, `eventmesh_pending_deliveries`, and `<topic>_DLQ` / `DeadLetterStore` |
| **At-least-once & commit ordering** | `100 %` of ACKed targets observe the event ≥ 1 time; `OffsetStore` advances monotonically strictly after subscriber ACK and strictly before `DeliveryStateStore` retirement (never on `ReliableDispatcher.recover()`); broker POP tokens (`BrokerSettlement`) acknowledge only after all matched targets ACK or confirm a DLQ write (plus legitimate `PopResult.FILTERED` drops and gone local targets where `deliverLocal` returns `false`), and release on DLQ write failure, remote POP forward failure (`HttpForwarder.forwardWithAck`), or no matching subscription (single-instance empty targets or clustered `PopResult.DEFERRED`) | `OffsetStore` + `DeliveryStateStore` commit ordering, `BrokerSettlement`, `eventmesh_dispatched_count`, `eventmesh_ack_count`, `eventmesh_pop_without_targets_count`, `eventmesh_pop_deferred_count`, `RocksDBOffsetStore.getOffsetWriteFailures()` |
| **Duplicate detectability & rate** | `100 %` of duplicates from retry, crash recovery, cross-instance handoff, or broker replay preserve original CloudEvent `(source, id)`; handoff retries deduplicate on the receiver RocksDB store for 24 h (`RocksDBDeliveryStateStore.acceptForward`); steady-state runtime redelivery rate ≤ 0.1 % | Subscriber `(source, id)` audit: `(total_deliveries - distinct_(source,id)) / total_deliveries`; runtime proxy: `eventmesh_redeliveries_count / eventmesh_dispatched_count`; `UniTrace` `dispatch` (replays) and `retry` (runtime timeout/nack) spans |
| **DLQ completion rate** | `100 %` eventually (`≥ 99.9 %` within 60 s steady state): after exhausting `DEFAULT_MAX_ATTEMPTS` (6), `<topic>_DLQ` confirms, `DeadLetterStore` (`/em/dlq/<deliveryId>`) records when clustered, `DeliveryStateStore` retires (and `PushService.removeCallback` drops the ACK callback), and `BrokerSettlement` settles; `DLQ_PUBLISHED` ledger retries never republish to `<topic>_DLQ` | `<topic>_DLQ` (`GET /admin/dlq/browse`), `DeadLetterStore` (`/em/dlq/`), `eventmesh_pending_deliveries == 0`, `eventmesh_dlq_count`, `BrokerSettlement` |
| **Ownership switch window & fencing** | In `PARTITION_OWNED_PULL` over partition-indexed storage (Kafka, RocketMQ 4.x), `0` concurrent owners (`StaleOwnerException` / HTTP `409` blocks stale offset writes on partition-scoped `partition >= 0` subscriber ACKs; outbound handoffs in `completeHandoff` drop silently without throwing, and unscoped `deliverLocal` deliveries use `partition = -1`); unowned gap ≤ 5 s after release (≤ 10 s total convergence) on planned rebalance, ≤ 5 s on graceful `EventMeshApplication` `leave()`, and ≤ 20 s on crash takeover (`EventMeshApplication` 15 s TTL + 5 s refresh; ≤ 35 s under `UniRuntime`'s 30 s embedder TTL, which also applies to `UniRuntime.shutdown()`) | Authoritative `ControlPlaneStore.assignments()` (`/em/assignments/`), `PartitionOwnership.ownedPartitions`, OTel `eventmesh_partition_owner`, `GET /admin/health` `partitionOwnership` |
| **Meta recovery time** | `0` silent empty/absent responses during outage (`MetaStoreUnavailableException` / HTTP `503`; `PartitionOwnership` fails closed to `[]`); once Meta returns, heartbeats, partition ownership, `DLQ_PUBLISHED` ledger retirements, and non-`503` control-plane responses converge within ≤ 15 s (≤ 30 s worst case with live Nacos reconnect and TTL expiry) | Control-plane HTTP `503` clearance, `PartitionOwnership` / `eventmesh_partition_owner` restoration, `eventmesh_pending_deliveries` draining `DLQ_PUBLISHED` |

## Where the code lives

| Piece | Location |
| --- | --- |
| Dispatcher (ACK / retry / DLQ) | `eventmesh-runtime/.../delivery/ReliableDispatcher.java` |
| Delivery state (RocksDB) | `eventmesh-runtime/.../state/RocksDBDeliveryStateStore.java` |
| DLQ ledger (meta, clustered) | `eventmesh-runtime/.../state/MetaBackedDeadLetterStore.java` |
| Offset store | `eventmesh-runtime/.../offset/RocksDBOffsetStore.java` |
| Push buffer + ACK callbacks (shared by all transports) | `eventmesh-runtime/.../push/PushService.java` |
| Push transports (nack on failure) | `eventmesh-runtime/.../push/ConnectionPushPump.java` |
| Metrics, SLOs & alert rules | [Observability](observability.md), `eventmesh-runtime/.../metrics/UniMetrics.java` |
| Tests | `RecoveryRedispatchTest`, `DeliveryRecoveryTest`, `CrossStoreFaultInjectionTest`, `AckTimeoutRedeliveryIntegrationTest`, `SseReconnectIntegrationTest`, `WsBoundaryIntegrationTest` |
