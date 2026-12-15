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

package org.apache.eventmesh.runtime.push;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.apache.eventmesh.common.wire.EventMeshFrame;
import org.apache.eventmesh.runtime.delivery.AckCallback;

import java.net.URI;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.atomic.AtomicBoolean;

import org.junit.jupiter.api.Test;

import io.cloudevents.CloudEvent;
import io.cloudevents.core.builder.CloudEventBuilder;

class ConnectionPushPumpTest {

    @Test
    void drainsBufferOntoOpenConnectionInOrder() {
        PushService push = new PushService();
        push.register("client-1");
        push.offer("client-1", "d-1", EventMeshFrame.fromCloudEvent(event("e-1")), noopCallback());
        push.offer("client-1", "d-2", EventMeshFrame.fromCloudEvent(event("e-2")), noopCallback());

        FakeConnection conn = new FakeConnection(true);
        ConnectionPushPump pump = new ConnectionPushPump(push, "client-1", conn);

        assertEquals(2, pump.pumpOnce(10));
        assertEquals(List.of("e-1", "e-2"), conn.sentIds);
        assertEquals(List.of("d-1", "d-2"), conn.sentDeliveryIds);
    }

    @Test
    void closedConnectionLeavesEventsBuffered() {
        PushService push = new PushService();
        push.register("client-1");
        push.offer("client-1", "d-1", EventMeshFrame.fromCloudEvent(event("e-1")), noopCallback());

        ConnectionPushPump pump = new ConnectionPushPump(push, "client-1", new FakeConnection(false));
        assertEquals(0, pump.pumpOnce(10), "nothing pushed to a closed connection");
        assertEquals(1, push.pending("client-1"), "event stays buffered for reconnect/redelivery");
    }

    /**
     * Connection dies mid-batch: the first event went out on the live socket, then the connection
     * reports closed while the batch still holds undelivered events. Those must be nacked back to
     * the dispatcher (delivery-reliability.md "Push write failure" row: "pump nacks the dispatcher
     * → re-dispatched immediately"), not left to ride out the full ACK timeout as orphans.
     */
    @Test
    void connectionClosingMidBatchNacksTheRemainingEvents() {
        PushService push = new PushService();
        push.register("client-1");
        List<String> nacked = new ArrayList<>();
        push.offer("client-1", "d-1", EventMeshFrame.fromCloudEvent(event("e-1")), noopCallback());
        push.offer("client-1", "d-2", EventMeshFrame.fromCloudEvent(event("e-2")), recordingCallback(nacked, "d-2"));
        push.offer("client-1", "d-3", EventMeshFrame.fromCloudEvent(event("e-3")), recordingCallback(nacked, "d-3"));

        // Reports closed right after the first send — simulates a socket dying mid-batch.
        Connection dying = new Connection() {

            final AtomicBoolean firstSent = new AtomicBoolean(false);

            @Override
            public boolean isOpen() {
                return !firstSent.get();
            }

            @Override
            public void send(String deliveryId, EventMeshFrame event) {
                firstSent.set(true); // from now on isOpen() is false
            }
        };
        ConnectionPushPump pump = new ConnectionPushPump(push, "client-1", dying);

        assertEquals(1, pump.pumpOnce(10), "first event pushed before the connection died");
        assertEquals(List.of("d-2", "d-3"), nacked, "remaining events nacked back for redelivery");
        assertEquals(0, push.pending("client-1"), "no orphaned events left in the buffer");
        assertEquals(1, push.callbackCount(), "the sent event keeps its ACK callback; only the nacked ones are released");
    }

    /**
     * The same mid-batch nack must be a no-op when the delivery was already resolved (an ACK raced
     * the disconnect): {@link PushService#nack} returns false and nothing is redelivered.
     */
    @Test
    void midBatchNackIsNoOpForAlreadyAckedDelivery() {
        PushService push = new PushService();
        push.register("client-1");
        List<String> nacked = new ArrayList<>();
        push.offer("client-1", "d-1", EventMeshFrame.fromCloudEvent(event("e-1")), recordingCallback(nacked, "d-1"));

        Connection dead = new Connection() {

            @Override
            public boolean isOpen() {
                return false;
            }

            @Override
            public void send(String deliveryId, EventMeshFrame event) {
                throw new IllegalStateException("not reached");
            }
        };
        // Resolve the delivery first (subscriber ACK raced the disconnect).
        assertTrue(push.ack("d-1"));

        ConnectionPushPump pump = new ConnectionPushPump(push, "client-1", dead);
        assertEquals(0, pump.pumpOnce(10));
        assertTrue(nacked.isEmpty(), "already-acked delivery is not nacked");
    }

    private static AckCallback noopCallback() {
        return new AckCallback() {

            @Override
            public void ack() {
            }

            @Override
            public void nack(Throwable reason) {
            }
        };
    }

    /** A callback that records its deliveryId in {@code nacked} when nack() fires. */
    private static AckCallback recordingCallback(List<String> nacked, String deliveryId) {
        return new AckCallback() {

            @Override
            public void ack() {
            }

            @Override
            public void nack(Throwable reason) {
                nacked.add(deliveryId);
            }
        };
    }

    private static CloudEvent event(String id) {
        return CloudEventBuilder.v1().withId(id).withSource(URI.create("test")).withType("t").build();
    }

    private static final class FakeConnection implements Connection {

        final boolean open;
        final List<String> sentIds = new ArrayList<>();
        final List<String> sentDeliveryIds = new ArrayList<>();

        FakeConnection(boolean open) {
            this.open = open;
        }

        @Override
        public boolean isOpen() {
            return open;
        }

        @Override
        public void send(String deliveryId, EventMeshFrame event) {
            sentDeliveryIds.add(deliveryId);
            sentIds.add(event.attributes().get("id"));
        }
    }
}
