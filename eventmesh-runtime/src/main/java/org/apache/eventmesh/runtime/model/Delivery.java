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

package org.apache.eventmesh.runtime.model;

import org.apache.eventmesh.api.storage.DeliveryId;
import org.apache.eventmesh.api.storage.DispatchCursor;
import org.apache.eventmesh.api.storage.PhysicalCursor;
import org.apache.eventmesh.common.wire.EventMeshFrame;
import org.apache.eventmesh.runtime.contract.BrokerSettlement;
import org.apache.eventmesh.runtime.contract.PushChannel;

import java.util.Optional;
import java.util.concurrent.atomic.AtomicBoolean;

/**
 * A single in-flight (delivered but not yet ACKed) delivery tracked by the reliable dispatcher
 * ({@code ReliableDispatcher} in {@code org.apache.eventmesh.runtime.delivery}).
 *
 * <p>The carried event is an {@link EventMeshFrame} (EventMesh's internal wire unit); the egress
 * channel converts it to the client's protocol (CloudEvents / MeshMessage) at delivery time.</p>
 *
 * <p>Mutable only on the attempt/nextAttemptAt fields, which the dispatcher updates under its own
 * lock-free invariants (a delivery lives behind a single ConcurrentHashMap entry and is touched by
 * the dispatch thread and the tick sweeper).</p>
 */
public final class Delivery {

    private final DeliveryId deliveryId;
    private final String topic;
    private final int partition;
    private final Optional<DispatchCursor> dispatchCursor;
    private final Optional<PhysicalCursor> physicalCursor;
    private final EventMeshFrame event;
    private final String clientId;
    private final PushChannel channel;
    /** MQ-layer ACK callback (RocketMQ 5.x POP mode: ACK broker on client ACK, not on poll). Null = no MQ ACK needed. */
    private final Runnable mqAckCallback;
    /**
     * #5701: settles the broker POP token once the delivery leaves the retry loop (client ACK, a
     * confirmed DLQ copy, or an abandoned delivery). Null = no broker token to settle.
     */
    private final BrokerSettlement brokerSettlement;
    /** #5701: the broker token is settled at most once per delivery (first outcome wins). */
    private final AtomicBoolean brokerTokenSettled = new AtomicBoolean();

    private volatile int attempt;
    private volatile long nextAttemptAtMs;

    public Delivery(String deliveryId, String topic, int partition, long offset, EventMeshFrame event,
        String clientId, PushChannel channel, int attempt, long nextAttemptAtMs) {
        this(deliveryId, topic, partition, offset, event, clientId, channel, attempt, nextAttemptAtMs, (Runnable) null);
    }

    public Delivery(String deliveryId, String topic, int partition, long offset, EventMeshFrame event,
        String clientId, PushChannel channel, int attempt, long nextAttemptAtMs, Runnable mqAckCallback) {
        this(deliveryId, topic, partition, offset, event, clientId, channel, attempt, nextAttemptAtMs,
            mqAckCallback, null);
    }

    public Delivery(String deliveryId, String topic, int partition, long offset, EventMeshFrame event,
        String clientId, PushChannel channel, int attempt, long nextAttemptAtMs, BrokerSettlement brokerSettlement) {
        this(deliveryId, topic, partition, offset, event, clientId, channel, attempt, nextAttemptAtMs,
            null, brokerSettlement);
    }

    public Delivery(String deliveryId, String topic, int partition, long offset, EventMeshFrame event,
        String clientId, PushChannel channel, int attempt, long nextAttemptAtMs, Runnable mqAckCallback,
        BrokerSettlement brokerSettlement) {
        this.deliveryId = new DeliveryId(deliveryId);
        this.topic = topic;
        this.partition = partition;
        this.dispatchCursor = offset < 0 ? Optional.empty() : Optional.of(new DispatchCursor(offset));
        this.physicalCursor = event == null ? Optional.empty() : PhysicalCursor.fromAttributes(event.attributes());
        this.event = event;
        this.clientId = clientId;
        this.channel = channel;
        this.attempt = attempt;
        this.nextAttemptAtMs = nextAttemptAtMs;
        this.mqAckCallback = mqAckCallback;
        this.brokerSettlement = brokerSettlement;
    }

    public String getDeliveryId() {
        return deliveryId.value();
    }

    public DeliveryId deliveryId() {
        return deliveryId;
    }

    public Optional<DispatchCursor> dispatchCursor() {
        return dispatchCursor;
    }

    public Optional<PhysicalCursor> physicalCursor() {
        return physicalCursor;
    }

    /**
     * MQ physical offset/partition for this delivery, stamped on the frame by the storage plugin
     * at poll time (frame attributes {@code emmqoffset}/{@code emmqpartition}); -1 when the
     * backend doesn't stamp (RocketMQ 5.x POP — broker re-delivers on invisible-timeout, no
     * cursor alignment needed). Recorded in the OffsetStore on client ACK so that
     * {@code UniRuntime.alignPullOffsetsToAck} can rewind the plugin's pull cursor on restart.
     */
    public long mqOffset() {
        return physicalCursor.map(PhysicalCursor::offset).orElse(-1L);
    }

    public int mqPartition() {
        return physicalCursor.map(PhysicalCursor::partition).orElse(-1);
    }

    public String getTopic() {
        return topic;
    }

    public int getPartition() {
        return partition;
    }

    public long getOffset() {
        return dispatchCursor.map(DispatchCursor::value).orElse(-1L);
    }

    public EventMeshFrame getEvent() {
        return event;
    }

    public String getClientId() {
        return clientId;
    }

    public PushChannel getChannel() {
        return channel;
    }

    public int getAttempt() {
        return attempt;
    }

    public long getNextAttemptAtMs() {
        return nextAttemptAtMs;
    }

    /** MQ-layer ACK callback (null = no MQ ACK needed, e.g. Kafka/RocketMQ4 PULL mode). */
    public Runnable getMqAckCallback() {
        return mqAckCallback;
    }

    /** #5701: settles the broker POP token this delivery was pulled under (null = none). */
    public BrokerSettlement getBrokerSettlement() {
        return brokerSettlement;
    }

    /**
     * #5701: claims the one broker-token settlement this delivery gets. Returns {@code false} when
     * the token was already settled (e.g. released after a failed DLQ write, then the DLQ retry
     * succeeds) so a later outcome cannot settle the same delivery twice.
     */
    public boolean markBrokerTokenSettled() {
        return brokerTokenSettled.compareAndSet(false, true);
    }

    /**
     * Schedule the next delivery attempt at the given time, incrementing the attempt counter.
     */
    public void reschedule(long nextAttemptAtMs) {
        this.attempt++;
        this.nextAttemptAtMs = nextAttemptAtMs;
    }

    /**
     * Move the next-attempt deadline without counting a new attempt (used by nack to apply backoff
     * before the reliable dispatcher's tick performs the actual redelivery).
     */
    public void scheduleRetryAt(long nextAttemptAtMs) {
        this.nextAttemptAtMs = nextAttemptAtMs;
    }
}
