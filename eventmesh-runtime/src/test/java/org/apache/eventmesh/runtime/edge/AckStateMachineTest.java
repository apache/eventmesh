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

package org.apache.eventmesh.runtime.edge;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.apache.eventmesh.api.SendCallback;
import org.apache.eventmesh.api.storage.BrokerAckToken;
import org.apache.eventmesh.api.storage.MeshStoragePlugin;
import org.apache.eventmesh.common.wire.EventMeshFrame;
import org.apache.eventmesh.runtime.delivery.StaleOwnerException;
import org.apache.eventmesh.runtime.ingress.UniIngressService;
import org.apache.eventmesh.runtime.offset.InMemoryOffsetStore;

import java.util.HashMap;
import java.util.HashSet;
import java.util.List;
import java.util.Map;
import java.util.Properties;
import java.util.Set;

import org.junit.jupiter.api.Test;

/**
 * Issue #5711: the shared ACK state machine is the single place that decides what an ACK of a
 * delivery id means across HTTP, WebSocket and gRPC.
 */
class AckStateMachineTest {

    private static final class StubIngress extends UniIngressService {

        private final Map<String, String> owners = new HashMap<>();
        private final Set<String> completed = new HashSet<>();
        private RuntimeException ackFailure;
        private boolean ackResult = true;
        boolean ackCalled;

        StubIngress() {
            super(new NoopStorage(), new InMemoryOffsetStore());
        }

        @Override
        public String deliveryOwner(String deliveryId) {
            return owners.get(deliveryId);
        }

        @Override
        public boolean ack(String deliveryId) {
            ackCalled = true;
            if (ackFailure != null) {
                throw ackFailure;
            }
            if (!ackResult) {
                return false;
            }
            if (!owners.containsKey(deliveryId)) {
                return false;
            }
            return completed.add(deliveryId);
        }
    }

    @Test
    void nullDeliveryIdIsUnknown() {
        StubIngress ingress = new StubIngress();
        AckStateMachine.Result result = AckStateMachine.acknowledge(ingress, null, "client-1");
        assertEquals(AckOutcome.UNKNOWN, result.outcome());
        assertEquals(404, result.httpStatus());
        assertEquals("unknown deliveryId", result.message());
        assertFalse(result.accepted());
        assertFalse(ingress.ackCalled, "no ack attempt for a null delivery id");
    }

    @Test
    void knownDeliveryIsAcked() {
        StubIngress ingress = new StubIngress();
        ingress.owners.put("d-1", "client-1");
        AckStateMachine.Result result = AckStateMachine.acknowledge(ingress, "d-1", "client-1");
        assertEquals(AckOutcome.ACKED, result.outcome());
        assertEquals(200, result.httpStatus());
        assertEquals("acked", result.message());
        assertTrue(result.accepted());
        assertTrue(ingress.completed.contains("d-1"));
    }

    @Test
    void unknownDeliveryIsUnknown() {
        StubIngress ingress = new StubIngress();
        AckStateMachine.Result result = AckStateMachine.acknowledge(ingress, "missing", "client-1");
        assertEquals(AckOutcome.UNKNOWN, result.outcome());
        assertEquals(404, result.httpStatus());
        assertEquals("unknown deliveryId", result.message());
        assertFalse(result.accepted());
    }

    @Test
    void foreignClientCannotAckSomeoneElsesDelivery() {
        StubIngress ingress = new StubIngress();
        ingress.owners.put("d-1", "client-1");
        AckStateMachine.Result result = AckStateMachine.acknowledge(ingress, "d-1", "client-2");
        assertEquals(AckOutcome.FOREIGN_CLIENT, result.outcome());
        assertEquals(403, result.httpStatus());
        assertEquals("delivery does not belong to client client-2", result.message());
        assertFalse(result.accepted());
        assertFalse(ingress.ackCalled, "#5453: a foreign ACK must not reach ingress.ack");
    }

    @Test
    void nullClientSkipsTheOwnershipCheck() {
        StubIngress ingress = new StubIngress();
        ingress.owners.put("d-1", "client-1");
        AckStateMachine.Result result = AckStateMachine.acknowledge(ingress, "d-1", null);
        assertEquals(AckOutcome.ACKED, result.outcome());
        assertTrue(result.accepted());
        assertTrue(ingress.completed.contains("d-1"));
    }

    @Test
    void failedCheckpointOnAStillTrackedDeliveryIsPending() {
        StubIngress ingress = new StubIngress();
        ingress.owners.put("d-1", "client-1");
        ingress.ackResult = false;
        AckStateMachine.Result result = AckStateMachine.acknowledge(ingress, "d-1", "client-1");
        assertEquals(AckOutcome.PENDING, result.outcome());
        assertEquals(503, result.httpStatus());
        assertEquals("delivery still pending, retry ACK", result.message());
        assertFalse(result.accepted());
    }

    @Test
    void fencedOwnerIsConflictWithThePartitionInTheMessage() {
        StubIngress ingress = new StubIngress();
        ingress.owners.put("d-1", "client-1");
        ingress.ackFailure = new StaleOwnerException("orders", 3);
        AckStateMachine.Result result = AckStateMachine.acknowledge(ingress, "d-1", "client-1");
        assertEquals(AckOutcome.FENCED, result.outcome());
        assertEquals(409, result.httpStatus());
        assertFalse(result.accepted());
        assertTrue(result.message().contains("orders#3"), result.message());
        assertTrue(result.message().contains("ownership moved on"), result.message());
    }

    /** Minimal storage: the stub never publishes or polls. */
    private static final class NoopStorage implements MeshStoragePlugin {

        @Override
        public void init(Properties properties) {
        }

        @Override
        public void send(String topic, EventMeshFrame frame, SendCallback callback) {
            throw new UnsupportedOperationException("noop");
        }

        @Override
        public List<EventMeshFrame> poll(String topic, int partition, long startOffset,
            int maxEvents, long timeoutMs) {
            return List.of();
        }

        @Override
        public void assignPartitions(String topic, List<Integer> partitions) {
        }

        @Override
        public void commitOffset(String topic, int partition, long offset) {
        }

        @Override
        public boolean ackPulledMessage(String topic, String ackKey) {
            return false;
        }

        @Override
        public boolean acknowledgeBroker(String topic, BrokerAckToken ackToken) {
            return false;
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
