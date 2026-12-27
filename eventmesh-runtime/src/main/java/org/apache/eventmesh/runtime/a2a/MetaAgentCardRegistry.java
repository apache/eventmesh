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
import org.apache.eventmesh.runtime.meta.MetaStore;

import java.util.List;
import java.util.Map;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.Executor;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.function.LongSupplier;

import com.fasterxml.jackson.databind.ObjectMapper;

import lombok.extern.slf4j.Slf4j;

/**
 * Cluster-shared {@link AgentCardRegistry} backed by {@link MetaStore} (issue #5302
 * Sub-PR D2). Survives runtime restarts and is shared across all Runtime instances.
 *
 * <p>Legacy cards use {@code /em/agent-cards/<agentId>}; replica cards append their UUID, with value
 * the JSON-serialized {@link AgentCard} (the model is already Jackson-friendly via
 * {@code @Data @Builder}). Reads are served from a per-process cache that is kept
 * fresh by a Meta watch on the {@code /em/agent-cards/} prefix; this is the same
 * pattern used by {@code ClusterSubscriptionStore}.</p>
 *
 * <p>Wire format: UTF-8 JSON. The agentId is the cache key; the AgentIdentity is not
 * stored separately because the same agentId is the unit of addressability in the A2A
 * gateway (the discovery topic is just {@code a2a/v1/discovery/{org}/{unit}/{agent}}
 * &mdash; the org and unit are part of the card's metadata).</p>
 *
 * <p>The default Jackson {@link ObjectMapper} is used; AgentCard has no special
 * polymorphic types so the default configuration is sufficient.</p>
 */
@Slf4j
public class MetaAgentCardRegistry implements AgentCardRegistry, AutoCloseable {

    private final MetaStore.Registration registration;

    /** Meta key prefix for agent cards. Cluster-shared, namespace-stable. */
    public static final String PREFIX = org.apache.eventmesh.runtime.meta.MetaKeys.AGENT_CARD_PREFIX;

    private final MetaStore meta;
    private final ObjectMapper json = new ObjectMapper();
    private final LongSupplier clock;
    private final Executor refreshExecutor;
    private final AtomicBoolean refreshing = new AtomicBoolean();
    private volatile long lastAttempt;
    private volatile long lastSuccess;
    private volatile boolean refreshFailed;
    private long revision;

    private volatile Map<String, java.util.concurrent.ConcurrentSkipListMap<String, AgentCard>> cache = new ConcurrentHashMap<>();

    public MetaAgentCardRegistry(MetaStore meta) {
        this(meta, System::nanoTime, Thread::startVirtualThread);
    }

    MetaAgentCardRegistry(MetaStore meta, LongSupplier clock, Executor refreshExecutor) {
        this.meta = meta;
        this.clock = clock;
        this.refreshExecutor = refreshExecutor;
        reconcile();
        registration = meta.subscribe(PREFIX, this::applyChange);
    }

    @Override
    public void close() {
        registration.close();
    }

    private void reconcile() {
        long before;
        synchronized (this) {
            before = revision;
        }
        Map<String, java.util.concurrent.ConcurrentSkipListMap<String, AgentCard>> snapshot = new ConcurrentHashMap<>();
        meta.getWithPrefix(PREFIX).forEach((key, value) -> decode(snapshot, key, value));
        synchronized (this) {
            if (revision == before) {
                cache = snapshot;
            }
            lastSuccess = clock.getAsLong();
            lastAttempt = lastSuccess;
            refreshFailed = false;
        }
    }

    private Map<String, java.util.concurrent.ConcurrentSkipListMap<String, AgentCard>> currentCards() {
        long now = clock.getAsLong();
        if (now - lastAttempt >= TimeUnit.SECONDS.toNanos(30) && refreshing.compareAndSet(false, true)) {
            lastAttempt = now;
            refreshExecutor.execute(() -> {
                try {
                    reconcile();
                } catch (RuntimeException failure) {
                    refreshFailed = true;
                    log.warn("Cannot reconcile AgentCards from Meta", failure);
                } finally {
                    refreshing.set(false);
                }
            });
        }
        return refreshFailed && now - lastSuccess >= TimeUnit.MINUTES.toNanos(2) ? Map.of() : cache;
    }

    @Override
    public void registerCard(AgentIdentity id, AgentCard card) {
        registerCard(id, card, -1L, null);
    }

    @Override
    public void registerCard(AgentIdentity id, AgentCard card, long ttlMs, String registrationId) {
        if (id == null || id.getAgentId() == null || card == null) {
            throw new IllegalArgumentException("agentId and card must be non-null");
        }
        String value;
        try {
            value = json.writeValueAsString(card);
        } catch (com.fasterxml.jackson.core.JsonProcessingException e) {
            throw new IllegalStateException("failed to serialize AgentCard for agentId=" + id.getAgentId(), e);
        }
        String key = key(id.getAgentId(), registrationId);
        meta.put(key, value);
        // Update the local cache immediately &mdash; the MetaStore watch is for
        // cross-instance propagation and may not fire (Nacos ConfigService is
        // per-dataId, not prefix-scan), so don't rely on it to reflect this
        // instance's own registration back.
        applyChange(key, value, false);
    }

    // #5482: the Meta registry holds the card durably cluster-wide; liveness TTL is not part
    // of the Meta key-value model, so a TTL registration degrades to a plain registration
    // (the default method's behaviour). Heartbeat is likewise a live-check no-op.

    @Override
    public boolean removeCard(AgentIdentity id) {
        return removeCard(id, null);
    }

    @Override
    public boolean removeCard(AgentIdentity id, String registrationId) {
        if (id == null || id.getAgentId() == null) {
            return false;
        }
        String key = key(id.getAgentId(), registrationId);
        boolean removed = meta.delete(key);
        applyChange(key, null, true);
        return removed;
    }

    @Override
    public boolean heartbeat(String agentId, long ttlMs) {
        return heartbeat(agentId, ttlMs, null);
    }

    @Override
    public boolean heartbeat(String agentId, long ttlMs, String registrationId) {
        var replicas = currentCards().get(agentId);
        return replicas != null && replicas.containsKey(AgentCardRegistry.replica(registrationId));
    }

    @Override
    public boolean isAgentRegistered(String agentName) {
        return getCard(agentName) != null;
    }

    @Override
    public AgentCard getCard(String agentName) {
        var replicas = agentName == null ? null : currentCards().get(agentName);
        var selected = replicas == null ? null : replicas.lastEntry();
        return selected == null ? null : selected.getValue();
    }

    @Override
    public List<String> listAgentIds() {
        return List.copyOf(currentCards().keySet());
    }

    private synchronized void applyChange(String key, String value, boolean deleted) {
        revision++;
        if (deleted) {
            String[] parts = key.substring(PREFIX.length()).split("/", 2);
            cache.computeIfPresent(parts[0], (name, replicas) -> {
                replicas.remove(parts.length == 1 ? "" : parts[1]);
                return replicas.isEmpty() ? null : replicas;
            });
        } else {
            decode(cache, key, value);
        }
    }

    private void decode(Map<String, java.util.concurrent.ConcurrentSkipListMap<String, AgentCard>> target,
                        String key, String value) {
        try {
            AgentCard card = json.readValue(value, AgentCard.class);
            String[] parts = key.substring(PREFIX.length()).split("/", 2);
            target.computeIfAbsent(parts[0], name -> new java.util.concurrent.ConcurrentSkipListMap<>())
                .put(parts.length == 1 ? "" : parts[1], card);
        } catch (Exception e) {
            log.warn("ignoring malformed agent card {}: {}", key, e.getMessage());
        }
    }

    private static String key(String agentId, String registrationId) {
        if (agentId.contains("/")) {
            throw new IllegalArgumentException("agentId must be a single segment");
        }
        return PREFIX + agentId + (registrationId == null ? "" : "/" + AgentCardRegistry.replica(registrationId));
    }
}
