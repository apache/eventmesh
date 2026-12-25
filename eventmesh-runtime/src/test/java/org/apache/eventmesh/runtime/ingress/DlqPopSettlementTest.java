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
import org.apache.eventmesh.api.exception.OnExceptionContext;
import org.apache.eventmesh.api.exception.StorageRuntimeException;
import org.apache.eventmesh.api.storage.BrokerAckToken;
import org.apache.eventmesh.api.storage.MeshStoragePlugin;
import org.apache.eventmesh.common.wire.EventMeshFrame;
import org.apache.eventmesh.runtime.cluster.ClusterCoordinator;
import org.apache.eventmesh.runtime.cluster.ClusterSubscriptionStore;
import org.apache.eventmesh.runtime.cluster.InMemoryMetaStore;
import org.apache.eventmesh.runtime.offset.InMemoryOffsetStore;
import org.apache.eventmesh.runtime.push.PushService;
import org.apache.eventmesh.runtime.subscription.DistributionMode;
import org.apache.eventmesh.runtime.subscription.SubscriptionManager;

import java.net.URI;
import java.util.ArrayList;
import java.util.List;
import java.util.Properties;
import java.util.Queue;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.ConcurrentLinkedQueue;
import java.util.concurrent.CopyOnWriteArrayList;
import java.util.concurrent.atomic.AtomicLong;

import org.junit.jupiter.api.Test;

import io.cloudevents.CloudEvent;
import io.cloudevents.core.builder.CloudEventBuilder;

/**
 * #5701: a delivery that leaves the retry loop must settle the broker POP token it was pulled
 * under — acknowledged once the DLQ copy is confirmed, released when the DLQ copy cannot be
 * written — and a DLQ'd or rejected target must still complete the cluster fan-out.
 */
class DlqPopSettlementTest {

    private static final String POP_TOKEN = "pop-token-1";

    @Test
    void dlqRetirementAcknowledgesThePopToken() throws Exception {
        AtomicLong clock = new AtomicLong(1_000_000L);
        InMemStorage storage = new InMemStorage();
        UniIngressService ingress = ingress(storage, clock, 2);
        ingress.subscribe("orders", "c1", DistributionMode.BROADCAST, null);
        ingress.publish("orders", popFrame("o-1")).get();
        ingress.pullAndDispatch("orders", 10, 0);
        assertEquals(1, ingress.getDispatcher().pendingCount());
        assertTrue(storage.brokerAcks.isEmpty(), "the token must not be acked before the delivery settles");

        expire(ingress, clock, 2);

        assertEquals(0, ingress.getDispatcher().pendingCount());
        assertEquals(List.of(POP_TOKEN), storage.brokerAcks,
            "a confirmed DLQ copy must acknowledge the broker POP token");
        assertTrue(storage.released.isEmpty());
        assertEquals(1, storage.sentTopics.stream().filter("orders_DLQ"::equals).count(),
            "the DLQ copy must be written exactly once: " + storage.sentTopics);
    }

    @Test
    void dlqSinkFailureReleasesThePopToken() throws Exception {
        AtomicLong clock = new AtomicLong(1_000_000L);
        InMemStorage storage = new InMemStorage();
        storage.dlqFails = true;
        UniIngressService ingress = ingress(storage, clock, 2);
        ingress.subscribe("orders", "c1", DistributionMode.BROADCAST, null);
        ingress.publish("orders", popFrame("o-1")).get();
        ingress.pullAndDispatch("orders", 10, 0);

        expire(ingress, clock, 2);

        assertEquals(List.of(POP_TOKEN), storage.released,
            "a DLQ copy that could not be written must release the broker POP token for redelivery");
        assertTrue(storage.brokerAcks.isEmpty(), "an unwritten DLQ copy must not acknowledge the token");
        assertEquals(1, ingress.getDispatcher().pendingCount(), "the delivery stays pending for a DLQ retry");

        // The DLQ write succeeds later: the token was already released, so it must not be acked now.
        storage.dlqFails = false;
        clock.addAndGet(2_000L);
        ingress.dispatcherTickUnchecked();
        assertEquals(0, ingress.getDispatcher().pendingCount());
        assertTrue(storage.brokerAcks.isEmpty(), "a released token must not be acknowledged afterwards");
        assertEquals(List.of(POP_TOKEN), storage.released, "the token is released exactly once");
    }

    @Test
    void sharedPopTokenIsAcknowledgedOnceWhenEveryTargetSettles() throws Exception {
        AtomicLong clock = new AtomicLong(1_000_000L);
        InMemStorage storage = new InMemStorage();
        UniIngressService ingress = ingress(storage, clock, 2);
        ingress.subscribe("orders", "c1", DistributionMode.BROADCAST, null);
        ingress.subscribe("orders", "c2", DistributionMode.BROADCAST, null);
        ingress.publish("orders", popFrame("o-1")).get();
        ingress.pullAndDispatch("orders", 10, 0);
        assertEquals(2, ingress.getDispatcher().pendingCount());

        String acked = ingress.poll("c1", 1, 0).getFirst().getDeliveryId();
        assertTrue(ingress.ack(acked));
        assertTrue(storage.brokerAcks.isEmpty(), "the token is shared by both targets");

        expire(ingress, clock, 2);

        assertEquals(0, ingress.getDispatcher().pendingCount());
        assertEquals(List.of(POP_TOKEN), storage.brokerAcks,
            "the shared token is acknowledged once the last target is DLQ'd");
        assertTrue(storage.released.isEmpty());
    }

    @Test
    void clusterDlqTargetStillCompletesThePopBatch() throws Exception {
        AtomicLong clock = new AtomicLong(1_000_000L);
        InMemStorage storage = new InMemStorage();
        UniIngressService ingress = ingress(storage, clock, 2);
        ClusterSubscriptionStore subscriptions = new ClusterSubscriptionStore(new InMemoryMetaStore());
        ingress.withCluster(new ClusterCoordinator("origin", subscriptions, ingress::deliverLocal,
            (target, client, topic, frame) -> true));
        // A local subscriber is registered both locally and in the cluster view.
        ingress.subscribe("orders", "c1", DistributionMode.BROADCAST, null);
        ingress.publish("orders", popFrame("o-1")).get();
        ingress.pullAndDispatch("orders", 10, 0);
        assertEquals(1, ingress.getDispatcher().pendingCount());

        expire(ingress, clock, 2);

        assertEquals(0, ingress.getDispatcher().pendingCount());
        assertEquals(List.of(POP_TOKEN), storage.brokerAcks,
            "a DLQ'd target must count as completed so the batch's POP token is acknowledged");
    }

    @Test
    void clusterRejectedTargetStillCompletesThePopBatch() throws Exception {
        AtomicLong clock = new AtomicLong(1_000_000L);
        InMemStorage storage = new InMemStorage();
        UniIngressService ingress = ingress(storage, clock, 2);
        ClusterSubscriptionStore subscriptions = new ClusterSubscriptionStore(new InMemoryMetaStore());
        ingress.withCluster(new ClusterCoordinator("origin", subscriptions, ingress::deliverLocal,
            (target, client, topic, frame) -> true));
        // The cluster view still lists a local subscriber this instance no longer knows.
        subscriptions.put("orders", "ghost", "origin", DistributionMode.BROADCAST, "");
        ingress.publish("orders", popFrame("o-1")).get();
        ingress.pullAndDispatch("orders", 10, 0);

        assertEquals(0, ingress.getDispatcher().pendingCount());
        assertEquals(List.of(POP_TOKEN), storage.brokerAcks,
            "a rejected local target must count as completed so the batch's POP token is acknowledged");
    }

    @Test
    void clusterFailedForwardReleasesThePopToken() throws Exception {
        AtomicLong clock = new AtomicLong(1_000_000L);
        InMemStorage storage = new InMemStorage();
        UniIngressService ingress = ingress(storage, clock, 2);
        ClusterSubscriptionStore subscriptions = new ClusterSubscriptionStore(new InMemoryMetaStore());
        ingress.withCluster(new ClusterCoordinator("origin", subscriptions, ingress::deliverLocal,
            (target, client, topic, frame) -> false));
        subscriptions.put("orders", "remote", "peer", DistributionMode.BROADCAST, "");
        ingress.publish("orders", popFrame("o-1")).get();
        ingress.pullAndDispatch("orders", 10, 0);

        assertEquals(List.of(POP_TOKEN), storage.released,
            "a failed forward must release the batch's POP token instead of holding it");
        assertTrue(storage.brokerAcks.isEmpty(), "a failed forward must not acknowledge the token");
    }

    @Test
    void nonClusterPopWithoutTargetsReleasesThePopToken() throws Exception {
        AtomicLong clock = new AtomicLong(1_000_000L);
        InMemStorage storage = new InMemStorage();
        UniIngressService ingress = ingress(storage, clock, 2);
        ingress.publish("orders", popFrame("o-1")).get();
        ingress.pullAndDispatch("orders", 10, 0);

        assertEquals(List.of(POP_TOKEN), storage.released,
            "a POP message with no local target must release its token instead of holding it");
        assertTrue(storage.brokerAcks.isEmpty());
    }

    // ---- helpers ----

    private static UniIngressService ingress(InMemStorage storage, AtomicLong clock, int maxAttempts) {
        return new UniIngressService(storage, new InMemoryOffsetStore(),
            new SubscriptionManager(90_000L, clock::get), new PushService(), 1_000L, maxAttempts, clock::get);
    }

    private static void expire(UniIngressService ingress, AtomicLong clock, int ticks) {
        for (int i = 0; i < ticks; i++) {
            clock.addAndGet(2_000L);
            ingress.dispatcherTickUnchecked();
        }
    }

    private static EventMeshFrame popFrame(String id) {
        CloudEvent event = CloudEventBuilder.v1().withId(id).withSource(URI.create("test"))
            .withType("order.created").build();
        return EventMeshFrame.fromCloudEvent(event).withAttribute("empopck", POP_TOKEN);
    }

    private static final class InMemStorage implements MeshStoragePlugin {

        private final ConcurrentHashMap<String, Queue<EventMeshFrame>> queues = new ConcurrentHashMap<>();
        final List<String> brokerAcks = new CopyOnWriteArrayList<>();
        final List<String> released = new CopyOnWriteArrayList<>();
        final List<String> sentTopics = new CopyOnWriteArrayList<>();
        volatile boolean dlqFails;

        @Override
        public void init(Properties properties) {
        }

        @Override
        public void send(String topic, EventMeshFrame frame, SendCallback callback) {
            sentTopics.add(topic);
            if (dlqFails && topic.endsWith("_DLQ")) {
                OnExceptionContext context = new OnExceptionContext();
                context.setTopic(topic);
                context.setException(new StorageRuntimeException("dlq unavailable"));
                callback.onException(context);
                return;
            }
            queues.computeIfAbsent(topic, k -> new ConcurrentLinkedQueue<>()).offer(frame);
            SendResult result = new SendResult();
            result.setMessageId(frame.attributes().getOrDefault("id", ""));
            result.setTopic(topic);
            callback.onSuccess(result);
        }

        @Override
        public boolean ackPulledMessage(String topic, String ackKey) {
            brokerAcks.add(ackKey);
            return true;
        }

        @Override
        public void releaseBrokerToken(String topic, BrokerAckToken ackToken) {
            released.add(ackToken.value());
        }

        @Override
        public List<EventMeshFrame> poll(String topic, int partition, long startOffset, int maxEvents, long timeoutMs) {
            Queue<EventMeshFrame> q = queues.get(topic);
            if (q == null) {
                return new ArrayList<>();
            }
            List<EventMeshFrame> out = new ArrayList<>();
            EventMeshFrame e;
            while (out.size() < maxEvents && (e = q.poll()) != null) {
                out.add(e);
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
