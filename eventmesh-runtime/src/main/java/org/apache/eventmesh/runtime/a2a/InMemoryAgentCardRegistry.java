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

import java.util.concurrent.ConcurrentHashMap;

import lombok.extern.slf4j.Slf4j;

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
@Slf4j
public class InMemoryAgentCardRegistry implements AgentCardRegistry {

    private final ConcurrentHashMap<String, AgentCard> cardsByAgentId = new ConcurrentHashMap<>();

    /** #5482: liveness deadline per agentId (epoch ms); absent = always live. */
    private final ConcurrentHashMap<String, Long> liveUntil = new ConcurrentHashMap<>();

    @Override
    public void registerCard(AgentIdentity id, AgentCard card) {
        registerCard(id, card, -1L);
    }

    @Override
    public void registerCard(AgentIdentity id, AgentCard card, long ttlMs) {
        cardsByAgentId.put(id.getAgentId(), card);
        if (ttlMs > 0) {
            liveUntil.put(id.getAgentId(), System.currentTimeMillis() + ttlMs);
        } else {
            liveUntil.remove(id.getAgentId());
        }
        log.info("Registered agent card: agentId={} ttl={}ms", id.getAgentId(), ttlMs);
    }

    @Override
    public boolean heartbeat(String agentId, long ttlMs) {
        if (!cardsByAgentId.containsKey(agentId)) {
            return false;
        }
        // A heart that arrives after the deadline does not resurrect a stale agent: the
        // card is still held but the agent must re-register (POST /a2a/agents).
        Long deadline = liveUntil.get(agentId);
        if (deadline != null && System.currentTimeMillis() >= deadline) {
            return false;
        }
        if (ttlMs > 0) {
            liveUntil.put(agentId, System.currentTimeMillis() + ttlMs);
        }
        return true;
    }

    @Override
    public boolean removeCard(AgentIdentity id) {
        liveUntil.remove(id.getAgentId());
        return cardsByAgentId.remove(id.getAgentId()) != null;
    }

    @Override
    public boolean isAgentRegistered(String agentName) {
        if (!cardsByAgentId.containsKey(agentName)) {
            return false;
        }
        Long deadline = liveUntil.get(agentName);
        return deadline == null || System.currentTimeMillis() < deadline;
    }

    @Override
    public AgentCard getCard(String agentName) {
        if (!isAgentRegistered(agentName)) {
            return null;
        }
        return cardsByAgentId.get(agentName);
    }

    @Override
    public java.util.List<String> listAgentIds() {
        java.util.List<String> out = new java.util.ArrayList<>();
        long now = System.currentTimeMillis();
        for (String agentId : cardsByAgentId.keySet()) {
            Long deadline = liveUntil.get(agentId);
            if (deadline == null || now < deadline) {
                out.add(agentId);
            }
        }
        return out;
    }
}
