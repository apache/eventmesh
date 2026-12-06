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
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.apache.eventmesh.api.SendCallback;
import org.apache.eventmesh.api.SendResult;
import org.apache.eventmesh.api.storage.MeshStoragePlugin;
import org.apache.eventmesh.common.wire.EventMeshFrame;
import org.apache.eventmesh.runtime.admin.UniAdminService;
import org.apache.eventmesh.runtime.ingress.UniIngressService;
import org.apache.eventmesh.runtime.offset.InMemoryOffsetStore;
import org.apache.eventmesh.runtime.security.FilterChain;
import org.apache.eventmesh.runtime.security.TokenAuthFilter;
import org.apache.eventmesh.runtime.security.gate.IdentityResolver;
import org.apache.eventmesh.runtime.security.gate.QuotaManager;
import org.apache.eventmesh.runtime.security.gate.SecurityGate;
import org.apache.eventmesh.runtime.security.gate.StaticIdentityResolver;

import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.HttpURLConnection;
import java.net.URI;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.Properties;
import java.util.Set;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.CopyOnWriteArrayList;

import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.Test;

/**
 * Issue #5455: the ACL principal and the quota key must be derived from the credential, not from
 * the caller-supplied {@code emtenantid} / {@code clientId}.
 *
 * <p>Before the fix a caller holding <i>any</i> valid token could claim <i>any</i> tenant: it
 * published to another tenant's topic by setting {@code emtenantid} in the payload, subscribed /
 * polled as another client by supplying its {@code clientId}, charged its throughput to a
 * competitor's quota bucket, and poisoned the audit trail with the forged principal.</p>
 */
class UniHttpServerCredentialIdentityTest {

    private static final String TOKEN_A = "tokenA";
    private static final String TOKEN_B = "tokenB";

    private UniHttpServer server;
    private RecordingQuotaManager quota;
    private int port;

    @AfterEach
    void tearDown() {
        if (server != null) {
            server.stop();
            server = null;
        }
    }

    private void boot() throws Exception {
        UniIngressService ingress = new UniIngressService(new InMemStorage(), new InMemoryOffsetStore());
        quota = new RecordingQuotaManager();
        server = new UniHttpServer(ingress, new UniAdminService(ingress))
            .withSecurityGate(new SecurityGate(
                new FilterChain(new TokenAuthFilter(Set.of(TOKEN_A, TOKEN_B))), quota, null))
            .withIdentityResolver(new StaticIdentityResolver(Map.of(
                TOKEN_A, IdentityResolver.Identity.of("tenantA", "clientA"),
                TOKEN_B, IdentityResolver.Identity.of("tenantB", "clientB"))));
        port = server.start(0);
    }

    // ---- (a) a tenantA token cannot publish as tenantB ----

    @Test
    void spoofedEmtenantidIsRejected() throws Exception {
        boot();
        String event = "{\"specversion\":\"1.0\",\"id\":\"e-1\",\"source\":\"s\",\"type\":\"t\",\"emtenantid\":\"%s\"}";

        assertEquals(403, call("POST", "/events/publish?topic=tenantB.orders",
            String.format(event, "tenantB"), TOKEN_A), "tenantA's token must not act as tenantB");
        assertEquals(202, call("POST", "/events/publish?topic=tenantA.orders",
            String.format(event, "tenantA"), TOKEN_A), "its own tenant is fine");
        // no emtenantid at all → the credential's tenant is used
        assertEquals(202, call("POST", "/events/publish?topic=tenantA.orders",
            "{\"specversion\":\"1.0\",\"id\":\"e-2\",\"source\":\"s\",\"type\":\"t\"}", TOKEN_A));
    }

    // ---- (b) a tenantA token cannot subscribe / poll as a tenantB client ----

    @Test
    void spoofedClientIdIsRejected() throws Exception {
        boot();
        assertEquals(403, call("POST", "/events/subscribe",
            "{\"clientId\":\"clientB\",\"topic\":\"tenantB.orders\",\"mode\":\"BROADCAST\"}", TOKEN_A),
            "tenantA's token must not subscribe as clientB");
        assertEquals(403, call("GET", "/events/poll?clientId=clientB", null, TOKEN_A),
            "tenantA's token must not poll clientB's buffer");
        assertEquals(403, call("GET", "/events/stream?clientId=clientB", null, TOKEN_A),
            "tenantA's token must not stream clientB's buffer");
        assertEquals(403, call("POST", "/events/unsubscribe", "{\"clientId\":\"clientB\"}", TOKEN_A),
            "tenantA's token must not unsubscribe clientB");

        // its own client id works, and may be omitted entirely (the credential carries it)
        assertEquals(200, call("POST", "/events/subscribe",
            "{\"clientId\":\"clientA\",\"topic\":\"tenantA.orders\",\"mode\":\"BROADCAST\"}", TOKEN_A));
        assertEquals(200, call("POST", "/events/subscribe",
            "{\"topic\":\"tenantA.orders\",\"mode\":\"BROADCAST\"}", TOKEN_A));
    }

    // ---- an unbound credential is not authenticated at all ----

    @Test
    void unboundCredentialIsRejected() throws Exception {
        boot();
        assertEquals(401, call("POST", "/events/publish?topic=tenantA.orders",
            "{\"specversion\":\"1.0\",\"id\":\"e-1\",\"source\":\"s\",\"type\":\"t\"}", "some-other-token"));
        assertEquals(401, call("POST", "/events/publish?topic=tenantA.orders",
            "{\"specversion\":\"1.0\",\"id\":\"e-1\",\"source\":\"s\",\"type\":\"t\"}", null));
    }

    // ---- (c) quota is charged to the authenticated tenant ----

    @Test
    void quotaIsChargedToTheAuthenticatedTenant() throws Exception {
        boot();
        assertEquals(202, call("POST", "/events/publish?topic=tenantA.orders",
            "{\"specversion\":\"1.0\",\"id\":\"e-1\",\"source\":\"s\",\"type\":\"t\"}", TOKEN_A));
        assertEquals(List.of("tenantA"), quota.keys(),
            "throughput must be charged to the credential's tenant, not to the payload or 'anonymous'");

        quota.keys().clear();
        assertEquals(200, call("POST", "/events/subscribe",
            "{\"topic\":\"tenantB.orders\",\"mode\":\"BROADCAST\"}", TOKEN_B));
        assertEquals(List.of("tenantB"), quota.keys());
    }

    // ---- the resolver itself ----

    @Test
    void staticResolverParsesThePropertyFormat() {
        StaticIdentityResolver resolver = StaticIdentityResolver.parse("t1=tenantA:clientA, t2=tenantB ,broken");
        assertEquals("tenantA", resolver.resolve("t1").tenantId());
        assertEquals("clientA", resolver.resolve("Bearer t1").clientId());
        assertEquals("tenantB", resolver.resolve("t2").tenantId());
        assertTrue(resolver.resolve("t2").clientId() == null);
        assertTrue(resolver.resolve("unknown") == null);
        assertTrue(resolver.resolve(null) == null);
        assertEquals(2, resolver.size());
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

    /** Records the quota key every charge was made against. */
    private static final class RecordingQuotaManager implements QuotaManager {

        private final List<String> keys = new CopyOnWriteArrayList<>();

        List<String> keys() {
            return keys;
        }

        @Override
        public boolean tryAcquire(String quotaKey, Resource resource, long units) {
            keys.add(quotaKey);
            return true;
        }

        @Override
        public void release(String quotaKey, Resource resource, long units) {
        }
    }

    private static final class InMemStorage implements MeshStoragePlugin {

        private final ConcurrentHashMap<String, List<EventMeshFrame>> queues = new ConcurrentHashMap<>();

        @Override
        public void init(Properties properties) {
        }

        @Override
        public void send(String topic, EventMeshFrame frame, SendCallback callback) {
            queues.computeIfAbsent(topic, k -> new CopyOnWriteArrayList<>()).add(frame);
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
