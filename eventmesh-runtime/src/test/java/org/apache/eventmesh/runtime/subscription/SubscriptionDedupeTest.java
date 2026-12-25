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

package org.apache.eventmesh.runtime.subscription;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNotEquals;
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.apache.eventmesh.api.SendCallback;
import org.apache.eventmesh.api.SendResult;
import org.apache.eventmesh.api.storage.MeshStoragePlugin;
import org.apache.eventmesh.common.wire.EventMeshFrame;
import org.apache.eventmesh.runtime.admin.UniAdminService;
import org.apache.eventmesh.runtime.http.UniHttpServer;
import org.apache.eventmesh.runtime.ingress.UniIngressService;
import org.apache.eventmesh.runtime.offset.InMemoryOffsetStore;

import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.HttpURLConnection;
import java.net.URI;
import java.net.URL;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.List;
import java.util.Properties;
import java.util.Queue;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.ConcurrentLinkedQueue;

import org.junit.jupiter.api.Test;

import io.cloudevents.CloudEvent;
import io.cloudevents.core.builder.CloudEventBuilder;

/**
 * #5699: one client has at most one subscription per topic. Re-subscribing is idempotent (the
 * existing subscription is reused for the same mode, replaced on a mode change) and
 * {@code unsubscribe(topic, clientId)} removes that client's subscription(s) on the topic.
 */
class SubscriptionDedupeTest {

    @Test
    void resubscribeSameModeReusesSubscription() {
        SubscriptionManager manager = new SubscriptionManager();
        String first = manager.subscribe("orders", "c1", DistributionMode.BROADCAST, null, ignored -> { });
        String second = manager.subscribe("orders", "c1", DistributionMode.BROADCAST, null, ignored -> { });

        assertEquals(first, second, "re-subscribing with the same mode must reuse the subscription id");
        assertEquals(1, manager.activeSubscriptions("orders").size());
        assertEquals(1, manager.targetsFor("orders", frame("o-1")).size(),
            "one event must be routed to the client once");
    }

    @Test
    void resubscribeWithDifferentModeReplacesSubscription() {
        SubscriptionManager manager = new SubscriptionManager();
        String first = manager.subscribe("orders", "c1", DistributionMode.BROADCAST, null, ignored -> { });
        String second = manager.subscribe("orders", "c1", DistributionMode.LOAD_BALANCE, null, ignored -> { });

        assertNotEquals(first, second, "a mode change must create a new subscription id");
        assertFalse(manager.heartbeat(first), "the old subscription must be gone");
        assertTrue(manager.heartbeat(second));
        assertEquals(1, manager.activeSubscriptions("orders").size());
        assertEquals(DistributionMode.LOAD_BALANCE, manager.activeSubscriptions("orders").get(0).getMode());
    }

    @Test
    void unsubscribeByTopicAndClientRemovesThatClientsSubscriptionsOnly() {
        SubscriptionManager manager = new SubscriptionManager();
        String c1 = manager.subscribe("orders", "c1", DistributionMode.BROADCAST, null, ignored -> { });
        String c2 = manager.subscribe("orders", "c2", DistributionMode.BROADCAST, null, ignored -> { });
        final String other = manager.subscribe("returns", "c1", DistributionMode.BROADCAST, null, ignored -> { });

        assertTrue(manager.unsubscribe("orders", "c1"));
        assertFalse(manager.heartbeat(c1));
        assertTrue(manager.heartbeat(c2), "another client's subscription must survive");
        assertTrue(manager.heartbeat(other), "the same client's other topic must survive");
        assertEquals(1, manager.activeSubscriptions("orders").size());
    }

    @Test
    void duplicateIngressSubscribeDeliversOnceAndUnsubscribeStopsIt() throws Exception {
        UniIngressService ingress = new UniIngressService(new InMemoryStorage(), new InMemoryOffsetStore());
        ingress.subscribe("orders", "c1", DistributionMode.BROADCAST, null);
        ingress.subscribe("orders", "c1", DistributionMode.BROADCAST, null);
        assertEquals(1, ingress.getSubscriptionManager().activeSubscriptions("orders").size(),
            "a second subscribe for the same (client, topic) must not add a subscription");

        ingress.publish("orders", event("o-1")).get();
        ingress.pullAndDispatch("orders", 10, 0);
        assertEquals(1, ingress.poll("c1", 10, 0L).size(), "the event must be delivered once, not per subscribe call");

        assertTrue(ingress.unsubscribe("orders", "c1"));
        assertEquals(0, ingress.getSubscriptionManager().activeSubscriptions("orders").size());
        ingress.publish("orders", event("o-2")).get();
        ingress.pullAndDispatch("orders", 10, 0);
        assertTrue(ingress.poll("c1", 10, 0L).isEmpty(), "nothing may be delivered after unsubscribe");
    }

    @Test
    void ungatedHttpSubscribeIsIdempotent() throws Exception {
        UniIngressService ingress = new UniIngressService(new InMemoryStorage(), new InMemoryOffsetStore());
        UniHttpServer server = new UniHttpServer(ingress, new UniAdminService(ingress));
        int port = server.start(0);
        try {
            String subscribe = "{\"clientId\":\"c1\",\"topic\":\"orders\",\"mode\":\"BROADCAST\"}";
            assertEquals(200, post(port, "/events/subscribe", subscribe));
            assertEquals(200, post(port, "/events/subscribe", subscribe));
            assertEquals(1, ingress.getSubscriptionManager().activeSubscriptions("orders").size(),
                "repeated /events/subscribe must not create duplicate subscriptions");

            String event = "{\"specversion\":\"1.0\",\"id\":\"o-1\",\"source\":\"test\",\"type\":\"order.created\"}";
            assertEquals(202, post(port, "/events/publish?topic=orders", event));
            ingress.pullAndDispatch("orders", 10, 0);
            String polled = get(port, "/events/poll?clientId=c1&max=10&timeoutMs=100");
            assertEquals(1, occurrences(polled, "\"o-1\""), "one event must appear once in the poll response: " + polled);

            assertEquals(200, post(port, "/events/unsubscribe", "{\"clientId\":\"c1\",\"topic\":\"orders\"}"));
            assertEquals(0, ingress.getSubscriptionManager().activeSubscriptions("orders").size(),
                "unsubscribe must remove the client's subscription on the topic");
            assertEquals(202, post(port, "/events/publish?topic=orders", event.replace("o-1", "o-2")));
            ingress.pullAndDispatch("orders", 10, 0);
            String after = get(port, "/events/poll?clientId=c1&max=10&timeoutMs=100");
            assertEquals(0, occurrences(after, "\"o-2\""), "no event may be delivered after unsubscribe: " + after);
        } finally {
            server.stop();
        }
    }

    private static int occurrences(String text, String needle) {
        int count = 0;
        for (int at = text.indexOf(needle); at >= 0; at = text.indexOf(needle, at + needle.length())) {
            count++;
        }
        return count;
    }

    private static CloudEvent event(String id) {
        return CloudEventBuilder.v1().withId(id).withSource(URI.create("test")).withType("order.created").build();
    }

    private static EventMeshFrame frame(String id) {
        return EventMeshFrame.fromCloudEvent(event(id));
    }

    private static int post(int port, String path, String body) throws IOException {
        HttpURLConnection conn = (HttpURLConnection) new URL("http://localhost:" + port + path).openConnection();
        conn.setRequestMethod("POST");
        conn.setDoOutput(true);
        conn.setRequestProperty("Content-Type", "application/json");
        try (OutputStream os = conn.getOutputStream()) {
            os.write(body.getBytes(StandardCharsets.UTF_8));
        }
        int code = conn.getResponseCode();
        try (InputStream is = code < 400 ? conn.getInputStream() : conn.getErrorStream()) {
            if (is != null) {
                is.readAllBytes();
            }
        }
        return code;
    }

    private static String get(int port, String path) throws IOException {
        HttpURLConnection conn = (HttpURLConnection) new URL("http://localhost:" + port + path).openConnection();
        conn.setRequestMethod("GET");
        conn.setConnectTimeout(5000);
        conn.setReadTimeout(5000);
        try (InputStream is = conn.getInputStream()) {
            return new String(is.readAllBytes(), StandardCharsets.UTF_8);
        }
    }

    private static final class InMemoryStorage implements MeshStoragePlugin {

        private final ConcurrentHashMap<String, Queue<CloudEvent>> queues = new ConcurrentHashMap<>();

        @Override
        public void init(Properties properties) {
        }

        @Override
        public void send(String topic, EventMeshFrame frame, SendCallback callback) {
            CloudEvent event = frame.toCloudEvent();
            queues.computeIfAbsent(topic, k -> new ConcurrentLinkedQueue<>()).offer(event);
            SendResult result = new SendResult();
            result.setMessageId(event.getId());
            result.setTopic(topic);
            callback.onSuccess(result);
        }

        @Override
        public List<EventMeshFrame> poll(String topic, int partition, long startOffset, int maxEvents, long timeoutMs) {
            Queue<CloudEvent> queue = queues.get(topic);
            if (queue == null) {
                return new ArrayList<>();
            }
            List<EventMeshFrame> out = new ArrayList<>();
            CloudEvent event;
            while (out.size() < maxEvents && (event = queue.poll()) != null) {
                out.add(EventMeshFrame.fromCloudEvent(event));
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
