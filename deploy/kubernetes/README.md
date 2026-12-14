# Deploying EventMesh on Kubernetes

Plain manifests for running the EventMesh runtime (StatefulSet) and the
connector-runtime (Deployment) on Kubernetes, wrapped with
[kustomize](https://kustomize.io). Helm packaging is a planned follow-up; the
operator path from the legacy `master` branch (`eventmesh-operator/`, issue
#3327) is not ported to the new architecture yet.

## Quick start

```shell
# 1. Point conf at your real broker (edit runtime-configmap.yaml):
#    eventMesh.server.kafka.namesrvAddr / eventMesh.server.rocketmq.namesrvAddr
# 2. Set a real admin token (runtime-secret.yaml) -- the admin API is
#    FAIL-CLOSED without -Deventmesh.admin.token.
# 3. Apply:
kubectl apply -k .
```

The runtime Service exposes `eventmesh-runtime.eventmesh-system:10105`
(traffic) and `:10106` (admin). Verify:

```shell
kubectl -n eventmesh-system get pods
TOKEN=$(kubectl -n eventmesh-system get secret eventmesh-admin-token -o jsonpath='{.data.token}' | base64 -d)
kubectl -n eventmesh-system run curl --rm -it --image=curlimages/curl --   curl -s -H "Authorization: Bearer $TOKEN"   http://eventmesh-runtime.eventmesh-system.svc.cluster.local:10106/admin/health
```

## What each piece does

| File | Purpose |
| --- | --- |
| `namespace.yaml` | `eventmesh-system` namespace |
| `runtime-configmap.yaml` | `eventmesh.properties` (storage endpoints) — subPath-mounted into `conf/` |
| `runtime-secret.yaml` | Admin bearer token (example; replace before use) |
| `runtime-statefulset.yaml` | Runtime pods: ports, probes on `/admin/health`, non-root (uid 10001), PVC for the RocksDB offset store |
| `runtime-service.yaml` | Stable DNS for traffic (10105) + admin (10106) |
| `connector-configmap.yaml` | Connector topology as `CONNECTOR_OPTS` (edit + rollout restart) |
| `connector-deployment.yaml` | Single connector-runtime pod, static topology (non-root uid 10002, process liveness probe) |
| `connector-statefulset-ha.yaml` | HA alternative to the Deployment: 3 dynamic-mode workers + headless Service for stable per-pod DNS |

## Scaling semantics

- Default `-Deventmesh.delivery.topology=LOCAL_STICKY_PULL`: every instance
  polls every partition of every subscribed topic. Works per-instance with no
  coordination, but instances duplicate consumption.
- `PARTITION_OWNED_PULL` (no duplicate consumption, fencing via a meta store):
  requires shared coordination. Add to `JAVA_OPTS` in the StatefulSet:

  ```yaml
  value: "-Deventmesh.admin.token=$(EVENTMESH_ADMIN_TOKEN) -XX:MaxRAMPercentage=70 -Deventmesh.meta.type=nacos -Deventmesh.meta.addr=<nacos-host>:8848 -Deventmesh.offset.meta=true"
  ```

  and scale `replicas`. See
  [deployment docs](../../docs/feature/deployment.md) for the coordination
  keys.

## Connector HA (multiple workers)

`connector-deployment.yaml` runs a single connector pod with a static topology
(`CONNECTOR_OPTS` names the connector class; the pod runs it and nothing else). If
that pod dies, its connectors stop until Kubernetes restarts it.

`connector-statefulset-ha.yaml` runs several workers instead and lets the runtime
assign connectors to them. The mechanism is already in the runtime — the scheduler
is always on (see [control plane](../../docs/feature/control-plane.md)); this manifest
is what turns it into an HA deployment.

How the assignment works:

- each worker registers + heartbeats through `POST /admin/connector-workers/heartbeat`;
  one whose heartbeat is older than the TTL (15s) drops out of the live set
- a connector definition is assigned to `workers[floorMod(id.hashCode(), n)]` — the
  same deterministic hashing as the runtime's `PartitionAssigner`, so every runtime
  instance computes the same owner without leader election
- losing a worker re-hashes its connectors onto the survivors on the next tick (5s)
- every assignment carries a fencing generation (#5382/#5445), so a delayed
  `/control/start|stop` from a superseded assignment can neither start nor kill the
  wrong generation

A StatefulSet rather than a scaled Deployment, because a worker's id and address must
be stable and unique: the scheduler pushes to `http://<address>/control/*`, and pods
sharing one Service address would make the assignment meaningless.

Four things must line up for pushes to arrive, and the manifest sets all of them:

| Setting | Why |
| --- | --- |
| `CONNECTOR_ADMIN_PORT=8083` | a fixed port — `0` auto-selects and would change on every restart, invalidating the recorded address |
| `-Dconnector.admin.bind=<pod-ip>` | the default `127.0.0.1` is unreachable from the runtime pod |
| `-Dconnector.admin.token=...` | the worker control plane is fail-closed: without a token every endpoint answers 503 |
| `-Dconnector.worker.id/address` | per-pod, from the downward API (pod name / pod IP) |

Create the token Secret before applying:

```shell
kubectl -n eventmesh-system create secret generic eventmesh-connector-admin-token \
  --from-literal=token=<secret>
```

Then apply `connector-statefulset-ha.yaml` instead of `connector-deployment.yaml`
(the two are alternatives — do not run both, or every connector runs twice).
Verify a worker registered:

```shell
kubectl -n eventmesh-system exec eventmesh-runtime-0 -- \
  curl -s -H "Authorization: Bearer <admin-token>" \
  http://localhost:10106/admin/connector-workers
```

Connector definitions are created through the admin API (`POST /admin/connectors`), not
through `CONNECTOR_OPTS` — in worker mode the runtime pushes them to the assigned
worker. See [admin API](../../docs/feature/admin-api.md).

## Storage backends

The image ships the memory (default, zero-dependency) / kafka / rocketmq / rocketmq5
storage plugins. Switch with `EVENTMESH_STORAGE_TYPE` on the runtime container
and point `eventMesh.server.<backend>.namesrvAddr` in the ConfigMap at the
in-cluster service (e.g. Strimzi Kafka bootstrap or a RocketMQ name server
Service).
