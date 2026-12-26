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

package org.apache.eventmesh.runtime.a2a;

import org.apache.eventmesh.runtime.security.gate.GateDecision;
import org.apache.eventmesh.runtime.security.gate.QuotaExceededException;
import org.apache.eventmesh.runtime.security.gate.QuotaHandle;
import org.apache.eventmesh.runtime.security.gate.RequestContext;
import org.apache.eventmesh.runtime.security.gate.SecurityGate;

import java.nio.charset.StandardCharsets;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.TimeUnit;

import io.netty.buffer.Unpooled;
import io.netty.channel.ChannelFutureListener;
import io.netty.channel.ChannelHandlerContext;
import io.netty.channel.SimpleChannelInboundHandler;
import io.netty.handler.codec.http.DefaultFullHttpResponse;
import io.netty.handler.codec.http.DefaultHttpContent;
import io.netty.handler.codec.http.DefaultHttpResponse;
import io.netty.handler.codec.http.DefaultLastHttpContent;
import io.netty.handler.codec.http.FullHttpRequest;
import io.netty.handler.codec.http.FullHttpResponse;
import io.netty.handler.codec.http.HttpHeaderNames;
import io.netty.handler.codec.http.HttpHeaderValues;
import io.netty.handler.codec.http.HttpResponseStatus;
import io.netty.handler.codec.http.HttpVersion;
import io.netty.handler.codec.http.QueryStringDecoder;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ObjectNode;

import lombok.extern.slf4j.Slf4j;

/**
 * Netty HTTP handler for the A2A Gateway REST + SSE API.
 *
 * <p>Endpoints (issue #5302 D1 scope; #5482 adds the agent registration contract):
 *
 * <pre>
 *   POST   /a2a/tasks              - submit task (sync/async)
 *   GET    /a2a/tasks               - list tasks (?state=COMPLETED&amp;limit=100&amp;offset=0)
 *   GET    /a2a/tasks/{taskId}      - get task status
 *   DELETE /a2a/tasks/{taskId}      - cancel task
 *   GET    /a2a/tasks/{taskId}/wait - wait for result (long-poll)
 *   GET    /a2a/tasks/{taskId}/stream - SSE stream of task status updates
 *   POST   /a2a/agents              - register an AgentCard (#5482; idempotent, ttlMs optional)
 *   GET    /a2a/agents              - list live agent ids (#5482)
 *   GET    /a2a/agents/{agentId}    - get one agent card (#5482)
 *   DELETE /a2a/agents/{agentId}    - deregister an agent (#5482)
 *   POST   /a2a/agents/{agentId}/heartbeat - refresh agent liveness (#5482)
 *   GET    /a2a/health              - health check
 * </pre>
 *
 * <p><b>Note:</b> the SSE stream and the long-poll endpoint resolve the same future; the SSE
 * stream additionally registers a {@link A2AGatewayService.StatusSubscriber} so intermediate
 * status updates (SUBMITTED -&gt; WORKING -&gt; COMPLETED) are pushed to the client before the
 * final result.</p>
 */
@Slf4j
@io.netty.channel.ChannelHandler.Sharable
public class A2AGatewayHttpHandler extends SimpleChannelInboundHandler<FullHttpRequest> {

    private static final ObjectMapper objectMapper = new ObjectMapper();

    private final A2AGatewayService gatewayService;
    private final long syncWaitMs;

    private final ConcurrentHashMap<StreamKey, PeerRefresh> peerRefreshes = new ConcurrentHashMap<>();
    private final ConcurrentHashMap<String, CompletableFuture<A2AGatewayService.TaskSnapshot>> opening = new ConcurrentHashMap<>();

    /** #5304: optional unified security/quota/audit gate; null = allow all (current behavior). */
    private volatile SecurityGate securityGate;

    /** #5405: optional bearer token; null = open gateway (dev mode, logged at boot). */
    private volatile String a2aToken;

    public A2AGatewayHttpHandler(A2AGatewayService gatewayService) {
        this(gatewayService, TimeUnit.SECONDS.toMillis(10));
    }

    A2AGatewayHttpHandler(A2AGatewayService gatewayService, long syncWaitMs) {
        this.gatewayService = gatewayService;
        this.syncWaitMs = syncWaitMs;
    }

    /** #5405: require {@code Authorization: Bearer <token>} on every gateway endpoint. */
    public A2AGatewayHttpHandler withToken(String token) {
        this.a2aToken = token;
        return this;
    }

    /** #5304: install the unified gate so A2A task ops flow through RequestContext. */
    public A2AGatewayHttpHandler withSecurityGate(
            org.apache.eventmesh.runtime.security.gate.SecurityGate gate) {
        this.securityGate = gate;
        return this;
    }

    @Override
    protected void channelRead0(ChannelHandlerContext ctx, FullHttpRequest req) throws Exception {
        String uri = req.uri();
        // #5362: classify the sub-operation from the route shape so the gate charges the
        // right resource (SUBMIT -> BACKLOG; GET / CANCEL / STREAM / list -> THROUGHPUT).
        // #5405: bearer token check first (cheapest rejection before gate/classify).
        if (!tokenCheck(ctx, req)) {
            return;
        }
        if (uri.startsWith("/a2a/agents") && req.headers().contains(REGISTRATION_HEADER)) {
            try {
                AgentCardRegistry.replica(req.headers().get(REGISTRATION_HEADER));
            } catch (IllegalArgumentException invalid) {
                writeJson(ctx, HttpResponseStatus.BAD_REQUEST, errJson("bad_request", "invalid registration UUID"));
                return;
            }
        }
        org.apache.eventmesh.runtime.security.gate.RequestContext.A2aOperation a2aOp =
            classify(req.method().name(), uri);
        // #5304: every A2A task operation goes through the unified gate first.
        SecurityGate gate = securityGate;
        RequestContext context = gate == null ? null : requestContext(ctx, req, uri, a2aOp);
        if (gate != null && !gateCheck(ctx, gate, context)) {
            return;
        }
        try {
            if (uri.startsWith("/a2a/tasks/") && uri.endsWith("/stream")) {
                handleSse(ctx, req);
            } else if (uri.startsWith("/a2a/tasks/") && uri.endsWith("/wait")) {
                handleLongPoll(ctx, req);
            } else if (uri.startsWith("/a2a/tasks/") && !uri.contains("?")) {
                String taskId = uri.substring("/a2a/tasks/".length());
                if ("DELETE".equalsIgnoreCase(req.method().name())) {
                    handleCancel(ctx, taskId);
                } else {
                    handleGet(ctx, taskId);
                }
            } else if (uri.equals("/a2a/tasks") || uri.startsWith("/a2a/tasks?")) {
                if ("POST".equalsIgnoreCase(req.method().name())) {
                    handleSubmit(ctx, req, gate, context);
                } else {
                    handleList(ctx, req);
                }
            } else if (uri.equals("/a2a/agents") || uri.startsWith("/a2a/agents?")) {
                // #5482: agent registration contract. POST registers an AgentCard (idempotent),
                // GET lists live agent ids. Heartbeat/DELETE are handled by the more specific
                // branches below.
                if ("POST".equalsIgnoreCase(req.method().name())) {
                    handleRegisterAgent(ctx, req);
                } else if ("DELETE".equalsIgnoreCase(req.method().name())) {
                    handleDeregisterAgent(ctx, req);
                } else {
                    handleListAgents(ctx);
                }
            } else if (uri.startsWith("/a2a/agents/") && uri.endsWith("/heartbeat")) {
                handleAgentHeartbeat(ctx, req);
            } else if (uri.startsWith("/a2a/agents/")) {
                if ("DELETE".equalsIgnoreCase(req.method().name())) {
                    handleDeregisterAgent(ctx, req);
                } else {
                    handleGetAgent(ctx, req);
                }
            } else if (uri.equals("/a2a/health") || uri.startsWith("/a2a/health?")) {
                handleHealth(ctx);
            } else {
                writeJson(ctx, HttpResponseStatus.NOT_FOUND, "{\"error\":\"not_found\"}");
            }
        } catch (org.apache.eventmesh.runtime.cluster.MetaStoreUnavailableException unavailable) {
            // #5707: the control-plane store could not answer — the task state is unknown, not
            // "not found". Report the outage so a client retries instead of treating it as gone.
            log.warn("Control-plane store unavailable handling {} {}", req.method(), uri, unavailable);
            writeJson(ctx, HttpResponseStatus.SERVICE_UNAVAILABLE,
                errJson("unavailable", "control-plane store unavailable"));
        } catch (Exception e) {
            log.error("Error handling {} {}", req.method(), uri, e);
            writeJson(ctx, HttpResponseStatus.INTERNAL_SERVER_ERROR,
                errJson("internal", String.valueOf(e.getMessage())));
        }
    }

    /**
     * #5304: run the unified gate for one A2A request. Principal = Authorization header;
     * quota key = principal or "anonymous". Writes the rejection response and returns
     * false when denied.
     */
    /**
     * Route-shape to A2A sub-operation (#5362). The router below performs the same shape
     * matching; this helper exists so the gate can classify before dispatching.
     */
    private static org.apache.eventmesh.runtime.security.gate.RequestContext.A2aOperation classify(
            String method, String uri) {
        if (uri.startsWith("/a2a/tasks/") && uri.endsWith("/stream")) {
            return org.apache.eventmesh.runtime.security.gate.RequestContext.A2aOperation.STREAM;
        }
        if (uri.startsWith("/a2a/tasks/") && uri.endsWith("/wait")) {
            return org.apache.eventmesh.runtime.security.gate.RequestContext.A2aOperation.GET;
        }
        if (uri.startsWith("/a2a/tasks/") && !uri.contains("?")) {
            return "DELETE".equalsIgnoreCase(method)
                ? org.apache.eventmesh.runtime.security.gate.RequestContext.A2aOperation.CANCEL
                : org.apache.eventmesh.runtime.security.gate.RequestContext.A2aOperation.GET;
        }
        if (uri.equals("/a2a/tasks") || uri.startsWith("/a2a/tasks?")) {
            return "POST".equalsIgnoreCase(method)
                ? org.apache.eventmesh.runtime.security.gate.RequestContext.A2aOperation.SUBMIT
                : org.apache.eventmesh.runtime.security.gate.RequestContext.A2aOperation.GET;
        }
        // #5482: agent registration endpoints — small-throughput operations; classify them as
        // GET (throughput) rather than leaving them null (a null A2aOperation for Operation.A2A
        // would skip the quota resource selection).
        if (uri.startsWith("/a2a/agents")) {
            return org.apache.eventmesh.runtime.security.gate.RequestContext.A2aOperation.GET;
        }
        return null;
    }


    /**
     * #5405: constant-time bearer check against the configured token (same pattern as the
     * admin token guard, #5364). A null token means the gateway is open — the boot logs a
     * warning so dev-mode openness is never silent.
     */
    private boolean tokenCheck(ChannelHandlerContext ctx, FullHttpRequest req) {
        String token = a2aToken;
        if (token == null) {
            return true;
        }
        String header = req.headers().get("Authorization");
        if (header == null || !header.startsWith("Bearer ")) {
            A2AMetrics.inc(A2AMetrics.GATEWAY_REJECTIONS);
            writeJson(ctx, HttpResponseStatus.UNAUTHORIZED,
                "{\"error\":\"unauthorized\",\"message\":\"A2A gateway requires Authorization: Bearer <eventmesh.a2a.token>\"}");
            return false;
        }
        String presented = header.substring("Bearer ".length());
        boolean ok = java.security.MessageDigest.isEqual(
            presented.getBytes(StandardCharsets.UTF_8), token.getBytes(StandardCharsets.UTF_8));
        if (!ok) {
            A2AMetrics.inc(A2AMetrics.GATEWAY_REJECTIONS);
            writeJson(ctx, HttpResponseStatus.UNAUTHORIZED,
                "{\"error\":\"unauthorized\",\"message\":\"invalid A2A gateway token\"}");
        }
        return ok;
    }

    private boolean gateCheck(ChannelHandlerContext ctx, SecurityGate gate, RequestContext rc) {
        GateDecision decision = rc.getA2aOperation() == RequestContext.A2aOperation.SUBMIT
            ? gate.authorizeTaskSubmission(rc) : gate.check(rc, null);
        if (decision.isAllowed()) {
            return true;
        }
        HttpResponseStatus status = decision.isQuotaExceeded()
                ? HttpResponseStatus.TOO_MANY_REQUESTS
                : HttpResponseStatus.valueOf(decision.getRejectStatus());
        writeJson(ctx, status,
            "{\"error\":\"forbidden\",\"message\":\"" + decision.getReason() + "\"}");
        return false;
    }

    private RequestContext requestContext(ChannelHandlerContext ctx, FullHttpRequest req, String uri,
        RequestContext.A2aOperation a2aOp) {
        String authorization = req.headers().get("Authorization");
        return RequestContext.builder(RequestContext.Operation.A2A).a2aOperation(a2aOp).topic(uri)
            .principal(authorization).credential(authorization)
            .remoteAddress(ctx.channel().remoteAddress() != null ? ctx.channel().remoteAddress().toString() : null)
            .source("a2a").build();
    }

    // =========================================================================
    // Endpoint handlers
    // =========================================================================

    private void handleSubmit(ChannelHandlerContext ctx, FullHttpRequest req, SecurityGate gate, RequestContext context) {
        String body = req.content().toString(StandardCharsets.UTF_8);
        Map<String, Object> payload;
        try {
            @SuppressWarnings("unchecked")
            Map<String, Object> parsed = objectMapper.readValue(body, Map.class);
            payload = parsed;
        } catch (Exception e) {
            // #5483: malformed JSON is a 400, not a 500 from ClassCastException
            writeJson(ctx, HttpResponseStatus.BAD_REQUEST,
                errJson("bad_request", "malformed JSON body"));
            return;
        }
        // #5483: type-check the string/boolean fields up front; wrong-typed values used to
        // surface as ClassCastException (500) deep inside the handler.
        String targetAgent = stringField(payload, "targetAgent");
        String message = stringField(payload, "message");
        String parentTaskId = stringField(payload, "parentTaskId");
        String contextId = stringField(payload, "contextId");
        Boolean sync = booleanField(payload, "sync");

        if (targetAgent == null || message == null) {
            writeJson(ctx, HttpResponseStatus.BAD_REQUEST,
                errJson("bad_request", "targetAgent and message are required"));
            return;
        }

        boolean synchronous = Boolean.TRUE.equals(sync);
        String requested = stringField(payload, "taskId");
        if (payload.containsKey("taskId") && (requested == null || !requested.matches("[A-Za-z0-9][A-Za-z0-9_.-]{0,63}")
            || requested.startsWith("task-") || synchronous || parentTaskId != null || contextId != null)) {
            writeJson(ctx, HttpResponseStatus.BAD_REQUEST, errJson("bad_request", "invalid async taskId or options"));
            return;
        }
        String taskId = requested != null ? requested
            : synchronous ? A2AGatewayService.generateTaskId() : "task-async-" + java.util.UUID.randomUUID();
        QuotaHandle slot = null;
        try {
            if (requested != null && replyIfRecorded(ctx, taskId, targetAgent, message)) {
                return;
            }
            if (gate != null) {
                slot = gate.reserveTask(context);
            }
            CompletableFuture<A2AGatewayService.TaskResult> submitFuture =
                gatewayService.submitTask(taskId, targetAgent, message, parentTaskId, contextId);
            if (slot != null) {
                QuotaHandle reservation = slot;
                submitFuture.whenComplete((result, failure) -> reservation.close());
                slot = null;
            }
            if (synchronous) {
                // #5483: a sync submit used to call .get(10s) right here — blocking the Netty
                // event loop for up to 10 seconds per slow agent and stalling every other
                // connection multiplexed on that same loop. Complete the response from the
                // future instead: Netty schedules writes from foreign threads back onto the
                // event loop, so the reply semantics are unchanged while the loop stays free.
                submitFuture.copy().orTimeout(syncWaitMs, TimeUnit.MILLISECONDS)
                    .whenComplete((result, ex) -> {
                        if (ex != null) {
                            Throwable cause = ex instanceof java.util.concurrent.CompletionException
                                && ex.getCause() != null ? ex.getCause() : ex;
                            if (cause instanceof java.util.concurrent.TimeoutException) {
                                writeJson(ctx, HttpResponseStatus.GATEWAY_TIMEOUT,
                                    errJson("timeout", "task timed out"));
                            } else {
                                writeSubmitFailure(ctx, cause);
                            }
                            return;
                        }
                        writeJson(ctx, HttpResponseStatus.OK, toJson(taskId, result));
                    });
                return;
            }
            // Async: return 202 with taskId
            // #5483: the future carries the failure (agent not registered, duplicate id,
            // store error); swallowing it returned 202 SUBMITTED for a task that was never
            // created and 404 on the subsequent GET. Complete the listener before answering.
            submitFuture.whenComplete((r, ex) -> {
                if (ex != null) {
                    log.warn("async submit failed for {}: {}", taskId, ex.toString());
                }
            });
            // A synchronous rejection (registration/store failure) completes the future
            // immediately — surface it instead of acking a task that doesn't exist.
            if (submitFuture.isCompletedExceptionally()) {
                try {
                    submitFuture.getNow(null);
                } catch (java.util.concurrent.CompletionException e) {
                    if (requested != null && e.getCause() instanceof A2AGatewayService.DuplicateTaskException) {
                        if (!replyIfRecorded(ctx, taskId, targetAgent, message)) {
                            writeJson(ctx, HttpResponseStatus.SERVICE_UNAVAILABLE, errJson("unavailable", "retry task lookup"));
                        }
                        return;
                    }
                    writeSubmitFailure(ctx, e.getCause() != null ? e.getCause() : e);
                    return;
                }
            }
            writeJson(ctx, HttpResponseStatus.ACCEPTED,
                "{\"taskId\":\"" + escapeJson(taskId) + "\",\"state\":\"SUBMITTED\"}");
        } catch (QuotaExceededException exhausted) {
            writeJson(ctx, HttpResponseStatus.TOO_MANY_REQUESTS, errJson("forbidden", exhausted.getMessage()));
        } catch (Exception e) {
            // submitTask can still throw synchronously on its non-future paths (event build,
            // id generation) — map those to the same failure envelope as a failed future.
            writeSubmitFailure(ctx, e);
        } finally {
            if (slot != null) {
                slot.close();
            }
        }
    }

    private boolean replyIfRecorded(ChannelHandlerContext ctx, String taskId, String targetAgent, String message) {
        var snapshot = gatewayService.getTaskStatus(taskId);
        if (snapshot == null) {
            return false;
        }
        var record = snapshot.getRecord();
        if (!targetAgent.equals(record.agentId) || !message.equals(record.input == null ? "" : record.input)
            || record.contextId != null || snapshot.getParentTaskId() != null) {
            writeJson(ctx, HttpResponseStatus.CONFLICT, errJson("conflict", "taskId already used for another request"));
        } else {
            writeJson(ctx, HttpResponseStatus.ACCEPTED, snapshotJson(snapshot));
        }
        return true;
    }

    /** #5483: map a submit failure to the right status instead of a blanket 400/500. */
    private void writeSubmitFailure(ChannelHandlerContext ctx, Throwable e) {
        if (e instanceof org.apache.eventmesh.runtime.cluster.MetaStoreUnavailableException) {
            writeJson(ctx, HttpResponseStatus.SERVICE_UNAVAILABLE,
                errJson("unavailable", "control-plane store unavailable"));
            return;
        }
        if (e instanceof org.apache.eventmesh.runtime.state.TaskStore.PersistenceException) {
            writeJson(ctx, HttpResponseStatus.SERVICE_UNAVAILABLE,
                errJson("unavailable", "cannot confirm task persistence"));
            return;
        }
        if (e instanceof IllegalArgumentException || e instanceof IllegalStateException) {
            writeJson(ctx, HttpResponseStatus.BAD_REQUEST,
                errJson("bad_request", String.valueOf(e.getMessage())));
            return;
        }
        writeJson(ctx, HttpResponseStatus.INTERNAL_SERVER_ERROR,
            errJson("internal", "task submission failed"));
    }

    /** #5483: JSON string escaping for values embedded into hand-built JSON. */
    private static String escapeJson(String s) {
        if (s == null) {
            return "";
        }
        try {
            String quoted = objectMapper.writeValueAsString(s);
            return quoted.substring(1, quoted.length() - 1);
        } catch (Exception e) {
            return "";
        }
    }

    /** #5483: build an error envelope via Jackson (message is escaped, not concatenated). */
    private static String errJson(String error, String message) {
        try {
            Map<String, Object> m = new java.util.LinkedHashMap<>();
            m.put("error", error);
            m.put("message", message);
            return objectMapper.writeValueAsString(m);
        } catch (Exception e) {
            return "{\"error\":\"" + error + "\"}";
        }
    }

    private static String stringField(Map<String, Object> payload, String name) {
        Object v = payload.get(name);
        return v instanceof String ? (String) v : null;
    }

    private static Boolean booleanField(Map<String, Object> payload, String name) {
        Object v = payload.get(name);
        return v instanceof Boolean ? (Boolean) v : null;
    }

    private void handleGet(ChannelHandlerContext ctx, String taskId) {
        A2AGatewayService.TaskSnapshot snap = gatewayService.getTaskStatus(taskId);
        if (snap == null) {
            writeJson(ctx, HttpResponseStatus.NOT_FOUND,
                errJson("not_found", "unknown task: " + taskId));
            return;
        }
        writeJson(ctx, HttpResponseStatus.OK, snapshotJson(snap));
    }

    private void handleCancel(ChannelHandlerContext ctx, String taskId) {
        boolean ok = gatewayService.cancelTask(taskId);
        if (!ok) {
            writeJson(ctx, HttpResponseStatus.NOT_FOUND,
                errJson("not_cancellable", "task not found or already terminal: " + taskId));
            return;
        }
        writeJson(ctx, HttpResponseStatus.OK,
            "{\"taskId\":\"" + escapeJson(taskId) + "\",\"state\":\"CANCELLED\"}");
    }

    private void handleList(ChannelHandlerContext ctx, FullHttpRequest req) {
        QueryStringDecoder qsd = new QueryStringDecoder(req.uri());
        String stateFilter = null;
        int limit = 100;
        int offset = 0;
        for (Map.Entry<String, List<String>> e : qsd.parameters().entrySet()) {
            if ("state".equalsIgnoreCase(e.getKey()) && !e.getValue().isEmpty()) {
                stateFilter = e.getValue().get(0);
            } else if ("limit".equalsIgnoreCase(e.getKey()) && !e.getValue().isEmpty()) {
                try {
                    limit = Integer.parseInt(e.getValue().get(0));
                } catch (NumberFormatException ignored) {
                    // keep default limit on invalid input
                }
            } else if ("offset".equalsIgnoreCase(e.getKey()) && !e.getValue().isEmpty()) {
                try {
                    offset = Integer.parseInt(e.getValue().get(0));
                } catch (NumberFormatException ignored) {
                    // keep default offset on invalid input
                }
            }
        }

        // #5483: build the list JSON via Jackson so task ids / states are escaped properly.
        // Query by client (the gateway id is the submitter of every task) — listByAgent with
        // the gateway id always returned an empty list (agentId on the record is the TARGET
        // agent, never the gateway).
        java.util.List<Map<String, Object>> tasks = new java.util.ArrayList<>(limit);
        int skipped = 0;
        for (var entry : gatewayService.getTaskStore().listByClient(
                gatewayService.getGatewayId(), null).stream()
            .sorted((a, b) -> Long.compare(b.createdAtMs, a.createdAtMs))
            .toList()) {
            if (stateFilter != null && !stateFilter.equalsIgnoreCase(
                    A2AGatewayService.toLegacyState(entry.status).name())) {
                continue;
            }
            if (skipped < offset) {
                skipped++;
                continue;
            }
            if (tasks.size() >= limit) {
                break;
            }
            Map<String, Object> t = new java.util.LinkedHashMap<>();
            t.put("taskId", entry.taskId);
            t.put("state", A2AGatewayService.toLegacyState(entry.status).name());
            t.put("createdAt", entry.createdAtMs);
            tasks.add(t);
        }
        Map<String, Object> out = new java.util.LinkedHashMap<>();
        out.put("tasks", tasks);
        out.put("totalListed", tasks.size());
        try {
            writeJson(ctx, HttpResponseStatus.OK, objectMapper.writeValueAsString(out));
        } catch (Exception e) {
            writeJson(ctx, HttpResponseStatus.INTERNAL_SERVER_ERROR, errJson("internal", "list failed"));
        }
    }

    private void handleLongPoll(ChannelHandlerContext ctx, FullHttpRequest req) {
        String uri = req.uri();
        String taskId = uri.substring("/a2a/tasks/".length(), uri.length() - "/wait".length());
        A2AGatewayService.TaskSnapshot snap = gatewayService.getTaskStatus(taskId);
        if (snap == null) {
            writeJson(ctx, HttpResponseStatus.NOT_FOUND,
                errJson("not_found", "unknown task: " + taskId));
            return;
        }
        if (snap.getRecord().status.ordinal() >= 2) { // COMPLETED, FAILED, CANCELED
            writeJson(ctx, HttpResponseStatus.OK, snapshotJson(snap));
            return;
        }
        // #5483: a redirect must carry a Location header, otherwise the client has nothing to
        // follow. Point at the SSE stream, which is the general solution.
        FullHttpResponse resp = new DefaultFullHttpResponse(
            HttpVersion.HTTP_1_1, HttpResponseStatus.SEE_OTHER, Unpooled.buffer(0));
        resp.headers().set(HttpHeaderNames.LOCATION, "/a2a/tasks/" + escapeUrl(taskId) + "/stream");
        resp.headers().set(HttpHeaderNames.CONTENT_TYPE, "application/json");
        resp.headers().setInt(HttpHeaderNames.CONTENT_LENGTH, 0);
        ctx.writeAndFlush(resp);
    }

    /** #5483: percent-encode a path segment for the Location header. */
    private static String escapeUrl(String s) {
        return java.net.URLEncoder.encode(s, StandardCharsets.UTF_8);
    }

    private void handleSse(ChannelHandlerContext ctx, FullHttpRequest req) {
        String uri = req.uri();
        String taskId = uri.substring("/a2a/tasks/".length(), uri.length() - "/stream".length());
        readSnapshot(ctx, taskId, snap -> openStream(ctx, taskId, snap), failure -> {
            if (failure instanceof org.apache.eventmesh.runtime.cluster.MetaStoreUnavailableException) {
                // #5707: cannot tell whether the task exists — retryable, not a server bug.
                writeJson(ctx, HttpResponseStatus.SERVICE_UNAVAILABLE,
                    errJson("unavailable", "control-plane store unavailable"));
            } else {
                writeJson(ctx, HttpResponseStatus.INTERNAL_SERVER_ERROR, errJson("internal", "cannot read task"));
            }
        });
    }

    private void readSnapshot(ChannelHandlerContext context, String taskId,
                              java.util.function.Consumer<A2AGatewayService.TaskSnapshot> success,
                              java.util.function.Consumer<Throwable> onError) {
        var candidate = new CompletableFuture<A2AGatewayService.TaskSnapshot>();
        var existing = opening.putIfAbsent(taskId, candidate);
        var read = existing == null ? candidate : existing;
        read.whenCompleteAsync((snapshot, error) -> {
            if (context.channel().isActive()) {
                if (error == null) {
                    success.accept(snapshot);
                } else {
                    Throwable cause = error instanceof java.util.concurrent.CompletionException
                        && error.getCause() != null ? error.getCause() : error;
                    onError.accept(cause);
                }
            }
        }, context.executor());
        if (existing == null) {
            Thread.startVirtualThread(() -> {
                try {
                    var snapshot = gatewayService.getTaskStatus(taskId);
                    opening.remove(taskId, candidate);
                    candidate.complete(snapshot);
                } catch (RuntimeException failure) {
                    opening.remove(taskId, candidate);
                    candidate.completeExceptionally(failure);
                }
            });
        }
    }

    private void openStream(ChannelHandlerContext ctx, String taskId, A2AGatewayService.TaskSnapshot snap) {
        if (snap == null) {
            writeJson(ctx, HttpResponseStatus.NOT_FOUND,
                errJson("not_found", "unknown task: " + taskId));
            return;
        }

        DefaultHttpResponse headers = new DefaultHttpResponse(HttpVersion.HTTP_1_1, HttpResponseStatus.OK);
        headers.headers().set(HttpHeaderNames.CONTENT_TYPE, "text/event-stream");
        headers.headers().set(HttpHeaderNames.CACHE_CONTROL, "no-cache");
        headers.headers().set(HttpHeaderNames.TRANSFER_ENCODING, HttpHeaderValues.CHUNKED);
        headers.headers().set(HttpHeaderNames.CONNECTION, HttpHeaderValues.CLOSE);
        ctx.write(headers);
        TaskStream stream = new TaskStream(ctx, snap);
        stream.snapshot(snap);
        if (stream.finished) {
            return;
        }
        ctx.channel().closeFuture().addListener(closed -> stream.stop());
        if (stream.local) {
            gatewayService.registerStatusSubscriber(taskId, stream);
            stream.refresh();
        } else {
            stream.observePeer();
        }
    }

    private static boolean isTerminal(A2AGatewayService.TaskSnapshot snapshot) {
        return switch (snapshot.getState()) {
            case COMPLETED, CANCELLED, FAILED -> true;
            default -> false;
        };
    }

    private record StreamKey(String taskId, long epoch) {
    }

    private final class PeerRefresh {
        private final java.util.Set<TaskStream> streams = new java.util.HashSet<>();
        private java.util.concurrent.ScheduledFuture<?> timer;

        private void schedule(StreamKey key) {
            timer = streams.iterator().next().context.executor().schedule(() -> {
                peerRefreshes.computeIfPresent(key, (ignored, current) -> {
                    if (current == this) {
                        var observers = List.copyOf(streams);
                        Thread.startVirtualThread(() -> refresh(key, observers));
                    }
                    return current;
                });
            }, 1, TimeUnit.SECONDS);
        }

        private void refresh(StreamKey key, List<TaskStream> observers) {
            try {
                var snapshot = gatewayService.getTaskStatus(key.taskId());
                for (TaskStream stream : observers) {
                    stream.context.executor().execute(() -> stream.acceptRefresh(snapshot));
                }
            } catch (RuntimeException failure) {
                log.warn("Cannot refresh peer task {}", key.taskId(), failure);
            } finally {
                peerRefreshes.computeIfPresent(key, (ignored, current) -> {
                    if (current == this) {
                        schedule(key);
                    }
                    return current;
                });
            }
        }
    }

    private final class TaskStream implements A2AGatewayService.StatusSubscriber {
        private final ChannelHandlerContext context;
        private final String taskId;
        private final long taskEpoch;
        private final boolean local;
        private final StreamKey key;
        private A2AGatewayService.TaskState lastState;
        private boolean finished;

        private TaskStream(ChannelHandlerContext context, A2AGatewayService.TaskSnapshot initial) {
            this.context = context;
            this.taskId = initial.getRecord().taskId;
            this.taskEpoch = initial.getRecord().taskEpoch;
            this.key = new StreamKey(taskId, taskEpoch);
            this.local = gatewayService.tracksTask(taskId);
        }

        private void snapshot(A2AGatewayService.TaskSnapshot snapshot) {
            lastState = snapshot.getState();
            emit(snapshotJson(snapshot), isTerminal(snapshot));
        }

        private void observePeer() {
            if (!finished && context.channel().isActive()) {
                peerRefreshes.compute(key, (ignored, existing) -> {
                    PeerRefresh group = existing == null ? new PeerRefresh() : existing;
                    group.streams.add(this);
                    if (existing == null) {
                        group.schedule(key);
                    }
                    return group;
                });
            }
        }

        private void refresh() {
            readSnapshot(context, taskId, current -> {
                acceptRefresh(current);
                if (!gatewayService.tracksTask(taskId)) {
                    observePeer();
                }
            }, failure -> observePeer());
        }

        private void acceptRefresh(A2AGatewayService.TaskSnapshot current) {
            if (finished || !context.channel().isActive()) {
                return;
            }
            if (current == null || current.getRecord().taskEpoch != taskEpoch) {
                end();
            } else if (isTerminal(current) || lastState != current.getState()) {
                snapshot(current);
            }
        }

        @Override
        public void onStatus(String id, String state, String data) {
            context.executor().execute(() -> {
                Map<String, Object> update = new java.util.LinkedHashMap<>();
                update.put("taskId", id);
                update.put("state", state);
                if (data != null) {
                    update.put("data", data);
                }
                emit(safeJson(update), "completed".equals(state) || "failed".equals(state) || "cancelled".equals(state));
            });
        }

        private void emit(String json, boolean terminal) {
            if (finished || !context.channel().isActive()) {
                return;
            }
            context.writeAndFlush(new DefaultHttpContent(Unpooled.copiedBuffer(
                "data: " + json + "\n\n", StandardCharsets.UTF_8))).addListener(ChannelFutureListener.CLOSE_ON_FAILURE);
            if (terminal) {
                end();
            }
        }

        private void stop() {
            if (finished) {
                return;
            }
            finished = true;
            peerRefreshes.computeIfPresent(key, (ignored, group) -> {
                group.streams.remove(this);
                if (!group.streams.isEmpty()) {
                    return group;
                }
                group.timer.cancel(false);
                return null;
            });
            if (local) {
                gatewayService.unregisterStatusSubscriber(taskId, this);
            }
        }

        private void end() {
            stop();
            context.writeAndFlush(new DefaultLastHttpContent(Unpooled.copiedBuffer(
                "event: end\ndata: {}\n\n", StandardCharsets.UTF_8))).addListener(ChannelFutureListener.CLOSE);
        }
    }

    /** #5483: serialize a map to JSON, never failing the stream. */
    private static String safeJson(Object o) {
        try {
            return objectMapper.writeValueAsString(o);
        } catch (Exception e) {
            return "{}";
        }
    }

    private void handleHealth(ChannelHandlerContext ctx) {
        Map<String, Object> m = new java.util.LinkedHashMap<>();
        m.put("status", "ok");
        m.put("gatewayId", gatewayService.getGatewayId());
        writeJson(ctx, HttpResponseStatus.OK, safeJson(m));
    }

    // =========================================================================
    // #5482: agent registration endpoints
    // =========================================================================

    /** Default liveness TTL for an agent card registered without one (3× the SDK's 30s heartbeat). */
    private static final long DEFAULT_AGENT_TTL_MS = 90_000L;
    private static final String REGISTRATION_HEADER = "X-EventMesh-Registration-Id";

    /**
     * #5482: POST /a2a/agents — register an AgentCard. Body is the AgentCard JSON; the agent
     * id is the card's {@code name}. Optional {@code "ttlMs"} field overrides the liveness
     * window. Idempotent: re-registering replaces the card and resets liveness.
     */
    private void handleRegisterAgent(ChannelHandlerContext ctx, FullHttpRequest req) throws Exception {
        String body = req.content().toString(StandardCharsets.UTF_8);
        org.apache.eventmesh.protocol.a2a.model.AgentCard card;
        long ttlMs = DEFAULT_AGENT_TTL_MS;
        try {
            ObjectNode registration = objectMapper.readValue(body, ObjectNode.class);
            JsonNode ttl = registration.remove("ttlMs");
            if (ttl != null && ttl.isIntegralNumber() && ttl.canConvertToLong()) {
                ttlMs = ttl.longValue();
            }
            JsonNode payload = registration.has("card") ? registration.get("card") : registration;
            card = objectMapper.treeToValue(payload, org.apache.eventmesh.protocol.a2a.model.AgentCard.class);
        } catch (Exception e) {
            writeJson(ctx, HttpResponseStatus.BAD_REQUEST,
                errJson("bad_request", "malformed AgentCard body: " + e.getMessage()));
            return;
        }
        if (card == null || card.getName() == null || card.getName().isEmpty() || card.getName().contains("/")) {
            writeJson(ctx, HttpResponseStatus.BAD_REQUEST,
                errJson("bad_request", "AgentCard.name is required"));
            return;
        }
        try {
            gatewayService.getAgentCardRegistry().registerCard(
                org.apache.eventmesh.protocol.a2a.AgentIdentity.builder()
                    .orgId("default").unitId("default").agentId(card.getName()).build(),
                card, ttlMs, req.headers().get(REGISTRATION_HEADER));
        } catch (RuntimeException e) {
            writeJson(ctx, HttpResponseStatus.INTERNAL_SERVER_ERROR,
                errJson("internal", "registration failed: " + e.getMessage()));
            return;
        }
        Map<String, Object> m = new java.util.LinkedHashMap<>();
        m.put("agentId", card.getName());
        m.put("ttlMs", ttlMs);
        writeJson(ctx, HttpResponseStatus.OK, safeJson(m));
    }

    /**
     * #5482: DELETE /a2a/agents/{agentId} (also DELETE /a2a/agents with ?agentId=) — remove
     * an agent registration.
     */
    private void handleDeregisterAgent(ChannelHandlerContext ctx, FullHttpRequest req) {
        String agentId = agentIdFromUri(req.uri());
        String registrationId = req.headers().get(REGISTRATION_HEADER);
        if (agentId == null || agentId.contains("/")) {
            writeJson(ctx, HttpResponseStatus.BAD_REQUEST,
                errJson("bad_request", "agentId is required"));
            return;
        }
        boolean removed = gatewayService.getAgentCardRegistry().removeCard(
            org.apache.eventmesh.protocol.a2a.AgentIdentity.builder()
                .orgId("default").unitId("default").agentId(agentId).build(), registrationId);
        if (!removed) {
            writeJson(ctx, HttpResponseStatus.NOT_FOUND,
                errJson("not_found", "unknown agent: " + agentId));
            return;
        }
        writeJson(ctx, HttpResponseStatus.OK, "{\"agentId\":\"" + escapeJson(agentId) + "\"}");
    }

    /** #5482: GET /a2a/agents — list live agent ids (name + version + description). */
    private void handleListAgents(ChannelHandlerContext ctx) {
        java.util.List<String> ids = gatewayService.getAgentCardRegistry().listAgentIds();
        java.util.List<Map<String, Object>> agents = new java.util.ArrayList<>(ids.size());
        for (String id : ids) {
            org.apache.eventmesh.protocol.a2a.model.AgentCard card =
                gatewayService.getAgentCardRegistry().getCard(id);
            Map<String, Object> a = new java.util.LinkedHashMap<>();
            a.put("agentId", id);
            if (card != null) {
                a.put("name", card.getName());
                if (card.getVersion() != null) {
                    a.put("version", card.getVersion());
                }
                if (card.getDescription() != null) {
                    a.put("description", card.getDescription());
                }
            }
            agents.add(a);
        }
        Map<String, Object> out = new java.util.LinkedHashMap<>();
        out.put("agents", agents);
        out.put("total", agents.size());
        writeJson(ctx, HttpResponseStatus.OK, safeJson(out));
    }

    /** #5482: GET /a2a/agents/{agentId} — one agent card. */
    private void handleGetAgent(ChannelHandlerContext ctx, FullHttpRequest req) {
        String agentId = agentIdFromUri(req.uri());
        if (agentId == null) {
            writeJson(ctx, HttpResponseStatus.BAD_REQUEST,
                errJson("bad_request", "agentId is required"));
            return;
        }
        org.apache.eventmesh.protocol.a2a.model.AgentCard card =
            gatewayService.getAgentCardRegistry().getCard(agentId);
        if (card == null) {
            writeJson(ctx, HttpResponseStatus.NOT_FOUND,
                errJson("not_found", "unknown agent: " + agentId));
            return;
        }
        try {
            writeJson(ctx, HttpResponseStatus.OK, objectMapper.writeValueAsString(card));
        } catch (Exception e) {
            writeJson(ctx, HttpResponseStatus.INTERNAL_SERVER_ERROR, errJson("internal", "serialize failed"));
        }
    }

    /**
     * #5482: POST /a2a/agents/{agentId}/heartbeat — refresh the agent's liveness window. 404
     * for an unknown or stale agent (re-register via POST /a2a/agents).
     */
    private void handleAgentHeartbeat(ChannelHandlerContext ctx, FullHttpRequest req) {
        String agentId = agentIdFromHeartbeatUri(req.uri());
        String registrationId = req.headers().get(REGISTRATION_HEADER);
        if (agentId == null) {
            writeJson(ctx, HttpResponseStatus.BAD_REQUEST,
                errJson("bad_request", "agentId is required"));
            return;
        }
        // TTL can also be supplied in the body ({"ttlMs": 60000}); default above.
        long ttlMs = DEFAULT_AGENT_TTL_MS;
        String body = req.content().toString(StandardCharsets.UTF_8);
        if (body != null && !body.isEmpty()) {
            try {
                Map<String, Object> parsed = objectMapper.readValue(body, Map.class);
                Object ttl = parsed.get("ttlMs");
                if (ttl instanceof Number) {
                    ttlMs = ((Number) ttl).longValue();
                }
            } catch (Exception ignored) {
                // body is optional — a malformed one keeps the default TTL
            }
        }
        boolean ok = gatewayService.getAgentCardRegistry().heartbeat(agentId, ttlMs, registrationId);
        if (!ok) {
            writeJson(ctx, HttpResponseStatus.NOT_FOUND,
                errJson("not_found", "unknown or expired agent: " + agentId));
            return;
        }
        writeJson(ctx, HttpResponseStatus.OK, "{\"agentId\":\"" + escapeJson(agentId) + "\"}");
    }

    /** Extract the agentId path segment from /a2a/agents/{agentId}. */
    private static String agentIdFromUri(String uri) {
        if (uri == null) {
            return null;
        }
        String rest = uri.startsWith("/a2a/agents/") ? uri.substring("/a2a/agents/".length()) : "";
        int q = rest.indexOf('?');
        if (q >= 0) {
            String query = rest.substring(q + 1);
            rest = rest.substring(0, q);
            // also accept ?agentId=... for DELETE /a2a/agents?agentId=x
            for (Map.Entry<String, List<String>> e
                : new QueryStringDecoder("?" + query).parameters().entrySet()) {
                if ("agentId".equalsIgnoreCase(e.getKey()) && !e.getValue().isEmpty()) {
                    return e.getValue().get(0);
                }
            }
        }
        return rest.isEmpty() ? null : rest;
    }

    /** Extract the agentId from /a2a/agents/{agentId}/heartbeat. */
    private static String agentIdFromHeartbeatUri(String uri) {
        String rest = agentIdFromUri(uri);
        if (rest == null) {
            return null;
        }
        int cut = rest.lastIndexOf("/heartbeat");
        return cut > 0 ? rest.substring(0, cut) : rest;
    }

    // =========================================================================
    // Helpers
    // =========================================================================

    private void writeJson(ChannelHandlerContext ctx, HttpResponseStatus status, String json) {
        // #5483: Content-Length must be the UTF-8 byte length, not the char count — a non-ASCII
        // payload (e.g. Chinese task output in an error message) would otherwise be truncated or
        // produce an invalid response.
        byte[] body = json.getBytes(StandardCharsets.UTF_8);
        FullHttpResponse resp = new DefaultFullHttpResponse(
            HttpVersion.HTTP_1_1, status,
            Unpooled.wrappedBuffer(body));
        resp.headers().set(HttpHeaderNames.CONTENT_TYPE, "application/json");
        resp.headers().set(HttpHeaderNames.ACCESS_CONTROL_ALLOW_ORIGIN, "*");
        resp.headers().setInt(HttpHeaderNames.CONTENT_LENGTH, body.length);
        ctx.writeAndFlush(resp);
    }

    private String snapshotJson(A2AGatewayService.TaskSnapshot snap) {
        // #5483: built via Jackson so task ids / agent ids / context ids are JSON-escaped —
        // hand concatenation produced malformed or injectable output.
        Map<String, Object> m = new java.util.LinkedHashMap<>();
        m.put("taskId", snap.getRecord().taskId);
        m.put("state", snap.getState());
        m.put("targetAgent", snap.getRecord().agentId);
        m.put("createdAt", snap.getRecord().createdAtMs);
        m.put("updatedAt", snap.getRecord().updatedAtMs);
        if (snap.getRecord().output != null) {
            m.put("output", snap.getRecord().output);
        }
        if (snap.getParentTaskId() != null) {
            m.put("parentTaskId", snap.getParentTaskId());
        }
        if (snap.getRecord().contextId != null) {
            m.put("contextId", snap.getRecord().contextId);
        }
        return safeJson(m);
    }

    private String toJson(String taskId, A2AGatewayService.TaskResult r) {
        // #5483: Jackson-built so data / errorMessage are JSON-escaped.
        Map<String, Object> m = new java.util.LinkedHashMap<>();
        m.put("taskId", taskId);
        m.put("state", r.getState());
        if (r.getData() != null) {
            m.put("data", r.getData());
        }
        if (r.getErrorMessage() != null) {
            m.put("errorMessage", r.getErrorMessage());
        }
        return safeJson(m);
    }

    @Override
    public void exceptionCaught(ChannelHandlerContext ctx, Throwable cause) {
        log.error("Channel exception", cause);
        ctx.close();
    }
}
