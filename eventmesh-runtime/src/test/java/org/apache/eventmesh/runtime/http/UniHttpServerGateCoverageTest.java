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
import org.apache.eventmesh.runtime.cluster.ClusterCoordinator;
import org.apache.eventmesh.runtime.cluster.ClusterSubscriptionStore;
import org.apache.eventmesh.runtime.cluster.InMemoryMetaStore;
import org.apache.eventmesh.runtime.ingress.UniIngressService;
import org.apache.eventmesh.runtime.offset.InMemoryOffsetStore;
import org.apache.eventmesh.runtime.push.PushService;
import org.apache.eventmesh.runtime.security.FilterChain;
import org.apache.eventmesh.runtime.security.FilterContext;
import org.apache.eventmesh.runtime.security.FilterVerdict;
import org.apache.eventmesh.runtime.security.IngressFilter;
import org.apache.eventmesh.runtime.security.TokenAuthFilter;
import org.apache.eventmesh.runtime.security.gate.IdentityResolver;
import org.apache.eventmesh.runtime.security.gate.QuotaManager.Resource;
import org.apache.eventmesh.runtime.security.gate.SecurityGate;
import org.apache.eventmesh.runtime.security.gate.TenantQuotaManager;
import org.apache.eventmesh.runtime.subscription.DistributionMode;
import org.apache.eventmesh.runtime.subscription.SubscriptionManager;
import org.apache.eventmesh.runtime.transport.http.EventMeshMessageHttpCodec;
import org.apache.eventmesh.runtime.transport.http.LegacyHttpBridge;

import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.HttpURLConnection;
import java.net.URI;
import java.net.http.HttpClient;
import java.net.http.WebSocket;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.Collections;
import java.util.List;
import java.util.Properties;
import java.util.Queue;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.ConcurrentLinkedQueue;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicLong;

import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.Test;

/**
 * Issue #5453: every data-plane endpoint registered on {@link UniHttpServer} must pass the
 * security gate, and the endpoints that act on somebody else's state must refuse a foreign caller.
 *
 * <p>Before the fix only eight handlers called {@code checkSecurity(..)}; {@code publish-batch},
 * {@code unsubscribe}, {@code ack}, {@code reply}, {@code stream}, the legacy bridge and
 * {@code /internal/forward} served unauthenticated traffic, {@code ack} completed any delivery id
 * without an ownership check, and {@code /internal/forward} was fully open when no admin token was
 * configured.</p>
 */
class UniHttpServerGateCoverageTest {

    private static final String TOKEN = "good-token";

    private UniHttpServer server;
    private UniIngressService ingress;
    private InMemStorage storage;

    @AfterEach
    void tearDown() {
        if (server != null) {
            server.stop();
            server = null;
        }
    }

    private void boot(IngressFilter... filters) throws Exception {
        storage = new InMemStorage();
        ingress = new UniIngressService(storage, new InMemoryOffsetStore());
        server = new UniHttpServer(ingress, new UniAdminService(ingress))
            .withSecurityGate(new SecurityGate(new FilterChain(filters), null, null))
            .withInternalToken("internal-secret")
            // #5454: the agent/session control plane has its own credential
            .withAdminToken("admin-secret")
            .withLegacyEndpoints(new LegacyHttpBridge(ingress, null, null, null, null));
        boundPort = server.start(0);
    }

    private int boundPort;

    private final AtomicLong clock = new AtomicLong(1000);

    private TenantQuotaManager bootWithCapacity(int capacity) throws IOException {
        var quota = new TenantQuotaManager(1, capacity, 100, 100, 60_000);
        var gate = new SecurityGate(new FilterChain(new TokenAuthFilter(Collections.singleton(TOKEN))), quota, null);
        ingress = new UniIngressService(new InMemStorage(), new InMemoryOffsetStore(),
            new SubscriptionManager(1000, clock::get), new PushService(), 1000, 3, clock::get);
        server = new UniHttpServer(ingress, new UniAdminService(ingress))
            .withIdentityResolver(credential -> TOKEN.equals(credential) ? IdentityResolver.Identity.of("tenant", null) : null)
            .withSecurityGate(gate)
            .withLegacyEndpoints(new LegacyHttpBridge(ingress, new EventMeshMessageHttpCodec(), null, null, "test"));
        boundPort = server.start(0);
        return quota;
    }

    private int subscribe(String clientId, String topic, String mode) throws IOException {
        return call("POST", "/events/subscribe",
            "{\"clientId\":\"" + clientId + "\",\"topic\":\"" + topic + "\",\"mode\":\"" + mode + "\"}", TOKEN);
    }

    @Test
    void pollAndCleanupDoNotRequireFreeSubscriptionCapacity() throws Exception {
        final var quota = bootWithCapacity(1);
        assertEquals(200, subscribe("first", "orders", "BROADCAST"));
        var manager = ingress.getSubscriptionManager();
        var original = manager.activeSubscriptions("orders").getFirst();
        assertEquals(200, subscribe("first", "orders", "BROADCAST"));
        assertEquals(List.of(original), manager.activeSubscriptions("orders"));
        for (int attempt = 0; attempt < 4; attempt++) {
            assertEquals(200, call("GET", "/events/poll?clientId=first&timeoutMs=0", null, TOKEN));
        }
        assertEquals(401, call("GET", "/events/poll?clientId=first&timeoutMs=0", null, null));
        assertEquals(429, subscribe("first", "returns", "BROADCAST"));
        assertEquals(429, subscribe("second", "orders", "BROADCAST"));
        assertEquals(200, subscribe("first", "orders", "LOAD_BALANCE"));
        assertEquals(1, manager.activeSubscriptions("orders").size());
        assertEquals(DistributionMode.LOAD_BALANCE, manager.activeSubscriptions("orders").getFirst().getMode());
        assertEquals(1, quota.currentUsage("tenant", Resource.SUBSCRIPTIONS));
        assertEquals(200, call("POST", "/events/unsubscribe", "{\"clientId\":\"first\",\"topic\":\"orders\"}", TOKEN));
        assertEquals(0, quota.currentUsage("tenant", Resource.SUBSCRIPTIONS));
        assertEquals(200, subscribe("second", "orders", "BROADCAST"));
        assertEquals(200, call("POST", "/events/unsubscribe", "{\"clientId\":\"second\"}", TOKEN));
        assertEquals(0, quota.currentUsage("tenant", Resource.SUBSCRIPTIONS));
    }

    @Test
    void sseUsesAConnectionWithoutAddingASubscription() throws Exception {
        final var quota = bootWithCapacity(1);
        assertEquals(200, subscribe("first", "orders", "BROADCAST"));
        String path = "/events/stream?clientId=first";
        HttpURLConnection stream = (HttpURLConnection) URI.create("http://127.0.0.1:" + boundPort + path)
            .toURL().openConnection();
        stream.setRequestProperty("Authorization", TOKEN);
        stream.setReadTimeout(5000);
        try {
            assertEquals(200, stream.getResponseCode());
            assertEquals(1, quota.currentUsage("tenant", Resource.CONNECTIONS));
            assertEquals(1, quota.currentUsage("tenant", Resource.SUBSCRIPTIONS));
            assertEquals(429, call("GET", path, null, TOKEN));
        } finally {
            stream.disconnect();
        }
        var frame = EventMeshFrame.event(java.util.Map.of("id", "sse", "source", "s", "type", "t",
            "specversion", "1.0"), new byte[0]);
        for (int attempt = 0; attempt < 50 && quota.currentUsage("tenant", Resource.CONNECTIONS) != 0; attempt++) {
            ingress.deliverLocal("orders", "first", frame);
            Thread.sleep(50);
        }
        assertEquals(0, quota.currentUsage("tenant", Resource.CONNECTIONS));
        assertEquals(1, quota.currentUsage("tenant", Resource.SUBSCRIPTIONS));
    }

    @Test
    void webSocketReleasesConnectionOnCloseWithoutConsumingSubscriptionCapacity() throws Exception {
        final var quota = bootWithCapacity(1);
        var gate = new SecurityGate(new FilterChain(new TokenAuthFilter(Collections.singleton(TOKEN))), quota, null);
        var ws = new UniWsServer(ingress).withSecurityGate(gate);
        int port = ws.start(0);
        try (var client = HttpClient.newHttpClient()) {
            URI uri = URI.create("ws://127.0.0.1:" + port + "/events/stream?clientId=first");
            WebSocket socket = client.newWebSocketBuilder().header("Authorization", TOKEN)
                .buildAsync(uri, new WebSocket.Listener() { }).get(5, TimeUnit.SECONDS);
            assertEquals(1, quota.currentUsage("first", Resource.CONNECTIONS));
            assertEquals(0, quota.currentUsage("first", Resource.SUBSCRIPTIONS));
            socket.sendClose(WebSocket.NORMAL_CLOSURE, "done").get(5, TimeUnit.SECONDS);
            for (int attempt = 0; attempt < 100 && quota.currentUsage("first", Resource.CONNECTIONS) != 0; attempt++) {
                Thread.sleep(20);
            }
            assertEquals(0, quota.currentUsage("first", Resource.CONNECTIONS));
        } finally {
            ws.stop();
        }
    }

    @Test
    void concurrentRegistrationsShareOneSlotAndExpiryReleasesIt() throws Exception {
        final var quota = bootWithCapacity(1);
        try (var pool = Executors.newFixedThreadPool(4)) {
            List<Future<Integer>> attempts = new ArrayList<>();
            for (int index = 0; index < 12; index++) {
                attempts.add(pool.submit(() -> subscribe("first", "orders", "BROADCAST")));
            }
            for (var attempt : attempts) {
                assertEquals(200, attempt.get());
            }
        }
        var manager = ingress.getSubscriptionManager();
        assertEquals(1, manager.activeSubscriptions("orders").size());
        assertEquals(1, quota.currentUsage("tenant", Resource.SUBSCRIPTIONS));
        clock.addAndGet(1001);
        assertTrue(manager.targetsFor("orders", EventMeshFrame.event(Collections.emptyMap(), new byte[0])).isEmpty());
        assertEquals(0, quota.currentUsage("tenant", Resource.SUBSCRIPTIONS));
        assertEquals(200, subscribe("first", "orders", "BROADCAST"));
        assertEquals(1, ingress.cleanupStaleClients(1));
        assertEquals(0, quota.currentUsage("tenant", Resource.SUBSCRIPTIONS));
        assertEquals(200, subscribe("second", "returns", "LOAD_BALANCE"));
    }

    @Test
    void failedClusterRegistrationDoesNotRetainLocalCapacity() throws Exception {
        final var quota = bootWithCapacity(1);
        var meta = new InMemoryMetaStore() {
            @Override
            public void put(String key, String value) {
                throw new IllegalStateException("unavailable");
            }
        };
        ingress.withCluster(new ClusterCoordinator("node", new ClusterSubscriptionStore(meta), null, null));
        assertEquals(500, subscribe("first", "orders", "BROADCAST"));
        assertTrue(ingress.getSubscriptionManager().activeSubscriptions("orders").isEmpty());
        assertEquals(0, quota.currentUsage("tenant", Resource.SUBSCRIPTIONS));
        ingress.withCluster(null);
        assertEquals(200, subscribe("second", "returns", "BROADCAST"));
    }

    @Test
    void legacyRequestsReserveEachTopicBeforeInstallingTheWebhook() throws Exception {
        final var quota = bootWithCapacity(2);
        String request = "{\"consumerGroup\":\"legacy\",\"url\":\"http://client.example/hook\","
            + "\"topics\":[\"orders\",\"returns\"]}";
        assertEquals(200, subscribe("first", "orders", "BROADCAST"));
        assertEquals(429, call("POST", "/eventmesh/subscribe", request, TOKEN));
        assertTrue(ingress.getSubscriptionManager().topicsForClient("legacy").isEmpty());
        assertEquals(1, quota.currentUsage("tenant", Resource.SUBSCRIPTIONS));
        assertEquals(200, call("POST", "/events/unsubscribe", "{\"clientId\":\"first\"}", TOKEN));
        assertEquals(200, call("POST", "/eventmesh/subscribe", request, TOKEN));
        assertEquals(200, call("POST", "/eventmesh/subscribe", request, TOKEN));
        assertEquals(2, quota.currentUsage("tenant", Resource.SUBSCRIPTIONS));
        assertEquals(200, call("POST", "/eventmesh/unsubscribe", request, TOKEN));
        assertEquals(0, quota.currentUsage("tenant", Resource.SUBSCRIPTIONS));
    }

    // ---- 1. no endpoint serves unauthenticated traffic ----

    @Test
    void everyRegisteredEndpointRejectsAnUnauthenticatedRequest() throws Exception {
        boot(new TokenAuthFilter(Collections.singleton(TOKEN)));

        String[][] endpoints = {
            {"POST", "/events/publish?topic=t"},
            {"POST", "/events/publish-batch?topic=t"},
            {"POST", "/events/subscribe"},
            {"POST", "/events/unsubscribe"},
            {"POST", "/events/ack"},
            {"GET", "/events/poll?clientId=victim"},
            {"POST", "/events/request?topic=t"},
            {"POST", "/events/reply"},
            {"GET", "/events/stream?clientId=victim"},
            {"POST", "/events/lite/create?topic=t&lite=l"},
            {"POST", "/events/lite/publish?topic=t&lite=l"},
            {"GET", "/events/lite/poll?topic=t&lite=l"},
            {"POST", "/events/lite/publish-bytes?topic=t&lite=l"},
            {"GET", "/events/lite/poll-bytes?topic=t&lite=l"},
            {"POST", "/agent/register"},
            {"POST", "/agent/ready"},
            {"POST", "/agent/heartbeat"},
            {"POST", "/agent/unregister"},
            {"POST", "/session/open"},
            {"GET", "/session/recommend?clientId=victim"},
            {"POST", "/session/close/s-1"},
            {"POST", "/session/stream/s-1"},
            {"POST", "/session/publish/s-1"},
            {"GET", "/session/subscribe/s-1"},
            {"POST", "/eventmesh/publish"},
            {"POST", "/eventmesh/subscribe"},
            {"POST", "/eventmesh/unsubscribe"},
        };
        for (String[] endpoint : endpoints) {
            int status = call(endpoint[0], endpoint[1], "{}", null);
            assertEquals(401, status, endpoint[0] + " " + endpoint[1] + " must require a credential");
        }
    }

    @Test
    void theSameEndpointsAreServedWithAValidCredential() throws Exception {
        boot(new TokenAuthFilter(Collections.singleton(TOKEN)));
        // Sanity check that the gate does not blanket-deny authenticated traffic: subscribe and
        // unsubscribe are served, and the 501 from a non-lite storage proves the handler ran.
        assertEquals(200, call("POST", "/events/subscribe",
            "{\"clientId\":\"c1\",\"topic\":\"orders\",\"mode\":\"BROADCAST\"}", TOKEN));
        assertEquals(200, call("POST", "/events/unsubscribe", "{\"clientId\":\"c1\"}", TOKEN));
        assertEquals(501, call("GET", "/events/lite/poll?topic=t&lite=l", null, TOKEN));
    }

    // ---- 2. ack only completes the caller's own delivery ----

    @Test
    void ackRejectsAForeignDeliveryId() throws Exception {
        boot(new TokenAuthFilter(Collections.singleton(TOKEN)));
        assertEquals(200, call("POST", "/events/subscribe",
            "{\"clientId\":\"owner\",\"topic\":\"orders\",\"mode\":\"BROADCAST\"}", TOKEN));

        EventMeshFrame frame = EventMeshFrame.event(
            java.util.Map.of("id", "e-1", "source", "s", "type", "t", "specversion", "1.0"), new byte[0]);
        assertTrue(ingress.deliverLocal("orders", "owner", frame), "the owner is a known local client");
        String deliveryId = ingress.getDispatcher().pendingIdsForTest().iterator().next();

        assertEquals(403, call("POST", "/events/ack",
            "{\"deliveryId\":\"" + deliveryId + "\",\"clientId\":\"attacker\"}", TOKEN),
            "a third party must not complete another client's delivery");
        assertEquals(400, call("POST", "/events/ack", "{\"deliveryId\":\"" + deliveryId + "\"}", TOKEN),
            "an ACK without the acknowledging client id is refused");
        assertEquals(200, call("POST", "/events/ack",
            "{\"deliveryId\":\"" + deliveryId + "\",\"clientId\":\"owner\"}", TOKEN));
    }

    // ---- 3. publish-batch is gated per element ----

    @Test
    void publishBatchAppliesTheGateToEveryElement() throws Exception {
        boot(new TokenAuthFilter(Collections.singleton(TOKEN)), new DenyBadIdFilter());

        String good = "{\"specversion\":\"1.0\",\"id\":\"ok-1\",\"source\":\"s\",\"type\":\"t\"}";
        String bad = "{\"specversion\":\"1.0\",\"id\":\"bad-1\",\"source\":\"s\",\"type\":\"t\"}";

        assertEquals(403, call("POST", "/events/publish-batch?topic=orders",
            "[" + good + "," + bad + "]", TOKEN), "one denied element rejects the whole batch");
        assertTrue(storage.published("orders").isEmpty(),
            "nothing may be published when an element of the batch is denied");

        assertEquals(202, call("POST", "/events/publish-batch?topic=orders", "[" + good + "]", TOKEN));
        assertEquals(1, storage.published("orders").size());
    }

    // ---- 4. /internal/forward is fail-closed and bound to a known client ----

    @Test
    void internalForwardFailsClosedWithoutAToken() throws Exception {
        storage = new InMemStorage();
        ingress = new UniIngressService(storage, new InMemoryOffsetStore());
        server = new UniHttpServer(ingress, new UniAdminService(ingress)).withInternalToken(null);
        boundPort = server.start(0);
        assertEquals(503, call("POST", "/internal/forward",
            "{\"clientId\":\"victim\",\"topic\":\"t\",\"frameB64\":\"\"}", null));
    }

    @Test
    void internalForwardRequiresTheTokenAndAKnownClient() throws Exception {
        boot(new TokenAuthFilter(Collections.singleton(TOKEN)));
        String frameB64 = java.util.Base64.getEncoder().encodeToString(EventMeshFrame.event(
            java.util.Map.of("id", "f-1", "source", "s", "type", "t", "specversion", "1.0"), new byte[0]).encode());
        String body = "{\"clientId\":\"victim\",\"topic\":\"orders\",\"frameB64\":\"" + frameB64 + "\"}";

        assertEquals(401, call("POST", "/internal/forward", body, null));
        assertEquals(401, call("POST", "/internal/forward", body, "Bearer wrong"));
        assertEquals(404, call("POST", "/internal/forward", body, "Bearer internal-secret"),
            "an unknown client must not get a buffer created for it");
    }

    // ---- helpers ----

    private int call(String method, String path, String body, String auth) throws IOException {
        HttpURLConnection conn = (HttpURLConnection) URI.create("http://127.0.0.1:" + boundPort + path)
            .toURL().openConnection();
        conn.setRequestMethod(method);
        // no keep-alive: each call must observe its own response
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

    /** Denies any event whose id starts with {@code bad} — proves per-element batch gating. */
    private static final class DenyBadIdFilter implements IngressFilter {

        @Override
        public FilterVerdict check(EventMeshFrame frame, FilterContext ctx) {
            String id = frame == null ? null : frame.attributes().get("id");
            return id != null && id.startsWith("bad")
                ? FilterVerdict.deny(FilterVerdict.STATUS_FORBIDDEN, "denied id " + id)
                : FilterVerdict.allow();
        }
    }

    private static final class InMemStorage implements MeshStoragePlugin {

        private final ConcurrentHashMap<String, Queue<EventMeshFrame>> queues = new ConcurrentHashMap<>();

        List<EventMeshFrame> published(String topic) {
            Queue<EventMeshFrame> q = queues.get(topic);
            return q == null ? List.of() : new ArrayList<>(q);
        }

        @Override
        public void init(Properties properties) {
        }

        @Override
        public void send(String topic, EventMeshFrame frame, SendCallback callback) {
            queues.computeIfAbsent(topic, k -> new ConcurrentLinkedQueue<>()).offer(frame);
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
