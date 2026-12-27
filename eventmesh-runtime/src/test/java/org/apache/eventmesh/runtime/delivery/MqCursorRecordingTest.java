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

import org.apache.eventmesh.api.storage.DispatchCursor;
import org.apache.eventmesh.api.storage.PhysicalCursor;
import org.apache.eventmesh.api.storage.SubscriberAckOffset;
import org.apache.eventmesh.common.wire.EventMeshFrame;
import org.apache.eventmesh.runtime.contract.AckCallback;
import org.apache.eventmesh.runtime.contract.PushChannel;
import org.apache.eventmesh.runtime.metrics.UniMetrics;
import org.apache.eventmesh.runtime.offset.InMemoryOffsetStore;
import org.apache.eventmesh.runtime.offset.OffsetStore;

import java.net.URI;
import java.util.concurrent.atomic.AtomicInteger;

import org.junit.jupiter.api.Test;

import io.cloudevents.core.builder.CloudEventBuilder;

/**
 * Tests for the Frame-native MQ-cursor recording (Plan A replacement of develop's
 * OffsetExtensions): the storage plugin stamps emmqoffset/emmqpartition on the frame at poll time;
 * ReliableDispatcher.ack() persists the MQ PHYSICAL offset under the reserved clientId
 * MQ_CURSOR_CLIENT so UniRuntime.alignPullOffsetsToAck can rewind plugin cursors on restart.
 */
class MqCursorRecordingTest {

    private static final long ACK_TIMEOUT = 10_000L;
    private static final int MAX_ATTEMPTS = 3;

    private static EventMeshFrame frame(String id, long mqOffset, int mqPartition) {
        EventMeshFrame f = EventMeshFrame.fromCloudEvent(
            CloudEventBuilder.v1().withId(id).withSource(URI.create("test")).withType("t").build());
        if (mqOffset >= 0) {
            f = f.withAttribute("emmqoffset", Long.toString(mqOffset))
                .withAttribute("emmqpartition", Integer.toString(mqPartition));
        }
        return f;
    }

    @Test
    void ackRecordsMqPhysicalCursorUnderReservedKey() {
        OffsetStore offsets = new InMemoryOffsetStore();
        RecordingChannel channel = new RecordingChannel();
        ReliableDispatcher dispatcher = new ReliableDispatcher(ACK_TIMEOUT, MAX_ATTEMPTS,
            () -> 0L, offsets, (t, e, r, a) -> java.util.concurrent.CompletableFuture.completedFuture(Boolean.TRUE), new UniMetrics());

        // MQ physical offset 4242 on partition 2 (as stamped by Kafka / RocketMQ-4.x at poll).
        dispatcher.deliver("orders", 2, 1L, frame("e-1", 4242L, 2), "client-1", channel);

        channel.lastCallback.ack();

        // Per-subscriber logical offset (1) recorded under the real clientId.
        assertEquals(1L, offsets.readOffset("orders", "client-1", 2));
        // MQ physical cursor (4242) recorded under the RESERVED key — this is what
        // alignPullOffsetsToAck reads on restart.
        assertEquals(4242L, offsets.readOffset("orders", ReliableDispatcher.MQ_CURSOR_CLIENT, 2),
            "MQ physical offset must be recorded under the reserved cursor key");
    }

    @Test
    void unstampedFrameRecordsNoCursor() {
        // RocketMQ 5.x POP stamps empopck but not emmqoffset — no cursor entry should be written.
        OffsetStore offsets = new InMemoryOffsetStore();
        RecordingChannel channel = new RecordingChannel();
        ReliableDispatcher dispatcher = new ReliableDispatcher(ACK_TIMEOUT, MAX_ATTEMPTS,
            () -> 0L, offsets, (t, e, r, a) -> java.util.concurrent.CompletableFuture.completedFuture(Boolean.TRUE), new UniMetrics());

        dispatcher.deliver("orders", 0, 1L, frame("e-1", -1, -1), "client-1", channel);
        channel.lastCallback.ack();

        assertEquals(-1L, offsets.readOffset("orders", ReliableDispatcher.MQ_CURSOR_CLIENT, 0),
            "no emmqoffset on frame → no cursor entry (5.x POP needs none)");
    }

    @Test
    void invalidOrPartialMetadataNeverBecomesARecoveryPosition() {
        var offsets = new InMemoryOffsetStore();
        var dispatcher = new ReliableDispatcher(offsets, null);
        var valid = frame("valid", 101, 2);
        var unstamped = frame("none", -1, -1);
        long sequence = 1000;
        for (var message : java.util.List.of(unstamped, unstamped.withAttribute("emmqpartition", "2"),
            unstamped.withAttribute("emmqoffset", "1"), valid.withAttribute("emmqoffset", "-1"),
            valid.withAttribute("emmqoffset", "9223372036854775808"), valid.withAttribute("emmqpartition", "2147483648"),
            valid.withAttribute("emmqpartition", "bad"), valid.withAttribute("emmqpartition", "-1"))) {
            var cursor = new DispatchCursor(++sequence);
            var id = dispatcher.deliver("orders", -1, cursor, message, "client", new RecordingChannel(), null);
            assertTrue(dispatcher.acknowledgeDelivery(id));
            assertEquals(new SubscriberAckOffset(sequence), offsets.readSubscriberAckOffset("orders", "client", -1).orElseThrow());
            assertTrue(offsets.readPhysicalCursors("orders").isEmpty());
        }
        assertFalse(offsets.writeSubscriberAckOffset("orders", OffsetStore.MQ_CURSOR_CLIENT, 2, new SubscriberAckOffset(10)));
    }

    @Test
    void failedPhysicalWriteRetainsTheDeliveryAndDefersBrokerAck() {
        var offsets = new InMemoryOffsetStore() {
            private boolean reject = true;

            @Override
            public boolean writePhysicalCursor(String topic, PhysicalCursor cursor) {
                if (reject) {
                    reject = false;
                    return false;
                }
                return super.writePhysicalCursor(topic, cursor);
            }
        };
        var dispatcher = new ReliableDispatcher(offsets, null);
        var receipts = new AtomicInteger();
        var id = dispatcher.deliver("orders", -1, new DispatchCursor(7), frame("test", 505, 3), "client",
            new RecordingChannel(), receipts::incrementAndGet);
        assertFalse(dispatcher.acknowledgeDelivery(id));
        assertEquals(1, dispatcher.pendingCount());
        assertEquals(0, receipts.get());
        assertTrue(dispatcher.acknowledgeDelivery(id));
        assertEquals(0, dispatcher.pendingCount());
        assertEquals(1, receipts.get());
        assertEquals(7, offsets.readOffset("orders", "client", -1));
        assertEquals(505, offsets.readOffset("orders", OffsetStore.MQ_CURSOR_CLIENT, 3));
    }

    @Test
    void cursorMonotonicAcrossMultipleAcks() {
        OffsetStore offsets = new InMemoryOffsetStore();
        ReliableDispatcher dispatcher = new ReliableDispatcher(ACK_TIMEOUT, MAX_ATTEMPTS,
            () -> 0L, offsets, (t, e, r, a) -> java.util.concurrent.CompletableFuture.completedFuture(Boolean.TRUE), new UniMetrics());

        RecordingChannel ch1 = new RecordingChannel();
        dispatcher.deliver("t", 0, 1L, frame("e-1", 100L, 0), "c1", ch1);
        ch1.lastCallback.ack();

        RecordingChannel ch2 = new RecordingChannel();
        dispatcher.deliver("t", 0, 2L, frame("e-2", 200L, 0), "c1", ch2);
        ch2.lastCallback.ack();

        // Monotonic cursor (P4 fix): ack of e-2 after e-1 leaves cursor at 200, not regressed.
        assertEquals(200L, offsets.readOffset("t", ReliableDispatcher.MQ_CURSOR_CLIENT, 0));
    }

    private static final class RecordingChannel implements PushChannel {
        volatile AckCallback lastCallback;
        final AtomicInteger deliverCount = new AtomicInteger();

        @Override
        public void deliver(String deliveryId, EventMeshFrame event, AckCallback callback) {
            lastCallback = callback;
            deliverCount.incrementAndGet();
        }
    }
}
