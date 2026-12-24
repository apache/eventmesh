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
 * In-memory {@link AgentCardRegistry}. Suitable for tests and single-process demos; not
 * cluster-safe (a fresh JVM starts with an empty registry).
 *
 * <p>Sub-PR D2 will add a Meta-backed implementation that survives restarts and is shared
 * across Runtime instances.</p>
 *
 * <p>#5482: entries registered with a TTL go stale when their liveness window expires —
 * {@code isAgentRegistered} then returns false until the agent heartbeats again. This is the
 * server side of the {@code POST /a2a/agents} + heartbeat registration contract.</p>
 */
public class InMemoryAgentCardRegistry implements AgentCardRegistry {

    private record Registration(AgentCard card, long deadline) {
        private boolean live(long now) {
            return deadline == 0 || now < deadline;
        }
    }

    private final java.util.Map<String, java.util.TreeMap<String, Registration>> cards = new java.util.HashMap<>();

    @Override
    public void registerCard(AgentIdentity id, AgentCard card) {
        registerCard(id, card, -1L);
    }

    @Override
    public void registerCard(AgentIdentity id, AgentCard card, long ttlMs) {
        registerCard(id, card, ttlMs, null);
    }

    @Override
    public synchronized void registerCard(AgentIdentity id, AgentCard card, long ttlMs, String registrationId) {
        long deadline = ttlMs > 0 ? System.currentTimeMillis() + ttlMs : 0;
        cards.computeIfAbsent(id.getAgentId(), name -> new java.util.TreeMap<>())
            .put(AgentCardRegistry.replica(registrationId), new Registration(card, deadline));
    }

    @Override
    public boolean heartbeat(String agentId, long ttlMs) {
        return heartbeat(agentId, ttlMs, null);
    }

    @Override
    public synchronized boolean heartbeat(String agentId, long ttlMs, String registrationId) {
        var replicas = cards.get(agentId);
        String key = AgentCardRegistry.replica(registrationId);
        Registration current = replicas == null ? null : replicas.get(key);
        long now = System.currentTimeMillis();
        if (current == null || !current.live(now)) {
            return false;
        }
        if (ttlMs > 0) {
            replicas.put(key, new Registration(current.card(), now + ttlMs));
        }
        return true;
    }

    @Override
    public boolean removeCard(AgentIdentity id) {
        return removeCard(id, null);
    }

    @Override
    public synchronized boolean removeCard(AgentIdentity id, String registrationId) {
        var replicas = cards.get(id.getAgentId());
        if (replicas == null || replicas.remove(AgentCardRegistry.replica(registrationId)) == null) {
            return false;
        }
        if (replicas.isEmpty()) {
            cards.remove(id.getAgentId());
        }
        return true;
    }

    @Override
    public boolean isAgentRegistered(String agentName) {
        return getCard(agentName) != null;
    }

    @Override
    public synchronized AgentCard getCard(String agentName) {
        var replicas = cards.get(agentName);
        if (replicas == null) {
            return null;
        }
        long now = System.currentTimeMillis();
        replicas.values().removeIf(entry -> !entry.live(now));
        return replicas.isEmpty() ? null : replicas.lastEntry().getValue().card();
    }

    @Override
    public synchronized java.util.List<String> listAgentIds() {
        cards.keySet().removeIf(name -> getCard(name) == null);
        return java.util.List.copyOf(cards.keySet());
    }
}
