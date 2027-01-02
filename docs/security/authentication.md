# Runtime authentication (admin and HTTP traffic planes)

EventMesh 1.12 shipped both HTTP planes without authentication: the admin server on port
10106 exposed client management, topic management and the configuration endpoints to
anyone who could reach the port, and the HTTP traffic server on port 10000 accepted
publish/subscribe/ack requests from unauthenticated clients.

This release adds a bearer-token gate to both planes. The configuration names and
behaviour match the 2.0 runtime (`AccessTokenGuard`), so the same deployment settings work
on both lines.

## Admin plane (port 10106)

| Setting | Default | Meaning |
| --- | --- | --- |
| `-Deventmesh.admin.token=<secret>` | — | Accepted bearer token |
| `EVENTMESH_ADMIN_TOKEN` | — | Accepted bearer token (used when the system property is unset) |

The admin plane is **fail-closed**:

| State | Response |
| --- | --- |
| No token configured | `503 Service Unavailable` (`admin_locked`) for every admin request |
| Missing / wrong `Authorization: Bearer <token>` | `401 Unauthorized` |
| Correct token | request is dispatched as before |

A health probe on the admin port is therefore also answered with `503` until a token is
configured; configure the token in the deployment (or probe the traffic port instead).

```bash
java -Deventmesh.admin.token="$(cat /run/secrets/eventmesh-admin-token)" ... 
curl -H "Authorization: Bearer $TOKEN" http://localhost:10106/client
```

## HTTP traffic plane (port 10000)

| Setting | Default | Meaning |
| --- | --- | --- |
| `-Deventmesh.security.tokens=<tok1,tok2>` | — | Comma-separated accepted bearer tokens |
| `-Deventmesh.security.mode=warn\|required\|disabled` | `warn` | Behaviour when no token is configured |

- When `eventmesh.security.tokens` is set, every HTTP traffic request must carry
  `Authorization: Bearer <token>` (or the bare token); otherwise it is rejected with
  `401 Unauthorized`. This applies in `warn` and `required` mode.
- Without tokens: `warn` (default) keeps the legacy unauthenticated behaviour and logs one
  prominent warning at startup; `required` refuses to start
  (`IllegalStateException`); `disabled` stays silent and accepts everything.
- `eventmesh.security.mode` defaults to `warn` so existing 1.12 clients (which do not send
  a token) keep working on upgrade. Multi-tenant or Internet-facing deployments must set
  `eventmesh.security.tokens` and/or `eventmesh.security.mode=required`.

The token is compared in constant time (`MessageDigest.isEqual`) across the whole
configured token list.
