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
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.apache.eventmesh.common.wire.EventMeshFrame;

import java.util.List;
import java.util.Map;
import java.util.Properties;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import java.util.concurrent.TimeUnit;

import org.junit.jupiter.api.Test;

/**
 * #5690: the memory lite pull cursor is per (parent, lite) and pullLite honours its timeout.
 */
class MemoryMeshStoragePluginLiteTest {

    private static EventMeshFrame frame(String id) {
        return EventMeshFrame.event(Map.of("id", id, "source", "test", "type", "t"), id.getBytes());
    }

    private static MemoryMeshStoragePlugin plugin() {
        MemoryMeshStoragePlugin plugin = new MemoryMeshStoragePlugin();
        plugin.init(new Properties());
        plugin.start();
        return plugin;
    }

    @Test
    void liteCursorsAreIsolatedPerLiteTopic() {
        MemoryMeshStoragePlugin plugin = plugin();
        try {
            plugin.createLiteTopic("p", "a", 1);
            plugin.createLiteTopic("p", "b", 1);
            plugin.sendLite("p", "a", frame("a1"), null);
            plugin.sendLite("p", "b", frame("b1"), null);

            assertEquals(1, plugin.pullLite("p", "a", 10, 0L).size());
            assertEquals(1, plugin.pullLite("p", "b", 10, 0L).size(), "b's frame must not be skipped");
            assertEquals(0, plugin.pullLite("p", "a", 10, 0L).size());

            plugin.sendLite("p", "b", frame("b2"), null);
            List<EventMeshFrame> next = plugin.pullLite("p", "b", 10, 0L);
            assertEquals(1, next.size());
            assertEquals("b2", next.get(0).attributes().get("id"));
        } finally {
            plugin.shutdown();
        }
    }

    @Test
    void pullLiteWaitsForTimeoutWhenEmpty() {
        MemoryMeshStoragePlugin plugin = plugin();
        try {
            long start = System.nanoTime();
            List<EventMeshFrame> out = plugin.pullLite("p", "empty", 10, 200L);
            long elapsedMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - start);

            assertTrue(out.isEmpty());
            assertTrue(elapsedMs >= 150L, "empty pullLite must wait for timeoutMs, took " + elapsedMs + "ms");
        } finally {
            plugin.shutdown();
        }
    }

    @Test
    void pullLiteWakesWhenFrameArrives() throws Exception {
        MemoryMeshStoragePlugin plugin = plugin();
        ExecutorService executor = Executors.newSingleThreadExecutor();
        try {
            Future<List<EventMeshFrame>> pending = executor.submit(() -> plugin.pullLite("p", "wait", 10, 2_000L));
            Thread.sleep(100L);
            plugin.sendLite("p", "wait", frame("w1"), null);

            List<EventMeshFrame> out = pending.get(1, TimeUnit.SECONDS);
            assertEquals(1, out.size());
            assertEquals("w1", out.get(0).attributes().get("id"));
        } finally {
            executor.shutdownNow();
            plugin.shutdown();
        }
    }

    @Test
    void removeTopicResetsLiteCursor() {
        MemoryMeshStoragePlugin plugin = plugin();
        try {
            plugin.createLiteTopic("t", "lite", 1);
            plugin.sendLite("t", "lite", frame("e1"), null);
            assertEquals(1, plugin.pullLite("t", "lite", 10, 0L).size());

            plugin.removeTopic("t");
            plugin.createLiteTopic("t", "lite", 1);
            plugin.sendLite("t", "lite", frame("e2"), null);

            List<EventMeshFrame> out = plugin.pullLite("t", "lite", 10, 0L);
            assertEquals(1, out.size(), "cursor must be dropped with the topic");
            assertEquals("e2", out.get(0).attributes().get("id"));
        } finally {
            plugin.shutdown();
        }
    }
}
