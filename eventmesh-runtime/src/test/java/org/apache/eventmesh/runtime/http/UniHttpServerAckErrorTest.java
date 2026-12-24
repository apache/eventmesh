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
import org.apache.eventmesh.runtime.boot.UniRuntime;
import org.apache.eventmesh.runtime.cluster.ClusterMembership;
import org.apache.eventmesh.runtime.cluster.DeliveryTopology;
import org.apache.eventmesh.runtime.cluster.FencingToken;
import org.apache.eventmesh.runtime.cluster.InMemoryMetaStore;
import org.apache.eventmesh.runtime.cluster.PartitionOwnership;
import org.apache.eventmesh.runtime.offset.InMemoryOffsetStore;
import org.apache.eventmesh.runtime.security.FilterChain;
import org.apache.eventmesh.runtime.security.gate.QuotaManager.Resource;
import org.apache.eventmesh.runtime.security.gate.SecurityGate;
import org.apache.eventmesh.runtime.security.gate.TenantQuotaManager;

import java.io.OutputStream;
import java.net.HttpURLConnection;
import java.net.URL;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.List;
import java.util.Properties;
import java.util.Queue;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.ConcurrentLinkedQueue;

import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.Test;

import io.cloudevents.CloudEvent;

/**
 * Issue #5432: the HTTP ACK path must always answer with a response.
 *
 * <p>Before, {@code UniHttpServer#ack} called into the reliability layer without catching
 * {@code StaleOwnerException}. When the ownership guard rejected the ACK, the exception escaped
 * the HTTP handler, so the client observed a closed connection without any response — and the
 * retry was answered with "unknown deliveryId" (404), because the ACK callback had already been
 * removed from the push service before the failure. The subscriber offset never advanced.
 *
 * <p>These tests drive the real HTTP server over localhost: publish → subscribe → poll → ack.
 */
class UniHttpServerAckErrorTest {

    private UniRuntime runtime;
    private UniHttpServer server;
    private int port;
    private volatile List<Integer> assigned = List.of(0);

    @AfterEach
    void tearDown() {
        if (server != null) {
            server.stop();
        }
        if (runtime != null) {
            runtime.shutdown();
        }
    }

    private void boot() throws Exception {
        InMemoryStorage storage = new InMemoryStorage();
        runtime = new UniRuntime(storage, new InMemoryOffsetStore(), 20L, 50L, 100, 50L,
            DeliveryTopology.LOCAL_STICKY_PULL, "self", "self:10105");

        InMemoryMetaStore meta = new InMemoryMetaStore();
        FencingToken token = new FencingToken();
        ClusterMembership membership = new ClusterMembership(meta, "self", "self:10105",
            15_000L, System::currentTimeMillis, token);
        PartitionOwnership ownership = new PartitionOwnership(
            membership, meta, storage, "self", 5_000L, System::currentTimeMillis, token) {
            @Override
            public List<Integer> ownedPartitions(String topic) {
                return assigned;
            }
        };
        runtime.ingress().withPartitionOwnership(ownership);

        runtime.start();
        UniAdminService admin = new UniAdminService(runtime.ingress());
        server = new UniHttpServer(runtime.ingress(), admin);
        port = server.start(0);
    }

    /**
     * The ACK must produce a well-formed HTTP response. The fenced delivery may be reported as
     * rejected, but the connection must not simply drop — the client needs a status code to
     * decide whether to retry.
     */
    @Test
    void ackOfFencedDeliveryReturnsAnHttpResponse() throws Exception {
        boot();

        subscribe("c1", "orders");
        publish("orders", "o-1");

        String deliveryId = pollOne("c1");
        assertTrue(deliveryId != null && !deliveryId.isEmpty(), "the subscriber received a delivery");

        assigned = List.of();
        assertEquals(409, acknowledge(deliveryId));
    }

    /**
     * A delivery that was never dispatched must still be answered with a plain 404 — the
     * endpoint's normal "unknown delivery" contract, unchanged by the error handling.
     */
    @Test
    void ackOfUnknownDeliveryReturns404() throws Exception {
        boot();

        HttpURLConnection conn = (HttpURLConnection) new URL("http://localhost:" + port + "/events/ack")
            .openConnection();
        conn.setRequestMethod("POST");
        conn.setDoOutput(true);
        conn.setRequestProperty("Content-Type", "application/json");
        try (OutputStream out = conn.getOutputStream()) {
            out.write("{\"deliveryId\":\"d-does-not-exist\",\"clientId\":\"c1\"}".getBytes(StandardCharsets.UTF_8));
        }
        assertEquals(404, conn.getResponseCode());
    }

    @Test
    void sequentialAcknowledgementsDoNotFillBacklog() throws Exception {
        var ingress = new org.apache.eventmesh.runtime.ingress.UniIngressService(new InMemoryStorage(), new InMemoryOffsetStore());
        var quota = new TenantQuotaManager(10, 100, 100, 1, 60_000);
        server = new UniHttpServer(ingress, new UniAdminService(ingress))
            .withSecurityGate(new SecurityGate(new FilterChain(), quota, null));
        port = server.start(0);
        subscribe("c1", "orders");
        for (int index = 0; index < 2; index++) {
            publish("orders", "order-" + index);
            ingress.pullAndDispatch("orders", 1, 0);
            String delivery = pollOne("c1");
            assertEquals(200, acknowledge(delivery));
            assertEquals(0, ingress.dispatcher().pendingCount());
            assertEquals(404, acknowledge(delivery));
            assertEquals(0, quota.currentUsage("c1", Resource.BACKLOG));
        }
        assertEquals(4, quota.currentUsage("c1", Resource.THROUGHPUT));
    }

    @Test
    void failedCheckpointKeepsTheSameDeliveryRetryable() throws Exception {
        var failOnce = new java.util.concurrent.atomic.AtomicBoolean(true);
        var offsets = new InMemoryOffsetStore() {
            @Override
            public boolean writeOffset(String topic, String clientId, int partition, long offset) {
                return !failOnce.getAndSet(false) && super.writeOffset(topic, clientId, partition, offset);
            }
        };
        var ingress = new org.apache.eventmesh.runtime.ingress.UniIngressService(new InMemoryStorage(), offsets);
        server = new UniHttpServer(ingress, new UniAdminService(ingress));
        port = server.start(0);
        subscribe("c1", "orders");
        publish("orders", "o-1");
        ingress.pullAndDispatch("orders", 1, 0);
        String deliveryId = pollOne("c1");
        assertEquals(503, acknowledge(deliveryId));
        assertEquals(1, ingress.dispatcher().pendingCount());
        assertEquals(-1L, offsets.readOffset("orders", "c1", -1));
        assertEquals(200, acknowledge(deliveryId));
        assertEquals(0, ingress.dispatcher().pendingCount());
        assertTrue(offsets.readOffset("orders", "c1", -1) > 0);
        assertEquals(404, acknowledge(deliveryId));
    }

    private int acknowledge(String deliveryId) throws Exception {
        HttpURLConnection conn = (HttpURLConnection) new URL("http://localhost:" + port + "/events/ack").openConnection();
        conn.setRequestMethod("POST");
        conn.setDoOutput(true);
        conn.setRequestProperty("Content-Type", "application/json");
        try (OutputStream out = conn.getOutputStream()) {
            out.write(("{\"deliveryId\":\"" + deliveryId + "\",\"clientId\":\"c1\"}").getBytes(StandardCharsets.UTF_8));
        }
        try {
            return conn.getResponseCode();
        } finally {
            conn.disconnect();
        }
    }

    private void subscribe(String clientId, String topic) throws Exception {
        HttpURLConnection conn = (HttpURLConnection) new URL("http://localhost:" + port + "/events/subscribe")
            .openConnection();
        conn.setRequestMethod("POST");
        conn.setDoOutput(true);
        conn.setRequestProperty("Content-Type", "application/json");
        try (OutputStream out = conn.getOutputStream()) {
            out.write(("{\"clientId\":\"" + clientId + "\",\"topic\":\"" + topic + "\",\"mode\":\"BROADCAST\"}")
                .getBytes(StandardCharsets.UTF_8));
        }
        assertEquals(200, conn.getResponseCode());
    }

    private void publish(String topic, String id) throws Exception {
        HttpURLConnection conn = (HttpURLConnection) new URL(
            "http://localhost:" + port + "/events/publish?topic=" + topic).openConnection();
        conn.setRequestMethod("POST");
        conn.setDoOutput(true);
        conn.setRequestProperty("Content-Type", "application/cloudevents+json");
        try (OutputStream out = conn.getOutputStream()) {
            out.write(("{\"specversion\":\"1.0\",\"id\":\"" + id + "\",\"source\":\"svc\",\"type\":\"t\"}")
                .getBytes(StandardCharsets.UTF_8));
        }
        assertEquals(202, conn.getResponseCode());
    }

    /** Poll the subscriber until a delivery shows up (or give up). */
    private String pollOne(String clientId) throws Exception {
        for (int i = 0; i < 50; i++) {
            HttpURLConnection conn = (HttpURLConnection) new URL(
                "http://localhost:" + port + "/events/poll?clientId=" + clientId + "&max=10&timeoutMs=500")
                .openConnection();
            conn.setRequestMethod("GET");
            String body = new String(conn.getInputStream().readAllBytes(), StandardCharsets.UTF_8);
            if (body.contains("deliveryId")) {
                int start = body.indexOf("\"deliveryId\":\"") + "\"deliveryId\":\"".length();
                int end = body.indexOf('"', start);
                return body.substring(start, end);
            }
            Thread.sleep(100);
        }
        return null;
    }

    /** Minimal in-memory MeshStoragePlugin: publish enqueues, poll drains. */
    private static final class InMemoryStorage implements MeshStoragePlugin {

        private final ConcurrentHashMap<String, Queue<CloudEvent>> queues = new ConcurrentHashMap<>();

        @Override
        public void init(Properties properties) {
        }

        @Override
        public void send(String topic, EventMeshFrame frame, SendCallback callback) {
            CloudEvent event = frame.toCloudEvent();
            queues.computeIfAbsent(topic, k -> new ConcurrentLinkedQueue<>()).offer(event);
            SendResult r = new SendResult();
            r.setMessageId(event.getId());
            r.setTopic(topic);
            callback.onSuccess(r);
        }

        @Override
        public List<EventMeshFrame> poll(String topic, int partition, long startOffset, int maxEvents,
            long timeoutMs) {
            Queue<CloudEvent> q = queues.get(topic);
            if (q == null) {
                return new ArrayList<>();
            }
            List<EventMeshFrame> out = new ArrayList<>();
            CloudEvent e;
            while (out.size() < maxEvents && (e = q.poll()) != null) {
                out.add(EventMeshFrame.fromCloudEvent(e));
            }
            return out;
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
