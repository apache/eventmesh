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

package org.apache.eventmesh.runtime.it;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.apache.eventmesh.api.SendCallback;
import org.apache.eventmesh.api.SendResult;
import org.apache.eventmesh.api.storage.MeshStoragePlugin;
import org.apache.eventmesh.common.wire.EventMeshFrame;
import org.apache.eventmesh.runtime.admin.UniAdminService;
import org.apache.eventmesh.runtime.http.UniHttpServer;
import org.apache.eventmesh.runtime.http.UniWsServer;
import org.apache.eventmesh.runtime.ingress.UniIngressService;
import org.apache.eventmesh.runtime.offset.InMemoryOffsetStore;
import org.apache.eventmesh.runtime.push.PushService;
import org.apache.eventmesh.runtime.subscription.SubscriptionManager;

import java.net.HttpURLConnection;
import java.net.URL;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.List;
import java.util.Queue;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.ConcurrentLinkedQueue;
import java.util.concurrent.CopyOnWriteArrayList;
import java.util.concurrent.Executors;
import java.util.concurrent.ScheduledExecutorService;
import java.util.concurrent.TimeUnit;

import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.Test;

import io.cloudevents.CloudEvent;
import io.cloudevents.core.builder.CloudEventBuilder;

/**
 * Transport-boundary integration tests for the WebSocket push transport: disconnect/reconnect
 * delivery semantics and the WS control-frame ACK path — the gaps the capability table calls out
 * for the SSE/WS GA promotion ("boundary tests: WS disconnect/reconnect, mid-stream break
 * recovery").
 *
 * <p>Uses the raw JDK {@code java.net.http.WebSocket} client (not the SDK wrapper) so tests can
 * assert on the exact wire frames and send control frames the SDK path would issue automatically.</p>
 */
class WsBoundaryIntegrationTest {

    private static final String TOPIC = "ws-boundary-" + System.nanoTime();

    private UniIngressService ingress;
    private UniHttpServer http;
    private UniWsServer ws;
    private int wsPort;
    private int httpPort;
    private String clientId = "ws-boundary-" + System.nanoTime();
    private ScheduledExecutorService pullDriver;
    private ScheduledExecutorService tickDriver;

    @AfterEach
    void tearDown() {
        if (pullDriver != null) {
            pullDriver.shutdownNow();
        }
        if (tickDriver != null) {
            tickDriver.shutdownNow();
        }
        if (ws != null) {
            ws.stop();
        }
        if (http != null) {
            http.stop();
        }
    }

    /**
     * Boot a controllable-ackTimeout harness (ACK timeout 1 s, not the 30 s production default)
     * with the WS server wired to the same ingress. Explicit pull + dispatcher-tick drivers —
     * nack → retry actually runs, and a half-open-TCP write comes back within ~1-2 s.
     */
    private void bootRuntime() throws Exception {
        ingress = new UniIngressService(new InMemoryStorage(), new InMemoryOffsetStore(),
            new SubscriptionManager(), new PushService(), 1_000L, 6, System::currentTimeMillis);
        http = new UniHttpServer(ingress, new UniAdminService(ingress));
        httpPort = http.start(0);
        ws = new UniWsServer(ingress);
        wsPort = ws.start(0);
        pullDriver = Executors.newSingleThreadScheduledExecutor(r -> {
            Thread t = new Thread(r, "ws-boundary-pull");
            t.setDaemon(true);
            return t;
        });
        pullDriver.scheduleAtFixedRate(() -> {
            try {
                ingress.pullAndDispatch(TOPIC, 100, 0L);
            } catch (Exception ignored) {
                // best-effort
            }
        }, 0, 100, TimeUnit.MILLISECONDS);
        tickDriver = Executors.newSingleThreadScheduledExecutor(r -> {
            Thread t = new Thread(r, "ws-boundary-tick");
            t.setDaemon(true);
            return t;
        });
        tickDriver.scheduleAtFixedRate(() -> {
            try {
                ingress.getDispatcher().tick();
            } catch (Exception ignored) {
                // best-effort
            }
        }, 0, 200, TimeUnit.MILLISECONDS);
    }

    private java.net.http.HttpClient newClient() {
        return java.net.http.HttpClient.newBuilder()
            .executor(java.util.concurrent.Executors.newSingleThreadExecutor(r -> {
                Thread t = new Thread(r, "ws-boundary-client");
                t.setDaemon(true);
                return t;
            }))
            .build();
    }

    /** Subscribe + connect a raw WS client that records every push frame's deliveryId. */
    private java.net.http.WebSocket connect(List<String> received, Runnable onOpen) throws Exception {
        post("/events/subscribe", "{\"clientId\":\"" + clientId + "\",\"topic\":\"" + TOPIC + "\",\"mode\":\"BROADCAST\"}");
        java.net.http.HttpClient client = newClient();
        java.net.http.WebSocket.Listener listener = new java.net.http.WebSocket.Listener() {

            private final StringBuilder partial = new StringBuilder();

            @Override
            public java.util.concurrent.CompletionStage<?> onText(java.net.http.WebSocket w, CharSequence data, boolean last) {
                partial.append(data);
                if (last) {
                    String frame = partial.toString();
                    partial.setLength(0);
                    if (frame.contains("\"deliveryId\"")) {
                        // raw wire frame: {"deliveryId":"...","event":{...}}
                        int a = frame.indexOf("\"deliveryId\":\"") + "\"deliveryId\":\"".length();
                        int b = frame.indexOf('"', a);
                        if (b > a) {
                            received.add(frame.substring(a, b));
                        }
                    }
                }
                w.request(1);
                return null;
            }
        };
        java.net.http.WebSocket sock = client.newWebSocketBuilder()
            .buildAsync(java.net.URI.create("ws://127.0.0.1:" + wsPort + "/events/stream?clientId=" + clientId),
                listener)
            .get(10, TimeUnit.SECONDS);
        if (onOpen != null) {
            onOpen.run();
        }
        return sock;
    }


    private void publish(String id) throws Exception {
        CloudEvent event = CloudEventBuilder.v1()
            .withId(id).withSource(java.net.URI.create("it")).withType("it.event")
            .withDataContentType("text/plain").withData(("hi-" + id).getBytes(StandardCharsets.UTF_8)).build();
        ingress.publish(TOPIC, event).get(10, TimeUnit.SECONDS);
    }

    private String post(String path, String jsonBody) throws Exception {
        HttpURLConnection conn = (HttpURLConnection) new URL("http://127.0.0.1:" + httpPort + path).openConnection();
        conn.setRequestMethod("POST");
        conn.setDoOutput(true);
        conn.setRequestProperty("Content-Type", "application/json");
        try (java.io.OutputStream out = conn.getOutputStream()) {
            out.write(jsonBody.getBytes(StandardCharsets.UTF_8));
        }
        int code = conn.getResponseCode();
        try (java.io.BufferedReader r = new java.io.BufferedReader(
            new java.io.InputStreamReader(conn.getInputStream(), StandardCharsets.UTF_8))) {
            StringBuilder sb = new StringBuilder();
            String line;
            while ((line = r.readLine()) != null) {
                sb.append(line);
            }
            conn.disconnect();
            return code + " " + sb;
        }
    }

    private static boolean await(List<String> received, int min, long timeoutMs) throws InterruptedException {
        long deadline = System.nanoTime() + TimeUnit.MILLISECONDS.toNanos(timeoutMs);
        while (System.nanoTime() < deadline) {
            if (received.size() >= min) {
                return true;
            }
            Thread.sleep(50);
        }
        return received.size() >= min;
    }

    /**
     * Events published while the WS subscriber is fully disconnected stay buffered server-side and
     * must be delivered on reconnect (same contract as the SSE transport — the buffer is shared).
     */
    @Test
    void eventsPublishedWhileDisconnectedArriveOnReconnect() throws Exception {
        bootRuntime();
        List<String> first = new CopyOnWriteArrayList<>();
        java.net.http.WebSocket sock = connect(first, null);
        publish("offline-0");
        assertTrue(await(first, 1, 15_000), "event must arrive on the live connection");
        // Hard-close the socket so channelInactive fires server-side.
        sock.sendClose(java.net.http.WebSocket.NORMAL_CLOSURE, "test-done").get(5, TimeUnit.SECONDS);
        Thread.sleep(500);

        publish("offline-1");
        publish("offline-2");

        // Reconnect with the same clientId — buffered events must drain onto the new connection.
        List<String> second = new CopyOnWriteArrayList<>();
        connect(second, null);
        assertTrue(await(second, 2, 15_000), "both buffered events must arrive after reconnect, got " + second);
    }

    /**
     * The server must accept the WS control frame {"type":"ack","deliveryId":"..."} — the same ACK
     * path the SDK uses after auto-ACKing a pushed event. The ACK lands in the dispatcher and
     * resolves the delivery (the ACK is idempotent; a second ACK is a no-op).
     */
    @Test
    void wsControlFrameAckResolvesTheDelivery() throws Exception {
        bootRuntime();
        List<String> received = new CopyOnWriteArrayList<>();
        java.net.http.WebSocket sock = connect(received, null);
        publish("ack-me");
        assertTrue(await(received, 1, 15_000), "event must arrive before it can be acked");

        String deliveryId = received.get(0);
        sock.sendText("{\"type\":\"ack\",\"deliveryId\":\"" + deliveryId + "\"}", true).get(5, TimeUnit.SECONDS);
        // The ACK is asynchronous — poll until the dispatcher resolves the delivery (no pending
        // deliveries left for this test's single publish).
        long deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(10);
        while (ingress.getDispatcher().pendingCount() > 0 && System.nanoTime() < deadline) {
            Thread.sleep(50);
        }
        assertEquals(0, ingress.getDispatcher().pendingCount(),
            "the WS control-frame ACK must resolve the delivery");

        // A duplicate ACK must be accepted as a no-op, not blow up the connection.
        sock.sendText("{\"type\":\"ack\",\"deliveryId\":\"" + deliveryId + "\"}", true).get(5, TimeUnit.SECONDS);
        Thread.sleep(300);
        assertFalse(sock.isOutputClosed(), "duplicate ACK must not close the connection");
    }

    /** Minimal in-memory MeshStoragePlugin: send queues; poll drains (each event delivered once). */
    static final class InMemoryStorage implements MeshStoragePlugin {

        private final ConcurrentHashMap<String, Queue<CloudEvent>> queues = new ConcurrentHashMap<>();

        @Override
        public void init(java.util.Properties p) {
        }

        @Override
        public void send(String topic, EventMeshFrame frame, SendCallback cb) {
            CloudEvent event = frame.toCloudEvent();
            queues.computeIfAbsent(topic, k -> new ConcurrentLinkedQueue<>()).offer(event);
            SendResult r = new SendResult();
            r.setMessageId(event.getId());
            r.setTopic(topic);
            cb.onSuccess(r);
        }

        @Override
        public List<EventMeshFrame> poll(String topic, int partition, long startOffset, int maxEvents, long timeoutMs) {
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
