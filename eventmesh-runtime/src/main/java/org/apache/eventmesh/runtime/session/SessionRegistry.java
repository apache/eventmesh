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

package org.apache.eventmesh.runtime.session;

import org.apache.eventmesh.runtime.cluster.MetaStore;
import org.apache.eventmesh.runtime.state.SessionStore;

import java.util.ArrayList;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.ConcurrentHashMap;
import java.util.function.LongSupplier;

import com.fasterxml.jackson.annotation.JsonInclude;
import com.fasterxml.jackson.databind.ObjectMapper;

import lombok.AllArgsConstructor;
import lombok.Builder;
import lombok.Data;
import lombok.NoArgsConstructor;
import lombok.extern.slf4j.Slf4j;

/**
 * Control-plane store for the streaming-session design (§5/§11.1). Sits on the existing {@link
 * MetaStore} abstraction (prod {@code NacosMetaStore} / test {@code InMemoryMetaStore}) and holds:
 *
 * <ul>
 *   <li><b>agent registry</b> — {@code /em/agents/<agentId>} = {@link AgentRecord} (capabilities /
 *       capacity / parent / load / status / heartbeat).</li>
 *   <li><b>client bindings</b> — {@code /em/bindings/<clientId>} = {@link AgentBinding} (client
 *       affinity, §7.1).</li>
 *   <li><b>session metadata</b> — {@code /em/sessions/<sessionId>} = {@link SessionMeta}.</li>
 * </ul>
 *
 * <p>It is consulted only at lifecycle points (register / open / heartbeat / close) — never on the
 * per-message data path. {@link MetaStore} has no native TTL, so agent liveness is enforced by the
 * {@code heartbeatTtlMs} window: {@link #readyAgents()} drops agents whose {@code hb} is stale.</p>
 *
 * <p><b>Coherence (issue #5686):</b> Meta is the source of truth. Reads consult Meta first and
 * never serve a record another instance deleted. A small per-JVM write buffer only bridges the
 * window in which a store's writes are not yet visible to reads (Nacos {@code publishConfig}):
 * after a local write the registry reads the key back; if Meta does not return the written value
 * yet, the value is buffered for at most {@link #PENDING_WRITE_TTL_MS} and dropped as soon as Meta
 * shows it. Stores that are read-after-write consistent (e.g. {@code InMemoryMetaStore}) never
 * buffer anything. Updates ({@code markAgentReady} / {@code heartbeat} / {@code touchSession}) use
 * {@link MetaStore#tryAcquire} compare-and-set when the record is visible in Meta, so a record
 * deleted (or changed) by another instance is never resurrected or blindly overwritten.</p>
 */
@Slf4j
public class SessionRegistry implements SessionStore {

    public static final String AGENT_PREFIX = "/em/agents/";
    public static final String BINDING_PREFIX = "/em/bindings/";
    public static final String SESSION_PREFIX = "/em/sessions/";

    /**
     * How long a local write that Meta has not yet made visible is served from the local write
     * buffer (bounded so a buffered value can never shadow a peer's delete indefinitely).
     */
    static final long PENDING_WRITE_TTL_MS = 5_000L;

    /** Compare-and-set retries when a concurrent peer update invalidated the value we read. */
    private static final int CAS_ATTEMPTS = 4;

    private final MetaStore meta;
    private final long heartbeatTtlMs;
    private final LongSupplier clock;
    private final ObjectMapper json = new ObjectMapper().setSerializationInclusion(JsonInclude.Include.NON_NULL);

    public SessionRegistry(MetaStore meta, long heartbeatTtlMs) {
        this(meta, heartbeatTtlMs, System::currentTimeMillis);
    }

    /** Testable variant with an injected clock (epoch millis). */
    public SessionRegistry(MetaStore meta, long heartbeatTtlMs, LongSupplier clock) {
        this.meta = meta;
        this.heartbeatTtlMs = heartbeatTtlMs;
        this.clock = clock;
    }

    /**
     * Local write buffer for Meta stores whose writes are not immediately visible to reads (Nacos
     * {@code publishConfig}). An entry exists only while Meta does not return the written value; it
     * is dropped on the first read that sees the value in Meta and never overrides a value Meta
     * does return.
     */
    private final ConcurrentHashMap<String, PendingWrite<AgentRecord>> pendingAgents = new ConcurrentHashMap<>();
    private final ConcurrentHashMap<String, PendingWrite<SessionMeta>> pendingSessions = new ConcurrentHashMap<>();

    // -------------------- agents --------------------

    /** Register a new agent in {@link AgentStatus#PENDING} (flipped to READY after subscribe, §5.2). */
    public void registerAgent(String agentId, String parent, List<String> capabilities, int capacity) {
        AgentRecord r = AgentRecord.builder()
            .agentId(agentId).parent(parent).capabilities(capabilities).capacity(capacity)
            .load(0).status(AgentStatus.PENDING.name()).hb(clock.getAsLong()).build();
        String key = AGENT_PREFIX + agentId;
        String value = write(r, AgentRecord.class);
        meta.put(key, value);
        bufferIfNotVisible(pendingAgents, agentId, key, value, r);
    }

    /** Flip a PENDING agent to READY (after it has subscribed to its channel). {@code false} if unknown. */
    public boolean markAgentReady(String agentId) {
        for (int attempt = 0; attempt < CAS_ATTEMPTS; attempt++) {
            Lookup<AgentRecord> current = lookupAgent(agentId);
            if (current == null) {
                return false;
            }
            AgentRecord r = current.record;
            // P1-2 fix: build a new immutable copy instead of mutating the shared bean in place.
            AgentRecord updated = AgentRecord.builder()
                .agentId(r.getAgentId()).parent(r.getParent()).capabilities(r.getCapabilities())
                .capacity(r.getCapacity()).load(r.getLoad())
                .status(AgentStatus.READY.name()).hb(clock.getAsLong()).build();
            if (commitAgent(agentId, current, updated)) {
                return true;
            }
        }
        return false;
    }

    /** Refresh heartbeat + reported load. {@code false} if the agent isn't registered. */
    public boolean heartbeat(String agentId, int activeSessions) {
        for (int attempt = 0; attempt < CAS_ATTEMPTS; attempt++) {
            Lookup<AgentRecord> current = lookupAgent(agentId);
            if (current == null) {
                return false;
            }
            AgentRecord r = current.record;
            // P1-2 fix: build a new immutable copy instead of mutating the shared bean in place.
            AgentRecord updated = AgentRecord.builder()
                .agentId(r.getAgentId()).parent(r.getParent()).capabilities(r.getCapabilities())
                .capacity(r.getCapacity()).load(activeSessions)
                .status(r.getStatus()).hb(clock.getAsLong()).build();
            if (commitAgent(agentId, current, updated)) {
                return true;
            }
        }
        return false;
    }

    public void unregisterAgent(String agentId) {
        pendingAgents.remove(agentId);
        meta.delete(AGENT_PREFIX + agentId);
        removeBindingsForAgent(agentId);
    }

    /**
     * Delete every binding pointing at {@code agentId}. Called from {@link #unregister} so a dying
     * agent doesn't leave orphaned client bindings (which would otherwise survive until each client
     * reconnects and the lazy cleanup in {@code Matchmaker.resolveAgent} drops them).
     */
    public void removeBindingsForAgent(String agentId) {
        for (Map.Entry<String, String> e : meta.getWithPrefix(BINDING_PREFIX).entrySet()) {
            AgentBinding b = read(e.getValue(), AgentBinding.class);
            if (b != null && agentId.equals(b.getAgentId())) {
                meta.delete(e.getKey());
            }
        }
    }

    public AgentRecord agent(String agentId) {
        Lookup<AgentRecord> current = lookupAgent(agentId);
        return current == null ? null : current.record;
    }

    /**
     * All agents eligible for matchmaking: {@link AgentStatus#READY}, heartbeat within the TTL window,
     * and not at capacity. Broker-group health filtering is the matchmaker's job (it pairs this list
     * with a {@link BrokerGroupHealth}).
     */
    public List<AgentRecord> readyAgents() {
        List<AgentRecord> out = new ArrayList<>();
        for (AgentRecord r : listAgents()) {
            if (r.getStatus() != null && AgentStatus.READY.name().equals(r.getStatus())
                && isFresh(r) && r.getLoad() < r.getCapacity()) {
                out.add(r);
            }
        }
        return out;
    }

    /**
     * Whether the agent's heartbeat is inside the liveness window. Matchmaking uses this for both
     * paths: fresh candidates from {@link #readyAgents()} and a client's sticky binding.
     */
    public boolean isFresh(AgentRecord agent) {
        return (clock.getAsLong() - agent.getHb()) <= heartbeatTtlMs;
    }

    /** All registered agents regardless of status/freshness (MetaStore + not-yet-visible local writes). */
    public List<AgentRecord> listAgents() {
        Map<String, AgentRecord> byId = new HashMap<>();
        for (Map.Entry<String, String> e : meta.getWithPrefix(AGENT_PREFIX).entrySet()) {
            AgentRecord r = read(e.getValue(), AgentRecord.class);
            if (r != null) {
                byId.put(r.getAgentId(), r);
                pendingAgents.remove(r.getAgentId());
            }
        }
        for (Map.Entry<String, PendingWrite<AgentRecord>> e : pendingAgents.entrySet()) {
            PendingWrite<AgentRecord> p = e.getValue();
            if (isExpired(p)) {
                pendingAgents.remove(e.getKey(), p);
                continue;
            }
            byId.putIfAbsent(e.getKey(), p.record);
        }
        return new ArrayList<>(byId.values());
    }

    // -------------------- client bindings (affinity) --------------------

    public void bind(String clientId, String agentId) {
        meta.put(BINDING_PREFIX + clientId, write(AgentBinding.builder().agentId(agentId).boundAt(clock.getAsLong()).build(), AgentBinding.class));
    }

    public AgentBinding binding(String clientId) {
        String v = meta.get(BINDING_PREFIX + clientId);
        return v == null ? null : read(v, AgentBinding.class);
    }

    public boolean unbind(String clientId) {
        return meta.delete(BINDING_PREFIX + clientId);
    }

    // -------------------- session metadata --------------------

    /** Record a mode-1 streaming-call session (opened via {@code POST /session/open}). */
    public void putSession(String sessionId, String clientId, String agentId) {
        SessionMeta m = SessionMeta.builder().clientId(clientId).agentId(agentId)
            .lastActiveAt(clock.getAsLong()).build();
        String key = SESSION_PREFIX + sessionId;
        String value = write(m, SessionMeta.class);
        meta.put(key, value);
        bufferIfNotVisible(pendingSessions, sessionId, key, value, m);
    }

    public SessionMeta session(String sessionId) {
        Lookup<SessionMeta> current = lookupSession(sessionId);
        return current == null ? null : current.record;
    }

    /**
     * Refresh this session's {@code lastActiveAt} (called on each {@code STREAM_REQ}). Best-effort:
     * no-op if the session is gone (already expired/closed).
     */
    public void touchSession(String sessionId) {
        for (int attempt = 0; attempt < CAS_ATTEMPTS; attempt++) {
            Lookup<SessionMeta> current = lookupSession(sessionId);
            if (current == null) {
                return;
            }
            SessionMeta m = current.record;
            // P1-2 fix: build a new immutable copy instead of mutating the shared bean in place.
            SessionMeta updated = SessionMeta.builder()
                .clientId(m.getClientId()).agentId(m.getAgentId())
                .lastActiveAt(clock.getAsLong()).build();
            if (commitSession(sessionId, current, updated)) {
                return;
            }
        }
    }

    /**
     * Remove every session idle for longer than {@code sessionTtlMs} (last activity older than the
     * deadline). Returns the expired sessionIds so the caller ({@code SessionRouter}) can tear down
     * their data-path state (sinks / consumers / mode-2 channels). Callers that never want reaping
     * pass {@code sessionTtlMs <= 0}.
     *
     * <p>The idle check compares Meta's current {@code lastActiveAt} (not a locally cached copy), so
     * a session touched on another instance is not reaped.</p>
     */
    public List<String> expireStaleSessions(long sessionTtlMs) {
        if (sessionTtlMs <= 0) {
            return List.of();
        }
        long deadline = clock.getAsLong() - sessionTtlMs;
        List<String> expired = new ArrayList<>();
        for (Map.Entry<String, String> e : meta.getWithPrefix(SESSION_PREFIX).entrySet()) {
            SessionMeta m = read(e.getValue(), SessionMeta.class);
            if (m != null && m.getLastActiveAt() < deadline) {
                expired.add(e.getKey().substring(SESSION_PREFIX.length()));
            }
        }
        for (String sessionId : expired) {
            removeSession(sessionId);
        }
        return expired;
    }

    public boolean removeSession(String sessionId) {
        PendingWrite<SessionMeta> buffered = pendingSessions.remove(sessionId);
        boolean removed = meta.delete(SESSION_PREFIX + sessionId);
        return removed || buffered != null;
    }

    // -------------------- coherence helpers --------------------

    private Lookup<AgentRecord> lookupAgent(String agentId) {
        String key = AGENT_PREFIX + agentId;
        String v = meta.get(key);
        if (v != null) {
            pendingAgents.remove(agentId);
            AgentRecord r = read(v, AgentRecord.class);
            return r == null ? null : new Lookup<>(r, v, false);
        }
        PendingWrite<AgentRecord> p = pendingAgents.get(agentId);
        if (p == null) {
            return null;
        }
        if (isExpired(p)) {
            pendingAgents.remove(agentId, p);
            return null;
        }
        return new Lookup<>(p.record, p.raw, true);
    }

    private Lookup<SessionMeta> lookupSession(String sessionId) {
        String key = SESSION_PREFIX + sessionId;
        String v = meta.get(key);
        if (v != null) {
            pendingSessions.remove(sessionId);
            SessionMeta m = read(v, SessionMeta.class);
            return m == null ? null : new Lookup<>(m, v, false);
        }
        PendingWrite<SessionMeta> p = pendingSessions.get(sessionId);
        if (p == null) {
            return null;
        }
        if (isExpired(p)) {
            pendingSessions.remove(sessionId, p);
            return null;
        }
        return new Lookup<>(p.record, p.raw, true);
    }

    /**
     * Persist an update. When the record came from Meta, the write is a compare-and-set against the
     * exact value we read, so a peer's delete is never undone and a peer's update is retried on the
     * fresh value. When the record is still only in the local write buffer (Meta has not shown it
     * yet), it is written through and stays buffered until Meta returns it.
     */
    private boolean commitAgent(String agentId, Lookup<AgentRecord> current, AgentRecord updated) {
        String key = AGENT_PREFIX + agentId;
        String newValue = write(updated, AgentRecord.class);
        if (current.pending) {
            meta.put(key, newValue);
            pendingAgents.put(agentId, new PendingWrite<>(updated, newValue, clock.getAsLong() + PENDING_WRITE_TTL_MS));
            return true;
        }
        if (!meta.tryAcquire(key, current.raw, newValue)) {
            return false;
        }
        bufferIfNotVisible(pendingAgents, agentId, key, newValue, updated);
        return true;
    }

    private boolean commitSession(String sessionId, Lookup<SessionMeta> current, SessionMeta updated) {
        String key = SESSION_PREFIX + sessionId;
        String newValue = write(updated, SessionMeta.class);
        if (current.pending) {
            meta.put(key, newValue);
            pendingSessions.put(sessionId, new PendingWrite<>(updated, newValue, clock.getAsLong() + PENDING_WRITE_TTL_MS));
            return true;
        }
        if (!meta.tryAcquire(key, current.raw, newValue)) {
            return false;
        }
        bufferIfNotVisible(pendingSessions, sessionId, key, newValue, updated);
        return true;
    }

    /**
     * After a local write, read the key back: if Meta already returns the written value the store is
     * read-after-write consistent for this key and nothing needs to be buffered (so a later peer
     * delete is visible immediately). Otherwise remember the value for a bounded grace window.
     */
    private <T> void bufferIfNotVisible(ConcurrentHashMap<String, PendingWrite<T>> pending, String id,
                                        String key, String value, T record) {
        String seen = meta.get(key);
        if (value.equals(seen)) {
            pending.remove(id);
            return;
        }
        pending.put(id, new PendingWrite<>(record, value, clock.getAsLong() + PENDING_WRITE_TTL_MS));
    }

    private boolean isExpired(PendingWrite<?> p) {
        return clock.getAsLong() > p.expiresAt;
    }

    private static final class PendingWrite<T> {

        final T record;
        final String raw;
        final long expiresAt;

        PendingWrite(T record, String raw, long expiresAt) {
            this.record = record;
            this.raw = raw;
            this.expiresAt = expiresAt;
        }
    }

    private static final class Lookup<T> {

        final T record;
        /** The exact serialized value read (used as the compare-and-set expectation). */
        final String raw;
        /** True when the record is only in the local write buffer (not yet visible in Meta). */
        final boolean pending;

        Lookup(T record, String raw, boolean pending) {
            this.record = record;
            this.raw = raw;
            this.pending = pending;
        }
    }

    // -------------------- helpers --------------------

    private <T> String write(T value, Class<T> type) {
        try {
            return json.writeValueAsString(value);
        } catch (Exception e) {
            throw new IllegalStateException("failed to serialize " + type.getSimpleName() + ": " + e, e);
        }
    }

    private <T> T read(String value, Class<T> type) {
        try {
            return json.readValue(value, type);
        } catch (Exception e) {
            log.warn("failed to parse {} (stale/corrupt?): {}", type.getSimpleName(), e.toString());
            return null;
        }
    }

    /** Client→agent affinity binding. */
    @Data
    @Builder
    @NoArgsConstructor
    @AllArgsConstructor
    public static class AgentBinding {
        private String agentId;
        /** Epoch millis the binding was (re)written; the matchmaker treats bindings past the TTL as stale. */
        private long boundAt;
    }

    /** Per-session metadata. */
    @Data
    @Builder
    @NoArgsConstructor
    @AllArgsConstructor
    public static class SessionMeta {
        private String clientId;
        private String agentId;
        /** Epoch millis the session was last active (OPEN or STREAM_REQ). Drives the session reaper. */
        private long lastActiveAt;
    }
}
