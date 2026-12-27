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

package org.apache.eventmesh.runtime.controlplane;

import java.util.List;

/**
 * Dead-letter ledger facade (issue #5708) over the {@code /em/dlq/<deliveryId>} key space,
 * shared with {@code MetaBackedDeadLetterStore}.
 *
 * <p>Value format: {@code "<dlqTopic>:<dlqOffset>"}. A ledger entry is write-once (first writer
 * wins via a conditional create), so it carries no stored version:
 * {@link DeadLetter#epoch()} is {@link ControlPlaneEpoch#ZERO}.</p>
 */
public interface DeadLetterLedger {

    /**
     * One recorded dead-letter entry.
     *
     * @param deliveryId the delivery that exhausted its retry budget
     * @param dlqTopic   the DLQ topic the body was published to
     * @param dlqOffset  the offset within {@code dlqTopic}, or {@code -1} when not reported
     * @param epoch      the record version ({@link ControlPlaneEpoch#ZERO}: write-once)
     */
    @SuppressWarnings("checkstyle:MethodName")
    record DeadLetter(String deliveryId, String dlqTopic, long dlqOffset, ControlPlaneEpoch epoch) {
    }

    /**
     * Record {@code deliveryId} as dead-lettered. Idempotent: a concurrent or repeated call for
     * an already recorded delivery returns true.
     *
     * @return true when the entry is on the ledger (newly written or already present); false
     *         only for invalid arguments
     */
    @Consistency(ConsistencyLevel.STRONG_CAS)
    boolean record(String deliveryId, String dlqTopic, long dlqOffset);

    /**
     * @return true when {@code deliveryId} is on the ledger
     */
    @Consistency(ConsistencyLevel.LINEARIZABLE_READ)
    boolean isDeadLettered(String deliveryId);

    /**
     * @return the ledger entry, or {@code null} when absent
     */
    @Consistency(ConsistencyLevel.LINEARIZABLE_READ)
    DeadLetter deadLetter(String deliveryId);

    /**
     * @return every ledger entry, ordered by delivery id
     */
    @Consistency(ConsistencyLevel.EVENTUAL_READ)
    List<DeadLetter> deadLetters();
}
