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

import org.apache.eventmesh.runtime.session.AgentRegistrar;

import java.io.IOException;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.List;
import java.util.Map;

import com.fasterxml.jackson.databind.JsonNode;
import com.sun.net.httpserver.HttpExchange;

/**
 * The {@code /agent/*} endpoint family — agent registration and liveness against the
 * {@link AgentRegistrar}.
 *
 * <p>Extracted from {@code UniHttpServer} as the first step of splitting its endpoint families
 * (issue #5515). The four handlers were self-contained apart from three shared concerns, which
 * stay in {@code UniHttpServer} behind the narrow {@link Support} interface so the security
 * logic is not duplicated:</p>
 *
 * <ul>
 *   <li>{@link Support#writeJson} — response writing</li>
 *   <li>{@link Support#resolveParticipant} — the participant-identity check, which is the
 *       security-critical part: it binds the {@code agentId} a caller claims to the identity the
 *       gate resolved from the credential, and refuses a mismatch with 403</li>
 *   <li>the parsed body, passed in as a {@link Request}</li>
 * </ul>
 */
final class AgentEndpoints {

    /**
     * The pieces of {@code UniHttpServer} this family needs; implemented there.
     *
     * <p>The parsed body and the identity the gate resolved are passed to each handler as an
     * explicit {@link Request} rather than re-read from the exchange: the gate resolves them
     * once before the handler runs, and reading them twice would let a handler see a different
     * body than the one that was authorized.</p>
     */
    interface Support {

        void writeJson(HttpExchange exchange, int status, Object body) throws IOException;

        /**
         * Resolve the participant this request may act as, or write the error response and
         * return {@code null}. {@code claimed} is what the caller asked for; it is honoured
         * only for an admin credential, otherwise the authenticated identity wins and a
         * mismatch is refused.
         */
        String resolveParticipant(Request request, String claimed, String fieldName) throws IOException;
    }

    /** What the gate already resolved for this request. Subclassed by the caller to carry the target. */
    static class Request {

        private final HttpExchange exchange;
        private final JsonNode body;

        Request(HttpExchange exchange, JsonNode body) {
            this.exchange = exchange;
            this.body = body;
        }

        HttpExchange exchange() {
            return exchange;
        }

        /** The parsed JSON body, or {@code null} when the request carried none. */
        JsonNode json() {
            return body;
        }
    }

    private final Support support;
    /**
     * The registrar is resolved per call rather than captured, because the server wires it in
     * after construction (withAgentRegistrar); capturing it here would pin a stale value.
     * Null (no agent runtime wired) makes every handler answer 503.
     */
    private final java.util.function.Supplier<AgentRegistrar> registrar;

    AgentEndpoints(Support support, java.util.function.Supplier<AgentRegistrar> registrar) {
        this.support = support;
        this.registrar = registrar;
    }

    void register(Request request) throws IOException {
        if (!"POST".equals(request.exchange().getRequestMethod())) {
            support.writeJson(request.exchange(), 405, HttpJson.error("method not allowed"));
            return;
        }
        if (registrar.get() == null) {
            support.writeJson(request.exchange(), 503, HttpJson.error("agent registrar not configured"));
            return;
        }
        JsonNode body = request.json();
        String agentId = support.resolveParticipant(request, HttpJson.text(body, "agentId"), "agentId");
        if (agentId == null) {
            return;
        }
        int capacity = body.has("capacity") ? body.get("capacity").asInt() : 100;
        List<String> caps = new ArrayList<>();
        if (body.has("capabilities") && body.get("capabilities").isArray()) {
            body.get("capabilities").forEach(n -> caps.add(n.asText()));
        }
        try {
            AgentRegistrar.RegisterResult res = registrar.get().register(agentId, caps, capacity);
            Map<String, Object> out = new HashMap<>();
            out.put("parent", res.parent());
            out.put("clientParent", res.clientParent());
            support.writeJson(request.exchange(), 200, out);
        } catch (org.apache.eventmesh.runtime.cluster.MetaStoreUnavailableException unavailable) {
            // #5707: the control-plane store could not confirm the registration.
            support.writeJson(request.exchange(), 503, HttpJson.error("control-plane store unavailable"));
        } catch (Exception e) {
            support.writeJson(request.exchange(), 500, HttpJson.error("register failed: " + e.getMessage()));
        }
    }

    void ready(Request request) throws IOException {
        if (!"POST".equals(request.exchange().getRequestMethod())) {
            support.writeJson(request.exchange(), 405, HttpJson.error("method not allowed"));
            return;
        }
        if (registrar.get() == null) {
            support.writeJson(request.exchange(), 503, HttpJson.error("agent registrar not configured"));
            return;
        }
        String agentId = support.resolveParticipant(request,
            HttpJson.text(request.json(), "agentId"), "agentId");
        if (agentId == null) {
            return;
        }
        support.writeJson(request.exchange(), registrar.get().ready(agentId) ? 200 : 404, HttpJson.ack("ok"));
    }

    void heartbeat(Request request) throws IOException {
        if (!"POST".equals(request.exchange().getRequestMethod())) {
            support.writeJson(request.exchange(), 405, HttpJson.error("method not allowed"));
            return;
        }
        if (registrar.get() == null) {
            support.writeJson(request.exchange(), 503, HttpJson.error("agent registrar not configured"));
            return;
        }
        JsonNode body = request.json();
        String agentId = support.resolveParticipant(request, HttpJson.text(body, "agentId"), "agentId");
        if (agentId == null) {
            return;
        }
        int activeSessions = body.has("activeSessions") ? body.get("activeSessions").asInt() : 0;
        support.writeJson(request.exchange(), registrar.get().heartbeat(agentId, activeSessions) ? 200 : 404,
            HttpJson.ack("ok"));
    }

    void unregister(Request request) throws IOException {
        if (!"POST".equals(request.exchange().getRequestMethod())) {
            support.writeJson(request.exchange(), 405, HttpJson.error("method not allowed"));
            return;
        }
        if (registrar.get() == null) {
            support.writeJson(request.exchange(), 503, HttpJson.error("agent registrar not configured"));
            return;
        }
        String agentId = support.resolveParticipant(request,
            HttpJson.text(request.json(), "agentId"), "agentId");
        if (agentId == null) {
            return;
        }
        registrar.get().unregister(agentId);
        support.writeJson(request.exchange(), 200, HttpJson.ack("ok"));
    }
}
