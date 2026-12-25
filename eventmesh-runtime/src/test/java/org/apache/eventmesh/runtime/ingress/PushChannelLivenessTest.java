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

package org.apache.eventmesh.runtime.ingress;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.apache.eventmesh.api.SendCallback;
import org.apache.eventmesh.api.SendResult;
import org.apache.eventmesh.api.storage.MeshStoragePlugin;
import org.apache.eventmesh.common.wire.EventMeshFrame;
import org.apache.eventmesh.runtime.offset.InMemoryOffsetStore;
import org.apache.eventmesh.runtime.push.PushService;
import org.apache.eventmesh.runtime.subscription.DistributionMode;

import java.net.URI;
import java.util.ArrayList;
import java.util.List;
import java.util.Properties;
import java.util.Queue;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.ConcurrentLinkedQueue;
import java.util.concurrent.CopyOnWriteArrayList;

import org.junit.jupiter.api.Test;

import io.cloudevents.CloudEvent;
import io.cloudevents.core.builder.CloudEventBuilder;

/**
 * #5698: the zombie-poll reaper must not evict subscribers whose transport never calls
 * {@code PushService.poll()} (gRPC stream, TCP, legacy HTTP webhook), and re-subscribing must not
 * erase an active poller's liveness.
 */
class PushChannelLivenessTest {

    @Test
    void pushChannelSubscriberSurvivesStaleReaper() throws Exception {
        UniIngressService ingress = new UniIngressService(new InMemoryStorage(), new InMemoryOffsetStore());
        List<String> pushed = new CopyOnWriteArrayList<>();
        ingress.registerChannel("webhook-1", (deliveryId, event, callback) -> {
            pushed.add(deliveryId);
            callback.ack();
        });
        ingress.subscribe("orders", "webhook-1", DistributionMode.BROADCAST, null);
        ingress.publish("orders", event("o-1")).get();
        ingress.pullAndDispatch("orders", 10, 0);
        assertEquals(1, pushed.size());

        assertEquals(0, ingress.cleanupStaleClients(60_000L),
            "a push-channel subscriber has no poll liveness and must not be reaped");
        assertEquals(1, ingress.getSubscriptionManager().activeSubscriptions("orders").size());

        ingress.publish("orders", event("o-2")).get();
        ingress.pullAndDispatch("orders", 10, 0);
        assertEquals(2, pushed.size(), "events must still reach the push-channel subscriber");
    }

    @Test
    void resubscribeKeepsPollLiveness() {
        PushService push = new PushService();
        push.register("c1");
        push.poll("c1", 10, 0L);
        assertTrue(push.getStaleClientIds(60_000L).isEmpty());
        push.register("c1");
        assertTrue(push.getStaleClientIds(60_000L).isEmpty(),
            "re-subscribing must not erase the client's last poll time");

        UniIngressService ingress = new UniIngressService(new InMemoryStorage(), new InMemoryOffsetStore());
        ingress.subscribe("orders", "c1", DistributionMode.BROADCAST, null);
        ingress.poll("c1", 1, 0L);
        ingress.subscribe("returns", "c1", DistributionMode.BROADCAST, null);
        assertEquals(0, ingress.cleanupStaleClients(60_000L),
            "adding a second topic must not make an active poller stale");
        assertEquals(1, ingress.getSubscriptionManager().activeSubscriptions("orders").size());
        assertEquals(1, ingress.getSubscriptionManager().activeSubscriptions("returns").size());
    }

    @Test
    void unsubscribeByClientDropsRegisteredChannel() throws Exception {
        UniIngressService ingress = new UniIngressService(new InMemoryStorage(), new InMemoryOffsetStore());
        List<String> webhookPushed = new CopyOnWriteArrayList<>();
        ingress.registerChannel("c1", (deliveryId, event, callback) -> {
            webhookPushed.add(deliveryId);
            callback.ack();
        });
        ingress.subscribe("orders", "c1", DistributionMode.BROADCAST, null);
        assertEquals(1, ingress.unsubscribeByClient("c1"));

        ingress.subscribe("orders", "c1", DistributionMode.BROADCAST, null);
        ingress.publish("orders", event("o-1")).get();
        ingress.pullAndDispatch("orders", 10, 0);
        assertTrue(webhookPushed.isEmpty(),
            "a client that re-subscribed for long-polling must not be dispatched to the dropped webhook channel");
        assertEquals(1, ingress.poll("c1", 10, 0L).size());
    }

    @Test
    void neverPolledPollClientIsStillReaped() {
        UniIngressService ingress = new UniIngressService(new InMemoryStorage(), new InMemoryOffsetStore());
        ingress.subscribe("orders", "ghost", DistributionMode.BROADCAST, null);
        assertEquals(1, ingress.cleanupStaleClients(60_000L),
            "a subscriber with no push channel that never polled is still a zombie-poll candidate");
        assertTrue(ingress.getSubscriptionManager().activeSubscriptions("orders").isEmpty());
    }

    private static CloudEvent event(String id) {
        return CloudEventBuilder.v1().withId(id).withSource(URI.create("test")).withType("order.created").build();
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
