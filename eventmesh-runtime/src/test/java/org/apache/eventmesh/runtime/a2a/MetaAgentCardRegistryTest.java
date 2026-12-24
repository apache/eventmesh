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

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.apache.eventmesh.protocol.a2a.AgentIdentity;
import org.apache.eventmesh.protocol.a2a.model.AgentCard;
import org.apache.eventmesh.runtime.cluster.InMemoryMetaStore;
import org.apache.eventmesh.runtime.cluster.MetaListener;

import java.util.List;
import java.util.Map;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicLong;

import org.junit.jupiter.api.Test;

/**
 * Issue #5340 D2a: MetaAgentCardRegistry unit tests. Verifies that:
 * <ol>
 *   <li>register / get / remove are wired through Meta;</li>
 *   <li>the registry survives a "restart" (re-open over the same Meta);</li>
 *   <li>two instances sharing the same Meta see each other's writes via watch;</li>
 *   <li>malformed JSON in Meta is logged and ignored (no cache corruption).</li>
 * </ol>
 */
class MetaAgentCardRegistryTest {

    private static AgentCard sampleCard(String name) {
        return AgentCard.builder()
            .name(name)
            .description("sample agent: " + name)
            .version("1.0")
            .build();
    }

    @Test
    void registerAndLookupArePersistedToMeta() {
        InMemoryMetaStore meta = new InMemoryMetaStore();
        MetaAgentCardRegistry reg = new MetaAgentCardRegistry(meta);
        AgentIdentity id = new AgentIdentity("org-1", "unit-1", "agent-A");
        reg.registerCard(id, sampleCard("agent-A"));
        assertTrue(reg.isAgentRegistered("agent-A"));
        AgentCard got = reg.getCard("agent-A");
        assertNotNull(got);
        assertEquals("agent-A", got.getName());
        // The raw Meta value is a JSON object containing the card's fields.
        String raw = meta.get("/em/agent-cards/agent-A");
        assertNotNull(raw);
        assertTrue(raw.contains("\"name\":\"agent-A\""),
            "Meta value is the JSON-serialized AgentCard: " + raw);
    }

    @Test
    void registrySurvivesWrapperRestart() {
        InMemoryMetaStore meta = new InMemoryMetaStore();
        MetaAgentCardRegistry first = new MetaAgentCardRegistry(meta);
        first.registerCard(new AgentIdentity("org-1", "unit-1", "agent-A"),
            sampleCard("agent-A"));
        first.registerCard(new AgentIdentity("org-1", "unit-1", "agent-B"),
            sampleCard("agent-B"));
        // The runtime restarts; the registry wrapper is re-opened over the same Meta.
        MetaAgentCardRegistry second = new MetaAgentCardRegistry(meta);
        assertTrue(second.isAgentRegistered("agent-A"));
        assertTrue(second.isAgentRegistered("agent-B"));
        assertEquals("agent-A", second.getCard("agent-A").getName());
        assertEquals("agent-B", second.getCard("agent-B").getName());
    }

    @Test
    void twoInstancesShareStateViaMeta() {
        InMemoryMetaStore meta = new InMemoryMetaStore();
        MetaAgentCardRegistry a = new MetaAgentCardRegistry(meta);
        MetaAgentCardRegistry b = new MetaAgentCardRegistry(meta);
        a.registerCard(new AgentIdentity("org-1", "unit-1", "agent-A"),
            sampleCard("agent-A"));
        // b observes a's write via the watch prefix.
        assertTrue(b.isAgentRegistered("agent-A"));
        assertEquals("agent-A", b.getCard("agent-A").getName());
        b.registerCard(new AgentIdentity("org-1", "unit-1", "agent-B"),
            sampleCard("agent-B"));
        assertTrue(a.isAgentRegistered("agent-B"));
        // a removes; b observes.
        assertTrue(a.removeCard(new AgentIdentity("org-1", "unit-1", "agent-A")));
        assertFalse(b.isAgentRegistered("agent-A"));
    }

    @Test
    void replicasSurvivePeerCloseAndLegacyDeletionInEitherOrder() {
        var identity = new AgentIdentity("org", "unit", "echo");
        for (boolean reverse : List.of(false, true)) {
            var meta = new InMemoryMetaStore();
            var first = new MetaAgentCardRegistry(meta);
            var second = new MetaAgentCardRegistry(meta);
            String oldId = java.util.UUID.randomUUID().toString();
            String newId = java.util.UUID.randomUUID().toString();
            first.registerCard(identity, sampleCard("echo"));
            first.registerCard(identity, sampleCard("old"), 3000, oldId);
            second.registerCard(identity, sampleCard("new"), 3000, newId);
            assertTrue(first.removeCard(identity));
            assertTrue(second.removeCard(identity, reverse ? newId : oldId));
            assertFalse(first.heartbeat("echo", 1000, reverse ? newId : oldId));
            assertTrue(first.heartbeat("echo", 1000, reverse ? oldId : newId));
            var restarted = new MetaAgentCardRegistry(meta);
            assertEquals(List.of("echo"), restarted.listAgentIds());
            assertEquals(reverse ? "old" : "new", restarted.getCard("echo").getName());
            assertTrue(restarted.removeCard(identity, reverse ? oldId : newId));
            assertFalse(second.isAgentRegistered("echo"));
        }
    }

    @Test
    void listAgentIdsTracksAddsUpdatesAndRemovals() {
        InMemoryMetaStore meta = new InMemoryMetaStore();
        MetaAgentCardRegistry registry = new MetaAgentCardRegistry(meta);
        AgentIdentity identity = new AgentIdentity("org-1", "unit-1", "agent-A");

        assertTrue(registry.listAgentIds().isEmpty());
        registry.registerCard(identity, sampleCard("agent-A"));
        assertTrue(registry.isAgentRegistered("agent-A"));
        assertEquals(List.of("agent-A"), registry.listAgentIds());

        registry.registerCard(identity, AgentCard.builder().name("agent-A").version("2").build());
        assertEquals("2", registry.getCard("agent-A").getVersion());

        assertTrue(registry.removeCard(identity));
        assertFalse(registry.isAgentRegistered("agent-A"));
        assertNull(registry.getCard("agent-A"));
        assertTrue(registry.listAgentIds().isEmpty());
    }

    @Test
    void missedNotificationsAndReadFailuresRecoverWithoutRestart() {
        var now = new AtomicLong();
        var meta = new InMemoryMetaStore() {
            boolean offline;
            int scans;

            @Override
            public void watch(String prefix, MetaListener listener) {
            }

            @Override
            public Map<String, String> getWithPrefix(String prefix) {
                scans++;
                if (offline) {
                    throw new IllegalStateException("Meta unavailable");
                }
                return super.getWithPrefix(prefix);
            }
        };
        var peer = new MetaAgentCardRegistry(meta, now::get, Runnable::run);
        var writer = new MetaAgentCardRegistry(meta);
        var identity = new AgentIdentity("org", "unit", "agent-A");
        writer.registerCard(identity, sampleCard("agent-A"));
        assertFalse(peer.isAgentRegistered("agent-A"));
        now.set(TimeUnit.SECONDS.toNanos(30));
        assertEquals(List.of("agent-A"), peer.listAgentIds());
        assertNotNull(peer.getCard("agent-A"));
        assertEquals(3, meta.scans);

        meta.offline = true;
        now.set(TimeUnit.SECONDS.toNanos(60));
        assertTrue(peer.isAgentRegistered("agent-A"));
        now.set(TimeUnit.SECONDS.toNanos(150));
        assertFalse(peer.isAgentRegistered("agent-A"));
        assertNull(peer.getCard("agent-A"));
        assertTrue(peer.listAgentIds().isEmpty());
        assertEquals(5, meta.scans);

        meta.offline = false;
        now.set(TimeUnit.SECONDS.toNanos(180));
        assertTrue(peer.isAgentRegistered("agent-A"));
        writer.removeCard(identity);
        now.set(TimeUnit.SECONDS.toNanos(210));
        assertNull(peer.getCard("agent-A"));
    }

    @Test
    void malformedJsonInMetaIsLoggedAndIgnored() {
        InMemoryMetaStore meta = new InMemoryMetaStore();
        // Pre-seed Meta with a malformed value (simulates a peer that wrote garbage).
        meta.put("/em/agent-cards/agent-X", "this is not valid JSON");
        // Construction must not throw; the bad entry is logged + ignored.
        MetaAgentCardRegistry reg = new MetaAgentCardRegistry(meta);
        assertFalse(reg.isAgentRegistered("agent-X"),
            "malformed JSON does not produce a cache entry");
        assertNull(reg.getCard("agent-X"));
        // After the malformed value, legitimate register still works.
        reg.registerCard(new AgentIdentity("org-1", "unit-1", "agent-Y"),
            sampleCard("agent-Y"));
        assertTrue(reg.isAgentRegistered("agent-Y"));
    }

    @Test
    void nullArgumentsAreRejected() {
        InMemoryMetaStore meta = new InMemoryMetaStore();
        MetaAgentCardRegistry reg = new MetaAgentCardRegistry(meta);
        assertThrows(IllegalArgumentException.class,
            () -> reg.registerCard(null, sampleCard("x")));
        assertThrows(IllegalArgumentException.class,
            () -> reg.registerCard(new AgentIdentity("o", "u", "a"), null));
        assertThrows(IllegalArgumentException.class,
            () -> reg.registerCard(
                new AgentIdentity(null, null, null), sampleCard("x")));
    }
}
