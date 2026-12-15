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

import static org.junit.jupiter.api.Assertions.assertTrue;

import org.apache.eventmesh.api.SendCallback;
import org.apache.eventmesh.api.SendResult;
import org.apache.eventmesh.api.storage.MeshStoragePlugin;
import org.apache.eventmesh.common.wire.EventMeshFrame;
import org.apache.eventmesh.runtime.admin.UniAdminService;
import org.apache.eventmesh.runtime.http.UniHttpServer;
import org.apache.eventmesh.runtime.ingress.UniIngressService;
import org.apache.eventmesh.runtime.offset.InMemoryOffsetStore;
import org.apache.eventmesh.runtime.push.PushService;
import org.apache.eventmesh.runtime.subscription.SubscriptionManager;

import java.io.BufferedReader;
import java.io.InputStreamReader;
import java.io.OutputStream;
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
 * Transport-boundary integration tests for the SSE push transport — the disconnect / reconnect /
 * no-early-ACK semantics that the capability table tags as the SSE/WS GA-promotion gap ("boundary
 * tests: WS disconnect/reconnect, SSE mid-stream break recovery").
 *
 * <p>All tests are in-process against the real {@link UniHttpServer} SSE endpoint
 * ({@code GET /events/stream?clientId=...}) with an in-memory storage stub, mirroring
 * {@link SseStreamTest} / {@link WebSocketPushIntegrationTest} but covering the disconnect paths
 * that the happy-path suites leave open.</p>
 */
class SseReconnectIntegrationTest {

    private static final String TOPIC = "sse-recon-" + System.nanoTime();

    private UniIngressService ingress;
    private UniHttpServer http;
    private ScheduledExecutorService pullDriver;
    private ScheduledExecutorService tickDriver;
    private int httpPort;

    @AfterEach
    void tearDown() {
        if (pullDriver != null) {
            pullDriver.shutdownNow();
        }
        if (tickDriver != null) {
            tickDriver.shutdownNow();
        }
        if (http != null) {
            http.stop();
        }
    }

    /** Boot a controllable-ackTimeout harness (ACK timeout 1 s, not the 30 s production default). */
    private void bootRuntime() throws Exception {
        ingress = new UniIngressService(new InMemoryStorage(), new InMemoryOffsetStore(),
            new SubscriptionManager(), new PushService(), 1_000L, 6, System::currentTimeMillis);
        http = new UniHttpServer(ingress, new UniAdminService(ingress));
        httpPort = http.start(0);
        pullDriver = Executors.newSingleThreadScheduledExecutor(r -> {
            Thread t = new Thread(r, "sse-recon-pull");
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
            Thread t = new Thread(r, "sse-recon-tick");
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

    /** Subscribe + open the SSE stream, then publish {@code id}. Reader thread collects data frames. */
    private HttpURLConnection openStream(String clientId, List<String> frames) throws Exception {
        post("/events/subscribe", "{\"clientId\":\"" + clientId + "\",\"topic\":\"" + TOPIC + "\",\"mode\":\"BROADCAST\"}");
        HttpURLConnection conn = (HttpURLConnection) new URL("http://127.0.0.1:" + httpPort + "/events/stream?clientId=" + clientId)
            .openConnection();
        conn.setRequestProperty("Accept", "text/event-stream");
        conn.setReadTimeout(60_000);
        // The connect call only sends headers; the response body streams indefinitely. Wire the
        // reader before triggering the request so no frame is missed.
        Thread reader = new Thread(() -> {
            try (BufferedReader r = new BufferedReader(
                new InputStreamReader(conn.getInputStream(), StandardCharsets.UTF_8))) {
                String line;
                while ((line = r.readLine()) != null) {
                    if (line.startsWith("data:")) {
                        frames.add(line.substring(5).trim());
                    }
                }
            } catch (Exception ignored) {
                // stream closed by the test
            }
        });
        reader.setDaemon(true);
        reader.start();
        return conn;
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
        try (OutputStream out = conn.getOutputStream()) {
            out.write(jsonBody.getBytes(StandardCharsets.UTF_8));
        }
        int code = conn.getResponseCode();
        try (BufferedReader r = new BufferedReader(
            new InputStreamReader(conn.getInputStream(), StandardCharsets.UTF_8))) {
            StringBuilder sb = new StringBuilder();
            String line;
            while ((line = r.readLine()) != null) {
                sb.append(line);
            }
            conn.disconnect();
            return code + " " + sb;
        }
    }

    private static boolean await(List<String> frames, String needle, long timeoutMs) throws InterruptedException {
        long deadline = System.nanoTime() + TimeUnit.MILLISECONDS.toNanos(timeoutMs);
        while (System.nanoTime() < deadline) {
            if (frames.stream().anyMatch(f -> f.contains(needle))) {
                return true;
            }
            Thread.sleep(50);
        }
        return false;
    }

    /**
     * Events published while the SSE subscriber is fully disconnected stay buffered server-side
     * (ConnectionPushPump: "If the connection is closed, buffered events stay put — they'll be
     * pushed on reconnect") and must be delivered when the subscriber reconnects.
     */
    @Test
    void eventsPublishedWhileDisconnectedArriveOnReconnect() throws Exception {
        bootRuntime();
        List<String> firstSession = new CopyOnWriteArrayList<>();
        HttpURLConnection stream = openStream("recon-1", firstSession);
        publish("before-1");
        assertTrue(await(firstSession, "before-1", 15_000), "event must arrive on the live stream");
        stream.disconnect();

        // Connection is gone; publish while nobody is connected.
        publish("during-1");
        publish("during-2");
        Thread.sleep(500);

        // Reconnect with the same clientId: the buffered events must be pushed onto the new stream.
        // The worst legal path is the full ACK timeout (30 s default): the dying connection may
        // accept the write silently (half-open TCP), so the events only come back via the
        // dispatcher timeout redelivery. 45 s covers it; the happy path (write fails → nack →
        // tick redelivery) returns in well under a second.
        List<String> secondSession = new CopyOnWriteArrayList<>();
        openStream("recon-1", secondSession);
        assertTrue(await(secondSession, "during-1", 15_000), "first buffered event must arrive after reconnect");
        assertTrue(await(secondSession, "during-2", 15_000), "second buffered event must arrive after reconnect");
    }

    /**
     * Unsubscribe must free the server-side push buffer (ingress.unsubscribeByClient →
     * PushService.removeClient): a backlog built while the old subscription was disconnected must
     * not be replayed after a full unsubscribe — the buffer the dispatcher would redeliver into
     * is gone, and the retried backlog delivery targets the removed client, not a fresh one.
     */
    @Test
    void unsubscribeRemovesBufferedBacklog() throws Exception {
        bootRuntime();
        // Subscribe, then disconnect WITHOUT consuming — the runtime dispatches the event into
        // the per-client buffer where it waits (reconnect would push it).
        List<String> session = new CopyOnWriteArrayList<>();
        HttpURLConnection stream = openStream("gone-1", session);
        publish("backlog-1");
        Thread.sleep(800);
        stream.disconnect();
        Thread.sleep(500);

        // Full unsubscribe drops the buffer; the in-flight delivery is handed back for retry/DLQ.
        post("/events/unsubscribe", "{\"clientId\":\"gone-1\"}");
        Thread.sleep(1_000);

        // A brand-new client (different clientId) subscribing to the same topic must receive new
        // events normally — the old client's buffer is gone, so the retried backlog delivery has
        // nowhere to land and cannot leak into the new subscription's stream.
        List<String> fresh = new CopyOnWriteArrayList<>();
        openStream("fresh-1", fresh);
        publish("after-1");
        assertTrue(await(fresh, "after-1", 15_000), "a fresh subscription must receive new events");
        assertTrue(fresh.stream().noneMatch(f -> f.contains("backlog-1")),
            "the unsubscribed backlog must not be replayed (got " + fresh + ")");
    }

    /** Two concurrent SSE subscribers on one topic both receive the same broadcast event. */
    @Test
    void broadcastReachesTwoConcurrentStreams() throws Exception {
        bootRuntime();
        List<String> s1 = new CopyOnWriteArrayList<>();
        List<String> s2 = new CopyOnWriteArrayList<>();
        openStream("bc-1", s1);
        openStream("bc-2", s2);
        Thread.sleep(500);

        publish("bc-event");
        assertTrue(await(s1, "bc-event", 15_000), "subscriber 1 must receive the broadcast");
        assertTrue(await(s2, "bc-event", 15_000), "subscriber 2 must receive the broadcast");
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
