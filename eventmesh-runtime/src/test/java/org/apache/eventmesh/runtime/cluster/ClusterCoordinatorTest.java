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

package org.apache.eventmesh.runtime.cluster;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.apache.eventmesh.common.wire.EventMeshFrame;
import org.apache.eventmesh.runtime.subscription.DistributionMode;

import java.net.URI;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.atomic.AtomicInteger;

import org.junit.jupiter.api.Test;

import io.cloudevents.CloudEvent;
import io.cloudevents.core.builder.CloudEventBuilder;

class ClusterCoordinatorTest {

    @Test
    void defaultForwardWithAckCompletesOnlySuccessfulForward() {
        AtomicInteger completed = new AtomicInteger();
        Forwarder successful = (target, client, topic, frame) -> true;
        successful.forwardWithAck("B", "c1", "orders", event("ok"), completed::incrementAndGet);
        assertEquals(1, completed.get());

        Forwarder unsuccessful = (target, client, topic, frame) -> false;
        unsuccessful.forwardWithAck("B", "c1", "orders", event("failed"), completed::incrementAndGet);
        assertEquals(1, completed.get(), "a failed forward must leave the broker ACK barrier open");
    }

    @Test
    void popRequiresRemoteSuccessAndCountsEachCompletionOnce() {
        var subscriptions = new ClusterSubscriptionStore(new InMemoryMetaStore());
        subscriptions.put("orders", "local", "A", DistributionMode.BROADCAST, "");
        subscriptions.put("orders", "remote", "B", DistributionMode.BROADCAST, "");
        var brokerAcks = new AtomicInteger();
        Forwarder forwarder = (target, client, topic, frame) -> "ok".equals(frame.attributes().get("id"));
        var coordinator = new ClusterCoordinator("A", subscriptions, (topic, client, frame) -> true, forwarder);
        for (String id : List.of("failed", "ok")) {
            coordinator.dispatchPop("orders", event(id), (client, complete) -> {
                complete.run();
                complete.run();
            }, brokerAcks::incrementAndGet);
            assertEquals("ok".equals(id) ? 1 : 0, brokerAcks.get());
        }
    }

    @Test
    void clusteredMulticastPreservesFilterSpec() {
        InMemoryMetaStore meta = new InMemoryMetaStore();
        ClusterSubscriptionStore store = new ClusterSubscriptionStore(meta);
        store.put("orders", "c1", "A", DistributionMode.MULTICAST, "type:t");
        EventMeshFrame matching = event("x");
        EventMeshFrame nonMatching = EventMeshFrame.fromCloudEvent(CloudEventBuilder.v1()
            .withId("x2").withSource(URI.create("test")).withType("payment.completed").build());
        assertEquals(1, store.targetsFor("orders", matching).size());
        assertEquals(0, store.targetsFor("orders", nonMatching).size());
    }

    @Test
    void subscribeOnADispatchOnBDeliversViaForward() {
        InMemoryMetaStore meta = new InMemoryMetaStore();
        Map<String, List<EventMeshFrame>> onA = new HashMap<>();
        Map<String, List<EventMeshFrame>> onB = new HashMap<>();

        Forwarder forwarder = (targetInstance, clientId, topic, event) -> {
            if ("A".equals(targetInstance)) {
                return record(onA, clientId, event);
            }
            if ("B".equals(targetInstance)) {
                return record(onB, clientId, event);
            }
            return false;
        };

        ClusterCoordinator a = new ClusterCoordinator("A", new ClusterSubscriptionStore(meta),
            (topic, clientId, event) -> record(onA, clientId, event), forwarder);
        ClusterCoordinator b = new ClusterCoordinator("B", new ClusterSubscriptionStore(meta),
            (topic, clientId, event) -> record(onB, clientId, event), forwarder);

        a.subscribe("orders", "c1", DistributionMode.BROADCAST, "");

        // B owns the partition, pulls the event and dispatches — c1 lives on A.
        int delivered = b.dispatch("orders", event("o-1"));
        assertEquals(1, delivered);
        assertEquals(List.of("o-1"), ids(onA.get("c1")));
        assertTrue(onB.isEmpty(), "nothing delivered locally on the dispatching instance");
    }

    @Test
    void popOnlyAcknowledgesDefiniteFilterMisses() {
        var subscriptions = new ClusterSubscriptionStore(new InMemoryMetaStore());
        var coordinator = new ClusterCoordinator("A", subscriptions, (topic, client, frame) -> false,
            (target, client, topic, frame) -> false);
        List<String> receipts = new ArrayList<>();
        java.util.function.BiConsumer<String, Runnable> unexpected = (client, complete) -> {
            throw new AssertionError("unexpected delivery to " + client);
        };
        coordinator.dispatchPop("orders", event("empty"), unexpected, () -> receipts.add("empty"));
        subscriptions.put("orders", "filtered", "A", DistributionMode.MULTICAST, "v1:type:other");
        coordinator.dispatchPop("orders", event("filtered"), unexpected, () -> receipts.add("filtered"));
        subscriptions.put("orders", "future", "B", DistributionMode.MULTICAST, "v2:type:t");
        coordinator.dispatchPop("orders", event("unknown"), unexpected, () -> receipts.add("unknown"));
        assertEquals(List.of("filtered"), receipts);
    }

    @Test
    void localSubscriberDeliveredWithoutForward() {
        InMemoryMetaStore meta = new InMemoryMetaStore();
        Map<String, List<EventMeshFrame>> onA = new HashMap<>();
        Forwarder forwarder = (inst, cid, topic, e) -> {
            throw new AssertionError("local delivery must not forward");
        };
        ClusterCoordinator a = new ClusterCoordinator("A", new ClusterSubscriptionStore(meta),
            (topic, clientId, event) -> record(onA, clientId, event), forwarder);

        a.subscribe("orders", "c1", DistributionMode.BROADCAST, "");
        assertEquals(1, a.dispatch("orders", event("o-1")));
        assertEquals(List.of("o-1"), ids(onA.get("c1")));
    }

    @Test
    void loadBalancePicksOneAcrossInstances() {
        InMemoryMetaStore meta = new InMemoryMetaStore();
        Map<String, List<EventMeshFrame>> onA = new HashMap<>();
        Map<String, List<EventMeshFrame>> onB = new HashMap<>();
        Forwarder forwarder = (targetInstance, clientId, topic, event) -> "A".equals(targetInstance)
            ? record(onA, clientId, event)
            : record(onB, clientId, event);
        ClusterCoordinator a = new ClusterCoordinator("A", new ClusterSubscriptionStore(meta),
            (topic, cid, e) -> record(onA, cid, e), forwarder);
        ClusterCoordinator b = new ClusterCoordinator("B", new ClusterSubscriptionStore(meta),
            (topic, cid, e) -> record(onB, cid, e), forwarder);

        // Two workers on different instances, LOAD_BALANCE on the same topic.
        a.subscribe("orders", "w-1", DistributionMode.LOAD_BALANCE, "");
        b.subscribe("orders", "w-2", DistributionMode.LOAD_BALANCE, "");

        int total = 0;
        for (int i = 0; i < 4; i++) {
            total += a.dispatch("orders", event("o-" + i));
        }
        // Each dispatch goes to exactly one worker (round-robin across the 2).
        assertEquals(4, total);
        int w1 = onA.getOrDefault("w-1", new ArrayList<>()).size();
        int w2 = onB.getOrDefault("w-2", new ArrayList<>()).size();
        assertEquals(4, w1 + w2, "no fan-out under LOAD_BALANCE");
    }

    @Test
    void mixedModesSelectOneWorkerAlongsideLocalAndRemoteFanout() {
        for (boolean reverse : List.of(false, true)) {
            var subscriptions = new ClusterSubscriptionStore(new InMemoryMetaStore());
            List<String> deliveries = new ArrayList<>();
            var coordinator = new ClusterCoordinator("A", subscriptions,
                (topic, client, frame) -> deliveries.add(client),
                (target, client, topic, frame) -> deliveries.add(client));
            List<String> clients = List.of("worker-b", "worker-a");
            for (String client : reverse ? clients.reversed() : clients) {
                subscriptions.put("orders", client, "B", DistributionMode.LOAD_BALANCE, "");
            }
            coordinator.subscribe("orders", "audit", DistributionMode.BROADCAST, "");
            subscriptions.put("orders", "alerts", "B", DistributionMode.MULTICAST, "type:t");
            var created = event("one").withAttribute("partitionkey", "b");
            assertEquals(3, coordinator.dispatch("orders", created));
            assertEquals(List.of("alerts", "audit", "worker-a"), deliveries.stream().sorted().toList());
            deliveries.clear();
            assertEquals(2, coordinator.dispatch("orders", created.withAttribute("type", "other")));
            assertEquals(List.of("audit", "worker-a"), deliveries.stream().sorted().toList());
        }
    }

    private static boolean record(Map<String, List<EventMeshFrame>> sink, String clientId, EventMeshFrame event) {
        sink.computeIfAbsent(clientId, k -> new ArrayList<>()).add(event);
        return true;
    }

    private static List<String> ids(List<EventMeshFrame> events) {
        List<String> out = new ArrayList<>();
        if (events == null) {
            return out;
        }
        for (EventMeshFrame e : events) {
            out.add(e.attributes().get("id"));
        }
        return out;
    }

    private static EventMeshFrame event(String id) {
        CloudEvent ce = CloudEventBuilder.v1().withId(id).withSource(URI.create("test")).withType("t").build();
        return EventMeshFrame.fromCloudEvent(ce);
    }
}
