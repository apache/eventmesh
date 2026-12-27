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

import org.apache.eventmesh.runtime.delivery.StaleOwnerException;
import org.apache.eventmesh.runtime.ingress.UniIngressService;

import lombok.extern.slf4j.Slf4j;

/**
 * The shared ACK state machine (issue #5711): one place that decides what an acknowledgement of
 * a delivery id means, whatever transport carried it.
 *
 * <p>Extracted from {@code UniHttpServer#ack}, which had the only copy of the ownership check
 * (#5453: a delivery may only be completed by the client it was dispatched to) and the fenced
 * rejection (#5432: a freshly-fenced owner races the {@link StaleOwnerException}), and from the
 * WebSocket and gRPC handlers, which called {@code ingress.ack} directly and so bypassed both
 * checks. The outcomes map onto {@link AckOutcome} → HTTP statuses and, for streams, to
 * accept/retry decisions.</p>
 */
@Slf4j
public final class AckStateMachine {

    private AckStateMachine() {
    }

    /** The outcome of one ACK attempt plus the client-facing message. */
    public record Result(AckOutcome outcome, String message) {

        /** The HTTP status the HTTP edge answers with. */
        public int httpStatus() {
            return outcome.httpStatus();
        }

        /** True when the delivery was completed. */
        public boolean accepted() {
            return outcome.accepted();
        }
    }

    /**
     * Acknowledge {@code deliveryId} on behalf of {@code clientId}.
     *
     * @param ingress    the ingress whose reliability layer tracks the delivery
     * @param deliveryId the delivery to complete (null → {@link AckOutcome#UNKNOWN})
     * @param clientId   the acknowledging client, or {@code null} when the transport cannot
     *                   attribute the ACK to a client (the ownership check is skipped then; the
     *                   transport is responsible for having authenticated the caller)
     */
    public static Result acknowledge(UniIngressService ingress, String deliveryId, String clientId) {
        if (deliveryId == null) {
            return new Result(AckOutcome.UNKNOWN, "unknown deliveryId");
        }
        if (clientId != null) {
            // #5453: a delivery may only be completed by the client it was dispatched to.
            // Completing a foreign delivery advanced that subscriber's offset and lost the
            // message for its owner.
            String owner = ingress.deliveryOwner(deliveryId);
            if (owner != null && !owner.equals(clientId)) {
                log.warn("ack rejected: delivery {} belongs to another client (caller={})",
                    deliveryId, clientId);
                return new Result(AckOutcome.FOREIGN_CLIENT, "delivery does not belong to client " + clientId);
            }
        }
        try {
            if (ingress.ack(deliveryId)) {
                return new Result(AckOutcome.ACKED, "acked");
            }
            if (ingress.deliveryOwner(deliveryId) != null) {
                return new Result(AckOutcome.PENDING, "delivery still pending, retry ACK");
            }
            return new Result(AckOutcome.UNKNOWN, "unknown deliveryId");
        } catch (StaleOwnerException e) {
            // #5432: the reliability layer rejected the ACK because this instance was fenced off
            // the delivery's partition. Report it explicitly: the delivery is dropped here and
            // the broker redelivers to the new owner (POP invisibleTime), so a retry is safe.
            log.warn("ack rejected: delivery={} fenced on {}#{}", deliveryId, e.topic(), e.partition());
            return new Result(AckOutcome.FENCED, "delivery fenced: partition ownership moved on " + e.topic()
                + "#" + e.partition() + "; the broker redelivers to the new owner, retry the delivery");
        }
    }
}
