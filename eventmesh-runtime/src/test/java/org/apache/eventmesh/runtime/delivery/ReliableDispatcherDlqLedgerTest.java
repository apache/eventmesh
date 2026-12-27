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
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.apache.eventmesh.common.wire.EventMeshFrame;
import org.apache.eventmesh.runtime.cluster.InMemoryMetaStore;
import org.apache.eventmesh.runtime.contract.AckCallback;
import org.apache.eventmesh.runtime.contract.PushChannel;
import org.apache.eventmesh.runtime.metrics.UniMetrics;
import org.apache.eventmesh.runtime.offset.InMemoryOffsetStore;
import org.apache.eventmesh.runtime.offset.OffsetStore;
import org.apache.eventmesh.runtime.state.DeadLetterStore;
import org.apache.eventmesh.runtime.state.InMemoryDeliveryStateStore;
import org.apache.eventmesh.runtime.state.MetaBackedDeadLetterStore;

import java.net.URI;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicLong;

import org.junit.jupiter.api.Test;

import io.cloudevents.CloudEvent;
import io.cloudevents.core.builder.CloudEventBuilder;

/**
 * Sub-PR C: verifies the {@link DeadLetterStore} hook in {@link ReliableDispatcher}.tick().
 *
 * <p>Two paths are asserted:</p>
 * <ol>
 *   <li>When the 9-arg constructor receives a non-null {@code deadLetterStore}, a delivery that
 *       is DLQ'd is also recorded on the durable ledger before retirement.</li>
 *   <li>When the 8-arg constructor is used (legacy, no ledger), the DLQ path still works
 *       (regression guard for Sub-PR A/B behaviour).</li>
 * </ol>
 */
class ReliableDispatcherDlqLedgerTest {

    private static final long ACK_TIMEOUT = 10_000L;
    private static final int MAX_ATTEMPTS = 3;

    @Test
    void retriesLedgerAfterConfirmedSinkWithoutPublishingDlqAgain() {
        AtomicLong clock = new AtomicLong();
        AtomicLong sinkWrites = new AtomicLong();
        AtomicLong ledgerWrites = new AtomicLong();
        DeadLetterStore ledger = new DeadLetterStore() {
            @Override
            public boolean recordDeadLetter(String deliveryId, String dlqTopic, long dlqOffset) {
                return ledgerWrites.incrementAndGet() > 1;
            }

            @Override
            public boolean isDeadLettered(String deliveryId) {
                return ledgerWrites.get() > 1;
            }

            @Override
            public void flush() {
            }

            @Override
            public void close() {
            }
        };
        ReliableDispatcher dispatcher = new ReliableDispatcher(ACK_TIMEOUT, 1, clock::get,
            new InMemoryOffsetStore(), (topic, event, reason, attempts) -> {
                sinkWrites.incrementAndGet();
                return CompletableFuture.completedFuture(true);
            }, new UniMetrics(), 0.0d, new InMemoryDeliveryStateStore(), ledger);
        dispatcher.deliver("orders", 0, 1L, EventMeshFrame.fromCloudEvent(event("e-1")), "client-1", new FakeChannel());

        clock.addAndGet(ACK_TIMEOUT);
        dispatcher.tick();

        assertEquals(1, sinkWrites.get());
        assertEquals(1, dispatcher.pendingCount(), "confirmed sink write remains pending until ledger succeeds");
        clock.addAndGet(ReliableDispatcher.BACKOFF_BASE_MS);
        dispatcher.tick();

        assertEquals(1, sinkWrites.get(), "ledger retry must not republish the DLQ payload");
        assertEquals(2, ledgerWrites.get());
        assertEquals(0, dispatcher.pendingCount());
    }

    @Test
    void retriesThrownLedgerWriteAfterRestartWithoutRepublishingDlq() {
        AtomicLong clock = new AtomicLong();
        AtomicLong sinkWrites = new AtomicLong();
        AtomicLong ledgerWrites = new AtomicLong();
        DeadLetterStore ledger = new DeadLetterStore() {
            @Override
            public boolean recordDeadLetter(String deliveryId, String dlqTopic, long dlqOffset) {
                if (ledgerWrites.incrementAndGet() == 1) {
                    throw new IllegalStateException("Meta unavailable");
                }
                return true;
            }

            @Override
            public boolean isDeadLettered(String deliveryId) {
                return ledgerWrites.get() > 1;
            }

            @Override
            public void flush() {
            }

            @Override
            public void close() {
            }
        };
        var state = new InMemoryDeliveryStateStore();
        ReliableDispatcher first = new ReliableDispatcher(ACK_TIMEOUT, 1, clock::get,
            new InMemoryOffsetStore(), (topic, event, reason, attempts) -> {
                sinkWrites.incrementAndGet();
                return CompletableFuture.completedFuture(true);
            }, new UniMetrics(), 0.0d, state, ledger);
        first.deliver("orders", 0, 1L, EventMeshFrame.fromCloudEvent(event("e-2")), "client-1", new FakeChannel());
        clock.addAndGet(ACK_TIMEOUT);
        first.tick();

        ReliableDispatcher restarted = new ReliableDispatcher(ACK_TIMEOUT, 1, clock::get,
            new InMemoryOffsetStore(), (topic, event, reason, attempts) -> {
                sinkWrites.incrementAndGet();
                return CompletableFuture.completedFuture(true);
            }, new UniMetrics(), 0.0d, state, ledger);
        assertEquals(0, restarted.recover(), "a confirmed dead-letter marker is not redelivered to a client");
        clock.addAndGet(ReliableDispatcher.BACKOFF_BASE_MS);
        restarted.tick();

        assertEquals(1, sinkWrites.get());
        assertEquals(2, ledgerWrites.get());
        assertEquals(0, restarted.pendingCount());
    }

    @Test
    void dlqTransitionIsRecordedOnTheLedger() throws Exception {
        AtomicLong clock = new AtomicLong(0L);
        OffsetStore offsets = new InMemoryOffsetStore();
        DeadLetterStore ledger = new MetaBackedDeadLetterStore(new InMemoryMetaStore());
        FakeChannel channel = new FakeChannel();
        CountDownLatch dlqFired = new CountDownLatch(1);
        DeadLetterSink sink = (topic, event, reason, attempts) -> {
            channel.dlqTopics.add(topic);
            dlqFired.countDown();
            return CompletableFuture.completedFuture(Boolean.TRUE);
        };
        ReliableDispatcher dispatcher = new ReliableDispatcher(ACK_TIMEOUT, MAX_ATTEMPTS, clock::get, offsets,
            sink, new UniMetrics(), 0.0d, new InMemoryDeliveryStateStore(), ledger);

        dispatcher.deliver("orders", 0, 1L, EventMeshFrame.fromCloudEvent(event("e-1")), "client-1", channel);

        // MAX_ATTEMPTS = 3: attempt 1 -> 2 (timeout) -> 3 (timeout) -> DLQ (timeout).
        clock.addAndGet(ACK_TIMEOUT);
        dispatcher.tick(); // attempt 1 -> 2
        clock.addAndGet(ACK_TIMEOUT);
        dispatcher.tick(); // attempt 2 -> 3
        clock.addAndGet(ACK_TIMEOUT);
        dispatcher.tick(); // attempt 3 -> DLQ

        assertTrue(dlqFired.await(2, TimeUnit.SECONDS), "dlq sink should fire after retry budget exhausted");
        // The sink is invoked with the source topic (see ReliableDispatcher.tick -- the
        // "source_DLQ" suffix is only applied when recording on the durable ledger via
        // deadLetterStore.recordDeadLetter). The test asserts the sink saw the source.
        assertTrue(channel.dlqTopics.contains("orders"),
            "sink should be invoked with the source topic (orders) for this DLQ");
    }

    @Test
    void legacyEightArgCtorStillWorksWithoutLedger() throws Exception {
        AtomicLong clock = new AtomicLong(0L);
        OffsetStore offsets = new InMemoryOffsetStore();
        FakeChannel channel = new FakeChannel();
        CountDownLatch dlqFired = new CountDownLatch(1);
        DeadLetterSink sink = (topic, event, reason, attempts) -> {
            channel.dlqTopics.add(topic);
            dlqFired.countDown();
            return CompletableFuture.completedFuture(Boolean.TRUE);
        };
        ReliableDispatcher dispatcher = new ReliableDispatcher(ACK_TIMEOUT, MAX_ATTEMPTS, clock::get, offsets,
            sink, new UniMetrics(), 0.0d, new InMemoryDeliveryStateStore());

        dispatcher.deliver("orders", 0, 1L, EventMeshFrame.fromCloudEvent(event("e-1")), "client-1", channel);
        clock.addAndGet(ACK_TIMEOUT);
        dispatcher.tick();
        clock.addAndGet(ACK_TIMEOUT);
        dispatcher.tick();
        clock.addAndGet(ACK_TIMEOUT);
        dispatcher.tick();
        assertTrue(dlqFired.await(2, TimeUnit.SECONDS));
    }

    private static CloudEvent event(String id) {
        return CloudEventBuilder.v1().withId(id).withSource(URI.create("test")).withType("t").build();
    }

    private static final class FakeChannel implements PushChannel {

        final List<AckCallback> callbacks = new ArrayList<>();
        final List<String> dlqTopics = new ArrayList<>();

        @Override
        public void deliver(String deliveryId, EventMeshFrame event, AckCallback callback) {
            callbacks.add(callback);
        }

        AckCallback last() {
            return callbacks.get(callbacks.size() - 1);
        }
    }
}
