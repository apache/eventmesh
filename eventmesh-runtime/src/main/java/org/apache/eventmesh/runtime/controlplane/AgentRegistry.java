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
 * Agent registry facade (issue #5708) over the {@code /em/agents/<agentId>} key space, shared with
 * {@code SessionRegistry} (the stored JSON uses the same field names as {@code AgentRecord}).
 *
 * <p>An agent record's version is its heartbeat timestamp: {@link RegisteredAgent#epoch()} is
 * {@code ControlPlaneEpoch.of(heartbeatAtMs)}. Registration is an owner-scoped unconditional
 * write; updates ({@link #update}) are conditional on the epoch the caller observed, mirroring
 * the compare-and-set {@code SessionRegistry} uses so a peer's delete or update is never
 * blindly overwritten.</p>
 *
 * <p>The client-binding and session maps ({@code /em/bindings/}, {@code /em/sessions/}) and the
 * A2A agent-card registry ({@code /em/agent-cards/}) stay in their existing stores until they
 * migrate onto this facade.</p>
 */
public interface AgentRegistry {

    /** {@code AgentStatus.PENDING} — registered, not yet routable. */
    String STATUS_PENDING = "PENDING";

    /** {@code AgentStatus.READY} — subscribed and routable. */
    String STATUS_READY = "READY";

    /**
     * One registered agent.
     *
     * @param agentId       the agent id
     * @param parent        the assigned agent-parent shard
     * @param capabilities  declared capabilities (model ids) used for matchmaking
     * @param capacity      max concurrent sessions
     * @param load          current active sessions
     * @param status        {@link #STATUS_PENDING} or {@link #STATUS_READY}
     * @param heartbeatAtMs epoch millis of the last heartbeat
     * @param epoch         version of the record ({@code epoch = heartbeatAtMs, generation = 0})
     */
    record RegisteredAgent(String agentId, String parent, List<String> capabilities, int capacity,
                           int load, String status, long heartbeatAtMs, ControlPlaneEpoch epoch) {

        /** Whether the heartbeat is inside the liveness window {@code ttlMs} at {@code nowMs}. */
        public boolean isFreshAt(long nowMs, long ttlMs) {
            return nowMs - heartbeatAtMs <= ttlMs;
        }
    }

    /**
     * Register a new agent in {@link #STATUS_PENDING} with zero load.
     *
     * @return the stored agent
     */
    @Consistency(ConsistencyLevel.LAST_WRITER_WINS)
    RegisteredAgent register(String agentId, String parent, List<String> capabilities, int capacity, long nowMs);

    /**
     * Update an agent's status, load and heartbeat only if it is still at {@code expected}.
     *
     * @return true only when the stored agent still matched {@code expected} and was replaced
     */
    @Consistency(ConsistencyLevel.STRONG_CAS)
    boolean update(String agentId, ControlPlaneEpoch expected, String status, int load, long heartbeatAtMs);

    /**
     * Remove an agent.
     *
     * @return true if the agent existed and was removed
     */
    @Consistency(ConsistencyLevel.LAST_WRITER_WINS)
    boolean unregister(String agentId);

    /**
     * @return the agent, or {@code null} when absent
     */
    @Consistency(ConsistencyLevel.LINEARIZABLE_READ)
    RegisteredAgent agent(String agentId);

    /**
     * @return every registered agent, ordered by agent id
     */
    @Consistency(ConsistencyLevel.EVENTUAL_READ)
    List<RegisteredAgent> agents();
}
