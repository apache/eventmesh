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
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertSame;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.apache.eventmesh.api.SendCallback;
import org.apache.eventmesh.api.SendResult;
import org.apache.eventmesh.api.storage.MeshStoragePlugin;
import org.apache.eventmesh.common.wire.EventMeshFrame;
import org.apache.eventmesh.runtime.admin.UniAdminService;
import org.apache.eventmesh.runtime.cluster.ClusterCoordinator;
import org.apache.eventmesh.runtime.cluster.ClusterMembership;
import org.apache.eventmesh.runtime.cluster.ClusterSubscriptionStore;
import org.apache.eventmesh.runtime.cluster.DynamicConfigWatcher;
import org.apache.eventmesh.runtime.cluster.FencingToken;
import org.apache.eventmesh.runtime.cluster.Forwarder;
import org.apache.eventmesh.runtime.cluster.HttpForwarder;
import org.apache.eventmesh.runtime.cluster.InMemoryMetaStore;
import org.apache.eventmesh.runtime.delivery.ReliableDispatcher;
import org.apache.eventmesh.runtime.http.UniHttpServer;
import org.apache.eventmesh.runtime.offset.InMemoryOffsetStore;
import org.apache.eventmesh.runtime.offset.OffsetStore;
import org.apache.eventmesh.runtime.push.BufferedEvent;
import org.apache.eventmesh.runtime.push.PushService;
import org.apache.eventmesh.runtime.state.InMemoryDeliveryStateStore;
import org.apache.eventmesh.runtime.subscription.CloudEventFilter;
import org.apache.eventmesh.runtime.subscription.DistributionMode;
import org.apache.eventmesh.runtime.subscription.SubscriptionManager;

import java.net.URI;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.Properties;
import java.util.Queue;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.ConcurrentLinkedQueue;
import java.util.concurrent.TimeoutException;
import java.util.concurrent.atomic.AtomicLong;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import io.cloudevents.CloudEvent;
import io.cloudevents.core.builder.CloudEventBuilder;

class UniIngressServiceTest {

    @Test
    void clusteredPopDistinguishesFilterMissesFromMissingState() throws Exception {
        var storage = new InMemoryStorage();
        var ingress = new UniIngressService(storage, new InMemoryOffsetStore());
        var subscriptions = new ClusterSubscriptionStore(new InMemoryMetaStore());
        subscriptions.put("orders", "filtered", "origin", DistributionMode.MULTICAST, "type:other");
        ingress.withCluster(new ClusterCoordinator("origin", subscriptions,
            ingress::deliverLocal, (target, client, topic, frame) -> true));
        ingress.publish("orders", EventMeshFrame.fromCloudEvent(event("unmatched"))
            .withAttribute("empopck", "unmatched-token")).get();

        ingress.pullAndDispatch("orders", 1, 0);

        assertEquals("unmatched-token", storage.receipts.poll());
        assertEquals(1, ingress.getMetrics().getPopWithoutTargetsCount());
        assertTrue(storage.released.isEmpty());
        subscriptions.remove("orders", "filtered");
        ingress.publish("orders", EventMeshFrame.fromCloudEvent(event("deferred"))
            .withAttribute("empopck", "retry-token")).get();
        ingress.pullAndDispatch("orders", 1, 0);
        assertEquals(1, ingress.getMetrics().getPopDeferredCount());
        assertEquals(List.of("retry-token"), storage.released);
        assertTrue(storage.receipts.isEmpty());
    }

    @Test
    void emptyPollAndConnectionPumpRenewOnlyTheirClients() {
        AtomicLong clock = new AtomicLong();
        var subscriptions = new SubscriptionManager(90_000L, clock::get);
        var push = new PushService();
        var ingress = new UniIngressService(new InMemoryStorage(), new InMemoryOffsetStore(), subscriptions,
            push, 10_000L, 3, clock::get);
        for (String client : List.of("idle", "http", "stream")) {
            ingress.subscribe("orders", client, DistributionMode.BROADCAST, null);
        }
        clock.set(85_000L);
        assertTrue(ingress.poll("http", 1, 0).isEmpty());
        assertTrue(push.poll("stream", 1, 0).isEmpty());
        clock.set(95_000L);
        assertEquals(2, subscriptions.activeSubscriptions("orders").size());
        clock.set(180_000L);
        assertTrue(subscriptions.activeSubscriptions("orders").isEmpty());
    }

    @Test
    void publishPullPollAckEndToEnd() throws Exception {
        InMemoryStorage storage = new InMemoryStorage();
        OffsetStore offsets = new InMemoryOffsetStore();
        UniIngressService svc = new UniIngressService(storage, offsets);

        svc.subscribe("orders", "client-1", DistributionMode.BROADCAST, null);

        svc.publish("orders", event("o-1")).get(); // persisted to MQ
        assertEquals(1, svc.pullAndDispatch("orders", 100, 0), "one event pulled & dispatched");

        List<BufferedEvent> delivered = svc.poll("client-1", 100, 0);
        assertEquals(1, delivered.size());
        assertEquals("o-1", delivered.get(0).getEvent().attributes().get("id"));

        assertTrue(svc.ack(delivered.get(0).getDeliveryId()));
        assertTrue(offsets.readOffset("orders", "client-1", -1) >= 1, "offset advances only on ACK");
    }

    @Test
    void rejectsReservedCursorClientBeforeCreatingASubscription() {
        var service = new UniIngressService(new InMemoryStorage(), new InMemoryOffsetStore());
        assertThrows(IllegalArgumentException.class,
            () -> service.subscribe("orders", OffsetStore.MQ_CURSOR_CLIENT, DistributionMode.BROADCAST, null));
        assertTrue(service.getSubscriptionManager().activeTopics().isEmpty());
    }

    @Test
    void persistedPendingDeliveriesRecoverAfterRestartAndDrainOnAck() throws Exception {
        InMemoryStorage storage = new InMemoryStorage();
        OffsetStore offsets = new InMemoryOffsetStore();
        InMemoryDeliveryStateStore durableState = new InMemoryDeliveryStateStore();

        // Previous process: two events pulled for the subscriber but never ACKed. The durable
        // state store is injected by the bootstrap before any traffic, just like production.
        UniIngressService before = new UniIngressService(storage, offsets);
        before.dispatcher().withStateStore(durableState);
        before.subscribe("orders", "client-1", DistributionMode.LOAD_BALANCE, null);
        before.publish("orders", event("o-1")).get();
        before.publish("orders", event("o-2")).get();
        before.pullAndDispatch("orders", 100, 0);
        assertEquals(2, before.dispatcher().pendingCount());

        // Restart: a fresh ingress starts on an empty in-memory store; the bootstrap then injects
        // the durable store (#5378). That injection must trigger recovery of the two records.
        UniIngressService after = new UniIngressService(storage, offsets);
        after.dispatcher().withStateStore(durableState);

        List<BufferedEvent> replayed = after.poll("client-1", 100, 0);
        assertEquals(2, replayed.size(),
            "persisted in-flight deliveries must be pollable after restart with their original ids");
        for (BufferedEvent buffered : replayed) {
            assertTrue(after.ack(buffered.getDeliveryId()),
                "the recovered delivery id must be ACKable through the ingress");
        }
        assertEquals(0, after.dispatcher().pendingCount(),
            "the durable pending ledger must drain once the recovered deliveries are ACKed");
        assertEquals(2L, offsets.readOffset("orders", "client-1", -1),
            "the logical offset advances only on the recovered ACKs");
    }

    @Test
    void loadBalanceSpreadsAcrossSubscribers() throws Exception {
        InMemoryStorage storage = new InMemoryStorage();
        OffsetStore offsets = new InMemoryOffsetStore();
        UniIngressService svc = new UniIngressService(storage, offsets);

        svc.subscribe("orders", "w-1", DistributionMode.LOAD_BALANCE, null);
        svc.subscribe("orders", "w-2", DistributionMode.LOAD_BALANCE, null);

        svc.publish("orders", event("o-1")).get();
        svc.publish("orders", event("o-2")).get();
        svc.pullAndDispatch("orders", 100, 0);

        int total = svc.poll("w-1", 100, 0).size() + svc.poll("w-2", 100, 0).size();
        assertEquals(2, total, "round-robin gave each event to one worker");
    }

    @Test
    void ackTimeoutRedelivers() throws Exception {
        AtomicLong clock = new AtomicLong(0L);
        InMemoryStorage storage = new InMemoryStorage();
        OffsetStore offsets = new InMemoryOffsetStore();
        UniIngressService svc = new UniIngressService(storage, offsets, new SubscriptionManager(),
            new PushService(), 10_000L, 3, clock::get);

        svc.subscribe("orders", "client-1", DistributionMode.BROADCAST, null);
        svc.publish("orders", event("o-1")).get();
        svc.pullAndDispatch("orders", 100, 0);
        assertEquals(1, svc.poll("client-1", 100, 0).size());

        // Subscriber never ACKs — advance the clock past the ACK window and run the retry sweep.
        clock.addAndGet(10_000L);
        svc.dispatcherTick();

        List<BufferedEvent> redelivered = svc.poll("client-1", 100, 0);
        assertEquals(1, redelivered.size(), "unacked event should be redelivered");
    }

    @Test
    void metaSnapshotsRemoveRulesWithoutResettingUnchangedOrLocalBuckets() throws Exception {
        InMemoryMetaStore meta = new InMemoryMetaStore();
        UniIngressService svc = new UniIngressService(new InMemoryStorage(), new InMemoryOffsetStore());
        String key = "/em/ratelimit/rules";
        String orders = "{\"topic\":\"orders\",\"capacity\":1,\"rate\":0}";
        String audit = orders.replace("orders", "audit");
        svc.setTopicRateLimit("orders", 1, 0);
        svc.publish("orders", event("local")).get();
        meta.put(key, "[" + orders + "," + audit + "]");
        new DynamicConfigWatcher(meta, svc).start();
        svc.publish("orders", event("burst")).get();
        svc.publish("audit", event("burst")).get();
        meta.put(key, "[" + orders + "]");
        svc.publish("audit", event("free")).get();
        assertTrue(svc.publish("orders", event("same")).isCompletedExceptionally());
        meta.put(key, "[" + audit + ",{}]");
        assertTrue(svc.publish("orders", event("unchanged")).isCompletedExceptionally());
        meta.put(key, "[]");
        assertTrue(svc.publish("orders", event("local-again")).isCompletedExceptionally());
        meta.put(key, "[" + audit + "]");
        svc.publish("audit", event("burst2")).get();
        assertTrue(svc.publish("audit", event("limited")).isCompletedExceptionally());
        meta.delete(key);
        svc.publish("audit", event("deleted")).get();
    }

    @Test
    void publishRespectsTopicRateLimit() throws Exception {
        InMemoryStorage storage = new InMemoryStorage();
        UniIngressService svc = new UniIngressService(storage, new InMemoryOffsetStore());
        // Capacity 1, near-zero refill: the second immediate publish is rejected.
        svc.setTopicRateLimit("orders", 1, 0.0001);

        svc.publish("orders", event("o-1")).get(); // consumes the single burst token
        CompletableFuture<Void> second = svc.publish("orders", event("o-2"));

        assertTrue(second.isCompletedExceptionally(), "second publish over the limit should be rejected");
        org.apache.eventmesh.runtime.ratelimit.RateLimitedException ex =
            (org.apache.eventmesh.runtime.ratelimit.RateLimitedException) second.handle((v, t) -> t).get();
        assertEquals("orders", ex.getTopic());
    }

    @Test
    void requestReplyReturnsTheReply() throws Exception {
        InMemoryStorage storage = new InMemoryStorage();
        UniIngressService svc = new UniIngressService(storage, new InMemoryOffsetStore());

        CloudEvent reply = event("reply-1");
        // The request blocks; a responder thread supplies the reply.
        CompletableFuture<Void> responder = CompletableFuture.runAsync(() -> {
            try {
                Thread.sleep(50);
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
            }
            svc.reply("corr-1", reply);
        });

        CloudEvent request = CloudEventBuilder.from(event("req-1"))
            .withExtension(UniIngressService.EXT_CORRELATION_ID, "corr-1").build();
        CloudEvent received = svc.request("rpc", request, 2_000L);

        assertSame(reply, received);
        responder.get();
    }

    @Test
    void requestTimesOutWhenNoReply() {
        InMemoryStorage storage = new InMemoryStorage();
        UniIngressService svc = new UniIngressService(storage, new InMemoryOffsetStore());

        CloudEvent request = CloudEventBuilder.from(event("req-1"))
            .withExtension(UniIngressService.EXT_CORRELATION_ID, "corr-2").build();

        assertThrows(TimeoutException.class, () -> svc.request("rpc", request, 100L));
    }

    @Test
    void lateReplyIsDiscarded() throws Exception {
        InMemoryStorage storage = new InMemoryStorage();
        UniIngressService svc = new UniIngressService(storage, new InMemoryOffsetStore());

        CloudEvent request = CloudEventBuilder.from(event("req-1"))
            .withExtension(UniIngressService.EXT_CORRELATION_ID, "corr-3").build();
        assertThrows(TimeoutException.class, () -> svc.request("rpc", request, 100L));

        // Reply arrives after the request already timed out — must be discarded, not resurrect the future.
        assertFalse(svc.reply("corr-3", event("late")));
    }

    @Test
    void metricsTrackPublishDispatchAck() throws Exception {
        InMemoryStorage storage = new InMemoryStorage();
        UniIngressService svc = new UniIngressService(storage, new InMemoryOffsetStore());
        final org.apache.eventmesh.runtime.metrics.UniMetrics metrics = svc.getMetrics();

        svc.subscribe("orders", "client-1", DistributionMode.BROADCAST, null);
        svc.publish("orders", event("o-1")).get();
        svc.pullAndDispatch("orders", 100, 0);
        java.util.List<BufferedEvent> delivered = svc.poll("client-1", 100, 0);
        svc.ack(delivered.get(0).getDeliveryId());

        assertEquals(1, metrics.getPublishCount());
        assertEquals(1, metrics.getEventsDispatched());
        assertEquals(1, metrics.getAckCount());
        assertEquals(0, metrics.getDlqCount());
        assertEquals(0, metrics.getRedeliveries());
    }

    /**
     * Graceful shutdown must leave NO cluster subscription behind. A ghost entry in the shared
     * Meta keeps the dead instance in every peer's subscription view, so peers keep forwarding
     * to a dead URL and keep pulling/assigning partitions for a dead topic — and with
     * nacos-client 2.1.1 a foreign client cannot deregister it later (server ignores it).
     */
    @Test
    void dropAllClusterSubscriptionsClearsLocalAndClusterViews() {
        org.apache.eventmesh.runtime.cluster.InMemoryMetaStore meta =
            new org.apache.eventmesh.runtime.cluster.InMemoryMetaStore();
        org.apache.eventmesh.runtime.cluster.ClusterSubscriptionStore clusterSubs =
            new org.apache.eventmesh.runtime.cluster.ClusterSubscriptionStore(meta);
        UniIngressService svc = new UniIngressService(new InMemoryStorage(), new InMemoryOffsetStore());
        svc.withCluster(new org.apache.eventmesh.runtime.cluster.ClusterCoordinator("self", clusterSubs,
            (topic, clientId, event) -> true, (inst, cid, topic, event) -> true));

        svc.subscribe("orders", "client-1", DistributionMode.BROADCAST, null);
        svc.subscribe("payments", "client-2", DistributionMode.BROADCAST, null);
        assertEquals(2, clusterSubs.topics().size(), "both subscriptions registered cluster-wide");

        int dropped = svc.dropAllClusterSubscriptions();

        assertEquals(2, dropped, "both local subscriptions dropped");
        assertTrue(svc.getSubscriptionManager().activeTopics().isEmpty(),
            "no local subscription may survive the drop");
        assertTrue(clusterSubs.topics().isEmpty(),
            "no cluster subscription entry may survive the drop (ghost entries cannot be removed "
                + "by a foreign client later)");
        assertTrue(meta.getWithPrefix(org.apache.eventmesh.runtime.cluster.ClusterSubscriptionStore.SUB_PREFIX)
            .isEmpty(), "the shared Meta must no longer carry the subscription keys");
    }

    @Test
    void dropAllClusterSubscriptionsWithoutClusterIsANoOpOnMeta() {
        // Single-instance mode (cluster == null): dropping local subscriptions must not throw and
        // must not touch any shared state.
        UniIngressService svc = new UniIngressService(new InMemoryStorage(), new InMemoryOffsetStore());
        svc.subscribe("orders", "client-1", DistributionMode.BROADCAST, null);

        assertEquals(1, svc.dropAllClusterSubscriptions());
        assertTrue(svc.getSubscriptionManager().activeTopics().isEmpty());
    }

    @Test
    void failedForwardRetriesAfterOwnerRestartAndDeduplicatesAtPeer(@TempDir Path root) throws Exception {
        var meta = new InMemoryMetaStore();
        var subscriptions = new ClusterSubscriptionStore(meta);
        subscriptions.put("orders", "remote", "peer", DistributionMode.BROADCAST, null);
        var peerOffsets = new InMemoryOffsetStore();
        var peer = new UniIngressService(new InMemoryStorage(), peerOffsets);
        peer.subscribe("orders", "remote", DistributionMode.BROADCAST, null);
        var server = new UniHttpServer(peer, new UniAdminService(peer)).withInternalToken("test-token");
        int port = server.start(0);
        var membership = new ClusterMembership(meta, "peer", "127.0.0.1:" + port,
            15000L, System::currentTimeMillis, new FencingToken());
        var forwarder = new HttpForwarder(membership, "test-token");
        final var storage = new InMemoryStorage();
        final var offsets = new InMemoryOffsetStore();
        final String ownerPath = root.resolve("owner").toString();
        final String peerPath = root.resolve("peer").toString();
        var ownerStore = new org.apache.eventmesh.runtime.state.RocksDBDeliveryStateStore(ownerPath);
        var peerStore = new org.apache.eventmesh.runtime.state.RocksDBDeliveryStateStore(peerPath);
        try {
            var owner = new UniIngressService(storage, offsets);
            owner.withCluster(new ClusterCoordinator("owner", subscriptions, owner::deliverLocal, forwarder));
            owner.dispatcher().withStateStore(ownerStore);
            final var frame = EventMeshFrame.fromCloudEvent(event("one"))
                .withAttribute("emmqpartition", "2").withAttribute("emmqoffset", "91");
            owner.publish("orders", frame).get();
            assertEquals(1, owner.pullAndDispatch("orders", 1, 0));
            assertEquals(1, ownerStore.count(), "HTTP 503 from a volatile receiver must retain the handoff");
            assertEquals(0, peer.dispatcher().pendingCount());
            final String handoff = owner.dispatcher().pendingIdsForTest().iterator().next();
            ownerStore.close();
            ownerStore = new org.apache.eventmesh.runtime.state.RocksDBDeliveryStateStore(ownerPath);
            peer.dispatcher().withStateStore(peerStore);
            var restarted = new UniIngressService(storage, offsets);
            restarted.dispatcher().withStateStore(ownerStore);
            assertTrue(restarted.poll("remote", 1, 0).isEmpty());
            restarted.withCluster(new ClusterCoordinator("owner", subscriptions, restarted::deliverLocal, forwarder));
            assertEquals(0, ownerStore.count());
            assertEquals(-1L, offsets.readOffset("orders", "remote", -1));
            assertEquals(1, peerStore.count());
            restarted.publish("orders", frame).get();
            assertEquals(1, restarted.pullAndDispatch("orders", 1, 0));
            assertEquals(0, ownerStore.count());
            assertTrue(forwarder.forwardReliable(handoff, "peer", "remote", "orders", frame));
            var entries = peer.poll("remote", 10, 1000);
            assertEquals(1, entries.size());
            assertEquals("in-" + handoff, entries.getFirst().getDeliveryId());
            assertTrue(peer.ack(entries.getFirst().getDeliveryId()));
            assertEquals(91L, offsets.readOffset("orders", ReliableDispatcher.MQ_CURSOR_CLIENT, 2));
            assertEquals(-1L, peerOffsets.readOffset("orders", ReliableDispatcher.MQ_CURSOR_CLIENT, 2));
            assertTrue(forwarder.forwardReliable(handoff, "peer", "remote", "orders", frame));
            assertTrue(peer.poll("remote", 1, 0).isEmpty());
            peerStore.close();
            peerStore = new org.apache.eventmesh.runtime.state.RocksDBDeliveryStateStore(peerPath);
            var recovered = new UniIngressService(new InMemoryStorage(), new InMemoryOffsetStore());
            recovered.dispatcher().withStateStore(peerStore);
            recovered.subscribe("orders", "remote", DistributionMode.BROADCAST, null);
            assertTrue(recovered.acceptForward("orders", "remote", frame, handoff));
            assertEquals(0, peerStore.count());
            assertTrue(recovered.poll("remote", 1, 0).isEmpty());
        } finally {
            server.stop();
            ownerStore.close();
            peerStore.close();
        }
    }

    @Test
    void reliableHttpForwardPreservesEscapedIdentifiers(@TempDir Path root) throws Exception {
        String client = "client-\"" + '\\' + (char) 0x53f0;
        String topic = "orders/\"" + '\\' + (char) 0x6771 + (char) 0x4eac;
        var peer = new UniIngressService(new InMemoryStorage(), new InMemoryOffsetStore());
        var ledger = new org.apache.eventmesh.runtime.state.RocksDBDeliveryStateStore(root.toString());
        var server = new UniHttpServer(peer, new UniAdminService(peer)).withInternalToken("test-token");
        try {
            peer.dispatcher().withStateStore(ledger);
            peer.subscribe(topic, client, DistributionMode.BROADCAST, null);
            int port = server.start(0);
            var membership = new ClusterMembership(new InMemoryMetaStore(), "peer", "127.0.0.1:" + port,
                15000L, System::currentTimeMillis, new FencingToken());
            var forwarder = new HttpForwarder(membership, "test-token");
            assertTrue(forwarder.forwardReliable("out-d-1-2-3", "peer", client, topic, EventMeshFrame.fromCloudEvent(event("one"))));
            var delivered = peer.poll(client, 1, 1000).getFirst();
            assertEquals("one", delivered.getEvent().attributes().get("id"));
            assertEquals(topic, peer.dispatcher().topicOf(delivered.getDeliveryId()));
            assertTrue(peer.ack(delivered.getDeliveryId()));
        } finally {
            server.stop();
            ledger.close();
        }
    }

    @Test
    void legacyAndUnconfirmedForwardersCannotConfirmHandoffs() throws Exception {
        var frame = EventMeshFrame.fromCloudEvent(event("one"));
        Forwarder legacy = (target, client, topic, message) -> true;
        assertFalse(legacy.forwardReliable("out-d-1-2-3", "peer", "remote", "orders", frame));
        var server = com.sun.net.httpserver.HttpServer.create(new java.net.InetSocketAddress("127.0.0.1", 0), 0);
        server.createContext("/internal/forward", exchange -> {
            try (exchange) {
                exchange.getRequestBody().readAllBytes();
                if ("out-d-1-2-4".equals(exchange.getRequestHeaders().getFirst("X-EventMesh-Delivery-Id"))) {
                    exchange.getResponseHeaders().set("X-EventMesh-Accepted", "out-d-1-2-3");
                }
                exchange.sendResponseHeaders(200, -1);
            }
        });
        server.start();
        try {
            var membership = new ClusterMembership(new InMemoryMetaStore(), "peer", "127.0.0.1:" + server.getAddress().getPort(),
                15000L, System::currentTimeMillis, new FencingToken());
            var forwarder = new HttpForwarder(membership);
            assertFalse(forwarder.forwardReliable("out-d-1-2-3", "peer", "remote", "orders", frame));
            assertFalse(forwarder.forwardReliable("out-d-1-2-4", "peer", "remote", "orders", frame));
        } finally {
            server.stop(0);
        }
    }

    @Test
    void forwardingFailureRetriesOnlyTheRemoteTargetThenDeadLetters() throws Exception {
        final var clock = new AtomicLong();
        var storage = new InMemoryStorage();
        var origin = new UniIngressService(storage, new InMemoryOffsetStore(), new SubscriptionManager(),
            new PushService(), 30000, 2, clock::get);
        var subscriptions = new ClusterSubscriptionStore(new InMemoryMetaStore());
        final List<String> attempts = new ArrayList<>();
        origin.withCluster(new ClusterCoordinator("owner", subscriptions, origin::deliverLocal, new Forwarder() {
            @Override
            public boolean forward(String target, String client, String topic, EventMeshFrame frame) {
                throw new AssertionError("legacy forward");
            }

            @Override
            public boolean forwardReliable(String id, String target, String client, String topic, EventMeshFrame frame) {
                attempts.add(target);
                return false;
            }
        }));
        origin.subscribe("orders", "local", DistributionMode.BROADCAST, null);
        subscriptions.put("orders", "remote", "peer", DistributionMode.BROADCAST, null);
        origin.publish("orders", event("one")).get();
        origin.pullAndDispatch("orders", 1, 0);
        assertTrue(origin.ack(origin.poll("local", 1, 1000).getFirst().getDeliveryId()));
        assertEquals(1, origin.dispatcher().pendingCount());
        subscriptions.put("orders", "remote", "new-peer", DistributionMode.BROADCAST, null);
        clock.set(2000);
        origin.dispatcherTickUnchecked();
        assertEquals(List.of("peer", "new-peer"), attempts);
        assertTrue(origin.poll("local", 1, 0).isEmpty());
        clock.set(5000);
        origin.dispatcherTickUnchecked();
        assertEquals(0, origin.dispatcher().pendingCount());
        assertEquals("one", storage.poll("orders_DLQ", -1, -1, 1, 0).getFirst().attributes().get("id"));
    }

    @Test
    void clusteredPopWaitsForBothLocalAndForwardedClientAcks() throws Exception {
        var meta = new InMemoryMetaStore();
        var subscriptions = new ClusterSubscriptionStore(meta);
        var storage = new InMemoryStorage();
        var origin = new UniIngressService(storage, new InMemoryOffsetStore());
        var peer = new UniIngressService(new InMemoryStorage(), new InMemoryOffsetStore());
        peer.subscribe("orders", "remote", DistributionMode.BROADCAST, null);
        var server = new UniHttpServer(peer, new UniAdminService(peer)).withInternalToken("test-token");
        int port = server.start(0);
        try {
            var membership = new ClusterMembership(meta, "peer", "127.0.0.1:" + port,
                15000L, System::currentTimeMillis, new FencingToken());
            membership.heartbeat();
            origin.withCluster(new ClusterCoordinator("origin", subscriptions, origin::deliverLocal,
                new HttpForwarder(membership, "test-token")));
            origin.subscribe("orders", "local", DistributionMode.BROADCAST, null);
            subscriptions.put("orders", "remote", "peer", DistributionMode.BROADCAST, null);
            origin.publish("orders", EventMeshFrame.fromCloudEvent(event("one")).withAttribute("empopck", "key")).get();
            origin.pullAndDispatch("orders", 1, 0);
            String localId = origin.poll("local", 1, 1000).getFirst().getDeliveryId();
            final String remoteId = peer.poll("remote", 1, 5000).getFirst().getDeliveryId();
            assertTrue(origin.ack(localId));
            assertFalse(origin.ack(localId));
            assertTrue(storage.receipts.isEmpty());
            assertTrue(peer.ack(remoteId));
            assertEquals("key", storage.receipts.poll(5, java.util.concurrent.TimeUnit.SECONDS));
            assertTrue(storage.receipts.isEmpty());
        } finally {
            server.stop();
        }
    }

    @Test
    void clusterDoesNotAckPopOnFailedForward() throws Exception {
        var subscriptions = new ClusterSubscriptionStore(new InMemoryMetaStore());
        var storage = new InMemoryStorage();
        var origin = new UniIngressService(storage, new InMemoryOffsetStore());
        origin.withCluster(new ClusterCoordinator("origin", subscriptions, origin::deliverLocal,
            (target, client, topic, frame) -> false));
        origin.subscribe("orders", "local", DistributionMode.BROADCAST, null);
        subscriptions.put("orders", "remote", "peer", DistributionMode.BROADCAST, null);
        origin.publish("orders", EventMeshFrame.fromCloudEvent(event("one")).withAttribute("empopck", "key")).get();
        origin.pullAndDispatch("orders", 1, 0);
        assertTrue(origin.ack(origin.poll("local", 1, 1000).getFirst().getDeliveryId()));
        assertTrue(storage.receipts.isEmpty());
    }

    @Test
    void multicastFiltersReachPeerAndUnsupportedPredicatesDoNotRegister() {
        var meta = new InMemoryMetaStore();
        var ingress = new UniIngressService(new InMemoryStorage(), new InMemoryOffsetStore());
        ingress.withCluster(new ClusterCoordinator("local", new ClusterSubscriptionStore(meta),
            ingress::deliverLocal, (target, client, topic, frame) -> false));
        ingress.subscribe("orders", "type", DistributionMode.MULTICAST, CloudEventFilter.byType("order.created"));
        ingress.subscribe("orders", "subject", DistributionMode.MULTICAST, CloudEventFilter.bySubject("a:b|c"));
        var peer = new ClusterSubscriptionStore(meta);
        var frame = EventMeshFrame.fromCloudEvent(event("one"));
        assertEquals("type", peer.targetsFor("orders", frame).getFirst().getClientId());
        assertEquals(1, peer.targetsFor("orders", frame).size());
        assertEquals(2, peer.targetsFor("orders", frame.withAttribute("subject", "a:b|c")).size());
        assertTrue(peer.targetsFor("orders", frame.withAttribute("type", "other")).isEmpty());
        assertThrows(IllegalArgumentException.class,
            () -> ingress.subscribe("other", "custom", DistributionMode.MULTICAST, ignored -> false));
        assertTrue(ingress.getSubscriptionManager().activeSubscriptions("other").isEmpty());
    }

    private static CloudEvent event(String id) {
        return CloudEventBuilder.v1().withId(id).withSource(URI.create("test")).withType("order.created").build();
    }

    /**
     * Minimal in-memory MeshStoragePlugin: send() enqueues, poll() drains.
     */
    private static final class InMemoryStorage implements MeshStoragePlugin {

        private final ConcurrentHashMap<String, Queue<CloudEvent>> queues = new ConcurrentHashMap<>();
        private final java.util.concurrent.LinkedBlockingQueue<String> receipts = new java.util.concurrent.LinkedBlockingQueue<>();
        private final List<String> released = new ArrayList<>();

        @Override
        public void releaseBrokerToken(String topic, org.apache.eventmesh.api.storage.BrokerAckToken token) {
            released.add(token.value());
        }

        @Override
        public boolean ackPulledMessage(String topic, String ackKey) {
            return receipts.add(ackKey);
        }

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
