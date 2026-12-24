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

package org.apache.eventmesh.runtime.a2a;

import org.apache.eventmesh.protocol.a2a.AgentIdentity;
import org.apache.eventmesh.protocol.a2a.model.AgentCard;

/**
 * Agent-card registry. Holds the discovery table that A2A clients consult before submitting
 * a task (so an unregistered agent cannot receive a message).
 *
 * <p><b>Issue #5302 D1 scope:</b> only the in-memory implementation
 * ({@link InMemoryAgentCardRegistry}) is provided. A Meta-backed implementation is the
 * subject of Sub-PR D2 &mdash; it will reuse {@code org.apache.eventmesh.runtime.state.SessionStore}
 * (Sub-PR A) for cluster-shared agent registration with prefix-watch invalidation.</p>
 */
public interface AgentCardRegistry {

    static String replica(String registrationId) {
        return registrationId == null ? "" : java.util.UUID.fromString(registrationId).toString();
    }

    /**
     * Registers a card under the given identity. If a card is already registered for the
     * same identity, the existing entry is replaced.
     */
    void registerCard(AgentIdentity id, AgentCard card);

    /**
     * #5482: registers a card and stamps it live for the next {@code ttlMs}. A card whose
     * liveness entry expires is treated as offline: {@link #isAgentRegistered} returns false
     * until the agent heartbeats again. Implementations without liveness semantics (e.g. the
     * Meta-backed registry) may treat this as a plain {@link #registerCard}.
     *
     * @param id    the agent identity (agentId is the registration key)
     * @param card  the card payload
     * @param ttlMs liveness window; &lt;= 0 means "no expiry" (always live)
     */
    default void registerCard(AgentIdentity id, AgentCard card, long ttlMs) {
        registerCard(id, card);
    }

    default void registerCard(AgentIdentity id, AgentCard card, long ttlMs, String registrationId) {
        registerCard(id, card, ttlMs);
    }

    /**
     * #5482: refresh the liveness window of a registered agent (heartbeat). No-op for
     * implementations without liveness semantics.
     *
     * @return {@code true} if the agent is known (heartbeat accepted)
     */
    default boolean heartbeat(String agentId, long ttlMs) {
        return isAgentRegistered(agentId);
    }

    default boolean heartbeat(String agentId, long ttlMs, String registrationId) {
        return heartbeat(agentId, ttlMs);
    }

    /**
     * Removes a card by identity. Returns {@code true} if a card was removed.
     */
    boolean removeCard(AgentIdentity id);

    default boolean removeCard(AgentIdentity id, String registrationId) {
        return removeCard(id);
    }

    /**
     * @return {@code true} if a card is registered for the given agent name (any identity
     *         tuple whose {@code agentId} field matches).
     */
    boolean isAgentRegistered(String agentName);

    /**
     * Looks up a card by agent name.
     */
    AgentCard getCard(String agentName);

    /**
     * #5482: all currently registered agent ids (route discovery, {@code GET /a2a/agents}).
     */
    default java.util.List<String> listAgentIds() {
        return java.util.Collections.emptyList();
    }
}
