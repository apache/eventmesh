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

package org.apache.eventmesh.runtime.delivery;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.apache.eventmesh.common.wire.EventMeshFrame;
import org.apache.eventmesh.runtime.contract.AckCallback;
import org.apache.eventmesh.runtime.contract.PushChannel;
import org.apache.eventmesh.runtime.offset.InMemoryOffsetStore;
import org.apache.eventmesh.runtime.offset.OffsetStore;

import java.net.URI;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.atomic.AtomicLong;

import org.junit.jupiter.api.Test;

import io.cloudevents.CloudEvent;
import io.cloudevents.core.builder.CloudEventBuilder;

class ReliableDispatcherTest {

    private static final long ACK_TIMEOUT = 10_000L;
    private static final int MAX_ATTEMPTS = 3;

    @Test
    void outboundHandoffDurablyAdvancesPhysicalCursorBeforeRetiring() {
        OffsetStore offsets = new InMemoryOffsetStore() {
            private boolean reject = true;

            @Override
            public boolean writeOffset(String topic, String clientId, int partition, long offset) {
                if (reject) {
                    reject = false;
                    return false;
                }
                return super.writeOffset(topic, clientId, partition, offset);
            }
        };
        ReliableDispatcher dispatcher = newDispatcher(offsets, new FakeChannel());
        FakeChannel peer = new FakeChannel();
        dispatcher.withForwardResolver((topic, clientId) -> peer);
        EventMeshFrame stamped = EventMeshFrame.fromCloudEvent(event("e-physical"))
            .withAttribute("emmqpartition", "2").withAttribute("emmqoffset", "91");

        dispatcher.forward("orders", 2, stamped, "remote-client");
        final String id = dispatcher.pendingIdsForTest().iterator().next();
        assertFalse(dispatcher.ack(id));
        assertFalse(peer.last().tryAck());
        assertEquals(-1L, offsets.readOffset("orders", ReliableDispatcher.MQ_CURSOR_CLIENT, 2));
        dispatcher.forward("orders", 2, stamped, "remote-client");
        assertEquals(1, peer.deliverCount);
        assertEquals(1, dispatcher.pendingCount());
        assertTrue(peer.last().tryAck());
        assertEquals(0, dispatcher.pendingCount());
        assertEquals(91L, offsets.readOffset("orders", ReliableDispatcher.MQ_CURSOR_CLIENT, 2));
        assertEquals(-1L, offsets.readOffset("orders", "remote-client", 2));
        ReliableDispatcher restarted = newDispatcher(offsets, peer);
        restarted.withForwardResolver((topic, client) -> peer);
        restarted.forward("orders", 2, stamped, "remote-client");
        assertTrue(restarted.pendingIdsForTest().contains(id));
    }

    @Test
    void ackAdvancesOffsetAndRetiresDelivery() {
        OffsetStore offsets = new InMemoryOffsetStore();
        FakeChannel channel = new FakeChannel();
        ReliableDispatcher dispatcher = newDispatcher(offsets, channel);

        dispatcher.deliver("orders", 0, 42L, EventMeshFrame.fromCloudEvent(event("e-1")), "client-1", channel);

        assertEquals(1, dispatcher.pendingCount());
        channel.last().ack();

        assertEquals(0, dispatcher.pendingCount());
        assertEquals(42L, offsets.readOffset("orders", "client-1", 0));
    }

    @Test
    void nackTriggersBackoffRetryThenAckSucceeds() {
        AtomicLong clock = new AtomicLong(1_000L);
        OffsetStore offsets = new InMemoryOffsetStore();
        FakeChannel channel = new FakeChannel();
        ReliableDispatcher dispatcher = new ReliableDispatcher(ACK_TIMEOUT, MAX_ATTEMPTS, clock::get, offsets,
            deadLetters(), new org.apache.eventmesh.runtime.metrics.UniMetrics());

        dispatcher.deliver("orders", 0, 10L, EventMeshFrame.fromCloudEvent(event("e-1")), "client-1", channel);
        assertEquals(1, channel.deliverCount);

        // Client rejects: retry scheduled at now + backoff(1) = 1s.
        channel.last().nack(new RuntimeException("busy"));
        clock.addAndGet(1_000L);
        dispatcher.tick();

        assertEquals(2, channel.deliverCount, "nack should cause one redelivery after backoff");
        channel.last().ack();

        assertEquals(0, dispatcher.pendingCount());
        assertEquals(10L, offsets.readOffset("orders", "client-1", 0));
    }

    @Test
    void ackTimeoutRedelivers() {
        AtomicLong clock = new AtomicLong(0L);
        OffsetStore offsets = new InMemoryOffsetStore();
        FakeChannel channel = new FakeChannel();
        ReliableDispatcher dispatcher = new ReliableDispatcher(ACK_TIMEOUT, MAX_ATTEMPTS, clock::get, offsets,
            deadLetters(), new org.apache.eventmesh.runtime.metrics.UniMetrics());

        dispatcher.deliver("orders", 0, 7L, EventMeshFrame.fromCloudEvent(event("e-1")), "client-1", channel);
        // No ack, no nack — let the ACK window expire.
        clock.addAndGet(ACK_TIMEOUT);
        dispatcher.tick();

        assertEquals(2, channel.deliverCount, "expired delivery should be redelivered");
        channel.last().ack();
        assertEquals(7L, offsets.readOffset("orders", "client-1", 0));
    }

    @Test
    void exhaustedRetriesGoToDLQ() {
        AtomicLong clock = new AtomicLong(0L);
        OffsetStore offsets = new InMemoryOffsetStore();
        FakeChannel channel = new FakeChannel();
        List<String> deadLetters = new ArrayList<>();
        ReliableDispatcher dispatcher = new ReliableDispatcher(ACK_TIMEOUT, MAX_ATTEMPTS, clock::get, offsets,
            (topic, event, reason, attempts) -> {
                deadLetters.add(event.attributes().get("id"));
                return java.util.concurrent.CompletableFuture.completedFuture(Boolean.TRUE);
            },
            new org.apache.eventmesh.runtime.metrics.UniMetrics());

        dispatcher.deliver("orders", 0, 99L, EventMeshFrame.fromCloudEvent(event("doomed")), "client-1", channel);

        // MAX_ATTEMPTS = 3: attempt 1 delivered; two timeouts redeliver (attempts 2, 3); the third
        // timeout dead-letters.
        clock.addAndGet(ACK_TIMEOUT);
        dispatcher.tick(); // attempt 1 -> 2
        assertEquals(2, channel.deliverCount);

        clock.addAndGet(ACK_TIMEOUT);
        dispatcher.tick(); // attempt 2 -> 3
        assertEquals(3, channel.deliverCount);

        clock.addAndGet(ACK_TIMEOUT);
        dispatcher.tick(); // attempt 3 exhausted -> DLQ

        assertEquals(3, channel.deliverCount, "no redelivery after DLQ");
        assertEquals(0, dispatcher.pendingCount());
        assertEquals(List.of("doomed"), deadLetters);
        assertEquals(-1L, offsets.readOffset("orders", "client-1", 0), "offset must NOT advance for DLQd event");
    }

    @Test
    void pendingDeadLetterIsSingleFlightAndCannotResurrectAnAckedDelivery() {
        AtomicLong clock = new AtomicLong();
        List<java.util.concurrent.CompletableFuture<Boolean>> writes = new ArrayList<>();
        ReliableDispatcher dispatcher = new ReliableDispatcher(ACK_TIMEOUT, 1, clock::get, new InMemoryOffsetStore(),
            (topic, frame, reason, attempts) -> {
                var pending = new java.util.concurrent.CompletableFuture<Boolean>();
                writes.add(pending);
                return pending;
            }, new org.apache.eventmesh.runtime.metrics.UniMetrics());
        final String id = dispatcher.deliver("orders", 0, 1L, EventMeshFrame.fromCloudEvent(event("one")), "client", new FakeChannel());
        clock.addAndGet(ACK_TIMEOUT);
        assertEquals(1, dispatcher.tick());
        clock.addAndGet(ACK_TIMEOUT);
        assertEquals(0, dispatcher.tick());
        assertEquals(1, writes.size());
        writes.get(0).complete(false);
        assertEquals(0, dispatcher.tick());
        clock.addAndGet(ReliableDispatcher.backoffMs(1));
        assertEquals(1, dispatcher.tick());
        assertEquals(2, writes.size());
        org.junit.jupiter.api.Assertions.assertTrue(dispatcher.ack(id));
        writes.get(1).completeExceptionally(new RuntimeException("late failure"));
        assertEquals(0, dispatcher.pendingCount());
        assertEquals(0, dispatcher.recover());
    }

    @Test
    void synchronousDeadLetterFailureReleasesTheAttemptForRetry() {
        AtomicLong clock = new AtomicLong();
        AtomicLong sends = new AtomicLong();
        ReliableDispatcher dispatcher = new ReliableDispatcher(ACK_TIMEOUT, 1, clock::get, new InMemoryOffsetStore(),
            (topic, frame, reason, attempts) -> {
                if (sends.incrementAndGet() == 1) {
                    throw new IllegalStateException("unavailable");
                }
                return java.util.concurrent.CompletableFuture.completedFuture(true);
            }, new org.apache.eventmesh.runtime.metrics.UniMetrics());
        dispatcher.deliver("orders", 0, 1L, EventMeshFrame.fromCloudEvent(event("one")), "client", new FakeChannel());
        clock.addAndGet(ACK_TIMEOUT);
        dispatcher.tick();
        assertEquals(1, dispatcher.pendingCount());
        clock.addAndGet(ReliableDispatcher.backoffMs(1));
        dispatcher.tick();
        assertEquals(2L, sends.get());
        assertEquals(0, dispatcher.pendingCount());
    }

    @Test
    void ackOfUnknownDeliveryIsFalse() {
        ReliableDispatcher dispatcher = newDispatcher(new InMemoryOffsetStore(), new FakeChannel());
        assertFalse(dispatcher.ack("nope"));
        assertFalse(dispatcher.nack("nope", new RuntimeException("x")));
    }

    @Test
    void backoffFollowsExponentialSchedule() {
        assertEquals(1_000L, ReliableDispatcher.backoffMs(1));
        assertEquals(2_000L, ReliableDispatcher.backoffMs(2));
        assertEquals(4_000L, ReliableDispatcher.backoffMs(3));
        assertEquals(8_000L, ReliableDispatcher.backoffMs(4));
        assertEquals(16_000L, ReliableDispatcher.backoffMs(5));
        assertEquals(16_000L, ReliableDispatcher.backoffMs(6), "capped at 16s");
    }

    private ReliableDispatcher newDispatcher(OffsetStore offsets, FakeChannel channel) {
        return new ReliableDispatcher(ACK_TIMEOUT, MAX_ATTEMPTS, new AtomicLong(0L)::get, offsets, deadLetters(),
            new org.apache.eventmesh.runtime.metrics.UniMetrics());
    }

    private static DeadLetterSink deadLetters() {
        return (topic, event, reason, attempts) ->
            java.util.concurrent.CompletableFuture.completedFuture(Boolean.TRUE);
    }

    private static CloudEvent event(String id) {
        return CloudEventBuilder.v1().withId(id).withSource(URI.create("test")).withType("t").build();
    }

    /**
     * Channel that records every delivery's AckCallback without acting on it, so the test controls
     * when (and whether) each delivery is acked/nacked.
     */
    private static final class FakeChannel implements PushChannel {

        final List<AckCallback> callbacks = new ArrayList<>();
        int deliverCount = 0;

        @Override
        public void deliver(String deliveryId, EventMeshFrame event, AckCallback callback) {
            deliverCount++;
            callbacks.add(callback);
        }

        AckCallback last() {
            return callbacks.get(callbacks.size() - 1);
        }
    }
}
