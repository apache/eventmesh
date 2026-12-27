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

import org.apache.eventmesh.runtime.cluster.MetaStore;

/**
 * Control-plane store facade (issue #5708, roadmap §9.3 Phase 1).
 *
 * <p>The runtime's control-plane state used to be spread over ten unrelated stores, each defining
 * its own key prefix, value format and CAS / lease / TTL / cache semantics. This facade groups the
 * control-plane state behind eight narrow interfaces and declares the consistency level of every
 * operation with {@link Consistency}:</p>
 *
 * <ul>
 *   <li>{@link #membership()} — instance heartbeat leases ({@code /em/instances/});</li>
 *   <li>{@link #assignments()} — fenced partition ownership ({@code /em/assignments/});</li>
 *   <li>{@link #subscriptions()} — cluster-wide subscription registry ({@code /em/subs/});</li>
 *   <li>{@link #tasks()} — task ledger ({@code /em/tasks/});</li>
 *   <li>{@link #checkpoints()} — connector checkpoints ({@code /em/connector-offset/});</li>
 *   <li>{@link #deadLetters()} — dead-letter ledger ({@code /em/dlq/});</li>
 *   <li>{@link #agents()} — agent registry ({@code /em/agents/});</li>
 *   <li>{@link #config()} — dynamic configuration watch ({@code /em/ratelimit/rules}).</li>
 * </ul>
 *
 * <p>Every record returned by a facade carries its version as a {@link ControlPlaneEpoch}. When
 * the backing store cannot answer, reads, scans, CAS operations and writes throw
 * {@link org.apache.eventmesh.runtime.cluster.MetaStoreUnavailableException}; they never report
 * an outage as "absent", a lost race, or success. {@link ControlPlaneStore#metaBacked(MetaStore)}
 * is the first implementation (Nacos in production, {@code InMemoryMetaStore} in tests); other
 * backends (etcd, ZooKeeper, a database) implement the same interfaces and are held to the same
 * contract tests.</p>
 *
 * <p>{@link #close()} releases the facade's own resources only — it never closes the
 * {@link MetaStore}, which is owned by the runtime and outlives any facade.</p>
 */
public interface ControlPlaneStore extends AutoCloseable {

    MembershipLeaseStore membership();

    AssignmentStore assignments();

    SubscriptionRegistry subscriptions();

    TaskLedger tasks();

    CheckpointStore checkpoints();

    DeadLetterLedger deadLetters();

    AgentRegistry agents();

    ConfigWatch config();

    @Override
    void close();

    /**
     * The {@link MetaStore}-backed implementation of the control-plane facade.
     */
    static ControlPlaneStore metaBacked(MetaStore meta) {
        return new MetaBackedControlPlaneStore(meta);
    }
}
