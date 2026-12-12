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

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertNotNull;

import org.apache.eventmesh.api.SendCallback;
import org.apache.eventmesh.api.SendResult;
import org.apache.eventmesh.api.storage.MeshStoragePlugin;
import org.apache.eventmesh.common.wire.EventMeshFrame;
import org.apache.eventmesh.runtime.admin.UniAdminService;
import org.apache.eventmesh.runtime.cluster.InMemoryMetaStore;
import org.apache.eventmesh.runtime.ingress.UniIngressService;
import org.apache.eventmesh.runtime.offset.InMemoryOffsetStore;
import org.apache.eventmesh.runtime.security.FilterChain;
import org.apache.eventmesh.runtime.security.TokenAuthFilter;
import org.apache.eventmesh.runtime.security.gate.SecurityGate;
import org.apache.eventmesh.runtime.session.AgentRegistrar;
import org.apache.eventmesh.runtime.session.BrokerGroupHealth;
import org.apache.eventmesh.runtime.session.Matchmaker;
import org.apache.eventmesh.runtime.session.SessionRegistry;

import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.HttpURLConnection;
import java.net.URI;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.Collections;
import java.util.List;
import java.util.Properties;

import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.Test;

/**
 * Issue #5454: the agent and session control plane must be authenticated with an administrative
 * credential distinct from the data-plane token, and a session may only be read / written / torn
 * down by one of its participants.
 *
 * <p>Before the fix none of the {@code /agent/*} / {@code /session/*} handlers called the gate at
 * all: an unauthenticated caller could register an agent with arbitrary capacity, unregister a
 * victim agent, replay another party's persisted session chunks and inject chunks into its
 * stream.</p>
 */
class UniHttpServerControlPlaneAuthTest {

    private static final String DATA_PLANE_TOKEN = "good-token";
    private static final String ADMIN_TOKEN = "admin-secret";

    private static final String[][] CONTROL_PLANE_ENDPOINTS = {
        {"POST", "/agent/register"},
        {"POST", "/agent/ready"},
        {"POST", "/agent/heartbeat"},
        {"POST", "/agent/unregister"},
        {"POST", "/session/open"},
        {"GET", "/session/recommend?clientId=c1"},
        {"POST", "/session/close/s-1"},
        {"POST", "/session/stream/s-1"},
        {"POST", "/session/publish/s-1"},
        {"GET", "/session/subscribe/s-1"},
    };

    private UniHttpServer server;
    private UniIngressService ingress;
    private SessionRegistry registry;
    private Matchmaker matchmaker;
    private int port;

    @AfterEach
    void tearDown() {
        if (server != null) {
            server.stop();
            server = null;
        }
    }

    private void boot(String adminToken) throws Exception {
        ingress = new UniIngressService(new InMemStorage(), new InMemoryOffsetStore());
        registry = new SessionRegistry(new InMemoryMetaStore(), 30_000L);
        matchmaker = new Matchmaker(registry, BrokerGroupHealth.alwaysHealthy(), 1_800_000L);
        server = new UniHttpServer(ingress, new UniAdminService(ingress))
            .withSecurityGate(new SecurityGate(
                new FilterChain(new TokenAuthFilter(Collections.singleton(DATA_PLANE_TOKEN))), null, null))
            .withAgentRegistrar(new AgentRegistrar(registry, p -> {
            }, "agent-parent-0", "client-parent"))
            .withMatchmaker(matchmaker)
            .withAdminToken(adminToken);
        port = server.start(0);
    }

    // ---- 1. fail closed without a control-plane credential ----

    @Test
    void controlPlaneIsFailClosedWithoutAnAdminToken() throws Exception {
        boot(null);
        for (String[] endpoint : CONTROL_PLANE_ENDPOINTS) {
            assertEquals(503, call(endpoint[0], endpoint[1], "{\"agentId\":\"a1\"}", "Bearer " + ADMIN_TOKEN),
                endpoint[0] + " " + endpoint[1] + " must be locked when no control-plane token is configured");
        }
    }

    // ---- 2. the data-plane token grants nothing on the control plane ----

    @Test
    void dataPlaneTokenIsRejectedOnTheControlPlane() throws Exception {
        boot(ADMIN_TOKEN);
        for (String[] endpoint : CONTROL_PLANE_ENDPOINTS) {
            assertEquals(401, call(endpoint[0], endpoint[1], "{\"agentId\":\"a1\"}", DATA_PLANE_TOKEN),
                endpoint[0] + " " + endpoint[1] + " must not accept the data-plane token");
            assertEquals(401, call(endpoint[0], endpoint[1], "{\"agentId\":\"a1\"}", null),
                endpoint[0] + " " + endpoint[1] + " must reject an anonymous caller");
        }
    }

    // ---- 3. the control-plane credential works ----

    @Test
    void adminCredentialServesTheAgentControlPlane() throws Exception {
        boot(ADMIN_TOKEN);
        assertEquals(200, call("POST", "/agent/register",
            "{\"agentId\":\"a1\",\"capabilities\":[\"m1\"],\"capacity\":4}", "Bearer " + ADMIN_TOKEN));
        assertEquals(200, call("POST", "/agent/ready", "{\"agentId\":\"a1\"}", "Bearer " + ADMIN_TOKEN));
        assertEquals(200, call("POST", "/agent/heartbeat",
            "{\"agentId\":\"a1\",\"activeSessions\":1}", "Bearer " + ADMIN_TOKEN));
        assertEquals(200, call("POST", "/agent/unregister", "{\"agentId\":\"a1\"}", "Bearer " + ADMIN_TOKEN));
    }

    // ---- 4. cross-session access is refused ----

    @Test
    void participantOfOneSessionCannotTouchAnother() throws Exception {
        boot(ADMIN_TOKEN);
        registry.registerAgent("a1", "agent-parent-0", List.of("m1"), 10);
        registry.markAgentReady("a1");

        String sessionA = matchmaker.open("clientA", null).sessionId();
        String sessionB = matchmaker.open("clientB", null).sessionId();
        assertNotNull(registry.session(sessionA));

        // a valid control-plane credential alone is not enough — the caller must be a participant
        assertEquals(403, call("POST", "/session/close/" + sessionB,
            "{\"clientId\":\"clientA\"}", "Bearer " + ADMIN_TOKEN),
            "clientA must not close clientB's session");
        assertEquals(403, call("GET", "/session/subscribe/" + sessionB + "?clientId=clientA",
            null, "Bearer " + ADMIN_TOKEN),
            "clientA must not replay clientB's session chunks");
        assertEquals(403, call("POST", "/session/publish/" + sessionB,
            "{\"clientId\":\"clientA\",\"seq\":1,\"chunk\":\"injected\"}", "Bearer " + ADMIN_TOKEN),
            "clientA must not inject into clientB's session");

        // the agent side of the session is a participant too
        assertEquals(200, call("POST", "/session/close/" + sessionA,
            "{\"agentId\":\"a1\"}", "Bearer " + ADMIN_TOKEN));
        // an unknown session is a 404, not an open door
        assertEquals(404, call("POST", "/session/close/s-unknown",
            "{\"clientId\":\"clientA\"}", "Bearer " + ADMIN_TOKEN));
    }

    private int call(String method, String path, String body, String auth) throws IOException {
        HttpURLConnection conn = (HttpURLConnection) URI.create("http://127.0.0.1:" + port + path)
            .toURL().openConnection();
        conn.setRequestMethod(method);
        conn.setRequestProperty("Connection", "close");
        if (auth != null) {
            conn.setRequestProperty("Authorization", auth);
        }
        if (!"GET".equals(method)) {
            conn.setDoOutput(true);
            conn.setRequestProperty("Content-Type", "application/json");
            try (OutputStream out = conn.getOutputStream()) {
                out.write(body.getBytes(StandardCharsets.UTF_8));
            }
        }
        int status = conn.getResponseCode();
        try (InputStream is = status < 400 ? conn.getInputStream() : conn.getErrorStream()) {
            if (is != null) {
                is.readAllBytes();
            }
        } catch (IOException ignored) {
            // best effort drain
        }
        conn.disconnect();
        return status;
    }

    @Test
    void boundParticipantCanOperateOwnSessionButCannotImpersonateOrCrossAccess() throws Exception {
        var identities = org.apache.eventmesh.runtime.security.gate.StaticIdentityResolver.parse(
            "tok-alice=tenantA:alice,tok-bob=tenantB:bob,tok-agent=tenantA:agent-1");
        boot(ADMIN_TOKEN);
        server.withIdentityResolver(identities);

        // Agent registers itself with its own bound credential
        assertEquals(200, request("POST", "/agent/register", "tok-agent",
            "{\"agentId\":\"agent-1\",\"capabilities\":[\"gpt-4o\"],\"capacity\":10}"));
        assertEquals(200, request("POST", "/agent/ready", "tok-agent", "{\"agentId\":\"agent-1\"}"));
        // Agent cannot register or unregister as another agent
        assertEquals(403, request("POST", "/agent/register", "tok-agent",
            "{\"agentId\":\"agent-2\",\"capabilities\":[\"gpt-4o\"],\"capacity\":10}"));
        assertEquals(403, request("POST", "/agent/unregister", "tok-agent", "{\"agentId\":\"agent-2\"}"));

        // Alice cannot open a session claiming to be Bob
        assertEquals(403, request("POST", "/session/open", "tok-alice", "{\"clientId\":\"bob\"}"));
        // Non-admin cannot access /session/recommend
        assertEquals(403, request("GET", "/session/recommend?clientId=alice", "tok-alice", null));
        assertEquals(200, request("GET", "/session/recommend?clientId=alice", ADMIN_TOKEN, null));

        // Create a session owned by alice & agent-1
        var openRes = matchmaker.open("alice", "gpt-4o");
        String sessionId = openRes.sessionId();

        // Bob cannot close or publish to Alice's session (even if he claims clientId=alice)
        assertEquals(403, request("POST", "/session/close/" + sessionId, "tok-bob", "{\"clientId\":\"alice\"}"));
        assertEquals(403, request("POST", "/session/close/" + sessionId, "tok-bob", "{\"clientId\":\"bob\"}"));
        assertEquals(403, request("POST", "/session/publish/" + sessionId, "tok-bob",
            "{\"clientId\":\"alice\",\"chunk\":\"hi\",\"seq\":0,\"done\":true}"));

        // Alice can close her own session without needing the admin token
        assertEquals(200, request("POST", "/session/close/" + sessionId, "tok-alice", "{}"));

        // Missing or invalid credentials return 401
        assertEquals(401, request("POST", "/session/open", null, "{}"));
        assertEquals(401, request("POST", "/session/open", "   ", "{}"));
        assertEquals(401, request("POST", "/session/open", "unknown-token", "{}"));

        // Query-based identity spoofing is rejected with 403
        var session2 = matchmaker.open("alice", "gpt-4o");
        assertEquals(403, request("GET", "/session/subscribe/" + session2.sessionId() + "?clientId=alice",
            "tok-bob", null));
        assertEquals(403, request("POST", "/session/stream/" + session2.sessionId() + "?clientId=alice",
            "tok-bob", "{\"prompt\":\"hi\"}"));
    }

    private int request(String method, String path, String bearerToken, String body) throws IOException {
        HttpURLConnection conn = (HttpURLConnection) URI.create("http://127.0.0.1:" + port + path).toURL()
            .openConnection();
        conn.setRequestMethod(method);
        if (bearerToken != null) {
            conn.setRequestProperty("Authorization", "Bearer " + bearerToken);
        }
        if (body != null) {
            conn.setDoOutput(true);
            conn.setRequestProperty("Content-Type", "application/json");
            try (OutputStream os = conn.getOutputStream()) {
                os.write(body.getBytes(StandardCharsets.UTF_8));
            }
        }
        int status = conn.getResponseCode();
        conn.disconnect();
        return status;
    }

    private static final class InMemStorage implements MeshStoragePlugin {

        @Override
        public void init(Properties properties) {
        }

        @Override
        public void send(String topic, EventMeshFrame frame, SendCallback callback) {
            SendResult result = new SendResult();
            result.setMessageId(frame.attributes().get("id"));
            result.setTopic(topic);
            callback.onSuccess(result);
        }

        @Override
        public List<EventMeshFrame> poll(String topic, int partition, long startOffset, int maxEvents, long timeoutMs) {
            return new ArrayList<>();
        }

        @Override
        public void assignPartitions(String topic, List<Integer> partitions) {
        }

        @Override
        public void commitOffset(String topic, int partition, long offset) {
        }

        @Override
        public boolean isStarted() {
            return true;
        }

        @Override
        public boolean isClosed() {
            return false;
        }

        @Override
        public void start() {
        }

        @Override
        public void shutdown() {
        }
    }
}
