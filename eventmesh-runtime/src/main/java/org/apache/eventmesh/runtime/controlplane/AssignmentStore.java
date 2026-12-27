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
 * Partition assignment facade (issue #5708) over the {@code /em/assignments/<topic>#<partition>}
 * key space.
 *
 * <p>Record format (shared with {@code PartitionOwnership}): {@code "<fencingToken>|<owner>"}
 * where the fencing token is a {@code "<bootEpoch>:<counter>"} pair — carried as the assignment's
 * {@link ControlPlaneEpoch} — and a released assignment is the {@code RELEASED} tombstone (which
 * reads as unclaimed).</p>
 *
 * <p>Ownership changes are fenced by {@link #compareAndSet}: the new owner installs a token
 * strictly greater than the one it observed, and the conditional write is atomic in the store, so
 * two instances that both read "unclaimed" can never both win.</p>
 */
public interface AssignmentStore {

    /**
     * One partition's assignment.
     *
     * @param topic           the topic
     * @param partition       the partition index
     * @param ownerInstanceId the instance that owns the partition
     * @param epoch           the fencing token ({@code epoch = bootEpoch, generation = counter})
     */
    record PartitionAssignment(String topic, int partition, String ownerInstanceId, ControlPlaneEpoch epoch) {

        public String partitionKey() {
            return topic + "#" + partition;
        }
    }

    /**
     * @return the current assignment, or {@code null} when the partition is unclaimed (absent or
     *         released)
     */
    @Consistency(ConsistencyLevel.LINEARIZABLE_READ)
    PartitionAssignment assignment(String topic, int partition);

    /**
     * @return every claimed assignment of {@code topic}, ordered by partition index
     */
    @Consistency(ConsistencyLevel.EVENTUAL_READ)
    List<PartitionAssignment> assignments(String topic);

    /**
     * Atomically replace the assignment of {@code topic#partition}.
     *
     * @param expected the assignment the caller observed, or {@code null} when the partition was
     *                 unclaimed (absent or released)
     * @param next     the assignment to install, or {@code null} to release the partition to the
     *                 {@code RELEASED} tombstone
     * @return true only when the stored record still matched {@code expected} and was replaced
     */
    @Consistency(ConsistencyLevel.STRONG_CAS)
    boolean compareAndSet(String topic, int partition, PartitionAssignment expected, PartitionAssignment next);

    /**
     * Release {@code topic#partition} if it still matches {@code expected}.
     *
     * @return true only when the record still matched {@code expected} and was released
     */
    @Consistency(ConsistencyLevel.STRONG_CAS)
    default boolean release(String topic, int partition, PartitionAssignment expected) {
        return compareAndSet(topic, partition, expected, null);
    }
}
