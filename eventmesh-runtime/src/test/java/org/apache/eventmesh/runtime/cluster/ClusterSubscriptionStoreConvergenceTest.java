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
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.apache.eventmesh.common.wire.EventMeshFrame;
import org.apache.eventmesh.runtime.state.fault.InMemorySubscriptionStore;
import org.apache.eventmesh.runtime.subscription.DistributionMode;
import org.apache.eventmesh.runtime.subscription.SubscriptionStore;

import java.util.concurrent.CountDownLatch;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.TimeUnit;

import org.junit.jupiter.api.Test;

/**
 * Regression for the bucket-drop race in {@link ClusterSubscriptionStore} (#5522).
 *
 * <p>The delete path used to be two steps:</p>
 *
 * <pre>
 * subs.remove(clientId);
 * if (subs.isEmpty()) {
 *     cache.remove(topic, subs);
 * }
 * </pre>
 *
 * <p>A {@code put()} landing between {@code isEmpty()} and {@code cache.remove()} reuses the
 * <b>same</b> inner map — {@code computeIfAbsent} finds the bucket that is still mapped — so the
 * two-arg {@code cache.remove(topic, subs)} still succeeded and took the freshly-put entry down
 * with the bucket. This instance then lost a subscription Meta and every other instance still
 * had, and {@code instanceOf()} — the forward-vs-local routing decision — answered differently
 * on each side.</p>
 *
 * <p>The window is narrow, so the concurrency test below repeats a register/unregister pair many
 * times and asserts agreement after every round; the single-threaded tests pin the behaviour the
 * atomic version must preserve.</p>
 */
class ClusterSubscriptionStoreConvergenceTest {

    @Test
    void failedWritesDoNotPublishSpeculativeOwnersOrLoseThePreviousOwner() {
        var meta = new InMemoryMetaStore() {
            @Override
            public void put(String key, String value) {
                if (value.contains("|failed|")) {
                    throw new IllegalStateException("put failed");
                }
                super.put(key, value);
            }

            @Override
            public boolean delete(String key) {
                throw new IllegalStateException("delete failed");
            }
        };
        var store = new ClusterSubscriptionStore(meta);
        assertThrows(IllegalStateException.class,
            () -> store.put("orders", "client", "failed", DistributionMode.BROADCAST, null));
        assertTrue(store.topics().isEmpty());
        store.put("orders", "client", "owner", DistributionMode.LOAD_BALANCE, null);
        assertThrows(IllegalStateException.class,
            () -> store.put("orders", "client", "failed", DistributionMode.BROADCAST, null));
        assertEquals("owner", store.instanceOf("orders", "client"));
        assertThrows(IllegalStateException.class, () -> store.remove("orders", "client"));
        assertEquals("owner", store.instanceOf("orders", "client"));
    }

    @Test
    void watchDeliveredDuringWriteWinsEvenWhenWriterFailsOrReturnsLate() {
        var meta = new InMemoryMetaStore() {
            @Override
            public void put(String key, String value) {
                super.put(key, value);
                super.put(key, "client|peer|BROADCAST|");
                if (value.contains("|failed|")) {
                    throw new IllegalStateException("ambiguous result");
                }
            }

            @Override
            public boolean delete(String key) {
                super.delete(key);
                super.put(key, "client|new-owner|BROADCAST|");
                return true;
            }
        };
        var store = new ClusterSubscriptionStore(meta);
        store.put("orders", "client", "old", DistributionMode.BROADCAST, null);
        assertEquals("peer", store.instanceOf("orders", "client"));
        assertThrows(IllegalStateException.class,
            () -> store.put("orders", "client", "failed", DistributionMode.BROADCAST, null));
        assertEquals("peer", store.instanceOf("orders", "client"));
        assertTrue(store.remove("orders", "client"));
        assertEquals("new-owner", store.instanceOf("orders", "client"));
    }

    @Test
    void ownershipIsTopicScopedAndClientOnlyLookupRequiresAgreement() {
        for (SubscriptionStore store : java.util.List.of(new ClusterSubscriptionStore(new InMemoryMetaStore()),
            new InMemorySubscriptionStore())) {
            store.put("orders", "client", "node-a", DistributionMode.BROADCAST, null);
            store.put("alerts", "client", "node-a", DistributionMode.MULTICAST, "v1:type:alert");
            assertEquals("node-a", store.instanceOf("client"));
            assertNull(store.instanceOf("unknown", "client"));

            store.put("alerts", "client", "node-b", DistributionMode.MULTICAST, "v1:type:alert");
            assertNull(store.instanceOf("client"));
            assertEquals("node-a", store.instanceOf("orders", "client"));
            assertEquals("node-b", store.instanceOf("alerts", "client"));
            assertNull(store.instanceOf("orders", "other"));

            assertTrue(store.remove("orders", "client"));
            assertEquals("node-b", store.instanceOf("client"));
            assertNull(store.instanceOf("orders", "client"));
            assertTrue(store.remove("alerts", "client"));
            assertNull(store.instanceOf("client"));
        }
    }

    @Test
    void slashInDifferentSegmentsDoesNotAliasOrChangeFlatKeys() {
        var meta = new InMemoryMetaStore();
        var writer = new ClusterSubscriptionStore(meta);
        writer.put("v2", "flat", "first", DistributionMode.BROADCAST, null);
        writer.put("a/b", "c", "second", DistributionMode.BROADCAST, null);
        writer.put("a", "b/c", "third", DistributionMode.BROADCAST, null);
        var peer = new ClusterSubscriptionStore(meta);
        assertNotNull(meta.get("/em/subs/v2/flat"));
        assertEquals("first", peer.instanceOf("flat"));
        assertEquals("second", peer.instanceOf("c"));
        assertEquals("third", peer.instanceOf("b/c"));
        assertTrue(writer.remove("a/b", "c"));
        assertNull(peer.instanceOf("c"));
        assertEquals("third", peer.instanceOf("b/c"));
    }

    @Test
    void slashTopicsRoundTripAndDeleteAcrossInstances() {
        InMemoryMetaStore meta = new InMemoryMetaStore();
        ClusterSubscriptionStore writer = new ClusterSubscriptionStore(meta);
        ClusterSubscriptionStore peer = new ClusterSubscriptionStore(meta);
        final String topic = "demo/a2a/v1/gateway/response/gateway/task-1";
        String clientId = "gateway/client/1";
        final EventMeshFrame frame = EventMeshFrame.fromCloudEvent(
            io.cloudevents.core.builder.CloudEventBuilder.v1().withId("one")
                .withSource(java.net.URI.create("test")).withType("task.reply").build());

        writer.put(topic, clientId, "node-a", DistributionMode.BROADCAST, null);

        assertTrue(peer.topics().contains(topic));
        assertEquals("node-a", peer.instanceOf(clientId));
        assertEquals(clientId, peer.targetsFor(topic, frame).getFirst().getClientId());
        assertEquals(1, meta.getWithPrefix(ClusterSubscriptionStore.SUB_PREFIX).size());

        assertTrue(writer.remove(topic, clientId));
        assertTrue(peer.topics().isEmpty());
    }

    /**
     * Two writers on one (topic, clientId) released together, many rounds. After each round both
     * instances must resolve the client to the same owner: a bucket dropped out from under a live
     * entry shows up as one instance reporting null while the other still reports a value.
     */
    @Test
    void instancesAgreeAfterRepeatedConcurrentPutAndRemove() throws Exception {
        InMemoryMetaStore meta = new InMemoryMetaStore();
        final ClusterSubscriptionStore a = new ClusterSubscriptionStore(meta);
        // b must exist before the rounds: it learns through the Meta watch, which is what the
        // per-round assertion is about. final satisfies VariableDeclarationUsageDistance.
        final ClusterSubscriptionStore b = new ClusterSubscriptionStore(meta);

        ExecutorService pool = Executors.newFixedThreadPool(2);
        try {
            for (int round = 0; round < 2000; round++) {
                // Seed so the bucket exists: the remover below empties it, which is what opens
                // the drop window for the concurrent put.
                a.put("t", "c", "seed", DistributionMode.BROADCAST, null);

                CountDownLatch start = new CountDownLatch(1);
                CountDownLatch done = new CountDownLatch(2);
                pool.submit(() -> {
                    try {
                        start.await();
                        a.remove("t", "c");
                    } catch (InterruptedException e) {
                        Thread.currentThread().interrupt();
                    } finally {
                        done.countDown();
                    }
                });
                pool.submit(() -> {
                    try {
                        start.await();
                        a.put("t", "c", "fresh", DistributionMode.BROADCAST, null);
                    } catch (InterruptedException e) {
                        Thread.currentThread().interrupt();
                    } finally {
                        done.countDown();
                    }
                });
                start.countDown();
                assertTrue(done.await(30, TimeUnit.SECONDS), "round " + round + " must finish");

                // Both writers are done, so no further event can re-sync the caches: a
                // disagreement here is permanent, which is what makes this a real assertion
                // rather than a race we got lucky on. Poll briefly anyway so a notification
                // still in flight on another thread is not mistaken for a divergence, and
                // fail with both views when they never agree.
                String ownerA = null;
                String ownerB = null;
                boolean agreed = false;
                long deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(5);
                while (System.nanoTime() < deadline) {
                    ownerA = a.instanceOf("c");
                    ownerB = b.instanceOf("c");
                    if (java.util.Objects.equals(ownerA, ownerB)) {
                        agreed = true;
                        break;
                    }
                    Thread.sleep(1);
                }
                assertTrue(agreed, "round " + round + ": both instances must resolve the client to the"
                    + " same owner (A=" + ownerA + " B=" + ownerB + ")");
            }
        } finally {
            pool.shutdownNow();
        }
    }

    /**
     * The original shape from {@code StateStoreDurabilityTest.twoInstancesConvergeOnSameView}:
     * an 8-thread register/unregister storm on one key, then both instances must agree. Kept here
     * because the storm is what makes the window reachable in the first place.
     */
    @Test
    void instancesAgreeOnOwnerAfterRegisterUnregisterStorm() throws Exception {
        InMemoryMetaStore meta = new InMemoryMetaStore();
        final ClusterSubscriptionStore a = new ClusterSubscriptionStore(meta);
        // b must exist before the storm: it learns through the Meta watch, which is what the
        // assertion below is about. Declared final to satisfy VariableDeclarationUsageDistance.
        final ClusterSubscriptionStore b = new ClusterSubscriptionStore(meta);

        ExecutorService pool = Executors.newFixedThreadPool(8);
        CountDownLatch start = new CountDownLatch(1);
        int iters = 200;
        for (int i = 0; i < iters; i++) {
            final int idx = i;
            pool.submit(() -> {
                try {
                    start.await();
                    a.put("storm-topic", "storm-client", idx % 2 == 0 ? "instance-A" : "instance-B",
                        DistributionMode.BROADCAST, null);
                } catch (InterruptedException e) {
                    Thread.currentThread().interrupt();
                }
            });
            pool.submit(() -> {
                try {
                    start.await();
                    a.remove("storm-topic", "storm-client");
                } catch (InterruptedException e) {
                    Thread.currentThread().interrupt();
                }
            });
        }
        start.countDown();
        pool.shutdown();
        assertTrue(pool.awaitTermination(30, TimeUnit.SECONDS), "storm must finish");

        // The storm is over, so no further write can re-sync a lost entry: a disagreement here
        // is permanent.
        String ownerA = a.instanceOf("storm-client");
        String ownerB = b.instanceOf("storm-client");
        assertEquals(ownerB, ownerA,
            "both instances must resolve the client to the same owner (A=" + ownerA + " B=" + ownerB + ")");
    }

    /**
     * The bucket drop itself must still happen — a removed topic may not linger as a ghost.
     */
    @Test
    void removingTheLastSubscriberStillDropsTheTopic() {
        InMemoryMetaStore meta = new InMemoryMetaStore();
        final ClusterSubscriptionStore a = new ClusterSubscriptionStore(meta);

        a.put("t1", "c1", "i", DistributionMode.BROADCAST, null);
        a.put("t1", "c2", "i", DistributionMode.BROADCAST, null);
        assertTrue(a.topics().contains("t1"));

        a.remove("t1", "c1");
        assertTrue(a.topics().contains("t1"), "one subscriber left — the topic stays");
        assertNotNull(a.instanceOf("c2"));

        a.remove("t1", "c2");
        assertTrue(a.topics().isEmpty(), "last subscriber gone — the topic must not linger");
        assertNull(a.instanceOf("c2"));
    }

    /**
     * Removing a subscriber that is not there must be a no-op, not a bucket drop.
     */
    @Test
    void removingAnAbsentSubscriberLeavesOtherSubscribersIntact() {
        InMemoryMetaStore meta = new InMemoryMetaStore();
        final ClusterSubscriptionStore a = new ClusterSubscriptionStore(meta);

        a.put("t1", "c1", "i", DistributionMode.BROADCAST, null);
        a.remove("t1", "no-such-client");

        assertTrue(a.topics().contains("t1"), "an unrelated remove must not drop the topic");
        assertEquals("i", a.instanceOf("c1"));
    }

    /**
     * A put must be visible on the writing instance and on every watching instance.
     */
    @Test
    void putIsVisibleOnBothInstances() {
        InMemoryMetaStore meta = new InMemoryMetaStore();
        final ClusterSubscriptionStore a = new ClusterSubscriptionStore(meta);
        final ClusterSubscriptionStore b = new ClusterSubscriptionStore(meta);

        a.put("t1", "c1", "instance-A", DistributionMode.BROADCAST, null);

        assertEquals("instance-A", a.instanceOf("c1"));
        assertEquals("instance-A", b.instanceOf("c1"), "B must see A's write via the Meta watch");
    }
}
