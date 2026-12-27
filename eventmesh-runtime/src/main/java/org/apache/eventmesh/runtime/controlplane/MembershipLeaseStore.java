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

import java.util.ArrayList;
import java.util.List;

/**
 * Membership lease facade (issue #5708) over the {@code /em/instances/<instanceId>} key space.
 *
 * <p>Record format (shared with {@code ClusterMembership}): {@code "<heartbeatMs>|<address>"},
 * optionally followed by {@code |<active>|<inflow>|<outflow>|<cpu>} load fields. The heartbeat
 * timestamp is the record's version: {@link MembershipLease#epoch()} is
 * {@code ControlPlaneEpoch.of(heartbeatAtMs)}.</p>
 *
 * <p>Membership is not fenced: a renew is an owner-scoped unconditional write
 * ({@link ConsistencyLevel#LAST_WRITER_WINS}), so a partition owner must treat a failed renew as
 * a lost lease and stop polling (see {@code PartitionOwnership}). Point reads are
 * {@link ConsistencyLevel#LINEARIZABLE_READ}; enumerations are
 * {@link ConsistencyLevel#EVENTUAL_READ}. Every operation throws
 * {@link org.apache.eventmesh.runtime.cluster.MetaStoreUnavailableException} when the store
 * cannot answer.</p>
 */
public interface MembershipLeaseStore {

    /**
     * One instance's membership lease.
     *
     * @param instanceId    the instance that owns the lease
     * @param address       the {@code host:port} the instance advertises for forwarding
     * @param heartbeatAtMs epoch millis of the last heartbeat
     * @param epoch         version of the record ({@code epoch = heartbeatAtMs, generation = 0})
     */
    record MembershipLease(String instanceId, String address, long heartbeatAtMs, ControlPlaneEpoch epoch) {

        /** Whether this lease is inside the liveness window {@code ttlMs} at {@code nowMs}. */
        public boolean isLiveAt(long nowMs, long ttlMs) {
            return nowMs - heartbeatAtMs <= ttlMs;
        }
    }

    /**
     * Create or renew {@code instanceId}'s lease at {@code heartbeatAtMs}.
     *
     * @return the stored lease
     */
    @Consistency(ConsistencyLevel.LAST_WRITER_WINS)
    MembershipLease renew(String instanceId, String address, long heartbeatAtMs);

    /**
     * @return the stored lease, or {@code null} when the instance has no lease (confirmed absent)
     */
    @Consistency(ConsistencyLevel.LINEARIZABLE_READ)
    MembershipLease lease(String instanceId);

    /**
     * @return every stored lease, ordered by instance id
     */
    @Consistency(ConsistencyLevel.EVENTUAL_READ)
    List<MembershipLease> leases();

    /**
     * @return the leases whose heartbeat is inside {@code ttlMs} at {@code nowMs}, ordered by instance id
     */
    @Consistency(ConsistencyLevel.EVENTUAL_READ)
    default List<MembershipLease> liveLeases(long nowMs, long ttlMs) {
        List<MembershipLease> out = new ArrayList<>();
        for (MembershipLease lease : leases()) {
            if (lease.isLiveAt(nowMs, ttlMs)) {
                out.add(lease);
            }
        }
        return out;
    }

    /**
     * Withdraw {@code instanceId}'s lease (graceful leave).
     *
     * @return true if the lease existed and was removed
     */
    @Consistency(ConsistencyLevel.LAST_WRITER_WINS)
    boolean leave(String instanceId);
}
