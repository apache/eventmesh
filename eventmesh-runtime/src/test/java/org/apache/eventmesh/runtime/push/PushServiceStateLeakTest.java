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
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.apache.eventmesh.common.wire.EventMeshFrame;
import org.apache.eventmesh.runtime.delivery.AckCallback;

import java.net.URI;
import java.util.concurrent.atomic.AtomicInteger;

import org.junit.jupiter.api.Test;

import io.cloudevents.CloudEvent;
import io.cloudevents.core.builder.CloudEventBuilder;

/**
 * Issue #5449: per-client slow-consumer state must not outlive the subscription, an evicted client
 * must be able to recover by re-subscribing, and ACK callbacks for retired (dead-lettered)
 * deliveries must not accumulate.
 */
class PushServiceStateLeakTest {

    private static CloudEvent event(String id) {
        return CloudEventBuilder.v1().withId(id).withSource(URI.create("test")).withType("t").build();
    }

    private static EventMeshFrame frame(String id) {
        return EventMeshFrame.fromCloudEvent(event(id));
    }

    /** Drive a client all the way to EVICTED by overflowing a tiny buffer repeatedly. */
    private static void evict(PushService push, String clientId) {
        RecordingCallback cb = new RecordingCallback();
        for (int i = 0; i < 200 && push.getClientState(clientId) != PushService.ClientState.EVICTED; i++) {
            push.offer(clientId, "d-" + i, frame("e-" + i), cb);
        }
    }

    @Test
    void removeClientClearsEveryPerClientMap() {
        PushService push = new PushService(2);
        push.register("client-1");
        RecordingCallback cb = new RecordingCallback();

        // Drive the client into a non-HEALTHY state so every map has an entry.
        for (int i = 0; i < 20; i++) {
            push.offer("client-1", "d-" + i, frame("e-" + i), cb);
        }
        push.poll("client-1", 1, 0);
        assertTrue(push.trackedStateCount() > 0, "the client must have slow-consumer state to clear");

        push.removeClient("client-1");

        assertEquals(0, push.trackedStateCount(),
            "removeClient must clear clientStates / slowCounters / stalledCounters / lastPollTime");
        assertEquals(PushService.ClientState.HEALTHY, push.getClientState("client-1"),
            "a removed client must not retain a stale slow-consumer state");
        assertEquals(0, push.slowConsumerCount(), "the gauge must not count a client that no longer exists");
    }

    @Test
    void stateMapsDoNotGrowAcrossSubscribeUnsubscribeCycles() {
        PushService push = new PushService(2);
        RecordingCallback cb = new RecordingCallback();

        for (int cycle = 0; cycle < 200; cycle++) {
            String clientId = "client-" + cycle;
            push.register(clientId);
            for (int i = 0; i < 5; i++) {
                push.offer(clientId, "d-" + cycle + "-" + i, frame("e"), cb);
            }
            push.poll(clientId, 1, 0);
            push.removeClient(clientId);
        }

        assertEquals(0, push.trackedStateCount(),
            "200 subscribe/unsubscribe cycles with unique client ids must not retain any state");
        assertEquals(0, push.clientIds().size(), "no buffer may be retained either");
    }

    @Test
    void evictedClientRecoversAfterResubscribe() {
        PushService push = new PushService(1);
        push.register("client-1");
        evict(push, "client-1");
        assertEquals(PushService.ClientState.EVICTED, push.getClientState("client-1"),
            "the client must reach EVICTED for this regression to mean anything");

        // While still evicted the client must not receive anything.
        RecordingCallback blocked = new RecordingCallback();
        assertFalse(push.offer("client-1", "d-blocked", frame("e"), blocked),
            "an evicted client must not accept deliveries");

        // Re-subscribing clears the terminal state, so deliveries flow again.
        push.register("client-1");
        assertEquals(PushService.ClientState.HEALTHY, push.getClientState("client-1"),
            "re-subscribing must clear the EVICTED marker");

        RecordingCallback cb = new RecordingCallback();
        assertTrue(push.offer("client-1", "d-after", frame("e-after"), cb),
            "a re-subscribed client must receive deliveries again");
        assertEquals(1, push.poll("client-1", 10, 0).size());
    }

    @Test
    void adminResetClearsTerminalState() {
        PushService push = new PushService(1);
        push.register("client-1");
        evict(push, "client-1");
        assertEquals(PushService.ClientState.EVICTED, push.getClientState("client-1"));

        push.resetClientState("client-1");
        assertEquals(PushService.ClientState.HEALTHY, push.getClientState("client-1"));
    }

    @Test
    void evictionHandsBufferedDeliveriesBackInsteadOfOrphaningThem() {
        PushService push = new PushService(1);
        push.register("client-1");
        RecordingCallback cb = new RecordingCallback();
        assertTrue(push.offer("client-1", "d-1", frame("e-1"), cb));

        evict(push, "client-1");

        assertTrue(cb.nacks.get() > 0,
            "buffered deliveries must be nacked on eviction so the dispatcher can retry / dead-letter them");
        assertEquals(0, push.callbackCount(),
            "evicting a client must not leave orphaned ACK callbacks behind");
    }

    @Test
    void retiredDeliveryCallbackIsDropped() {
        PushService push = new PushService();
        push.register("client-1");
        RecordingCallback cb = new RecordingCallback();
        push.offer("client-1", "d-1", frame("e-1"), cb);
        assertEquals(1, push.callbackCount());

        assertTrue(push.removeCallback("d-1"), "the callback of a retired delivery must be removable");
        assertEquals(0, push.callbackCount());
        assertFalse(push.ack("d-1"),
            "a retired delivery must no longer be ackable — the dispatcher already retired it");
        assertFalse(push.removeCallback("d-1"), "removing twice is a no-op");
    }

    private static final class RecordingCallback implements AckCallback {

        final AtomicInteger acks = new AtomicInteger();
        final AtomicInteger nacks = new AtomicInteger();

        @Override
        public void ack() {
            acks.incrementAndGet();
        }

        @Override
        public void nack(Throwable reason) {
            nacks.incrementAndGet();
        }
    }
}
