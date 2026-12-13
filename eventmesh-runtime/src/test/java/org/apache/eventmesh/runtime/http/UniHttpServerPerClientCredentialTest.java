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
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertTrue;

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
import org.apache.eventmesh.runtime.security.gate.IdentityResolver;
import org.apache.eventmesh.runtime.security.gate.SecurityGate;
import org.apache.eventmesh.runtime.security.gate.StaticIdentityResolver;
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
import java.util.Map;
import java.util.Properties;

import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.Test;

/**
 * Issue #5480: a lower-privilege per-client/per-agent credential for the control plane, with the
 * participant derived from the authenticated principal rather than the caller-supplied id.
 *
 * <p>Acceptance (enforce mode): an SDK client with its per-client token opens a session and streams;
 * no token gives 401; client A cannot act as client B; an agent credential cannot register as a
 * different agent.</p>
 *
 * <p>Credentials below are bound through the {@code -Deventmesh.security.identities} map
 * ({@link StaticIdentityResolver}), the same map that binds the data-plane principal (#5455).</p>
 */
class UniHttpServerPerClientCredentialTest {

    private static final String ADMIN_TOKEN = "admin-secret";
    private static final String TOKEN_A = "token-clientA";
    private static final String TOKEN_B = "token-clientB";
    private static final String TOKEN_AGENT = "token-agent1";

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

    /** Identity map: clientA → clientA, clientB → clientB, agent1 → agent1 (as agentId). */
    private void boot() throws Exception {
        ingress = new UniIngressService(new InMemStorage(), new InMemoryOffsetStore());
        registry = new SessionRegistry(new InMemoryMetaStore(), 30_000L);
        matchmaker = new Matchmaker(registry, BrokerGroupHealth.alwaysHealthy(), 1_800_000L);
        server = new UniHttpServer(ingress, new UniAdminService(ingress))
            .withSecurityGate(new SecurityGate(
                new FilterChain(new TokenAuthFilter(Collections.singleton(TOKEN_A))), null, null))
            .withAgentRegistrar(new AgentRegistrar(registry, p -> {
            }, "agent-parent-0", "client-parent"))
            .withMatchmaker(matchmaker)
            .withAdminToken(ADMIN_TOKEN)
            .withIdentityResolver(new StaticIdentityResolver(Map.of(
                TOKEN_A, IdentityResolver.Identity.of("tenantA", "clientA"),
                TOKEN_B, IdentityResolver.Identity.of("tenantB", "clientB"),
                TOKEN_AGENT, IdentityResolver.Identity.of("tenantA", "agent1"))));
        port = server.start(0);
    }

    /** Boot with no identity map — the plane stays admin-only (legacy #5454). */
    private void bootAdminOnly() throws Exception {
        ingress = new UniIngressService(new InMemStorage(), new InMemoryOffsetStore());
        registry = new SessionRegistry(new InMemoryMetaStore(), 30_000L);
        matchmaker = new Matchmaker(registry, BrokerGroupHealth.alwaysHealthy(), 1_800_000L);
        server = new UniHttpServer(ingress, new UniAdminService(ingress))
            .withAgentRegistrar(new AgentRegistrar(registry, p -> {
            }, "agent-parent-0", "client-parent"))
            .withMatchmaker(matchmaker)
            .withAdminToken(ADMIN_TOKEN);
        port = server.start(0);
    }

    // ---- 1. a per-client token opens a session and streams (acceptance) ----

    @Test
    void perClientCredentialOpensAndStreams() throws Exception {
        boot();
        registry.registerAgent("agent1", "agent-parent-0", List.of("m1"), 10);
        registry.markAgentReady("agent1");

        // /session/open as clientA with clientA's own token
        String sid = openSessionId("{\"clientId\":\"clientA\",\"model\":\"m1\"}", "Bearer " + TOKEN_A);
        assertEquals(true, sid != null && !sid.isEmpty(),
            "clientA's token must open a session as clientA");
        // the session really belongs to clientA
        assertEquals(200, call("POST", "/session/close/" + sid,
            "{\"clientId\":\"clientA\"}", "Bearer " + TOKEN_A),
            "clientA must close its own session");
    }

    @Test
    void perAgentCredentialRegistersAndHeartbeats() throws Exception {
        boot();
        assertEquals(200, call("POST", "/agent/register",
            "{\"agentId\":\"agent1\",\"capabilities\":[\"m1\"],\"capacity\":4}", "Bearer " + TOKEN_AGENT),
            "agent1's credential must register agent1");
        assertEquals(200, call("POST", "/agent/ready", "{\"agentId\":\"agent1\"}",
            "Bearer " + TOKEN_AGENT));
        assertEquals(200, call("POST", "/agent/heartbeat",
            "{\"agentId\":\"agent1\",\"activeSessions\":1}", "Bearer " + TOKEN_AGENT));
    }

    // ---- 2. no token / bad token gives 401 ----

    @Test
    void missingTokenIsRejected() throws Exception {
        boot();
        assertEquals(401, call("POST", "/session/open", "{\"clientId\":\"clientA\"}", null),
            "anonymous caller must be rejected even with an identity map configured");
        assertEquals(401, call("POST", "/session/open", "{\"clientId\":\"clientA\"}",
            "Bearer not-a-credential"),
            "an unknown credential must be rejected");
    }

    @Test
    void adminOnlyModeRejectsIdentityTokens() throws Exception {
        bootAdminOnly();
        // a ready agent is needed for /session/open to reach matchmaking and answer 200
        registry.registerAgent("agent1", "agent-parent-0", List.of("m1"), 10);
        registry.markAgentReady("agent1");
        // the identity map is absent, so per-client tokens are not credentials on the control plane
        assertEquals(401, call("POST", "/session/open", "{\"clientId\":\"clientA\"}",
            "Bearer " + TOKEN_A));
        assertEquals(200, call("POST", "/session/open", "{\"clientId\":\"clientA\"}",
            "Bearer " + ADMIN_TOKEN));
    }

    // ---- 3. client A cannot act as client B ----

    @Test
    void clientACannotActAsClientB() throws Exception {
        boot();
        registry.registerAgent("agent1", "agent-parent-0", List.of("m1"), 10);
        registry.markAgentReady("agent1");

        // clientB opens its own session
        String openB = "{\"clientId\":\"clientB\",\"model\":\"m1\"}";
        String sidB = openSessionId(openB, "Bearer " + TOKEN_B);

        // clientA's token must not open a session claiming to be clientB
        assertEquals(403, call("POST", "/session/open", "{\"clientId\":\"clientB\"}",
            "Bearer " + TOKEN_A),
            "clientA's credential must not open a session as clientB");
        // clientA's token must not close clientB's session
        assertEquals(403, call("POST", "/session/close/" + sidB,
            "{\"clientId\":\"clientA\"}", "Bearer " + TOKEN_A),
            "clientA must not close clientB's session");
        // clientA's token must not replay clientB's session chunks
        assertEquals(403, call("GET", "/session/subscribe/" + sidB + "?clientId=clientA",
            null, "Bearer " + TOKEN_A),
            "clientA must not subscribe to clientB's session");
        // clientA's token must not inject into clientB's stream
        assertEquals(403, call("POST", "/session/publish/" + sidB,
            "{\"clientId\":\"clientA\",\"seq\":1,\"chunk\":\"injected\"}", "Bearer " + TOKEN_A),
            "clientA must not publish into clientB's session");

        // clientB itself still works
        assertEquals(200, call("POST", "/session/close/" + sidB,
            "{\"clientId\":\"clientB\"}", "Bearer " + TOKEN_B));
    }

    @Test
    void agentCredentialCannotRegisterAsAnotherAgent() throws Exception {
        boot();
        assertEquals(403, call("POST", "/agent/register",
            "{\"agentId\":\"agent2\",\"capabilities\":[\"m1\"],\"capacity\":4}",
            "Bearer " + TOKEN_AGENT),
            "agent1's credential must not register agent2");
    }

    // ---- 4. a bound credential may not spoof a different id in the body even on /session/* ----

    @Test
    void boundCredentialCannotSpoofIdOnSessionPath() throws Exception {
        boot();
        registry.registerAgent("agent1", "agent-parent-0", List.of("m1"), 10);
        registry.markAgentReady("agent1");
        String sidA = openSessionId("{\"clientId\":\"clientA\"}", "Bearer " + TOKEN_A);

        // clientA's token claims agent1 in the close body — must be rejected (bound to clientA)
        assertEquals(403, call("POST", "/session/close/" + sidA,
            "{\"agentId\":\"agent1\"}", "Bearer " + TOKEN_A));
        // admin (unbound) may act as any participant — closing as the agent side is fine
        assertEquals(200, call("POST", "/session/close/" + sidA,
            "{\"agentId\":\"agent1\"}", "Bearer " + ADMIN_TOKEN));
    }

    // ---- 5. mode-2 free-form keys are capabilities shared by both parties, not owned sessions ----

    @Test
    void mode2KeyIsUsableByBothParties() throws Exception {
        boot();
        String key = "ps-session-" + System.nanoTime();

        // The publisher and the subscriber are different principals by design: neither may be
        // locked out by the other, and neither may claim the key for itself.
        int publishA = call("POST", "/session/publish/" + key, "{\"chunk\":\"hi\"}", "Bearer " + TOKEN_A);
        assertTrue(passesParticipantCheck(publishA),
            "clientA must pass the participant check on a mode-2 key (status=" + publishA + ")");
        int subscribeB = call("GET", "/session/subscribe/" + key, null, "Bearer " + TOKEN_B);
        assertTrue(passesParticipantCheck(subscribeB),
            "clientB must pass the participant check on the same key (status=" + subscribeB + ")");
        int publishAdmin = call("POST", "/session/publish/" + key,
            "{\"clientId\":\"clientA\",\"chunk\":\"again\"}", "Bearer " + ADMIN_TOKEN);
        assertTrue(passesParticipantCheck(publishAdmin),
            "the admin credential keeps full control of a mode-2 key (status=" + publishAdmin + ")");

        // No ownership is recorded, so nothing is persisted for a free-form key.
        assertNull(registry.session(key), "a mode-2 key must not be written to the session store");
    }

    @Test
    void mode2RejectsWeakOrMalformedKeys() throws Exception {
        boot();
        // Too short to be unguessable.
        assertEquals(400, call("POST", "/session/publish/short-key", "{\"chunk\":\"hi\"}",
            "Bearer " + TOKEN_A));
        assertEquals(400, call("GET", "/session/subscribe/short-key", null, "Bearer " + TOKEN_B));
        // Path / topic-name characters are refused so the key stays one lite-topic segment.
        assertEquals(400, call("POST", "/session/publish/ps-session-1234567890/../etc",
            "{\"chunk\":\"hi\"}", "Bearer " + TOKEN_A));
        assertEquals(400, call("POST", "/session/publish/" + "k".repeat(129), "{\"chunk\":\"hi\"}",
            "Bearer " + TOKEN_A));
        // A 16-character key is the accepted minimum.
        assertTrue(passesParticipantCheck(call("POST", "/session/publish/" + "k".repeat(16),
            "{\"chunk\":\"hi\"}", "Bearer " + TOKEN_A)));
    }

    @Test
    void boundCredentialCannotSpoofIdOnMode2Key() throws Exception {
        boot();
        String key = "ps-session-" + System.nanoTime();
        assertEquals(403, call("POST", "/session/publish/" + key,
            "{\"clientId\":\"clientB\",\"chunk\":\"injected\"}", "Bearer " + TOKEN_A),
            "clientA's credential must not act as clientB on a mode-2 key");
        assertEquals(403, call("GET", "/session/subscribe/" + key + "?clientId=clientB",
            null, "Bearer " + TOKEN_A));
        assertTrue(passesParticipantCheck(call("POST", "/session/publish/" + key,
            "{\"clientId\":\"clientA\",\"chunk\":\"ok\"}", "Bearer " + TOKEN_A)));
    }

    @Test
    void mode1UnknownSessionStaysStrict() throws Exception {
        boot();
        String unknown = "s-never-opened-" + System.nanoTime();
        // Anonymous is rejected at the credential check.
        assertEquals(401, call("POST", "/session/close/" + unknown, "{}", null));
        // Mode-1 paths never create a session: unknown means 404 for bound and admin callers.
        assertEquals(404, call("POST", "/session/close/" + unknown,
            "{\"clientId\":\"clientA\"}", "Bearer " + TOKEN_A));
        assertEquals(404, call("POST", "/session/close/" + unknown,
            "{\"clientId\":\"clientA\"}", "Bearer " + ADMIN_TOKEN));
        assertEquals(404, call("POST", "/session/stream/" + unknown,
            "{\"clientId\":\"clientA\",\"prompt\":\"hi\"}", "Bearer " + TOKEN_A));
        // A bound credential may not act as another principal even on an unknown session.
        assertEquals(403, call("POST", "/session/close/" + unknown,
            "{\"clientId\":\"clientB\"}", "Bearer " + TOKEN_A));
    }

    /** The participant check passed when the request reached the handler (which answers 501/503 without a router). */
    private static boolean passesParticipantCheck(int status) {
        return status != 400 && status != 401 && status != 403 && status != 404;
    }

    private String openSessionId(String body, String auth) throws IOException {
        String resp = body("POST", "/session/open", body, auth);
        return resp == null ? null : extract("sessionId", resp);
    }

    private static String extract(String field, String json) {
        int idx = json.indexOf("\"" + field + "\":");
        if (idx < 0) {
            return null;
        }
        int start = json.indexOf('"', idx + field.length() + 2);
        int end = json.indexOf('"', start + 1);
        return start < 0 || end < 0 ? null : json.substring(start + 1, end);
    }

    private String body(String method, String path, String body, String auth) throws IOException {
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
        InputStream is = status < 400 ? conn.getInputStream() : conn.getErrorStream();
        if (is == null) {
            conn.disconnect();
            return null;
        }
        String resp = new String(is.readAllBytes(), StandardCharsets.UTF_8);
        conn.disconnect();
        return status < 400 ? resp : null;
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
