# Security

**Audience:** operators and embedders securing an EventMesh deployment —
auth/ACL/quota/audit at the traffic plane, TLS on the wire, and the admin
plane's token guard.

---

## The unified SecurityGate

`SecurityGate` (issue #5304) is an **opt-in** per-request gate installed at
every ingress point. When installed, each request flows through one
immutable `RequestContext` and is checked in order:

```
   ingress request
        │
        ▼
   SecurityGate.check(RequestContext, EventMeshFrame)
        │
        ├─ 1. FilterChain.invoke(frame)          TokenAuthFilter → SignatureVerifierFilter → AclFilter
        │     verdict: ALLOW / DENY
        ├─ 2. if ALLOW → QuotaManager.acquire(ctx, Resource)
        │     Resources: CONNECTIONS | SUBSCRIPTIONS | THROUGHPUT | BACKLOG
        └─ 3. AuditSink.emit(decision, ctx, frame)   LoggingAuditSink (default) or custom
```

Any rejection short-circuits downstream — the request never touches the
storage SPI. Rejections map to HTTP **401** (unauthenticated), **403**
(forbidden), **429** (quota exceeded).

### Design points

- **One context per request.** `RequestContext` (builder-built, immutable)
  carries `tenantId`, `principal`, `roles`, `scopes`, `credential`,
  `remoteAddress`, `source`, `traceContext`, `quotaKey`, and an `Operation`
  enum (`PUBLISH` / `SUBSCRIBE` / `ACK` / `CONNECTOR` / `A2A` / `ADMIN`).
- **The gate composes policy, it does not duplicate it.** The existing
  `FilterChain` (`TokenAuthFilter`, `SignatureVerifierFilter`, `AclFilter`)
  still produces the auth/ACL verdict; new filters drop in without touching
  the gate.
- **Quota is keyed by `RequestContext.quotaKey()`** (defaults to `tenantId`)
  against a `Resource` enum — `TenantQuotaManager` is the in-memory
  implementation, `QuotaManager.unlimited()` disables enforcement.
- **HTTP subscriptions are leases.** Each distinct (quota key, client, topic)
  registration consumes one `SUBSCRIPTIONS` unit. Retrying the registration,
  changing its mode, polling and unsubscribing require authorization but no
  additional slot. Legacy webhook registrations reserve one slot per topic.
  Removal, stale-client cleanup and idle pruning return the capacity. An SSE
  stream or WebSocket reads an existing buffer and holds a `CONNECTIONS` unit
  until disconnect, not a second subscription. A disconnect alone does not
  cancel a subscription: a client can reconnect and resume polling.
- **Audit is best-effort by design**: an `AuditSink` failure is logged and
  must not take down the data path.
- **Fail-safe on malformed ACL entries**: logged at WARN, request denied,
  deny counted in gate metrics.

### Wiring points

| Ingress | Builder |
| --- | --- |
| Traffic HTTP (`/events/*`, SSE, WS upgrade) | `UniHttpServer#withSecurityGate(gate)` |
| A2A gateway | `A2AGatewayHttpHandler#withSecurityGate(gate)` |
| Connector scheduling | `ConnectorScheduler#withSecurityGate(gate)` (rejects with `ConnectorAccessDeniedException` → HTTP 403) |
| Embedder bootstrap | `EventMeshApplication#withSecurityGate(gate)` — installed into the traffic server at `start()` |

When no gate is installed the runtime behaves as before (open) — but new
endpoints are expected to install one, and embedders can fail closed at boot
before serving traffic.

## Container / deployment posture: secure-by-default (issue #5487a)

The **image and Kubernetes manifests default to `eventmesh.security.mode=required`** —
the runtime refuses to start unless a credential source is configured. This
reverses the old dev-friendly posture (default `warn` = start unauthenticated and
log a banner) for packaged deployments; a single-tenant development instance can
still opt out by setting `eventmesh.security.mode=warn` (or `disabled`) explicitly.

- `deploy/kubernetes/runtime-configmap.yaml` sets `eventmesh.security.mode=required`.
- `deploy/kubernetes/runtime-secret.yaml` carries a `security` value; the StatefulSet
  injects it as `-Deventmesh.security.tokens=$(EVENTMESH_SECURITY_TOKEN)`.
- The image tag is pinned (not `latest`) so a registry push cannot silently change
  the security posture of an already-deployed cluster.

An embedder that starts its own `EventMeshApplication` keeps the `warn` default —
`required` is a deployment-time choice, enforced via
`SecurityProfile.from(props)` → `IllegalStateException` when the mode is `required`
and no tokens are set.

## Rate limiting (per-topic)

`UniIngressService` enforces an optional per-topic token bucket
(`configureTopicRateLimit(topic, capacity, permitsPerSecond)`). Exhausted
buckets fail publish with `RateLimitedException` → HTTP **429**.
Cluster-wide limits are inspectable/adjustable at `/admin/ratelimit` —
see [Admin API](../feature/admin-api.md).

## TLS / mTLS on the traffic port

TLS terminates at the traffic HTTP server. Keys (read at boot by
`EventMeshApplication`):

| Key | Default | Purpose |
| --- | --- | --- |
| `eventmesh.tls.keystore` | — | Keystore path; empty = plain HTTP |
| `eventmesh.tls.keystore.password` | — | Keystore password |
| `eventmesh.tls.truststore` | — | Truststore for client certs (mTLS) |
| `eventmesh.tls.truststore.password` | — | Truststore password |
| `eventmesh.tls.protocol` | `TLSv1.3` | TLS protocol |
| `eventmesh.tls.needClientAuth` | `false` | `true` + truststore → require client certificates |

Embedders can instead call `withTls(SSLContext)` /
`withClientAuth(boolean)` before `start()`.

The two password keys are resolved by `SecretResolver` and never have to be passed
as `-D` arguments (which every local user can read from `ps` / `/proc/<pid>/cmdline`).
For each key, in order of precedence:

1. `<key>.file` system property, or `<KEY>_FILE` environment variable — path of a file
   whose content is the password (trailing `CR`/`LF` stripped); intended for Kubernetes
   secret mounts and systemd credentials. A configured but unreadable file fails startup.
2. `<key>` system property (legacy `-D` form, still supported).
3. `<KEY>` environment variable — e.g. `EVENTMESH_TLS_KEYSTORE_PASSWORD`,
   `EVENTMESH_TLS_TRUSTSTORE_PASSWORD` — not exposed in the process command line.

```bash
# preferred: password from a mounted secret file
java -Deventmesh.tls.keystore=/etc/eventmesh/server.p12 \
     -Deventmesh.tls.keystore.password.file=/run/secrets/tls-keystore-password ...
# or from the environment
EVENTMESH_TLS_KEYSTORE_PASSWORD=... java -Deventmesh.tls.keystore=/etc/eventmesh/server.p12 ...
```

## Admin plane: fail-closed token guard (issue #5364)

Every admin endpoint **except `/admin/health`** is wrapped by a bearer-token
guard (`-Deventmesh.admin.token=<secret>`):

- Missing/wrong `Authorization: Bearer <token>` → **401**.
- **No token configured at all → 503 `admin_locked`** — the admin API is
  fail-closed by default; an operator who never set a token cannot use it
  accidentally. Only `/admin/health` (liveness probe) is exempt.
- The comparison is constant-time (`MessageDigest.isEqual`).

## Data plane: one gate for every endpoint (issue #5453)

Every context registered on `UniHttpServer` goes through `register(path, handler, resolver)`,
which resolves the request identity (topic / clientId / payload frame) and runs the
`SecurityGate` (or the legacy `FilterChain`) **before** the handler. A handler can no longer
opt out of authorization by simply not calling `checkSecurity(..)`.

- `POST /events/publish-batch` is gated **per element**, with the same ACL / signature / quota
  checks as a single publish; one denied element rejects the whole batch before anything is
  published.
- `POST /events/ack` requires the acknowledging `clientId` and refuses (403) a `deliveryId`
  that belongs to another client — completing a foreign delivery used to advance that
  subscriber's offset and lose the message for its owner. Each authorized ACK attempt
  consumes one unit of windowed `THROUGHPUT`, including retries. ACK requests do not
  create or release `BACKLOG` reservations.
- `POST /internal/forward` is **not** a data-plane endpoint: it requires
  `-Deventmesh.admin.token=<secret>` (constant-time compare) and answers **503** when none is
  configured. With `-Deventmesh.internal.port=<port>` it is served on its own listener (bound
  to loopback unless `-Deventmesh.internal.bind` says otherwise) instead of the public traffic
  port, and `HttpForwarder` targets that port. An unknown `clientId` is answered with 404 —
  `deliverLocal` no longer creates a buffer for a client it does not know.

## Agent / session control plane (issue #5454, updated #5480)

`/agent/*` and `/session/*` are protected by a two-tier fail-closed control-plane guard:

- **Administrative credential** (`-Deventmesh.security.adminToken=<secret>`, falling back to
  `eventmesh.admin.token`), compared in constant time: grants full administrative access,
  including `/session/recommend` (live cluster membership and per-instance load).
- **Bound participant credential** (`-Deventmesh.security.identities=<token>=<tenant>:<clientId>`):
  ordinary SDK clients and agent runtimes (`-Dagent.runtime.token=<token>`) authenticate with
  their own bound credential without needing the admin token. The server derives the participant
  identity (`clientId` / `agentId`) strictly from the authenticated principal — never from
  untrusted request parameters — and rejects mismatched claims or cross-participant session
  access with **403**.
- **No admin token and no identity map configured → 503** — the control plane is fail-closed.
- An unbound or missing credential is rejected with **401**; `/session/recommend` rejects
  non-admin credentials with **403**.

The ACL-layer half of the admin policy — `RequestContext.aclAction()` must not degrade into "any
rule matches" for `ADMIN` / `CONNECTOR` — is addressed by #5457 (explicit `ADMIN` / `CONNECTOR`
rule actions, unknown action denied).

## Identity binding: the principal comes from the credential (issue #5455)

Authentication and authorization used to be decoupled: `TokenAuthFilter` only checked that the
`Authorization` header was a member of a flat token set, while the ACL principal and the quota key
were taken from caller-supplied request fields — the `emtenantid` CloudEvent extension on publish,
the `clientId` in the body / query on subscribe and poll. Any caller holding *any* valid token
could therefore claim *any* tenant (cross-tenant ACL bypass, quota evasion, audit poisoning).

With an identity map configured, the edge resolves the credential and builds `RequestContext` from
the **resolved identity**:

```
-Deventmesh.security.identities=tokenA=tenantA:clientA,tokenB=tenantB
```

| Situation | Result |
| --- | --- |
| Credential resolves, no claim in the request | Principal / quota key = the credential's tenant; `clientId` defaults to the credential's client |
| `emtenantid` (payload) or `clientId` (body/query) matches the credential | Honored |
| `emtenantid` / `clientId` disagrees with the credential | **403**, logged as a security event — never silently overridden |
| Identity map configured but the credential is unbound | **401** — an unmapped token is not authenticated at all |
| No identity map configured | Legacy behaviour (request-derived principal), with a boot warning |

The token may be presented bare or as `Bearer <token>`; lookup is constant-time over the
configured credentials.

## Bounded request bodies (issue #5458)

The 1 MiB `MAX_MESSAGE_SIZE` used to be enforced from the `Content-Length` header only, and the
body was then read with an unbounded `readAllBytes()`. Chunked encoding carried no header and
skipped the check, a malformed header was swallowed, and a lying header was never compared with
the bytes actually read — so a handful of concurrent oversized requests could exhaust the heap.

- The limit is enforced **while reading** (`readBounded`): a malformed / negative
  `Content-Length` is **400**, an over-limit body is **413** regardless of `Content-Length` or
  `Transfer-Encoding`, and a body larger than its declared length is **400**. Every endpoint that
  reads a body goes through it — there is one read per request, in the registration wrapper.
- `POST /events/publish-batch` is bounded on three axes: total body (`MAX_BATCH_BODY_SIZE`,
  4 MiB), element count (`MAX_BATCH_ELEMENTS`, 1000) and per-element size (`MAX_MESSAGE_SIZE`).
- Every request reserves its whole allowance from a per-instance in-flight budget
  (`MAX_INFLIGHT_BYTES`, 64 MiB) before reading and releases it when the response is written;
  a saturated instance answers **503** instead of growing the heap.

## Where the code lives

| Piece | Location |
| --- | --- |
| Gate core | `eventmesh-runtime/.../security/gate/SecurityGate.java`, `RequestContext.java`, `GateDecision.java` |
| Quota | `security/gate/QuotaManager.java`, `TenantQuotaManager.java`, `UnlimitedQuotaManager.java` |
| Audit | `security/gate/AuditSink.java`, `LoggingAuditSink.java`, `DisabledAuditSink.java` |
| Auth/ACL filters | `eventmesh-runtime/.../security/TokenAuthFilter.java`, `SignatureVerifierFilter.java`, `AclFilter.java` |
| TLS factory | `eventmesh-runtime/.../http/TlsContextFactory.java` |
| Admin guard | `eventmesh-runtime/.../admin/UniAdminServer.java` (`guarded()` / `authorized()`) |
| Tests | `SecurityGateTest` (per-Resource allow/deny, every Operation, short-circuit), `TlsIntegrationTest`, `RateLimitIntegrationTest` |
