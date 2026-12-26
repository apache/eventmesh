/*
 * Licensed to the Apache Software Foundation (ASF) under one or more
 * contributor license agreements.  See the NOTICE file distributed with
 * this work for additional information regarding copyright ownership.
 * The ASF licenses this file to You under the Apache License, Version 2.0
 * (the "License"); you may not use this file except in compliance with
 * the License.  You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

package org.apache.eventmesh.runtime.http;

import org.apache.eventmesh.common.protocol.ByteTransport;
import org.apache.eventmesh.common.wire.EventMeshFrame;
import org.apache.eventmesh.protocol.api.FrameAdaptors;
import org.apache.eventmesh.runtime.admin.UniAdminService;
import org.apache.eventmesh.runtime.delivery.StaleOwnerException;
import org.apache.eventmesh.runtime.ingress.UniIngressService;
import org.apache.eventmesh.runtime.push.BufferedEvent;
import org.apache.eventmesh.runtime.ratelimit.RateLimitedException;
import org.apache.eventmesh.runtime.security.gate.QuotaExceededException;
import org.apache.eventmesh.runtime.security.gate.QuotaHandle;
import org.apache.eventmesh.runtime.security.gate.RequestContext;
import org.apache.eventmesh.runtime.subscription.DistributionMode;

import java.io.IOException;
import java.io.OutputStream;
import java.net.InetSocketAddress;
import java.net.URI;
import java.nio.charset.StandardCharsets;
import java.util.HashMap;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.Executors;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.locks.ReentrantLock;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ObjectNode;
import com.sun.net.httpserver.HttpExchange;
import com.sun.net.httpserver.HttpHandler;
import com.sun.net.httpserver.HttpServer;

import lombok.extern.slf4j.Slf4j;

/**
 * Real HTTP ingress for the uni runtime (§6 {@code UniIngressHandler}). Built on the JDK
 * {@link HttpServer} so the new architecture is runnable with zero extra server dependencies; a
 * production deployment can swap this for the existing netty {@code AbstractHTTPServer} without
 * touching the {@link UniIngressService} it delegates to.
 *
 * <p>Endpoints (CloudEvents 1.0 structured JSON on the wire):</p>
 * <ul>
 *   <li>{@code POST /events/publish?topic=...} — structured CloudEvent body → 202 Accepted</li>
 *   <li>{@code POST /events/subscribe} — {@code {clientId, topic, mode}} → {@code {subscriptionId}}</li>
 *   <li>{@code POST /events/ack} — {@code {deliveryId}} → 200 / 404</li>
 *   <li>{@code GET /events/poll?clientId=...&max=...&timeoutMs=...} — {@code [{deliveryId, event}]}</li>
 *   <li>{@code GET /admin/metrics} — counters JSON</li>
 * </ul>
 */
@Slf4j
public class UniHttpServer {

    /** §13.8.2 max message size — payloads larger than this are rejected with 413. */
    static final long MAX_MESSAGE_SIZE = BoundedBodyReader.MAX_MESSAGE_SIZE;

    /**
     * #5458: total body budget for {@code POST /events/publish-batch} (a batch is several events,
     * so it gets a larger envelope than a single publish — but still bounded).
     */
    static final long MAX_BATCH_BODY_SIZE = BoundedBodyReader.MAX_BATCH_BODY_SIZE;

    /** #5458: maximum number of elements in one {@code publish-batch} request. */
    static final int MAX_BATCH_ELEMENTS = 1000;

    /**
     * #5458: per-instance budget of request bytes in flight. Each request reserves its whole
     * allowance up front and releases it when the response is written, so a handful of concurrent
     * oversized requests cannot exhaust the heap (the server runs on virtual threads with no
     * concurrency cap).
     */
    static final long MAX_INFLIGHT_BYTES = 64L * 1024 * 1024;

    /** #5453: the internal forwarding endpoint's own credential; unset = fail closed (503). */
    private static final String INTERNAL_TOKEN_PROPERTY = "eventmesh.admin.token";

    /**
     * #5454: credential for the agent / session control plane. Deliberately distinct from the
     * data-plane token validated by the gate's {@code TokenAuthFilter}: holding a data-plane
     * token must not grant agent registration or access to somebody else's session.
     */
    private static final String ADMIN_TOKEN_PROPERTY = "eventmesh.security.adminToken";

    /** #5480: accepted shape of a mode-2 (free-form, capability-style) session key. */
    private static final java.util.regex.Pattern MODE2_SESSION_KEY =
        java.util.regex.Pattern.compile("[A-Za-z0-9][A-Za-z0-9._-]{15,127}");

    private final UniIngressService ingress;
    private final UniAdminService admin;
    private final ObjectMapper mapper = new ObjectMapper();

    private HttpServer server;
    /** #5453: optional dedicated listener for {@code /internal/forward} (never the traffic port). */
    private HttpServer internalServer;
    private int internalPort = -1;
    private volatile String internalToken = System.getProperty(INTERNAL_TOKEN_PROPERTY);
    /** #5454: agent/session control-plane credential; unset = fail closed (503). */
    private volatile String adminToken = defaultAdminToken();
    /**
     * #5455: credential → identity binding. Null keeps the legacy request-derived principal; when
     * set, the ACL principal and quota key come from the credential and a request that claims a
     * different tenant / client is rejected.
     */
    private volatile org.apache.eventmesh.runtime.security.gate.IdentityResolver identityResolver;
    /** #5458: bytes reserved by requests currently being read / handled. */
    private final java.util.concurrent.atomic.AtomicLong inFlightBytes =
        new java.util.concurrent.atomic.AtomicLong();
    private javax.net.ssl.SSLContext sslContext;
    private org.apache.eventmesh.runtime.security.FilterChain filterChain;
    private org.apache.eventmesh.runtime.security.gate.SecurityGate securityGate;
    private final ConcurrentHashMap<SubscriptionKey, Registration> registrations = new ConcurrentHashMap<>();
    private final ReentrantLock[] registrationLocks = java.util.stream.Stream.generate(ReentrantLock::new)
        .limit(64).toArray(ReentrantLock[]::new);
    private org.apache.eventmesh.runtime.transport.http.LegacyHttpBridge legacyBridge;
    private String selfInstanceId;
    private org.apache.eventmesh.runtime.session.AgentRegistrar agentRegistrar;
    private org.apache.eventmesh.runtime.session.Matchmaker matchmaker;
    private org.apache.eventmesh.runtime.session.SessionRouter sessionRouter;
    /** Cluster membership for /session/recommend (reads live instances + load). Null = single instance. */
    private org.apache.eventmesh.runtime.cluster.ClusterMembership clusterMembership;
    /** This instance's advertised address (host:port) for instanceUrl; null = not configured (SDK falls back). */
    private String advertisedAddr;

    public UniHttpServer(UniIngressService ingress, UniAdminService admin) {
        this.ingress = ingress;
        this.admin = admin;
    }

    /**
     * Serve the legacy {@code /eventmesh/*} API on the same port, backed by {@code bridge}, so old
     * {@code EventMeshHttpClient} clients work unchanged against the new runtime.
     *
     * @return this, for chaining before {@link #start(int)}
     */
    public UniHttpServer withLegacyEndpoints(
        org.apache.eventmesh.runtime.transport.http.LegacyHttpBridge bridge) {
        this.legacyBridge = bridge;
        return this;
    }

    /** Enable HTTPS (TLS) on the traffic port with the given SSLContext (§4.5). */
    public UniHttpServer withTls(javax.net.ssl.SSLContext sslContext) {
        this.sslContext = sslContext;
        return this;
    }

    /**
     * Require client certificate authentication (mTLS): the HTTPS handshake demands a client cert
     * signed by the truststore. Configure via {@code -Deventmesh.tls.needClientAuth=true} plus
     * {@code -Deventmesh.tls.truststore=<path>} [+ .password]. No-op when TLS isn't enabled.
     */
    public UniHttpServer withClientAuth(boolean needClientAuth) {
        this.needClientAuth = needClientAuth;
        return this;
    }

    private volatile boolean needClientAuth;

    /** Wire the ingress security filter chain (auth/acl/signature) into publish (§4.5). */
    public UniHttpServer withFilterChain(org.apache.eventmesh.runtime.security.FilterChain filterChain) {
        this.filterChain = filterChain;
        return this;
    }

    /**
     * #5304: install the unified security/quota/audit gate. When set, the gate wraps the
     * filter chain (or an allow-all chain when none is configured) so every ingress path
     * funnels through one RequestContext-based check.
     */
    public UniHttpServer withSecurityGate(org.apache.eventmesh.runtime.security.gate.SecurityGate gate) {
        this.securityGate = gate;
        if (gate != null && this.filterChain == null) {
            this.filterChain = new org.apache.eventmesh.runtime.security.FilterChain();
        }
        return this;
    }

    /**
     * Wire cluster membership so {@code /session/recommend} can read live instances + load (§3.2).
     */
    public UniHttpServer withClusterMembership(org.apache.eventmesh.runtime.cluster.ClusterMembership membership) {
        this.clusterMembership = membership;
        return this;
    }

    /** Set this instance's advertised address ({@code host:port}); returned as instanceUrl (§3.4). */
    public UniHttpServer withAdvertisedAddr(String advertisedAddr) {
        this.advertisedAddr = advertisedAddr;
        return this;
    }

    /**
     * Wire the agent control-plane registrar so {@code POST /agent/register|ready|heartbeat|unregister}
     * (§5.2) are served. Without this those endpoints return 503.
     */
    public UniHttpServer withAgentRegistrar(org.apache.eventmesh.runtime.session.AgentRegistrar agentRegistrar) {
        this.agentRegistrar = agentRegistrar;
        return this;
    }

    /**
     * Wire the session matchmaker so {@code POST /session/open} (handshake + matchmaking) and
     * {@code POST /session/close/{sessionId}} (§5②⑤) are served. Without this they return 503.
     */
    public UniHttpServer withMatchmaker(org.apache.eventmesh.runtime.session.Matchmaker matchmaker) {
        this.matchmaker = matchmaker;
        return this;
    }

    /**
     * Wire the v2 session router so {@code POST /session/stream/{sessionId}} (SSE) is served. Without
     * this the endpoint returns 503.
     */
    public UniHttpServer withSessionRouter(org.apache.eventmesh.runtime.session.SessionRouter sessionRouter) {
        this.sessionRouter = sessionRouter;
        return this;
    }

    /**
     * #5453: serve {@code POST /internal/forward} on its own listener instead of the public
     * traffic port. {@code port < 0} (the default) keeps it on the traffic port, where it is
     * protected by the mandatory internal token instead. The listener binds to loopback unless
     * {@code -Deventmesh.internal.bind} names another address.
     */
    public UniHttpServer withInternalPort(int port) {
        this.internalPort = port;
        return this;
    }

    /** #5453: override the internal forwarding token (tests; production reads {@code eventmesh.admin.token}). */
    public UniHttpServer withInternalToken(String token) {
        this.internalToken = token;
        return this;
    }

    /**
     * #5454: override the agent/session control-plane credential (tests; production reads
     * {@code -Deventmesh.security.adminToken}, falling back to {@code eventmesh.admin.token}).
     */
    public UniHttpServer withAdminToken(String token) {
        this.adminToken = token;
        return this;
    }

    /**
     * #5455: bind credentials to identities ({@code -Deventmesh.security.identities}).
     * Pass {@code null} to keep the legacy request-derived principal.
     */
    public UniHttpServer withIdentityResolver(
        org.apache.eventmesh.runtime.security.gate.IdentityResolver resolver) {
        this.identityResolver = resolver;
        return this;
    }

    private static String defaultAdminToken() {
        String dedicated = System.getProperty(ADMIN_TOKEN_PROPERTY);
        if (dedicated != null && !dedicated.isEmpty()) {
            return dedicated;
        }
        String shared = System.getProperty(INTERNAL_TOKEN_PROPERTY);
        return shared == null || shared.isEmpty() ? null : shared;
    }

    /**
     * Bind to {@code port} (0 = auto-select) and start serving.
     *
     * @return the actual bound port
     */
    public int start(int port) throws IOException {
        if (sslContext != null) {
            com.sun.net.httpserver.HttpsServer https = com.sun.net.httpserver.HttpsServer.create(new InetSocketAddress(port), 0);
            final boolean clientAuth = needClientAuth;
            https.setHttpsConfigurator(new com.sun.net.httpserver.HttpsConfigurator(sslContext) {
                @Override
                public void configure(com.sun.net.httpserver.HttpsParameters params) {
                    params.setNeedClientAuth(clientAuth);
                    try {
                        // HttpsServer ignores params.setNeedClientAuth(..) once SSLParameters are set,
                        // so the client-auth requirement has to be part of the SSLParameters.
                        javax.net.ssl.SSLParameters sslParameters = sslContext.getDefaultSSLParameters();
                        sslParameters.setNeedClientAuth(clientAuth);
                        params.setSSLParameters(sslParameters);
                    } catch (Exception e) {
                        log.warn("failed to apply SSL parameters: {}", e.toString());
                    }
                }
            });
            server = https;
        } else {
            server = HttpServer.create(new InetSocketAddress(port), 0);
        }
        // #5453: every context is registered through register(..), which runs the security gate
        // before the handler. A handler can no longer opt out of authorization by simply not
        // calling checkSecurity(..).
        register("/events/publish", this::publish, this::publishFrameTarget);
        register("/events/publish-batch", this::publishBatch, this::publishBatchTarget);
        register("/events/subscribe", this::subscribe, this::jsonBodyTarget);
        register("/events/unsubscribe", this::unsubscribe, this::jsonBodyTarget);
        register("/events/ack", this::ack, this::jsonBodyTarget);
        register("/events/poll", this::poll, this::queryTarget);
        register("/events/request", this::request, this::publishFrameTarget);
        register("/events/reply", this::reply, this::jsonBodyTarget);
        register("/events/stream", this::stream, this::queryTarget);
        register("/events/lite/create", this::liteCreate, this::rawBodyTarget);
        // NOTE: publish-bytes/poll-bytes must precede publish/poll — HttpServer matches by longest
        // prefix and "/events/lite/publish" is a prefix of "/events/lite/publish-bytes".
        register("/events/lite/publish-bytes", this::litePublishBytes, this::rawBodyTarget);
        register("/events/lite/poll-bytes", this::litePollBytes, this::queryTarget);
        register("/events/lite/publish", this::litePublish, this::publishFrameTarget);
        register("/events/lite/poll", this::litePoll, this::queryTarget);
        register("/agent/register", this::agentRegister, this::jsonBodyTarget);
        register("/agent/ready", this::agentReady, this::jsonBodyTarget);
        register("/agent/heartbeat", this::agentHeartbeat, this::jsonBodyTarget);
        register("/agent/unregister", this::agentUnregister, this::jsonBodyTarget);
        register("/session/open", this::sessionOpen, this::jsonBodyTarget);
        register("/session/recommend", this::sessionRecommend, this::queryTarget);
        register("/session/close", this::sessionClose, this::jsonBodyTarget);
        register("/session/stream", this::sessionStream, this::jsonBodyTarget);
        register("/session/publish", this::sessionPublish, this::jsonBodyTarget);
        register("/session/subscribe", this::sessionSubscribe, this::pathTarget);
        if (legacyBridge != null) {
            register("/eventmesh/publish", this::legacyPublish, this::rawBodyTarget);
            register("/eventmesh/subscribe", this::legacySubscribe, this::rawBodyTarget);
            register("/eventmesh/unsubscribe", this::legacyUnsubscribe, this::rawBodyTarget);
        }
        // #5376: the receiving side of cross-instance forwarding (HttpForwarder POSTs here).
        // #5453: never on the public traffic port when a dedicated internal listener is configured.
        if (internalPort >= 0) {
            internalServer = HttpServer.create(internalBindAddress(internalPort), 0);
            internalServer.createContext("/internal/forward", internalForwardHandler());
            internalServer.setExecutor(Executors.newVirtualThreadPerTaskExecutor());
            internalServer.start();
            log.info("uni internal forward listener started on {}", internalServer.getAddress());
        } else {
            server.createContext("/internal/forward", internalForwardHandler());
        }
        server.setExecutor(Executors.newVirtualThreadPerTaskExecutor());
        server.start();
        int bound = server.getAddress().getPort();
        log.info("uni HTTP ingress started on port {}", bound);
        return bound;
    }

    public void stop() {
        if (server != null) {
            server.stop(0);
            server = null;
        }
        if (internalServer != null) {
            internalServer.stop(0);
            internalServer = null;
        }
    }

    /** #5453: the internal listener binds to loopback unless {@code -Deventmesh.internal.bind} says otherwise. */
    private static InetSocketAddress internalBindAddress(int port) {
        String bind = System.getProperty("eventmesh.internal.bind");
        return bind == null || bind.isEmpty()
            ? new InetSocketAddress(java.net.InetAddress.getLoopbackAddress(), port)
            : new InetSocketAddress(bind, port);
    }

    /** The bound internal forwarding port, or -1 when it is served on the traffic port. */
    public int internalBoundPort() {
        return internalServer == null ? -1 : internalServer.getAddress().getPort();
    }

    // ---- #5453: single security enforcement point ----

    /**
     * Everything the gate needs to know about a request, resolved once before the handler runs —
     * plus the already-read body / parsed JSON / built frames, so the handler reuses exactly the
     * same bytes instead of reading the stream a second time.
     *
     * <p>#5453: this is deliberately NOT cached in {@code HttpExchange} attributes — the JDK stores
     * those per <i>context</i>, not per request, so a second request on the same path would see the
     * first request's body.</p>
     */
    private static final class GateTarget {

        private RequestContext subscriptionContext;
        private final String topic;
        private final String clientId;
        private final byte[] body;
        private final JsonNode json;
        private final EventMeshFrame frame;
        private final List<EventMeshFrame> frames;
        /** #5455: the identity the credential resolved to; set by the gate before the handler runs. */
        private org.apache.eventmesh.runtime.security.gate.IdentityResolver.Identity identity;
        /** #5480: true when authenticated with the control-plane admin credential. */
        private boolean isAdmin;

        GateTarget(String topic, String clientId, byte[] body, JsonNode json,
            EventMeshFrame frame, List<EventMeshFrame> frames) {
            this.topic = topic;
            this.clientId = clientId;
            this.body = body;
            this.json = json;
            this.frame = frame;
            this.frames = frames;
        }

        static GateTarget of(String topic, String clientId) {
            return new GateTarget(topic, clientId, null, null, null, null);
        }

        /** The request body, or {@code null} when the resolver did not read one. */
        byte[] body() {
            return body;
        }

        /** The request body parsed as JSON, or {@code null} when the resolver did not parse one. */
        JsonNode json() {
            return json;
        }

        /** #5455: the client the credential is bound to, or {@code null} when unbound / not resolved. */
        String identityClientId() {
            return identity == null ? null : identity.clientId();
        }
    }

    /** Resolves the gate target of a request; reads the body exactly once. */
    private interface TargetResolver {
        GateTarget resolve(HttpExchange exchange) throws IOException;
    }

    /** A handler that receives the resolved (and already gated) request. */
    private interface GatedHandler {
        void handle(HttpExchange exchange, GateTarget target) throws IOException;
    }

    /**
     * Register a context whose every request passes the gate first. A batch target is checked
     * element by element, exactly like the single-event path, and the whole request is rejected
     * before anything is published when any element is denied.
     */
    private void register(String path, GatedHandler handler, TargetResolver resolver) {
        server.createContext(path, exchange -> {
            long allowance = BoundedBodyReader.maxBodyBytes(exchange.getRequestURI().getPath());
            if (!tryReserveBytes(allowance)) {
                writeJson(exchange, 503, error("server busy: too many request bytes in flight"));
                return;
            }
            try {
                handleGated(exchange, resolver, handler);
            } catch (BoundedBodyReader.RequestBodyException e) {
                writeBestEffort(exchange, e.status(), error(e.getMessage()));
            } catch (QuotaExceededException exhausted) {
                writeBestEffort(exchange, 429, error(exhausted.getMessage()));
            } catch (org.apache.eventmesh.runtime.cluster.MetaStoreUnavailableException unavailable) {
                // #5707: the control-plane store could not answer — the state is unknown, not
                // absent, so the client must retry instead of treating it as an empty result.
                writeBestEffort(exchange, 503, error("control-plane store unavailable: " + unavailable.getMessage()));
            } catch (IllegalArgumentException e) {
                // #5485: bad client input (unknown enum value, malformed numeric param, ...) must
                // answer 400 JSON, not bubble to the JDK server which drops the connection.
                writeBestEffort(exchange, 400, error("bad request: " + e.getMessage()));
            } catch (Exception e) {
                // #5485: top-level catch — an uncaught handler exception used to close the
                // connection with no response at all, so clients saw an empty reply.
                writeBestEffort(exchange, 500, error("internal error: " + e));
            } finally {
                releaseBytes(allowance);
            }
        });
    }

    private void handleGated(HttpExchange exchange, TargetResolver resolver, GatedHandler handler)
        throws IOException {
        GateTarget target = resolver.resolve(exchange);
        if (isControlPlanePath(exchange.getRequestURI().getPath())) {
            // #5454/#5480: fail-closed control-plane authentication, checked before the
            // data-plane gate (whose token must NOT grant control-plane access). Two credential
            // classes: the admin token (isAdmin, full control) or a bound identity credential
            // (the caller is that principal). The resolved identity is attached to the target so
            // participant checks derive from the authenticated principal.
            ControlPlaneCredential credential = resolveControlPlaneCredential(exchange);
            if (credential == null) {
                return;
            }
            if (credential.identity() == null) {
                target.isAdmin = true;
            } else {
                target.identity = credential.identity();
            }
            handler.handle(exchange, target);
            return;
        }
        if (target.frames != null && !target.frames.isEmpty()) {
            for (EventMeshFrame frame : target.frames) {
                if (!checkSecurity(exchange, target, frame)) {
                    return;
                }
            }
        } else if (!checkSecurity(exchange, target, target.frame)) {
            return;
        }
        handler.handle(exchange, target);
    }

    /** #5454: the agent / session control plane is authenticated by its own credential, not the gate. */
    private static boolean isControlPlanePath(String path) {
        return path.startsWith("/agent/") || path.startsWith("/session/");
    }

    /**
     * #5480: the resolved control-plane credential. {@code identity == null} means the
     * administrative token (full control, trusted operator); otherwise the credential is bound in
     * the identity map and the caller <i>is</i> that principal — it may only act as itself.
     */
    private record ControlPlaneCredential(
        org.apache.eventmesh.runtime.security.gate.IdentityResolver.Identity identity) {
    }

    /**
     * #5454/#5480: fail-closed control-plane authentication. Two credential classes are accepted:
     * <ol>
     *   <li>the administrative token — full control, trusted operator;</li>
     *   <li>a credential bound in the {@code -Deventmesh.security.identities} map — a per-client /
     *       per-agent credential whose principal is the bound {@code clientId}. This is what
     *       first-party SDK clients and agent runtimes present, so end users never need the admin
     *       token to open a session or register an agent.</li>
     * </ol>
     * Anything else is rejected; when no control-plane credential is configured at all the plane
     * is fail-closed (503). Comparisons are constant-time.
     *
     * @return the credential, or {@code null} when the request was rejected (response written)
     */
    private ControlPlaneCredential resolveControlPlaneCredential(HttpExchange exchange) throws IOException {
        String header = exchange.getRequestHeaders().getFirst("Authorization");
        if (adminToken != null && !adminToken.isEmpty()
            && constantTimeEquals("Bearer " + adminToken, header)) {
            return new ControlPlaneCredential(null);
        }
        if (identityResolver != null) {
            org.apache.eventmesh.runtime.security.gate.IdentityResolver.Identity identity =
                identityResolver.resolve(header);
            if (identity != null) {
                return new ControlPlaneCredential(identity);
            }
        }
        if (adminToken == null || adminToken.isEmpty()) {
            if (identityResolver == null) {
                writeJson(exchange, 503, error("agent/session control plane is fail-closed: set -D"
                    + ADMIN_TOKEN_PROPERTY + "=<secret> or -D"
                    + org.apache.eventmesh.runtime.security.gate.StaticIdentityResolver.IDENTITIES_PROPERTY
                    + "=token=tenant[:client],... to enable it"));
                return null;
            }
            // Per-client credentials are configured; an unknown one is simply unauthenticated.
            writeJson(exchange, 401, error("unauthorized: unknown control-plane credential"));
            return null;
        }
        log.warn("control-plane request rejected from {}: {} requires the control-plane credential",
            exchange.getRemoteAddress(), exchange.getRequestURI().getPath());
        writeJson(exchange, 401, error("unauthorized: the agent/session control plane requires "
            + "Authorization: Bearer <" + ADMIN_TOKEN_PROPERTY + "> or a credential bound in "
            + org.apache.eventmesh.runtime.security.gate.StaticIdentityResolver.IDENTITIES_PROPERTY));
        return null;
    }

    /**
     * #5454/#5480: a session may only be read, written or torn down by one of its participants
     * ({@code clientId} / {@code agentId} from the session record). Holding a valid control-plane
     * credential is not enough — otherwise any caller could replay another party's persisted
     * session chunks or inject into its stream.
     *
     * <p>#5480 mode-2 keys are capabilities, not owned sessions. A mode-2 pub/sub key is never opened
     * through the matchmaker, and its publisher and subscriber are deliberately different
     * principals, so ownership cannot be derived from the first caller — recording one would lock
     * the legitimate counterparty out. Any authenticated control-plane caller that knows the key may
     * use it, nothing is persisted, and the key must therefore be unguessable
     * ({@link #isMode2SessionKey}). Mode-1 paths (stream/close) keep #5454's strict 404.</p>
     *
     * @return true when the caller may proceed; otherwise the response has been written
     */
    private boolean verifySessionParticipant(HttpExchange exchange, GateTarget target, String sessionId)
        throws IOException {
        String caller = target.identityClientId();
        String claimed = participantOf(exchange, target);
        // #5480: a bound credential *is* its principal — declaring a different id in the body or
        // query is a spoof attempt on every session path, mode 1 and mode 2 alike.
        if (caller != null && !caller.isEmpty() && claimed != null && !claimed.equals(caller)) {
            log.warn("SECURITY: credential bound to {} claimed participant {} on session {}",
                caller, claimed, sessionId);
            writeJson(exchange, 403, error("participant identity does not match authenticated credential"));
            return false;
        }
        org.apache.eventmesh.runtime.session.SessionRegistry.SessionMeta meta = sessionMeta(sessionId);
        if (meta == null) {
            String path = exchange.getRequestURI().getPath();
            if (path.startsWith("/session/publish/") || path.startsWith("/session/subscribe/")) {
                if (!isMode2SessionKey(sessionId)) {
                    writeJson(exchange, 400, error("mode-2 session key must be 16-128 characters of "
                        + "[A-Za-z0-9._-], starting with a letter or digit"));
                    return false;
                }
                // Capability semantics: the key is the shared secret between the two parties, so no
                // owner is recorded and nothing is written to the session store.
                return true;
            }
            writeJson(exchange, 404, error("no such session"));
            return false;
        }
        if (caller == null || caller.isEmpty()) {
            // #5454 invariant: an admin (unbound) credential is still not a free pass — it may
            // only act on behalf of a participant asserted in the body/query, exactly like the
            // legacy admin path. A bound credential never reaches this branch.
            caller = target.isAdmin ? claimed : null;
            if (caller == null) {
                writeJson(exchange, 400, error("missing participant: supply clientId or agentId"));
                return false;
            }
        }
        if (!caller.equals(meta.getClientId()) && !caller.equals(meta.getAgentId())) {
            log.warn("control-plane request rejected: {} is not a participant of session {}", caller, sessionId);
            writeJson(exchange, 403, error("not a participant of session " + sessionId));
            return false;
        }
        return true;
    }

    /**
     * #5480: a mode-2 session key doubles as the shared secret between its publisher and
     * subscriber, and it is also a segment of the lite topic name — so it must be unguessable and
     * free of path characters: 16-128 characters from {@code [A-Za-z0-9._-]}, starting with a letter
     * or digit.
     */
    private static boolean isMode2SessionKey(String sessionId) {
        return sessionId != null && MODE2_SESSION_KEY.matcher(sessionId).matches();
    }

    /** The participant the caller claims to be: body {@code clientId}/{@code agentId}/{@code participantId}, else query. */
    private static String participantOf(HttpExchange exchange, GateTarget target) {
        JsonNode json = target.json();
        if (json != null) {
            for (String field : new String[] {"clientId", "agentId", "participantId"}) {
                String v = text(json, field);
                if (v != null) {
                    return v;
                }
            }
        }
        for (String field : new String[] {"clientId", "agentId", "participantId"}) {
            String v = param(exchange.getRequestURI(), field);
            if (v != null) {
                return v;
            }
        }
        return null;
    }

    private org.apache.eventmesh.runtime.session.SessionRegistry.SessionMeta sessionMeta(String sessionId) {
        if (sessionRouter != null) {
            return sessionRouter.sessionOf(sessionId);
        }
        return matchmaker == null ? null : matchmaker.sessionOf(sessionId);
    }

    /** Identity from the query string ({@code topic} / {@code clientId}). */
    private GateTarget queryTarget(HttpExchange exchange) {
        return GateTarget.of(param(exchange.getRequestURI(), "topic"), param(exchange.getRequestURI(), "clientId"));
    }

    /** Identity from the JSON body ({@code topic} / {@code clientId}). */
    private GateTarget jsonBodyTarget(HttpExchange exchange) throws IOException {
        byte[] body = readAll(exchange);
        JsonNode json;
        try {
            json = body.length == 0 ? mapper.createObjectNode() : mapper.readTree(body);
        } catch (com.fasterxml.jackson.core.JsonProcessingException e) {
            // #5453: a malformed body must still be gated (authentication first) and then answered
            // with the handler's own 400, never with an unhandled 500 from the wrapper.
            json = mapper.createObjectNode();
        }
        return new GateTarget(text(json, "topic"), text(json, "clientId"), body, json, null, null);
    }

    /** No body identity (session paths carry their session id in the path; #5454 adds the admin policy). */
    private GateTarget pathTarget(HttpExchange exchange) {
        return GateTarget.of(null, null);
    }

    /** Opaque body (legacy bridge, lite publish-bytes): the gate still authenticates the caller. */
    private GateTarget rawBodyTarget(HttpExchange exchange) throws IOException {
        return new GateTarget(param(exchange.getRequestURI(), "topic"), null, readAll(exchange), null, null, null);
    }

    /**
     * Single-event CloudEvents body: build the frame so signature / ACL filters see the real
     * payload. A malformed body yields a null frame — the gate still authenticates, and the
     * handler answers with its own 400 (including the A2A class-confusion hint).
     */
    private GateTarget publishFrameTarget(HttpExchange exchange) throws IOException {
        String topic = param(exchange.getRequestURI(), "topic");
        byte[] body = readAll(exchange);
        EventMeshFrame frame = null;
        try {
            frame = FrameAdaptors.get("cloudevents").toFrame(new ByteTransport(body));
        } catch (RuntimeException | org.apache.eventmesh.protocol.api.exception.ProtocolHandleException ignored) {
            // malformed body — the handler reports it
        }
        return new GateTarget(topic, null, body, null, frame, null);
    }

    /** Batch CloudEvents array: every element is gated exactly like a single publish. */
    private GateTarget publishBatchTarget(HttpExchange exchange) throws IOException {
        String topic = param(exchange.getRequestURI(), "topic");
        byte[] body = readAll(exchange);
        List<EventMeshFrame> frames = null;
        try {
            JsonNode node = mapper.readTree(body);
            if (node.isArray()) {
                // #5458: a batch is bounded on three axes — total body (readBounded), element
                // count, and the size of each individual element.
                if (node.size() > MAX_BATCH_ELEMENTS) {
                    throw new BoundedBodyReader.RequestBodyException(413,
                        "too many events in one batch (max " + MAX_BATCH_ELEMENTS + ")");
                }
                frames = new java.util.ArrayList<>(node.size());
                for (JsonNode el : node) {
                    byte[] encoded = mapper.writeValueAsBytes(el);
                    if (encoded.length > MAX_MESSAGE_SIZE) {
                        throw new BoundedBodyReader.RequestBodyException(413,
                            "event too large (max " + MAX_MESSAGE_SIZE + " bytes)");
                    }
                    frames.add(FrameAdaptors.get("cloudevents").toFrame(new ByteTransport(encoded)));
                }
            }
        } catch (BoundedBodyReader.RequestBodyException e) {
            throw e;
        } catch (RuntimeException | org.apache.eventmesh.protocol.api.exception.ProtocolHandleException
            | com.fasterxml.jackson.core.JsonProcessingException ignored) {
            // malformed body — the handler reports it
        }
        return new GateTarget(topic, null, body, null, null, frames);
    }

    /**
     * #5453: {@code POST /internal/forward} is not a data-plane endpoint — it authenticates with
     * the internal token, which is now mandatory (fail closed with 503 when unset) and compared in
     * constant time.
     */
    private HttpHandler internalForwardHandler() {
        return exchange -> {
            if (!"POST".equals(exchange.getRequestMethod())) {
                writeJson(exchange, 405, error("method not allowed"));
                return;
            }
            // #5458: the forwarding envelope carries a base64 frame, so it gets the same bounded
            // read and in-flight reservation as any other body.
            if (!tryReserveBytes(MAX_MESSAGE_SIZE)) {
                writeJson(exchange, 503, error("server busy: too many request bytes in flight"));
                return;
            }
            String token = internalToken;
            if (token == null || token.isEmpty()) {
                writeJson(exchange, 503, error("internal forwarding is fail-closed: set -D"
                    + INTERNAL_TOKEN_PROPERTY + "=<secret> to enable cross-instance forwarding"));
                return;
            }
            String header = exchange.getRequestHeaders().getFirst("Authorization");
            if (!constantTimeEquals("Bearer " + token, header)) {
                log.warn("internal forward rejected from {}: bad or missing internal token",
                    exchange.getRemoteAddress());
                writeJson(exchange, 401, error("unauthorized"));
                return;
            }
            try {
                internalForward(exchange);
            } catch (BoundedBodyReader.RequestBodyException e) {
                writeJson(exchange, e.status(), error(e.getMessage()));
            } finally {
                releaseBytes(MAX_MESSAGE_SIZE);
            }
        };
    }

    /** Length-independent, content constant-time comparison (#5446 pattern). */
    private static boolean constantTimeEquals(String expected, String actual) {
        if (actual == null) {
            return false;
        }
        return java.security.MessageDigest.isEqual(
            expected.getBytes(StandardCharsets.UTF_8), actual.getBytes(StandardCharsets.UTF_8));
    }

    /**
     * Infer the #5304 operation from the request path so the gate / ACL match per action.
     */
    private org.apache.eventmesh.runtime.security.gate.RequestContext.Operation inferOperation(HttpExchange exchange) {
        String path = exchange.getRequestURI().getPath();
        if (path.startsWith("/events/publish") || path.startsWith("/events/lite/publish")
                || path.startsWith("/events/reply") || path.startsWith("/eventmesh/publish")) {
            return org.apache.eventmesh.runtime.security.gate.RequestContext.Operation.PUBLISH;
        }
        if (path.startsWith("/events/poll") || path.startsWith("/events/subscribe")
                || path.startsWith("/events/unsubscribe") || path.startsWith("/events/stream")
                || path.startsWith("/events/lite/poll")
                || path.startsWith("/eventmesh/subscribe") || path.startsWith("/eventmesh/unsubscribe")) {
            return org.apache.eventmesh.runtime.security.gate.RequestContext.Operation.SUBSCRIBE;
        }
        if (path.startsWith("/events/ack")) {
            return org.apache.eventmesh.runtime.security.gate.RequestContext.Operation.ACK;
        }
        if (path.startsWith("/agent/") || path.startsWith("/session/")) {
            return org.apache.eventmesh.runtime.security.gate.RequestContext.Operation.ADMIN;
        }
        return org.apache.eventmesh.runtime.security.gate.RequestContext.Operation.PUBLISH;
    }

    /**
     * Map a gate operation onto the ACL rule action for the legacy {@code filterChain} path
     * (#5457) — the gate path gets it from {@code RequestContext.aclAction()}.
     */
    private static org.apache.eventmesh.runtime.security.AclRule.Action aclActionFor(
        org.apache.eventmesh.runtime.security.gate.RequestContext.Operation operation) {
        switch (operation) {
            case PUBLISH:
                return org.apache.eventmesh.runtime.security.AclRule.Action.PUBLISH;
            case SUBSCRIBE:
            case ACK:
                return org.apache.eventmesh.runtime.security.AclRule.Action.SUBSCRIBE;
            case A2A:
                return org.apache.eventmesh.runtime.security.AclRule.Action.REQUEST;
            case ADMIN:
                return org.apache.eventmesh.runtime.security.AclRule.Action.ADMIN;
            case CONNECTOR:
            default:
                return org.apache.eventmesh.runtime.security.AclRule.Action.CONNECTOR;
        }
    }

    /**
     * Run the security gate / filter chain (if configured) for any request. Returns true if allowed,
     * false if already rejected (response written).
     *
     * <p>#5453: called exactly once per request, from the registration wrapper — never from a
     * handler — so no endpoint can serve traffic without an authorization decision.</p>
     */
    private boolean checkSecurity(HttpExchange exchange, GateTarget target, EventMeshFrame frame)
        throws IOException {
        String credential = exchange.getRequestHeaders().getFirst("Authorization");
        String claimedTenant = frame == null ? null : frame.attributes().get("emtenantid");
        String claimedClient = target.clientId;

        // #5455: the principal / quota key come from the credential, never from the request.
        org.apache.eventmesh.runtime.security.gate.IdentityResolver.Identity identity =
            identityResolver == null ? null : identityResolver.resolve(credential);
        if (identityResolver != null && identity == null) {
            // An identity map is configured, so an unbound credential is not authenticated at all.
            log.warn("SECURITY: unbound credential from {} on {}", exchange.getRemoteAddress(),
                exchange.getRequestURI().getPath());
            writeJson(exchange, 401, error("unknown credential"));
            return false;
        }
        if (identity != null) {
            if (claimedTenant != null && !claimedTenant.equals(identity.tenantId())) {
                log.warn("SECURITY: credential bound to tenant {} presented emtenantid={} on {} from {}",
                    identity.tenantId(), claimedTenant, exchange.getRequestURI().getPath(),
                    exchange.getRemoteAddress());
                writeJson(exchange, 403, error("emtenantid does not match the authenticated tenant"));
                return false;
            }
            if (claimedClient != null && identity.clientId() != null && !claimedClient.equals(identity.clientId())) {
                log.warn("SECURITY: credential bound to client {} presented clientId={} on {} from {}",
                    identity.clientId(), claimedClient, exchange.getRequestURI().getPath(),
                    exchange.getRemoteAddress());
                writeJson(exchange, 403, error("clientId does not match the authenticated client"));
                return false;
            }
            target.identity = identity;
        }

        // Authorized identity: the credential's, when bound; otherwise the legacy request-derived one.
        String tenant = identity != null ? identity.tenantId() : claimedTenant;
        String clientId = identity != null ? identity.clientId() : claimedClient;

        if (securityGate != null) {
            org.apache.eventmesh.runtime.security.gate.RequestContext.Builder rc =
                org.apache.eventmesh.runtime.security.gate.RequestContext.builder(inferOperation(exchange))
                    .topic(target.topic)
                    .clientId(clientId)
                    .tenantId(tenant)
                    .credential(credential)
                    .remoteAddress(exchange.getRemoteAddress().getAddress().getHostAddress())
                    .source("http")
                    .traceContext(java.util.Collections.emptyMap());
            if (identity != null) {
                // Quota and audit follow the authenticated tenant, never the payload.
                rc.principal(identity.tenantId())
                    .quotaKey(identity.tenantId())
                    .roles(identity.roles())
                    .scopes(identity.scopes());
            }
            RequestContext context = rc.build();
            boolean subscription = context.getOperation() == RequestContext.Operation.SUBSCRIBE;
            org.apache.eventmesh.runtime.security.gate.GateDecision decision = subscription
                ? securityGate.authorizeSubscription(context) : securityGate.check(context, frame);
            if (!decision.isAllowed()) {
                writeJson(exchange, decision.getRejectStatus(), error(decision.getReason()));
                return false;
            }
            if (subscription) {
                target.subscriptionContext = context;
            }
            return true;
        }
        if (filterChain == null) {
            return true;
        }
        // #5457: carry the request action so AclFilter can distinguish publish from subscribe.
        org.apache.eventmesh.runtime.security.FilterContext ctx =
            new org.apache.eventmesh.runtime.security.FilterContext(target.topic, clientId, tenant, credential,
                exchange.getRemoteAddress().getAddress().getHostAddress(),
                aclActionFor(inferOperation(exchange)));
        // For non-publish endpoints there's no EventMeshFrame to check; build a minimal
        // security-check frame so the filter chain has *something* to evaluate. The filters
        // themselves read tenant / credential from the FilterContext, so a frame with empty
        // attributes is sufficient for the auth/acl decision (#5299 sub-PR B).
        org.apache.eventmesh.common.wire.EventMeshFrame stubFrame = frame != null ? frame
            : org.apache.eventmesh.common.wire.EventMeshFrame.event(java.util.Collections.emptyMap(), new byte[0]);
        org.apache.eventmesh.runtime.security.FilterVerdict verdict = filterChain.check(stubFrame, ctx);
        if (!verdict.isAllowed()) {
            writeJson(exchange, verdict.getRejectStatus(), error(verdict.getReason()));
            return false;
        }
        return true;
    }

    // ---- handlers ----

    private void publish(HttpExchange exchange, GateTarget target) throws IOException {
        if (!"POST".equals(exchange.getRequestMethod())) {
            writeJson(exchange, 405, error("method not allowed"));
            return;
        }
        // §13.8.2 / #5458: the size limit is enforced while reading (readBounded), not from the
        // Content-Length header — chunked bodies and lying headers cannot get past it.
        String topic = param(exchange.getRequestURI(), "topic");
        if (topic == null) {
            writeJson(exchange, 400, error("missing query param 'topic'"));
            return;
        }
        // #5485: reject invalid topic segments at the HTTP edge — a 400 JSON instead of the
        // ingress's downstream IllegalArgumentException (which used to drop the connection).
        if (!validIdSegment(topic)) {
            writeJson(exchange, 400, error("invalid topic: " + describeRejected(topic)));
            return;
        }
        byte[] body = target.body();
        // #5453: the registration wrapper already built (and gated) this frame; re-parse only when
        // the body was not parseable, so the caller still gets the specific 400 below.
        EventMeshFrame frame = target.frame;
        if (frame == null) {
            try {
                // Ingress: structured CloudEvents JSON bytes → internal EventMeshFrame.
                // (#5299: runtime no longer touches io.cloudevents.CloudEvent directly on the ingress
                // path; the protocol adaptor owns the conversion.)
                frame = FrameAdaptors.get("cloudevents").toFrame(new ByteTransport(body));
            } catch (RuntimeException | org.apache.eventmesh.protocol.api.exception.ProtocolHandleException e) {
                // #5225 / #5405: an A2A JSON-RPC body posted here is the most common class confusion —
                // point the caller at the gateway endpoints instead of an opaque transform error.
                if (looksLikeA2aJsonRpc(body)) {
                    writeJson(exchange, 400, error(
                        "this endpoint accepts CloudEvents JSON, not A2A JSON-RPC; post A2A task "
                        + "requests to the A2A gateway instead (POST /a2a/tasks on the a2a port, "
                        + "default 10108, enabled via -Deventmesh.a2a.enabled=true)"));
                    return;
                }
                writeJson(exchange, 400, error("invalid CloudEvent: " + e.getMessage()));
                return;
            }
        }
        try {
            ingress.publish(topic, frame).get(10, TimeUnit.SECONDS);
            writeJson(exchange, 202, ack("accepted"));
        } catch (Exception e) {
            // §6.6: a RateLimitedException (per-topic token bucket exhausted) is a 429, not a 500 —
            // lets clients distinguish "slow down, retry" from a genuine server fault. The future
            // wraps it in ExecutionException, so unwrap the cause chain.
            if (isRateLimited(e)) {
                writeJson(exchange, 429, error("rate limited: " + e.getMessage()));
            } else {
                writeJson(exchange, 500, error("publish failed: " + e.getMessage()));
            }
        }
    }

    /** Batch publish (§13.7.3): body is a CloudEvent JSON array → 202 Accepted. */
    private void publishBatch(HttpExchange exchange, GateTarget target) throws IOException {
        if (!"POST".equals(exchange.getRequestMethod())) {
            writeJson(exchange, 405, error("method not allowed"));
            return;
        }
        String topic = param(exchange.getRequestURI(), "topic");
        if (topic == null) {
            writeJson(exchange, 400, error("missing query param 'topic'"));
            return;
        }
        // #5485: same id-segment rules the ingress enforces — reject at the HTTP edge so the
        // error is a 400 JSON, not a half-accepted batch or a poisoned RocksDB key.
        if (!validIdSegment(topic)) {
            writeJson(exchange, 400, error("invalid topic: " + describeRejected(topic)));
            return;
        }
        try {
            // #5453: the wrapper already parsed (and gated) every element with the same ACL /
            // signature / quota checks the single-event path applies; reuse those frames.
            List<EventMeshFrame> frames = target.frames;
            if (frames == null) {
                JsonNode node = mapper.readTree(target.body());
                if (!node.isArray()) {
                    writeJson(exchange, 400, error("expected a CloudEvent JSON array"));
                    return;
                }
                // Batch ingress: each element is a CloudEvents-JSON object → internal EventMeshFrame.
                // (#5299)
                frames = new java.util.ArrayList<>(node.size());
                for (JsonNode el : node) {
                    frames.add(FrameAdaptors.get("cloudevents")
                        .toFrame(new ByteTransport(mapper.writeValueAsBytes(el))));
                }
            }
            // #5485: per-event results — a single failure must surface which elements failed
            // (docs/feature/client-java.md: partial batch failure answers 502 with results).
            java.util.List<String> results = ingress.publishBatchFramesDetailed(topic, frames)
                .get(30, TimeUnit.SECONDS);
            boolean anyFailure = false;
            for (String r : results) {
                if (r != null) {
                    anyFailure = true;
                    break;
                }
            }
            if (!anyFailure) {
                writeJson(exchange, 202, ack("accepted"));
                return;
            }
            Map<String, Object> out = new HashMap<>();
            out.put("error", "batch publish failed for " + countFailures(results) + " of "
                + results.size() + " events");
            // One entry per event, in request order: null = accepted, otherwise the failure.
            // The event's id is echoed so the client knows exactly which ids to retry.
            List<Object> perEvent = new java.util.ArrayList<>(results.size());
            for (int i = 0; i < results.size(); i++) {
                Map<String, Object> entry = new HashMap<>();
                entry.put("index", i);
                if (i < frames.size()) {
                    String id = frames.get(i).attributes().get("id");
                    if (id != null) {
                        entry.put("id", id);
                    }
                }
                entry.put("accepted", results.get(i) == null);
                if (results.get(i) != null) {
                    entry.put("error", results.get(i));
                }
                perEvent.add(entry);
            }
            out.put("results", perEvent);
            writeJson(exchange, 502, out);
        } catch (Exception e) {
            if (isRateLimited(e)) {
                writeJson(exchange, 429, error("rate limited: " + e.getMessage()));
            } else {
                writeJson(exchange, 500, error("batch publish failed: " + e.getMessage()));
            }
        }
    }

    private static int countFailures(List<String> results) {
        int n = 0;
        for (String r : results) {
            if (r != null) {
                n++;
            }
        }
        return n;
    }

    private record SubscriptionKey(String quotaKey, String topic, String clientId) {
    }

    private static final class Registration {
        private final QuotaHandle slot;
        private final DistributionMode mode;
        private String id;

        Registration(QuotaHandle slot, DistributionMode mode) {
            this.slot = slot;
            this.mode = mode;
        }
    }

    private String subscribeWithCapacity(GateTarget target, List<String> topics, String clientId, DistributionMode mode) {
        if (clientId == null || clientId.isBlank()) {
            throw new IllegalArgumentException("missing clientId");
        }
        RequestContext context = target.subscriptionContext;
        if (context == null) {
            String id = null;
            for (String topic : topics) {
                id = ingress.subscribe(topic, clientId, mode, null);
            }
            return id;
        }
        var manager = ingress.getSubscriptionManager();
        ReentrantLock registrationLock = registrationLock(clientId);
        registrationLock.lock();
        try {
            Map<SubscriptionKey, Registration> pending = new LinkedHashMap<>();
            String id = null;
            try {
                for (String topic : topics) {
                    SubscriptionKey key = new SubscriptionKey(context.getQuotaKey(), topic, clientId);
                    Registration previous = registrations.get(key);
                    if (previous != null && previous.mode == mode && manager.heartbeat(previous.id)) {
                        id = previous.id;
                    } else if (!pending.containsKey(key)) {
                        QuotaHandle slot = previous == null ? securityGate.reserveSubscription(context) : previous.slot;
                        pending.put(key, new Registration(slot, mode));
                    }
                }
                for (var entry : pending.entrySet()) {
                    SubscriptionKey key = entry.getKey();
                    Registration next = entry.getValue();
                    next.id = ingress.subscribe(key.topic(), clientId, mode, null, () -> releaseRegistration(key, next));
                    id = next.id;
                }
            } catch (RuntimeException failure) {
                pending.forEach((key, next) -> rollbackRegistration(key, next, failure));
                throw failure;
            }
            pending.forEach((key, next) -> {
                Registration previous = registrations.put(key, next);
                if (previous != null) {
                    manager.unsubscribe(previous.id);
                }
            });
            return id;
        } finally {
            registrationLock.unlock();
        }
    }

    private void releaseRegistration(SubscriptionKey key, Registration next) {
        ReentrantLock lock = registrationLock(key.clientId());
        lock.lock();
        try {
            if (registrations.remove(key, next)) {
                next.slot.close();
            }
        } finally {
            lock.unlock();
        }
    }

    private void rollbackRegistration(SubscriptionKey key, Registration next, RuntimeException failure) {
        Registration previous = registrations.get(key);
        if (previous == null) {
            next.slot.close();
        }
        if (next.id != null) {
            try {
                if (previous == null) {
                    ingress.unsubscribe(next.id);
                } else {
                    ingress.getSubscriptionManager().unsubscribe(next.id);
                }
            } catch (RuntimeException cleanupFailure) {
                failure.addSuppressed(cleanupFailure);
            }
        }
    }

    private ReentrantLock registrationLock(String clientId) {
        return registrationLocks[Math.floorMod(clientId.hashCode(), registrationLocks.length)];
    }

    private void subscribe(HttpExchange exchange, GateTarget target) throws IOException {
        if (!"POST".equals(exchange.getRequestMethod())) {
            writeJson(exchange, 405, error("method not allowed"));
            return;
        }
        JsonNode body = target.json();
        // #5455: fall back to the client the credential is bound to; a claimed clientId that
        // disagrees with it was already rejected by the gate.
        String clientId = text(body, "clientId") != null ? text(body, "clientId") : target.identityClientId();
        String topic = text(body, "topic");
        String modeName = text(body, "mode");
        if (clientId == null || topic == null || modeName == null) {
            writeJson(exchange, 400, error("missing clientId/topic/mode"));
            return;
        }
        // #5485: validate topic/clientId at the edge (the ingress has the same rules — this
        // makes the rejection a 400 JSON instead of a downstream exception), and resolve the
        // mode without valueOf so an unknown value answers 400 instead of dropping the
        // connection (IllegalArgumentException used to escape to the JDK server).
        if (!validIdSegment(topic)) {
            writeJson(exchange, 400, error("invalid topic: " + describeRejected(topic)));
            return;
        }
        if (!validIdSegment(clientId)) {
            writeJson(exchange, 400, error("invalid clientId: " + describeRejected(clientId)));
            return;
        }
        DistributionMode mode = resolveMode(modeName);
        if (mode == null) {
            writeJson(exchange, 400, error("unknown mode '" + modeName
                + "': expected BROADCAST or LOAD_BALANCE"));
            return;
        }
        String subId = subscribeWithCapacity(target, List.of(topic), clientId, mode);
        Map<String, String> out = new HashMap<>();
        out.put("subscriptionId", subId);
        // Return the instance the subscriber should pin its subsequent polls to (load balancing, §3.4).
        // Empty when no advertised address is configured → SDK keeps using its original baseUrl.
        out.put("instanceUrl", selfInstanceUrl());
        writeJson(exchange, 200, out);
    }

    /**
     * {@code POST /events/unsubscribe} body {@code {clientId, topic?}}:
     * <ul>
     *   <li>{@code topic} present → remove that one topic's subscription for the client (keep others);</li>
     *   <li>{@code topic} absent → remove ALL the client's subscriptions.</li>
     * </ul>
     * Returns {@code {removed: true|false}}.
     */
    private void unsubscribe(HttpExchange exchange, GateTarget target) throws IOException {
        if (!"POST".equals(exchange.getRequestMethod())) {
            writeJson(exchange, 405, error("method not allowed"));
            return;
        }
        JsonNode body = target.json();
        String clientId = text(body, "clientId") != null ? text(body, "clientId") : target.identityClientId();
        String topic = text(body, "topic");
        if (clientId == null) {
            writeJson(exchange, 400, error("missing clientId"));
            return;
        }
        Map<String, Object> out = new HashMap<>();
        ReentrantLock lock = registrationLock(clientId);
        lock.lock();
        try {
            if (topic != null) {
                out.put("removed", ingress.unsubscribe(topic, clientId));
            } else {
                out.put("removed", ingress.unsubscribeByClient(clientId) > 0);
            }
        } finally {
            lock.unlock();
        }
        writeJson(exchange, 200, out);
    }

    /**
     * #5376: receiving side of cross-instance forwarding. A partition-owning peer POSTs
     * {@code {"clientId":..,"topic":..,"frameB64":..}}; we decode the frame and deliver through
     * the local reliable path (same as a local poll dispatch), so ACK/redelivery semantics are
     * identical for forwarded and local deliveries.
     *
     * <p>#5453: the internal token is mandatory (see {@link #internalForwardHandler()}) and an
     * unknown {@code clientId} is answered with 404 instead of silently creating a buffer for it.</p>
     */
    private void internalForward(HttpExchange exchange) throws IOException {
        byte[] raw = readAll(exchange);
        JsonNode body = raw.length == 0 ? mapper.createObjectNode() : mapper.readTree(raw);
        String clientId = text(body, "clientId");
        String topic = text(body, "topic");
        String frameB64 = text(body, "frameB64");
        if (clientId == null || topic == null || frameB64 == null) {
            writeJson(exchange, 400, error("missing clientId/topic/frameB64"));
            return;
        }
        try {
            byte[] frameBytes = java.util.Base64.getDecoder().decode(frameB64);
            org.apache.eventmesh.common.wire.EventMeshFrame frame =
                org.apache.eventmesh.common.wire.EventMeshFrame.decode(frameBytes);
            boolean waitForAck = Boolean.parseBoolean(exchange.getRequestHeaders().getFirst("X-EventMesh-Wait-For-Ack"));
            String deliveryId = exchange.getRequestHeaders().getFirst("X-EventMesh-Delivery-Id");
            if (waitForAck) {
                var receipt = new java.util.concurrent.CompletableFuture<Boolean>();
                if (!ingress.deliverLocal(topic, clientId, frame, () -> receipt.complete(true))) {
                    writeJson(exchange, 404, error("no such client"));
                    return;
                }
                receipt.completeOnTimeout(false, 30, TimeUnit.SECONDS).thenAcceptAsync(acked -> {
                    try {
                        if (acked) {
                            exchange.getResponseHeaders().set("X-EventMesh-Acked", "true");
                            writeJson(exchange, 200, ack("acked"));
                        } else {
                            writeJson(exchange, 504, error("subscriber ACK timed out"));
                        }
                    } catch (IOException closed) {
                        exchange.close();
                    }
                }, Thread::startVirtualThread);
            } else if (deliveryId != null) {
                if (!deliveryId.matches("out-(d-[0-9a-f]+-[0-9a-f]+-[0-9]+|v1-[0-9a-f]{32})")) {
                    writeJson(exchange, 400, error("invalid handoff id"));
                    return;
                }
                try {
                    if (!ingress.acceptForward(topic, clientId, frame, deliveryId)) {
                        writeJson(exchange, 404, error("no such subscription"));
                        return;
                    }
                } catch (IllegalStateException failure) {
                    log.warn("Cannot persist handoff {}", deliveryId, failure);
                    writeJson(exchange, 503, error("handoff persistence unavailable"));
                    return;
                }
                exchange.getResponseHeaders().set("X-EventMesh-Accepted", deliveryId);
                writeJson(exchange, 200, ack("accepted"));
            } else if (ingress.deliverLocal(topic, clientId, frame)) {
                writeJson(exchange, 200, ack("forwarded"));
            } else {
                writeJson(exchange, 404, error("no such client"));
            }
        } catch (IllegalArgumentException e) {
            writeJson(exchange, 400, error("bad frame encoding: " + e.getMessage()));
        }
    }

    private void ack(HttpExchange exchange, GateTarget target) throws IOException {
        if (!"POST".equals(exchange.getRequestMethod())) {
            writeJson(exchange, 405, error("method not allowed"));
            return;
        }
        JsonNode body = target.json();
        String deliveryId = text(body, "deliveryId");
        String clientId = text(body, "clientId") != null ? text(body, "clientId") : target.identityClientId();
        if (deliveryId == null) {
            writeJson(exchange, 400, error("missing deliveryId"));
            return;
        }
        if (clientId == null) {
            // #5453: without the acknowledging client we cannot tell whose delivery this is.
            writeJson(exchange, 400, error("missing clientId"));
            return;
        }
        // #5453: a delivery may only be completed by the client it was dispatched to. Completing
        // a foreign delivery advanced that subscriber's offset and lost the message for its owner.
        String owner = ingress.deliveryOwner(deliveryId);
        if (owner != null && !owner.equals(clientId)) {
            log.warn("ack rejected: delivery {} belongs to another client (caller={})", deliveryId, clientId);
            writeJson(exchange, 403, error("delivery does not belong to client " + clientId));
            return;
        }
        try {
            if (ingress.ack(deliveryId)) {
                writeJson(exchange, 200, ack("acked"));
            } else if (ingress.deliveryOwner(deliveryId) != null) {
                writeJson(exchange, 503, error("delivery still pending, retry ACK"));
            } else {
                writeJson(exchange, 404, error("unknown deliveryId"));
            }
        } catch (StaleOwnerException e) {
            // #5432: the reliability layer rejected the ACK because this instance was fenced off
            // the delivery's partition. Letting the exception escape the handler left the client
            // with a closed connection and no response at all, and the retry was then answered
            // with "unknown deliveryId" — the subscriber could neither learn what happened nor
            // recover. Report it explicitly: the delivery is dropped here and the broker
            // redelivers to the new owner (POP invisibleTime), so a retry is safe.
            log.warn("ack rejected: delivery={} fenced on {}#{}", deliveryId, e.topic(), e.partition());
            writeJson(exchange, 409, error("delivery fenced: partition ownership moved on " + e.topic()
                + "#" + e.partition() + "; the broker redelivers to the new owner, retry the delivery"));
        }
    }

    private static Map<String, Object> ack(String msg) {
        return HttpJson.ack(msg);
    }

    private void poll(HttpExchange exchange, GateTarget target) throws IOException {
        if (!"GET".equals(exchange.getRequestMethod())) {
            writeJson(exchange, 405, error("method not allowed"));
            return;
        }
        String clientId = param(exchange.getRequestURI(), "clientId") != null
            ? param(exchange.getRequestURI(), "clientId") : target.identityClientId();
        if (clientId == null) {
            writeJson(exchange, 400, error("missing clientId"));
            return;
        }
        int max = intParam(exchange.getRequestURI(), "max", 100);
        long timeoutMs = longParam(exchange.getRequestURI(), "timeoutMs", 1000L);
        List<BufferedEvent> events = ingress.poll(clientId, max, timeoutMs);

        // Each entry is {deliveryId, event:<structured CloudEvent JSON>}.
        List<ObjectNode> out = new java.util.ArrayList<>(events.size());
        for (BufferedEvent be : events) {
            // Egress: push buffer carries Frame; serialize as CloudEvents-JSON via the FrameAdaptor SPI.
            byte[] serialized = org.apache.eventmesh.protocol.api.FrameAdaptors.toCloudEventsJson(be.getEvent());
            ObjectNode entry = mapper.createObjectNode();
            entry.put("deliveryId", be.getDeliveryId());
            entry.put("topic", ingress.dispatcher().topicOf(be.getDeliveryId()));
            entry.set("event", mapper.readTree(serialized));
            out.add(entry);
        }
        writeJson(exchange, 200, mapper.createArrayNode().addAll(out));
    }

    private void metrics(HttpExchange exchange) throws IOException {
        Map<String, Object> out = new LinkedHashMap<>();
        out.put("publishCount", admin.metrics().getPublishCount());
        out.put("publishFailed", admin.metrics().getPublishFailed());
        out.put("rateLimited", admin.metrics().getRateLimited());
        out.put("eventsDispatched", admin.metrics().getEventsDispatched());
        out.put("ackCount", admin.metrics().getAckCount());
        out.put("redeliveries", admin.metrics().getRedeliveries());
        out.put("dlqCount", admin.metrics().getDlqCount());
        out.put("pendingDeliveries", admin.pendingDeliveries());
        writeJson(exchange, 200, out);
    }

    private void request(HttpExchange exchange, GateTarget target) throws IOException {
        // §17 blocking request-reply: body = CloudEvent; reply returned as the response body.
        if (!"POST".equals(exchange.getRequestMethod())) {
            writeJson(exchange, 405, error("method not allowed"));
            return;
        }
        String topic = param(exchange.getRequestURI(), "topic");
        long timeout = longParam(exchange.getRequestURI(), "timeoutMs", 30_000L);
        try {
            // Ingress: structured CloudEvents JSON body → internal EventMeshFrame. (#5299)
            EventMeshFrame event = target.frame;
            if (event == null) {
                event = FrameAdaptors.get("cloudevents").toFrame(new ByteTransport(target.body()));
            }
            // request-reply: send Frame in, get Frame back, then serialize to CloudEvents JSON
            // for the response body via the egress adapter.
            EventMeshFrame reply = ingress.requestFrame(topic, event, timeout);
            byte[] replyBytes = FrameAdaptors.toCloudEventsJson(reply);
            exchange.getResponseHeaders().add("Content-Type", "application/cloudevents+json");
            exchange.sendResponseHeaders(200, replyBytes.length);
            try (OutputStream os = exchange.getResponseBody()) {
                os.write(replyBytes);
            }
        } catch (Exception e) {
            writeJson(exchange, 504, error("request timeout/error: " + e.getMessage()));
        }
    }

    private void reply(HttpExchange exchange, GateTarget target) throws IOException {
        if (!"POST".equals(exchange.getRequestMethod())) {
            writeJson(exchange, 405, error("method not allowed"));
            return;
        }
        try {
            JsonNode body = target.json();
            String corrId = text(body, "correlationId");
            // Ingress: CloudEvents JSON → internal EventMeshFrame. (#5299)
            EventMeshFrame replyEvent = FrameAdaptors.get("cloudevents")
                .toFrame(new ByteTransport(mapper.writeValueAsBytes(body.get("event"))));
            // §17.6 reply routing (sticky model - no cross-instance forwarding).
            // Cross-instance reply forwarding is REMOVED with the forward path: the client posts
            // the reply to the instance it sent the request to (pinned via instanceUrl); a reply
            // landing on the wrong instance 404s (unknown correlationId) and the caller retries
            // on the correct instance.
            writeJson(exchange, ingress.replyFrame(corrId, replyEvent) ? 200 : 404, ack("ok"));
        } catch (Exception e) {
            writeJson(exchange, 500, error("reply error: " + e.getMessage()));
        }
    }

    private void stream(HttpExchange exchange, GateTarget target) throws IOException {
        // SSE: hold the response open and pump buffered events to the client (§5). Blocks this
        // thread until the client disconnects; Java-21 virtual threads (Phase 7) will make this cheap.
        if (!"GET".equals(exchange.getRequestMethod())) {
            writeJson(exchange, 405, error("method not allowed"));
            return;
        }
        String clientId = param(exchange.getRequestURI(), "clientId") != null
            ? param(exchange.getRequestURI(), "clientId") : target.identityClientId();
        if (clientId == null) {
            writeJson(exchange, 400, error("missing clientId"));
            return;
        }
        try (QuotaHandle connection = target.subscriptionContext == null ? null
                : securityGate.reserveConnection(target.subscriptionContext)) {
            pumpStream(exchange, clientId);
        }
    }

    private void pumpStream(HttpExchange exchange, String clientId) throws IOException {
        exchange.getResponseHeaders().add("Content-Type", "text/event-stream");
        exchange.getResponseHeaders().add("Cache-Control", "no-cache");
        exchange.sendResponseHeaders(200, 0);
        OutputStream out = exchange.getResponseBody();
        org.apache.eventmesh.runtime.push.SseConnection conn = new org.apache.eventmesh.runtime.push.SseConnection(out);
        org.apache.eventmesh.runtime.push.ConnectionPushPump pump =
            new org.apache.eventmesh.runtime.push.ConnectionPushPump(ingress.getPushService(), clientId, conn);
        long lastWrite = System.nanoTime();
        try {
            while (conn.isOpen()) {
                if (pump.pumpOnce(100) > 0) {
                    lastWrite = System.nanoTime();
                } else if (System.nanoTime() - lastWrite >= TimeUnit.SECONDS.toNanos(10)) {
                    out.write(": keepalive\n\n".getBytes(StandardCharsets.UTF_8));
                    out.flush();
                    lastWrite = System.nanoTime();
                }
                Thread.sleep(20);
            }
        } catch (IOException disconnected) {
            log.debug("SSE stream closed for {}: {}", clientId, disconnected.toString());
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
        } finally {
            conn.close();
            exchange.close();
        }
    }

    private void writeSse(OutputStream out, org.apache.eventmesh.common.stream.StreamChunk chunk) throws IOException {
        String json = mapper.writeValueAsString(chunk);
        out.write(("data: " + json + "\n\n").getBytes(StandardCharsets.UTF_8));
        out.flush();
    }

    // ---- lite topic handlers (RIP-83, 5.x-only) ----

    /** {@code POST /events/lite/create?topic=<parent>&lite=<lite>} — ensure parent is lite-capable + declare lite sub-topic. */
    private void liteCreate(HttpExchange exchange, GateTarget target) throws IOException {
        if (!"POST".equals(exchange.getRequestMethod())) {
            writeJson(exchange, 405, error("method not allowed"));
            return;
        }
        if (!ingress.isLiteCapable()) {
            writeJson(exchange, 501, error("storage does not support lite topic (needs rocketmq5)"));
            return;
        }
        String parent = param(exchange.getRequestURI(), "topic");
        String lite = param(exchange.getRequestURI(), "lite");
        if (parent == null || lite == null) {
            writeJson(exchange, 400, error("missing query param 'topic' and/or 'lite'"));
            return;
        }
        try {
            target.body(); // drain any body
            int qc = intParam(exchange.getRequestURI(), "queueCount", 4);
            if (qc == 4) {
                ingress.createLiteTopic(parent, lite);
            } else {
                ingress.createLiteTopic(parent, lite, qc);
            }
            writeJson(exchange, 200, ack("created"));
        } catch (Exception e) {
            writeJson(exchange, 500, error("create lite topic failed: " + e.getMessage()));
        }
    }

    /** {@code POST /events/lite/publish?topic=<parent>&lite=<lite>} body=structured CloudEvent → 202. */
    private void litePublish(HttpExchange exchange, GateTarget target) throws IOException {
        if (!"POST".equals(exchange.getRequestMethod())) {
            writeJson(exchange, 405, error("method not allowed"));
            return;
        }
        if (!ingress.isLiteCapable()) {
            writeJson(exchange, 501, error("storage does not support lite topic (needs rocketmq5)"));
            return;
        }
        String parent = param(exchange.getRequestURI(), "topic");
        String lite = param(exchange.getRequestURI(), "lite");
        if (parent == null || lite == null) {
            writeJson(exchange, 400, error("missing query param 'topic' and/or 'lite'"));
            return;
        }
        try {
            // Ingress: structured CloudEvents JSON body → internal EventMeshFrame. (#5299)
            EventMeshFrame event = target.frame;
            if (event == null) {
                event = FrameAdaptors.get("cloudevents").toFrame(new ByteTransport(target.body()));
            }
            ingress.publishLiteFrame(parent, lite, event).get(10, TimeUnit.SECONDS);
            writeJson(exchange, 202, ack("accepted"));
        } catch (Exception e) {
            writeJson(exchange, 500, error("lite publish failed: " + e.getMessage()));
        }
    }

    /** {@code GET /events/lite/poll?topic=<parent>&lite=<lite>&max=&timeoutMs=} → CloudEvent JSON array from the LMQ. */
    private void litePoll(HttpExchange exchange, GateTarget target) throws IOException {
        if (!"GET".equals(exchange.getRequestMethod())) {
            writeJson(exchange, 405, error("method not allowed"));
            return;
        }
        if (!ingress.isLiteCapable()) {
            writeJson(exchange, 501, error("storage does not support lite topic (needs rocketmq5)"));
            return;
        }
        String parent = param(exchange.getRequestURI(), "topic");
        String lite = param(exchange.getRequestURI(), "lite");
        if (parent == null || lite == null) {
            writeJson(exchange, 400, error("missing query param 'topic' and/or 'lite'"));
            return;
        }
        try {
            int max = intParam(exchange.getRequestURI(), "max", 100);
            long timeoutMs = longParam(exchange.getRequestURI(), "timeoutMs", 1000L);
            // Egress: drain EventMeshFrames from the LMQ, serialize each as CloudEvents JSON
            // via the egress adapter. (#5299)
            List<EventMeshFrame> events = ingress.pollLiteFrames(parent, lite, max, timeoutMs);
            com.fasterxml.jackson.databind.node.ArrayNode arr = mapper.createArrayNode();
            for (EventMeshFrame e : events) {
                arr.add(mapper.readTree(FrameAdaptors.toCloudEventsJson(e)));
            }
            writeJson(exchange, 200, arr);
        } catch (NumberFormatException e) {
            writeJson(exchange, 400, error("invalid max/timeoutMs parameter"));
        } catch (Exception e) {
            writeJson(exchange, 500, error("lite poll failed: " + e.getMessage()));
        }
    }

    /**
     * {@code POST /events/lite/publish-bytes?topic=<parent>&lite=<lite>} — publish a raw byte payload
     * (a {@link org.apache.eventmesh.common.wire.EventMeshFrame}) to a lite topic, bypassing CloudEvents
     * serialization. The request body IS the frame bytes (Content-Type arbitrary). The internal
     * runtime↔agent streaming wire uses this endpoint (§1.3). 202 on success.
     */
    private void litePublishBytes(HttpExchange exchange, GateTarget target) throws IOException {
        if (!"POST".equals(exchange.getRequestMethod())) {
            writeJson(exchange, 405, error("method not allowed"));
            return;
        }
        if (!ingress.isLiteCapable()) {
            writeJson(exchange, 501, error("storage does not support lite topic (needs rocketmq5)"));
            return;
        }
        String parent = param(exchange.getRequestURI(), "topic");
        String lite = param(exchange.getRequestURI(), "lite");
        if (parent == null || lite == null) {
            writeJson(exchange, 400, error("missing query param 'topic' and/or 'lite'"));
            return;
        }
        try {
            byte[] payload = target.body();
            if (payload.length == 0) {
                writeJson(exchange, 400, error("empty body"));
                return;
            }
            ingress.publishLiteBytes(parent, lite, payload).get(10, TimeUnit.SECONDS);
            writeJson(exchange, 202, ack("accepted"));
        } catch (Exception e) {
            writeJson(exchange, 500, error("lite publish-bytes failed: " + e.getMessage()));
        }
    }

    /**
     * {@code GET /events/lite/poll-bytes?topic=<parent>&lite=<lite>&max=&timeoutMs=} → JSON array of
     * base64-encoded raw payloads from the LMQ (each a {@link org.apache.eventmesh.common.wire.EventMeshFrame}).
     * The byte counterpart of {@link #litePoll}; used by the agent over the internal streaming wire.
     */
    private void litePollBytes(HttpExchange exchange, GateTarget target) throws IOException {
        if (!"GET".equals(exchange.getRequestMethod())) {
            writeJson(exchange, 405, error("method not allowed"));
            return;
        }
        if (!ingress.isLiteCapable()) {
            writeJson(exchange, 501, error("storage does not support lite topic (needs rocketmq5)"));
            return;
        }
        String parent = param(exchange.getRequestURI(), "topic");
        String lite = param(exchange.getRequestURI(), "lite");
        if (parent == null || lite == null) {
            writeJson(exchange, 400, error("missing query param 'topic' and/or 'lite'"));
            return;
        }
        try {
            int max = intParam(exchange.getRequestURI(), "max", 100);
            long timeoutMs = longParam(exchange.getRequestURI(), "timeoutMs", 1000L);
            java.util.List<byte[]> payloads = ingress.pollLiteBytes(parent, lite, max, timeoutMs);
            com.fasterxml.jackson.databind.node.ArrayNode arr = mapper.createArrayNode();
            java.util.Base64.Encoder b64 = java.util.Base64.getEncoder();
            for (byte[] p : payloads) {
                arr.add(b64.encodeToString(p));
            }
            writeJson(exchange, 200, arr);
        } catch (NumberFormatException e) {
            writeJson(exchange, 400, error("invalid max/timeoutMs parameter"));
        } catch (Exception e) {
            writeJson(exchange, 500, error("lite poll-bytes failed: " + e.getMessage()));
        }
    }

    // ---- agent control endpoints (§5.2) ----

    private String resolveAuthorizedParticipant(HttpExchange exchange, GateTarget target, String claimed,
        String fieldName) throws IOException {
        if (target.isAdmin) {
            if (claimed == null) {
                writeJson(exchange, 400, error("missing '" + fieldName + "'"));
                return null;
            }
            return claimed;
        }
        String principal = target.identityClientId();
        if (principal == null || principal.isEmpty()) {
            writeJson(exchange, 403, error("authenticated credential has no participant identity"));
            return null;
        }
        if (claimed != null && !claimed.equals(principal)) {
            log.warn("SECURITY: credential bound to {} claimed {}={} on {}",
                principal, fieldName, claimed, exchange.getRequestURI().getPath());
            writeJson(exchange, 403, error(fieldName + " does not match authenticated credential"));
            return null;
        }
        return principal;
    }

    // ---- /agent/* (see AgentEndpoints) ----
    //
    // The family lives in AgentEndpoints; these adapt the gated (exchange, target) shape to it.
    // The participant check stays here behind AgentEndpoints.Support — it is the security-critical
    // part and must not be duplicated per family.

    private AgentEndpoints agentEndpoints;

    private AgentEndpoints agentEndpoints() {
        if (agentEndpoints == null) {
            agentEndpoints = new AgentEndpoints(new AgentEndpoints.Support() {
                @Override
                public void writeJson(HttpExchange exchange, int status, Object body) throws IOException {
                    UniHttpServer.this.writeJson(exchange, status, body);
                }

                @Override
                public String resolveParticipant(AgentEndpoints.Request request, String claimed,
                    String fieldName) throws IOException {
                    return resolveAuthorizedParticipant(request.exchange(), targetOf(request),
                        claimed, fieldName);
                }

                /** The gate target this request was resolved with — carried on the Request. */
                private GateTarget targetOf(AgentEndpoints.Request request) {
                    return request instanceof UniHttpServer.AgentRequest
                        ? ((UniHttpServer.AgentRequest) request).target : null;
                }
            }, () -> agentRegistrar);
        }
        return agentEndpoints;
    }

    /** An {@link AgentEndpoints.Request} that also carries the gate target for the participant check. */
    private static final class AgentRequest extends AgentEndpoints.Request {

        private final GateTarget target;

        AgentRequest(HttpExchange exchange, GateTarget target) {
            super(exchange, target == null ? null : target.json());
            this.target = target;
        }
    }

    private void agentRegister(HttpExchange exchange, GateTarget target) throws IOException {
        agentEndpoints().register(new AgentRequest(exchange, target));
    }

    private void agentReady(HttpExchange exchange, GateTarget target) throws IOException {
        agentEndpoints().ready(new AgentRequest(exchange, target));
    }

    private void agentHeartbeat(HttpExchange exchange, GateTarget target) throws IOException {
        agentEndpoints().heartbeat(new AgentRequest(exchange, target));
    }

    private void agentUnregister(HttpExchange exchange, GateTarget target) throws IOException {
        agentEndpoints().unregister(new AgentRequest(exchange, target));
    }

    private void sessionOpen(HttpExchange exchange, GateTarget target) throws IOException {
        if (!"POST".equals(exchange.getRequestMethod())) {
            writeJson(exchange, 405, error("method not allowed"));
            return;
        }
        if (matchmaker == null) {
            writeJson(exchange, 503, error("matchmaker not configured"));
            return;
        }
        JsonNode body = target.json();
        String clientId = resolveAuthorizedParticipant(exchange, target, text(body, "clientId"), "clientId");
        if (clientId == null) {
            return;
        }
        String model = text(body, "model");
        try {
            var res = matchmaker.open(clientId, model);
            java.util.Map<String, Object> out = new java.util.HashMap<>();
            out.put("sessionId", res.sessionId());
            out.put("agentId", res.agentId());
            // Return the instance the client should pin subsequent turns/close to (§3.4). Empty when
            // no advertised address is configured → SDK keeps using its original baseUrl.
            out.put("instanceUrl", selfInstanceUrl());
            writeJson(exchange, 200, out);
        } catch (org.apache.eventmesh.runtime.session.Matchmaker.NoAgentAvailableException e) {
            writeJson(exchange, 429, error(e.getMessage()));
        }
    }

    /**
     * {@code GET /session/recommend} (admin credential) — pick the least-loaded live instance for a
     * new session and return its {@code instanceUrl}. This is an operator / external-load-balancer
     * helper, not part of the SDK streaming-session flow: the SDK pins to the {@code instanceUrl}
     * returned by {@code POST /session/open} (the instance it already contacted). Single-instance
     * (no cluster membership) → returns self. Scoring (§3.3):
     * {@code activeSessions×w1 + inflowBytesPerSec×w2 + outflowBytesPerSec×w2 + cpuLoad×w3}, lowest
     * wins; overload avoidance: instances past the load threshold have their score inflated (negative
     * feedback). Query parameters are ignored.
     */
    private void sessionRecommend(HttpExchange exchange, GateTarget target) throws IOException {
        if (!"GET".equals(exchange.getRequestMethod())) {
            writeJson(exchange, 405, error("method not allowed"));
            return;
        }
        if (!target.isAdmin) {
            writeJson(exchange, 403, error("admin credential required for /session/recommend"));
            return;
        }
        java.util.Map<String, Object> out = new java.util.HashMap<>();
        String url = recommendInstanceUrl();
        out.put("instanceUrl", url);
        writeJson(exchange, 200, out);
    }

    /**
     * Pick the best instance's URL for a new session, or self's advertised URL when not clustered.
     */
    private String recommendInstanceUrl() {
        // Single-instance or no membership: return self (or empty if not advertised).
        if (clusterMembership == null) {
            return selfInstanceUrl();
        }
        java.util.Map<String, org.apache.eventmesh.runtime.cluster.ClusterMembership.InstanceInfo> live =
            clusterMembership.liveInstancesWithLoad();
        if (live.isEmpty()) {
            return selfInstanceUrl();
        }
        // Score each live instance; pick the lowest. Weights make byte-rate + CPU dominate over
        // session count (a heavy client shouldn't pick the instance it already overloads).
        final double wSessions = 1.0;
        final double wBytes = 0.001; // bytes/s in the hundreds-to-millions → scale down
        final double wCpu = 1000.0;  // cpuLoad ∈ [0,1] → scale up to compete with bytes
        String bestId = null;
        double bestScore = Double.POSITIVE_INFINITY;
        for (java.util.Map.Entry<String, org.apache.eventmesh.runtime.cluster.ClusterMembership.InstanceInfo> e : live.entrySet()) {
            org.apache.eventmesh.runtime.ingress.LoadMeter.Snapshot load = e.getValue().load;
            double score;
            if (load == null) {
                // Peer reports no load → treat as lightly loaded (prefer peers that DO report only if
                // they're genuinely lighter; a no-report peer gets a neutral mid score).
                score = 500.0;
            } else {
                score = load.activeSessions * wSessions
                    + load.inflowBytesPerSec * wBytes
                    + load.outflowBytesPerSec * wBytes
                    + load.cpuLoad * wCpu;
                // Overload negative feedback: an instance near saturation is pushed to the back so new
                // sessions flow to lighter peers (§3.3 mechanism 3).
                if (load.cpuLoad > 0.8 || load.inflowBytesPerSec > 5_000_000) {
                    score += 10000.0;
                }
            }
            if (score < bestScore) {
                bestScore = score;
                bestId = e.getKey();
            }
        }
        if (bestId == null) {
            return selfInstanceUrl();
        }
        org.apache.eventmesh.runtime.cluster.ClusterMembership.InstanceInfo best = live.get(bestId);
        // Address may be instanceId placeholder if advertisedAddr isn't configured; fall back to self.
        String addr = best.address != null && !best.address.isEmpty() ? best.address : null;
        if (addr == null || addr.equals(bestId)) {
            // Best is self or peer without a real address → return self's URL (sticky to this instance).
            return selfInstanceUrl();
        }
        return "http://" + addr;
    }

    /** This instance's own instanceUrl, or empty string if no advertised address configured. */
    private String selfInstanceUrl() {
        return advertisedAddr != null && !advertisedAddr.isEmpty() ? "http://" + advertisedAddr : "";
    }

    private void sessionClose(HttpExchange exchange, GateTarget target) throws IOException {
        if (!"POST".equals(exchange.getRequestMethod())) {
            writeJson(exchange, 405, error("method not allowed"));
            return;
        }
        if (matchmaker == null) {
            writeJson(exchange, 503, error("matchmaker not configured"));
            return;
        }
        // path: /session/close/<sessionId>
        String path = exchange.getRequestURI().getPath();
        String sessionId = path.startsWith("/session/close/") ? path.substring("/session/close/".length()) : null;
        if (sessionId == null || sessionId.isEmpty()) {
            writeJson(exchange, 400, error("missing sessionId in path"));
            return;
        }
        // #5454: only a participant may tear a session down.
        if (!verifySessionParticipant(exchange, target, sessionId)) {
            return;
        }
        boolean closed = matchmaker.close(sessionId);
        if (closed && sessionRouter != null) {
            // Explicit close tears the session's channel down: in mode 2 the per-session reply
            // consumer + the agent's per-session request subscription (kept alive across turns by
            // endTurn) are released here. Idempotent.
            sessionRouter.cancel(sessionId);
        }
        writeJson(exchange, closed ? 200 : 404, ack("ok"));
    }

    /**
     * {@code POST /session/stream/{sessionId}} — v2 SSE streaming (§5③). Resolves the session's agent +
     * channel via the router, publishes one STREAM_REQ, and drains CHUNKs to the client until a terminal
     * chunk, the deadline, or disconnect.
     */
    private void sessionStream(HttpExchange exchange, GateTarget target) throws IOException {
        if (!"POST".equals(exchange.getRequestMethod())) {
            writeJson(exchange, 405, error("method not allowed"));
            return;
        }
        String path = exchange.getRequestURI().getPath();
        String sessionId = path.startsWith("/session/stream/") ? path.substring("/session/stream/".length()) : null;
        if (sessionId == null || sessionId.isEmpty()) {
            writeJson(exchange, 400, error("missing sessionId in path"));
            return;
        }
        // #5454: authorize first — only a participant may stream another turn of this session.
        if (!verifySessionParticipant(exchange, target, sessionId)) {
            return;
        }
        if (!ingress.isLiteCapable()) {
            writeJson(exchange, 501, error("storage does not support lite topic (needs rocketmq5)"));
            return;
        }
        if (sessionRouter == null) {
            writeJson(exchange, 503, error("session router not configured"));
            return;
        }
        JsonNode body = target.json();
        String prompt = text(body, "prompt");
        if (prompt == null) {
            writeJson(exchange, 400, error("missing 'prompt' in body"));
            return;
        }
        String model = text(body, "model");
        long timeoutMs = body.has("timeoutMs") ? body.get("timeoutMs").asLong() : 0L;

        org.apache.eventmesh.runtime.session.SessionRouter.StreamSink sink;
        try {
            sink = sessionRouter.startStream(sessionId, prompt, model, timeoutMs);
        } catch (org.apache.eventmesh.runtime.session.SessionRouter.NoSuchSessionException e) {
            writeJson(exchange, 404, error(e.getMessage()));
            return;
        } catch (Exception e) {
            writeJson(exchange, 500, error("stream start failed: " + e.getMessage()));
            return;
        }

        // true once a terminal (done/error/timeout) chunk reached the client → the turn ended
        // naturally (keep the session channel alive for multi-turn). False on a mid-stream
        // disconnect → tear the session down. (See SessionRouter.endTurn vs cancel.)
        boolean terminalSent = false;
        try {
            // Header send lives inside the try so an early client disconnect (sendResponseHeaders
            // throws IOException after startStream already registered the sink + published STREAM_REQ)
            // still hits the finally and cancels the session — otherwise the sink orphans until reaper.
            exchange.getResponseHeaders().add("Content-Type", "text/event-stream");
            exchange.getResponseHeaders().add("Cache-Control", "no-cache");
            exchange.sendResponseHeaders(200, 0);
            OutputStream out = exchange.getResponseBody();
            while (sink.isActive()) {
                long remaining = sink.remainingMs();
                if (remaining <= 0) {
                    writeSse(out, sessionTimeoutChunk(sink));
                    terminalSent = true;
                    break;
                }
                org.apache.eventmesh.common.stream.StreamChunk chunk;
                try {
                    chunk = sink.poll(remaining);
                } catch (InterruptedException ie) {
                    Thread.currentThread().interrupt();
                    break;
                }
                if (chunk == null) {
                    writeSse(out, sessionTimeoutChunk(sink));
                    terminalSent = true;
                    break;
                }
                writeSse(out, chunk);
                if (chunk.isDone()) {
                    terminalSent = true;
                    break;
                }
            }
            // Flush any chunk the reply consumer offered but we didn't drain. The consumer offers the
            // terminal chunk then cancels the sink; if that cancel wins the race with our poll() above,
            // the terminal chunk would be stranded in the queue and the client's last chunk would be
            // non-terminal. Drain so the terminal done/error marker always reaches the client.
            org.apache.eventmesh.common.stream.StreamChunk tail;
            while ((tail = sink.pollNoWait()) != null) {
                writeSse(out, tail);
                if (tail.isDone()) {
                    terminalSent = true;
                    break;
                }
            }
        } catch (IOException e) {
            log.debug("session-stream client disconnected: {}", e.toString());
        } finally {
            if (terminalSent) {
                sessionRouter.endTurn(sessionId, sink);
            } else {
                sessionRouter.cancel(sessionId, sink);
            }
            exchange.close();
        }
    }

    private static org.apache.eventmesh.common.stream.StreamChunk sessionTimeoutChunk(
        org.apache.eventmesh.runtime.session.SessionRouter.StreamSink sink) {
        return org.apache.eventmesh.common.stream.StreamChunk.builder()
            .sessionId(sink.sessionId).seq(-1).chunk("").done(true).error("timeout").build();
    }

    /**
     * {@code POST /session/publish/{sessionId}} (§5④, mode 2 pub/sub) — publish one chunk onto the
     * session's lite topic. Body is a {@link org.apache.eventmesh.common.stream.StreamChunk}; the
     * lite key is derived deterministically from {@code sessionId} ({@code session.<sessionId>}), so
     * the publisher and subscriber always agree on the physical topic. One POST per chunk.
     */
    private void sessionPublish(HttpExchange exchange, GateTarget target) throws IOException {
        if (!"POST".equals(exchange.getRequestMethod())) {
            writeJson(exchange, 405, error("method not allowed"));
            return;
        }
        String path = exchange.getRequestURI().getPath();
        String sessionId = path.startsWith("/session/publish/")
            ? path.substring("/session/publish/".length()) : null;
        if (sessionId == null || sessionId.isEmpty()) {
            writeJson(exchange, 400, error("missing sessionId in path"));
            return;
        }
        // #5454: authorize first — only a participant may inject chunks into this session's stream.
        if (!verifySessionParticipant(exchange, target, sessionId)) {
            return;
        }
        if (!ingress.isLiteCapable()) {
            writeJson(exchange, 501, error("storage does not support lite topic (needs rocketmq5)"));
            return;
        }
        if (sessionRouter == null || !sessionRouter.isMode2Enabled()) {
            writeJson(exchange, 503, error("session publish/subscribe not configured on this runtime"));
            return;
        }
        org.apache.eventmesh.common.stream.StreamChunk chunk =
            mapper.treeToValue(target.json(), org.apache.eventmesh.common.stream.StreamChunk.class);
        if (chunk == null) {
            writeJson(exchange, 400, error("missing StreamChunk body"));
            return;
        }
        // Stamp the sessionId from the path so the chunk is self-describing on the lite topic even if
        // the publisher omitted it (it must match the routing key).
        chunk.setSessionId(sessionId);
        try {
            sessionRouter.publishSession(sessionId, chunk);
            writeJson(exchange, 201, ack("published"));
        } catch (Exception e) {
            writeJson(exchange, 500, error("publish failed: " + e.getMessage()));
        }
    }

    /**
     * {@code GET /session/subscribe/{sessionId}} (§5④, mode 2 pub/sub) — open an SSE stream that
     * drains the session's lite topic to the subscriber. Single-cursor: a fresh subscribe replays
     * from the head of the lite (persistence-backed), so a crashed-and-restarted consumer resyncs
     * without coordination. One subscriber per session at a time.
     */
    private void sessionSubscribe(HttpExchange exchange, GateTarget target) throws IOException {
        if (!"GET".equals(exchange.getRequestMethod())) {
            writeJson(exchange, 405, error("method not allowed"));
            return;
        }
        String path = exchange.getRequestURI().getPath();
        String sessionId = path.startsWith("/session/subscribe/")
            ? path.substring("/session/subscribe/".length()) : null;
        if (sessionId == null || sessionId.isEmpty()) {
            writeJson(exchange, 400, error("missing sessionId in path"));
            return;
        }
        // #5454: authorize before anything else — only a participant may replay this session's
        // persisted chunks, and a non-participant must not even learn whether the runtime is
        // lite-capable.
        if (!verifySessionParticipant(exchange, target, sessionId)) {
            return;
        }
        if (!ingress.isLiteCapable()) {
            writeJson(exchange, 501, error("storage does not support lite topic (needs rocketmq5)"));
            return;
        }
        if (sessionRouter == null || !sessionRouter.isMode2Enabled()) {
            writeJson(exchange, 503, error("session publish/subscribe not configured on this runtime"));
            return;
        }
        org.apache.eventmesh.runtime.session.SessionRouter.StreamSink sink;
        try {
            sink = sessionRouter.startSubscribe(sessionId);
        } catch (IllegalStateException e) {
            writeJson(exchange, 409, error(e.getMessage())); // already a subscriber for this session
            return;
        }
        try {
            exchange.getResponseHeaders().add("Content-Type", "text/event-stream");
            exchange.getResponseHeaders().add("Cache-Control", "no-cache");
            exchange.sendResponseHeaders(200, 0);
            OutputStream out = exchange.getResponseBody();
            while (sink.isActive()) {
                org.apache.eventmesh.common.stream.StreamChunk chunk;
                try {
                    chunk = sink.poll(sink.remainingMs());
                } catch (InterruptedException ie) {
                    Thread.currentThread().interrupt();
                    break;
                }
                if (chunk == null) {
                    continue;
                }
                writeSse(out, chunk);
                if (chunk.isDone()) {
                    break;
                }
            }
        } catch (IOException e) {
            log.debug("session-subscribe client disconnected: {}", e.toString());
        } finally {
            sessionRouter.cancelSubscribe(sessionId);
            exchange.close();
        }
    }

    // ---- legacy /eventmesh/* handlers (old EventMeshHttpClient compat) ----

    private void legacyPublish(HttpExchange exchange, GateTarget target) throws IOException {
        if (!"POST".equals(exchange.getRequestMethod())) {
            writeJson(exchange, 405, error("method not allowed"));
            return;
        }
        try {
            legacyBridge.publish(target.body()).get(10, TimeUnit.SECONDS);
            writeJson(exchange, 200, ack("ok"));
        } catch (Exception e) {
            writeJson(exchange, 500, error("legacy publish failed: " + e.getMessage()));
        }
    }

    private void legacySubscribe(HttpExchange exchange, GateTarget target) throws IOException {
        if (!"POST".equals(exchange.getRequestMethod())) {
            writeJson(exchange, 405, error("method not allowed"));
            return;
        }
        try {
            legacyBridge.subscribe(target.body(), request -> subscribeWithCapacity(target,
                request.getTopics(), request.getClientId(), request.getMode()));
            writeJson(exchange, 200, ack("ok"));
        } catch (QuotaExceededException exhausted) {
            throw exhausted;
        } catch (IllegalArgumentException e) {
            writeJson(exchange, 400, error("legacy subscribe failed: " + e.getMessage()));
        } catch (Exception e) {
            writeJson(exchange, 500, error("legacy subscribe failed: " + e.getMessage()));
        }
    }

    private void legacyUnsubscribe(HttpExchange exchange, GateTarget target) throws IOException {
        if (!"POST".equals(exchange.getRequestMethod())) {
            writeJson(exchange, 405, error("method not allowed"));
            return;
        }
        int removed = legacyBridge.unsubscribe(target.body());
        java.util.Map<String, Object> out = new java.util.HashMap<>();
        out.put("status", "ok");
        out.put("removed", removed);
        writeJson(exchange, 200, out);
    }

    // ---- helpers ----

    /** True if {@code e} (or any wrapped cause) is a {@link RateLimitedException} — the future
     *  returned by ingress.publish wraps it in ExecutionException, so check the chain. */
    private static boolean isRateLimited(Throwable e) {
        Throwable t = e;
        while (t != null) {
            if (t instanceof RateLimitedException) {
                return true;
            }
            t = t.getCause();
        }
        return false;
    }

    private void writeJson(HttpExchange exchange, int status, Object body) throws IOException {
        byte[] out = mapper.writeValueAsBytes(body);
        exchange.getResponseHeaders().add("Content-Type", "application/json");
        exchange.sendResponseHeaders(status, out.length);
        try (OutputStream os = exchange.getResponseBody()) {
            os.write(out);
        } finally {
            exchange.close();
        }
    }

    /**
     * #5485: error-path variant of {@link #writeJson} used from the top-level handler catch:
     * never throws — if the response head was already sent (the handler answered then threw
     * anyway, or the socket died), swallow so the JDK server still closes the exchange cleanly
     * instead of logging an unhandled exchange error.
     */
    private void writeBestEffort(HttpExchange exchange, int status, Object body) {
        try {
            writeJson(exchange, status, body);
        } catch (Exception suppressed) {
            try {
                exchange.close();
            } catch (Exception ignore) {
                // socket already gone
            }
        }
    }

    /**
     * #5405: heuristic A2A JSON-RPC detection for the traffic-port guidance — a body whose
     * first object contains a {@code "jsonrpc":"2.0"} member (A2A/MCP wire shape) or an
     * {@code "protocoltype: a2a"} request header. Cheap prefix scan, no full parse.
     */
    private static boolean looksLikeA2aJsonRpc(byte[] body) {
        if (body == null || body.length == 0 || body.length > 4096) {
            return false;
        }
        String head = new String(body, 0, Math.min(body.length, 4096), java.nio.charset.StandardCharsets.UTF_8);
        return head.contains("\"jsonrpc\"") && head.contains("\"2.0\"");
    }

    private static Map<String, Object> error(String msg) {
        return HttpJson.error(msg);
    }

    private byte[] readAll(HttpExchange exchange) throws IOException {
        return BoundedBodyReader.readBounded(exchange,
            BoundedBodyReader.maxBodyBytes(exchange.getRequestURI().getPath()));
    }

    /** #5458: reserve {@code bytes} of the in-flight budget; false when the instance is saturated. */
    private boolean tryReserveBytes(long bytes) {
        while (true) {
            long current = inFlightBytes.get();
            if (current + bytes > MAX_INFLIGHT_BYTES) {
                return false;
            }
            if (inFlightBytes.compareAndSet(current, current + bytes)) {
                return true;
            }
        }
    }

    private void releaseBytes(long bytes) {
        inFlightBytes.addAndGet(-bytes);
    }

    private static String text(JsonNode node, String field) {
        return HttpJson.text(node, field);
    }

    /**
     * #5485: DistributionMode lookup without {@code valueOf} — an unknown mode is a client
     * input error and must answer 400 JSON, not an escaping IllegalArgumentException.
     */
    private static DistributionMode resolveMode(String modeName) {
        for (DistributionMode m : DistributionMode.values()) {
            if (m.name().equalsIgnoreCase(modeName)) {
                return m;
            }
        }
        return null;
    }

    /**
     * #5485: HTTP-edge copy of the ingress id-segment rules — non-null, non-empty, &le;255 chars,
     * no leading/trailing space, no {@code |} / {@code #} / control characters (the RocksDB state
     * store's key separators).
     */
    static boolean validIdSegment(String s) {
        if (s == null || s.isEmpty() || s.length() > 255) {
            return false;
        }
        if (s.charAt(0) == ' ' || s.charAt(s.length() - 1) == ' ') {
            return false;
        }
        for (int i = 0; i < s.length(); i++) {
            char c = s.charAt(i);
            if (c == '|' || c == '#' || c < 0x20 || c == 0x7f) {
                return false;
            }
        }
        return true;
    }

    /** #5485: a safe rejection description — never echoes the rejected value back. */
    static String describeRejected(String s) {
        return s == null ? "null" : "len=" + s.length();
    }

    private static String param(URI uri, String name) {
        String query = uri.getQuery();
        if (query == null) {
            return null;
        }
        for (String pair : query.split("&")) {
            int eq = pair.indexOf('=');
            if (eq > 0 && pair.substring(0, eq).equals(name)) {
                return java.net.URLDecoder.decode(pair.substring(eq + 1), StandardCharsets.UTF_8);
            }
        }
        return null;
    }

    private static int intParam(URI uri, String name, int dflt) {
        String v = param(uri, name);
        return v == null ? dflt : Integer.parseInt(v);
    }

    private static long longParam(URI uri, String name, long dflt) {
        String v = param(uri, name);
        return v == null ? dflt : Long.parseLong(v);
    }
}
