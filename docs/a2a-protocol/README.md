# A2A gateway contract (Experimental)

This page describes the EventMesh HTTP gateway used by the Java SDK. For the
protocol design see [A2A](../feature/a2a.md). Send a bearer token with requests
and use UTF-8 JSON for request bodies.

## Register, submit and observe

1. Register the agent with `POST /a2a/agents` and a body containing `card` and
   `ttlMs`. The SDK uses a separate `X-EventMesh-Registration-Id` per replica
   for registration, heartbeat and removal. Explicitly deregister Meta-backed
   agents; a heartbeat is not a distributed registration lease.
2. Submit `{"targetAgent":"echo","message":"hello","sync":false}` to
   `POST /a2a/tasks`. HTTP 202 returns a task ID and state. Acceptance does
   not imply that the agent finished. With `sync:true`, a result has HTTP 200,
   `taskId`, `state` and, when present, `data` or `errorMessage`. An expired HTTP
   wait can return 504 without cancelling the stored task.
3. Read `GET /a2a/tasks/{taskId}` for the stored state and optional `output`.
   A missing record returns 404. With shared task storage another gateway
   can observe the result. `GET /a2a/tasks/{taskId}/stream` uses SSE; peer
   updates sample persisted state, not a replay of every progress event.

If the gateway cannot confirm task creation, the persistence error maps to
HTTP 503 (`unavailable`). A timeout or unavailable response is **not** proof
that the store rejected a write. Reconcile using the task ID when known.
For asynchronous requests without a parent or context, the caller can supply
`taskId` (`[A-Za-z0-9][A-Za-z0-9_.-]{0,63}`, excluding the `task-` prefix).
While the record is retained, retrying the same target and message returns
202 with its snapshot; a different payload returns 409. Invalid options return
400. This does not guarantee exactly-once execution by the agent.

## D2b integration checks

Run the complete ordered suite with JDK 21 and Docker:

    ./gradlew :eventmesh-runtime:a2aHaTest :eventmesh-runtime:checkstyleA2aHa

The default unit test task does not start containers. The dedicated task needs
Docker access, space to pull Nacos 2.3.2 and Kafka 3.7.0, and free local ports
18848, 19848 and 19849 (Nacos HTTP and gRPC offsets). Run one suite per host.
Testcontainers owns both containers. Three EventMesh applications run in the
test JVM with independent clients, ports and delivery ledgers. The test kills
only its own Nacos container and starts that same container again.

| Scenario | Acceptance criterion |
| --- | --- |
| Cross-instance request | Register on B, submit through A, observe the terminal task on C and read the expected reply through A. |
| Fencing | A stale task epoch cannot transition a live task; a late write cannot replace its accepted terminal output. |
| Submission outage | Pause immediately before the create operation, kill Nacos, then require an SDK error containing HTTP 503 within 30 seconds of releasing the write. |
| Recovery | Confirm the previous completion is visible and the interrupted request left no record in this controlled case. Wait for a fresh CAS write on A (the HTTP list may recover before gRPC), then require a new submission to complete without retrying it. |

Each convergence wait has a 90-second budget. Initial Nacos readiness has a
three-minute allowance. These are test thresholds, **not production SLOs**.
The test does not simulate loss of the Nacos data volume or independent JVM
crashes. See the [readiness decision](../a2a-readiness-decision.md).
