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

package org.apache.eventmesh.storage.memory;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.apache.eventmesh.common.wire.EventMeshFrame;

import java.util.List;
import java.util.Map;
import java.util.Properties;

import org.junit.jupiter.api.Test;

/**
 * Issue #5450: the in-memory storage plugin must not retain every published event forever.
 * Covers the per-topic cap, the global cap, TTL eviction, stable logical offsets across
 * eviction, pending-ACK bounding and topic cleanup.
 */
class MemoryMeshStoragePluginRetentionTest {

    private static EventMeshFrame frame(String id) {
        return EventMeshFrame.event(Map.of("id", id, "source", "test", "type", "t"), id.getBytes());
    }

    private static MemoryMeshStoragePlugin plugin(int perTopic, int total, long ttlMs) {
        final MemoryMeshStoragePlugin plugin = new MemoryMeshStoragePlugin();
        final Properties props = new Properties();
        props.setProperty("inmem.maxEventsPerTopic", String.valueOf(perTopic));
        props.setProperty("inmem.maxTotalEvents", String.valueOf(total));
        props.setProperty("inmem.ttlMs", String.valueOf(ttlMs));
        plugin.init(props);
        plugin.start();
        return plugin;
    }

    @Test
    void perTopicCapEvictsTheOldestFrames() {
        final MemoryMeshStoragePlugin plugin = plugin(3, 1000, 0);
        for (int i = 0; i < 10; i++) {
            plugin.send("t", frame("e-" + i), null);
        }

        assertEquals(3, plugin.retainedEventCount(), "only the cap may be retained");
        assertEquals(7, plugin.evictedEventCount(), "the oldest frames must be evicted");
        assertEquals(10L, plugin.endOffset("t", 0),
            "the logical end offset must keep growing across eviction");
    }

    @Test
    void logicalOffsetsStayStableAcrossEviction() {
        MemoryMeshStoragePlugin plugin = plugin(3, 1000, 0);
        for (int i = 0; i < 10; i++) {
            plugin.send("t", frame("e-" + i), null);
        }

        // Offset 8 is still retained and must return exactly e-8 and e-9.
        List<EventMeshFrame> atEight = plugin.poll("t", 0, 8L, 10, 0L);
        assertEquals(2, atEight.size());
        assertEquals("e-8", atEight.get(0).attributes().get("id"));
        assertEquals("e-9", atEight.get(1).attributes().get("id"));

        // An offset below the base is clamped to the oldest retained frame rather than lost.
        List<EventMeshFrame> belowBase = plugin.poll("t", 0, 0L, 10, 0L);
        assertEquals(3, belowBase.size(), "a read below the base offset is clamped, not empty");
        assertEquals("e-7", belowBase.get(0).attributes().get("id"));
    }

    @Test
    void cursorResumesAcrossEviction() {
        MemoryMeshStoragePlugin plugin = plugin(5, 1000, 0);
        for (int i = 0; i < 5; i++) {
            plugin.send("t", frame("e-" + i), null);
        }
        assertEquals(5, plugin.poll("t", 0, -1L, 10, 0L).size(), "the cursor starts at the head");

        for (int i = 5; i < 8; i++) {
            plugin.send("t", frame("e-" + i), null);
        }
        // Self-resume must continue past the evicted head, not restart from it.
        List<EventMeshFrame> resumed = plugin.poll("t", 0, -1L, 10, 0L);
        assertEquals(3, resumed.size());
        assertEquals("e-5", resumed.get(0).attributes().get("id"));
    }

    @Test
    void alignPullOffsetRewindsToARetainedOffset() {
        MemoryMeshStoragePlugin plugin = plugin(5, 1000, 0);
        for (int i = 0; i < 8; i++) {
            plugin.send("t", frame("e-" + i), null);
        }
        assertTrue(plugin.alignPullOffset("t", 0, 6L));
        List<EventMeshFrame> redelivered = plugin.poll("t", 0, -1L, 10, 0L);
        assertEquals(2, redelivered.size(), "redelivery must restart at the acked offset");
        assertEquals("e-6", redelivered.get(0).attributes().get("id"));
    }

    @Test
    void globalCapEvictsFromTheLargestLog() {
        MemoryMeshStoragePlugin plugin = plugin(1000, 10, 0);
        for (int i = 0; i < 8; i++) {
            plugin.send("hot", frame("h-" + i), null);
        }
        for (int i = 0; i < 5; i++) {
            plugin.send("cold", frame("c-" + i), null);
        }

        assertTrue(plugin.retainedEventCount() <= 10,
            "the global cap must hold, retained=" + plugin.retainedEventCount());
        assertTrue(plugin.evictedEventCount() >= 3, "the overflow must be evicted");
        // The hot topic is the largest, so it gives up frames first and the cold topic survives.
        assertEquals(5, plugin.debugTopics().get("cold").size(),
            "the largest log must be evicted first");
    }

    @Test
    void ttlEvictsExpiredFrames() throws Exception {
        MemoryMeshStoragePlugin plugin = plugin(1000, 1000, 30L);
        plugin.send("t", frame("old"), null);
        Thread.sleep(60L);
        plugin.send("t", frame("new"), null);

        assertEquals(1, plugin.retainedEventCount(), "the expired frame must be evicted");
        assertEquals("new", plugin.debugTopics().get("t").get(0).attributes().get("id"));
        assertEquals(1, plugin.evictedEventCount());
    }

    @Test
    void pendingAcksAreBounded() {
        MemoryMeshStoragePlugin plugin = new MemoryMeshStoragePlugin();
        Properties props = new Properties();
        props.setProperty("inmem.maxPendingAcks", "5");
        plugin.init(props);
        plugin.start();

        for (int i = 0; i < 50; i++) {
            plugin.sendLite("parent", "lite", frame("e-" + i), null);
        }
        assertEquals(5, plugin.pendingAckCount(), "retained POP ACK callbacks must be bounded");
    }

    @Test
    void removeTopicDropsEveryDerivedEntry() {
        MemoryMeshStoragePlugin plugin = plugin(1000, 1000, 0);
        plugin.assignPartitions("t", List.of(0, 1));
        plugin.commitOffset("t", 0, 42L);
        plugin.poll("t", 0, 0L, 10, 0L);
        plugin.send("t", frame("e"), null);
        plugin.createLiteTopic("t", "lite");
        plugin.sendLite("t", "lite", frame("l"), null);

        assertTrue(plugin.removeTopic("t"));
        assertEquals(-1L, plugin.endOffset("t", 0), "the topic must be gone");
        assertEquals(-1, plugin.partitionCount("t"), "the partition assignment must be gone");
        assertEquals(0, plugin.retainedEventCount(), "no frame may survive");
        assertFalse(plugin.removeTopic("t"), "removing twice is a no-op");
    }

    @Test
    void shutdownReleasesEverything() {
        MemoryMeshStoragePlugin plugin = plugin(1000, 1000, 0);
        plugin.send("t", frame("e"), null);
        plugin.sendLite("p", "l", frame("e"), null);

        plugin.shutdown();

        assertEquals(0, plugin.retainedEventCount(), "shutdown must release retained frames");
        assertEquals(0, plugin.pendingAckCount(), "shutdown must release pending ACK callbacks");
        assertTrue(plugin.isClosed());
    }
}
