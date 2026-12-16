# Connector HA drill — evidence template

Copy this file to `docs/architecture/review/evidence.md`'s
"Production-HA acceptance" section as a new row after each drill run,
and fill in the run link.

## Drill summary

| Field | Value |
| --- | --- |
| Drill | `connector-ha-drill.yml` (workflow_dispatch or nightly) |
| Topology | 1 runtime (memory storage) + 2 connector workers (docker network) |
| Connector under test | `org.apache.eventmesh.connector.file.source.FileSourceConnector` (source, topic `ha-drill-topic`) |
| Fault injected | `docker rm -f` of the worker that owned the connector |
| Run link | https://github.com/apache/eventmesh/actions/runs/&lt;id&gt; |
| Date | YYYY-MM-DD |
| Result | PASS / FAIL |

## Assertions (each must hold for PASS)

| # | Claim | How the drill asserts it |
| --- | --- | --- |
| 1 | Both workers registered before the kill | `GET /admin/connector-workers` lists worker-1 and worker-2 |
| 2 | Connector assigned and producing before the kill | events `line-2`, `line-3` observed by the drill subscriber |
| 3 | Connector migrated to the survivor within TTL(15s)+tick(5s) | owner field changes from the killed worker to the other |
| 4 | Production continues after failover | events `line-4`, `line-5` observed after the kill |
| 5 | No replay of already-committed lines | zero duplicate `file-*` event ids across both poll windows; no `line-0`/`line-1` re-emission |
| 6 | Remote checkpoint advanced | `GET /connector/offset?connectorId=ha-file-source` reports the post-kill committed line |

## Interpretation

- Claims 3-6 are exactly the "real-cluster" HA behaviors that the in-process
  suites (`ConnectorSchedulingIntegrationTest`, `ConnectorGenerationFencingTest`,
  `CrashRecoveryTest`) cannot cover: a real process death, a real TTL expiry,
  a real re-hash push to a second real process, and a resume from the remote
  checkpoint rather than an in-process store.
- A FAIL in claim 5 (duplicate ids) means the checkpoint resume broke — the
  connector re-read the file from line 1 after the migration. File a bug
  against the offset backend (`MetaBackedConnectorOffsetBackend` /
  `RocksDbConnectorOffsetBackend`) and `FileSourceConnector.resume`.
- A FAIL in claim 3 means the worker TTL or the scheduler tick did not
  converge — check `ConnectorScheduler` javadoc (15s TTL / 5s tick) and the
  runtime logs for the re-hash decision.

## Still not covered by this drill (explicitly deferred)

- Real Nacos / real broker (memory storage + in-process meta here) — the
  #5347 Testcontainers E2E track covers the real-Meta variant for A2A; the
  connector flavor needs the same harness.
- Rolling upgrade (version skew between runtime and worker).
- Chaos on the runtime side (runtime death with workers alive).

Update this table when a new drill flavor lands.
