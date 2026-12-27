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

import static org.assertj.core.api.Assertions.assertThat;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.apache.eventmesh.runtime.cluster.InMemoryMetaStore;
import org.apache.eventmesh.runtime.meta.MetaListener;
import org.apache.eventmesh.runtime.meta.MetaStore;
import org.apache.eventmesh.runtime.model.AgentRecord;

import java.util.LinkedHashMap;
import java.util.LinkedHashSet;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.atomic.AtomicLong;

import org.junit.jupiter.api.Test;

/**
 * Issue #5686: the per-JVM {@code SessionRegistry} caches must never outlive records deleted (or
 * updated) by another instance. Meta is the source of truth; the local write buffer only bridges
 * the window in which a Meta store's writes are not yet visible to reads (Nacos publishConfig).
 */
class SessionRegistryCoherenceTest {

    private static final List<String> CAPS = List.of("m");

    // ---- S1: a peer's unregister is visible; heartbeat / markReady must not resurrect ----

    @Test
    void peerUnregisterIsVisibleAndHeartbeatDoesNotResurrect() {
        InMemoryMetaStore meta = new InMemoryMetaStore();
        AtomicLong now = new AtomicLong(1_000_000L);
        SessionRegistry a = new SessionRegistry(meta, 30_000L, now::get);
        SessionRegistry b = new SessionRegistry(meta, 30_000L, now::get);

        a.registerAgent("agent-x", "parent-0", CAPS, 10);
        a.markAgentReady("agent-x");
        assertTrue(b.heartbeat("agent-x", 0), "B reads the agent from Meta and caches its own write");

        a.unregisterAgent("agent-x");

        assertNull(b.agent("agent-x"), "B must not keep serving the agent A unregistered");
        assertThat(b.readyAgents()).isEmpty();
        assertFalse(b.heartbeat("agent-x", 0), "heartbeat must not resurrect a deleted agent");
        assertFalse(b.markAgentReady("agent-x"), "markReady must not resurrect a deleted agent");
        assertThat(meta.getWithPrefix(SessionRegistry.AGENT_PREFIX)).isEmpty();
    }

    // ---- S2: a peer's removeSession is visible; touch must not resurrect ----

    @Test
    void peerRemoveSessionIsVisibleAndTouchDoesNotResurrect() {
        InMemoryMetaStore meta = new InMemoryMetaStore();
        AtomicLong now = new AtomicLong(1_000_000L);
        SessionRegistry a = new SessionRegistry(meta, 30_000L, now::get);
        SessionRegistry b = new SessionRegistry(meta, 30_000L, now::get);

        a.putSession("s1", "c1", "agent-x");
        assertTrue(b.removeSession("s1"));

        assertNull(a.session("s1"), "A must not keep serving the session B removed");
        a.touchSession("s1");
        assertThat(meta.getWithPrefix(SessionRegistry.SESSION_PREFIX))
            .as("touch must not recreate the deleted session").isEmpty();
        assertFalse(a.removeSession("s1"));
    }

    // ---- S3: the reaper compares Meta's current lastActiveAt ----

    @Test
    void reaperUsesMetasCurrentLastActiveAt() {
        InMemoryMetaStore meta = new InMemoryMetaStore();
        AtomicLong now = new AtomicLong(1_000_000L);
        SessionRegistry a = new SessionRegistry(meta, 30_000L, now::get);
        SessionRegistry b = new SessionRegistry(meta, 30_000L, now::get);

        a.putSession("s3", "c1", "agent-x");
        now.addAndGet(400_000L);
        b.touchSession("s3");
        now.addAndGet(100_000L); // 500s since open, 100s since B touched it; TTL 300s

        assertThat(a.expireStaleSessions(300_000L)).isEmpty();
        assertNotNull(meta.get(SessionRegistry.SESSION_PREFIX + "s3"));
        assertEquals(1_400_000L, a.session("s3").getLastActiveAt());
    }

    // ---- concurrent peer update: CAS retry keeps the freshest record ----

    @Test
    void heartbeatRetriesAfterConcurrentPeerUpdate() {
        InMemoryMetaStore meta = new InMemoryMetaStore();
        AtomicLong now = new AtomicLong(1_000_000L);
        SessionRegistry a = new SessionRegistry(meta, 30_000L, now::get);
        final SessionRegistry b = new SessionRegistry(meta, 30_000L, now::get);

        a.registerAgent("a1", "parent-0", CAPS, 10);
        a.markAgentReady("a1");
        now.addAndGet(1_000L);
        assertTrue(a.heartbeat("a1", 1));
        now.addAndGet(1_000L);
        assertTrue(b.heartbeat("a1", 2));

        AgentRecord r = a.agent("a1");
        assertEquals(2, r.getLoad());
        assertEquals(1_002_000L, r.getHb());
    }

    // ---- async Meta store: same-instance read-after-write is preserved ----

    @Test
    void asyncStoreKeepsSameInstanceReadAfterWrite() {
        DelayedMetaStore meta = new DelayedMetaStore();
        AtomicLong now = new AtomicLong(1_000_000L);
        SessionRegistry reg = new SessionRegistry(meta, 30_000L, now::get);

        reg.registerAgent("a1", "parent-0", CAPS, 10);
        assertNotNull(reg.agent("a1"), "the local write buffer bridges the not-yet-visible put");
        assertThat(reg.listAgents()).extracting(AgentRecord::getAgentId).containsExactly("a1");

        assertTrue(reg.markAgentReady("a1"));
        assertEquals(AgentStatus.READY.name(), reg.agent("a1").getStatus());
        assertTrue(reg.heartbeat("a1", 3));
        assertEquals(3, reg.agent("a1").getLoad());
        assertThat(reg.readyAgents()).extracting(AgentRecord::getAgentId).containsExactly("a1");

        reg.putSession("s1", "c1", "a1");
        assertNotNull(reg.session("s1"));
        now.addAndGet(5_000L);
        reg.touchSession("s1");
        assertEquals(1_005_000L, reg.session("s1").getLastActiveAt());
        assertTrue(reg.removeSession("s1"), "closing a session that is still buffered locally succeeds");
        assertNull(reg.session("s1"));

        // Once the store catches up, Meta is authoritative and the buffer is dropped.
        meta.flush();
        assertEquals(AgentStatus.READY.name(), reg.agent("a1").getStatus());
        assertTrue(meta.get(SessionRegistry.AGENT_PREFIX + "a1").contains("\"load\":3"));
    }

    @Test
    void asyncStorePeerDeleteWinsOnceTheWriteIsVisible() {
        DelayedMetaStore meta = new DelayedMetaStore();
        AtomicLong now = new AtomicLong(1_000_000L);
        SessionRegistry reg = new SessionRegistry(meta, 30_000L, now::get);

        reg.registerAgent("a1", "parent-0", CAPS, 10);
        reg.markAgentReady("a1");
        meta.flush();
        // the first read sees the value in Meta, confirming the write and dropping the local buffer
        assertNotNull(reg.agent("a1"));

        // a peer unregisters: the delete is immediately visible (only puts lag in this double)
        meta.delete(SessionRegistry.AGENT_PREFIX + "a1");

        assertNull(reg.agent("a1"));
        assertFalse(reg.heartbeat("a1", 0));
        assertThat(meta.getWithPrefix(SessionRegistry.AGENT_PREFIX)).isEmpty();
    }

    @Test
    void pendingWriteIsBoundedByTheGraceWindow() {
        DelayedMetaStore meta = new DelayedMetaStore();
        AtomicLong now = new AtomicLong(1_000_000L);
        SessionRegistry reg = new SessionRegistry(meta, 30_000L, now::get);

        reg.registerAgent("a1", "parent-0", CAPS, 10);
        assertNotNull(reg.agent("a1"));

        now.addAndGet(SessionRegistry.PENDING_WRITE_TTL_MS + 1);
        assertNull(reg.agent("a1"), "an unconfirmed local write must not be served forever");
        assertThat(reg.listAgents()).isEmpty();
    }

    /**
     * A Meta store whose {@code put} is staged and only becomes visible to reads on {@link #flush()}
     * — the Nacos {@code publishConfig} lag the local buffer has to bridge. Deletes are immediate.
     */
    private static final class DelayedMetaStore implements MetaStore {

        private final InMemoryMetaStore visible = new InMemoryMetaStore();
        private final Map<String, String> stagedPuts = new LinkedHashMap<>();
        private final Set<String> stagedKeys = new LinkedHashSet<>();

        @Override
        public void watch(String prefix, MetaListener listener) {
            visible.watch(prefix, listener);
        }

        @Override
        public void put(String key, String value) {
            synchronized (stagedPuts) {
                stagedPuts.put(key, value);
                stagedKeys.add(key);
            }
        }

        @Override
        public boolean putIfAbsent(String key, String value) {
            if (visible.get(key) != null) {
                return false;
            }
            put(key, value);
            return true;
        }

        @Override
        public String get(String key) {
            return visible.get(key);
        }

        @Override
        public Map<String, String> getWithPrefix(String prefix) {
            return visible.getWithPrefix(prefix);
        }

        @Override
        public boolean delete(String key) {
            synchronized (stagedPuts) {
                stagedPuts.remove(key);
                stagedKeys.remove(key);
            }
            return visible.delete(key);
        }

        @Override
        public boolean tryAcquire(String key, String expectedOldValue, String newValue) {
            return visible.tryAcquire(key, expectedOldValue, newValue);
        }

        void flush() {
            synchronized (stagedPuts) {
                for (String key : stagedKeys) {
                    visible.put(key, stagedPuts.get(key));
                }
                stagedPuts.clear();
                stagedKeys.clear();
            }
        }
    }
}
