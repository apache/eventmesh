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

package org.apache.eventmesh.runtime.state;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.apache.eventmesh.runtime.state.TaskStore.Status;
import org.apache.eventmesh.runtime.state.TaskStore.TaskRecord;

import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.List;
import java.util.concurrent.CyclicBarrier;
import java.util.concurrent.Executors;
import java.util.concurrent.TimeUnit;

import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;

/**
 * Issue #5405: local durable {@link RocksDBTaskStore} — CRUD round-trip, epoch CAS rejection,
 * duplicate-id rejection, contextId persistence, expiry sweep and cross-restart durability
 * (a fresh store instance on the same dir sees earlier writes).
 */
class RocksDBTaskStoreTest {

    private Path dir;
    private RocksDBTaskStore store;

    @BeforeEach
    void setUp() throws Exception {
        dir = Files.createTempDirectory("a2a-rocks-test");
        store = new RocksDBTaskStore(dir.toString());
    }

    @AfterEach
    void tearDown() {
        if (store != null) {
            store.close();
        }
    }

    @Test
    void createGetRoundTripWithOpaquePayload() {
        TaskRecord rec = store.createTask("t-1", "agent-A", "client-X",
            "café | pipe\nnewline");
        assertNotNull(rec);
        assertEquals(Status.PENDING, rec.status);

        TaskRecord loaded = store.getTask("t-1");
        assertNotNull(loaded);
        assertEquals("agent-A", loaded.agentId);
        assertEquals("client-X", loaded.clientId);
        assertEquals("café | pipe\nnewline", loaded.input);
        assertNull(loaded.output);
    }

    @Test
    void concurrentCreatesAndConflictingTerminalWritesHaveOneWinner() throws Exception {
        var barrier = new CyclicBarrier(2);
        try (var worker = Executors.newSingleThreadExecutor()) {
            for (int index = 0; index < 40; index++) {
                String id = "race-" + index;
                var first = worker.submit(() -> {
                    barrier.await(5, TimeUnit.SECONDS);
                    return store.createTask(id, "agent", "gateway", "one");
                });
                barrier.await(5, TimeUnit.SECONDS);
                var second = store.createTask(id, "agent", "gateway", "two");
                var created = first.get(5, TimeUnit.SECONDS);
                assertTrue((created == null) != (second == null));
                long epoch = (created == null ? second : created).taskEpoch;
                var completed = worker.submit(() -> {
                    barrier.await(5, TimeUnit.SECONDS);
                    return store.updateStatus(id, epoch, Status.COMPLETED, "reply");
                });
                barrier.await(5, TimeUnit.SECONDS);
                boolean cancelled = store.updateStatus(id, epoch, Status.CANCELED, null);
                assertEquals(!cancelled, completed.get(5, TimeUnit.SECONDS));
                assertEquals(cancelled ? Status.CANCELED : Status.COMPLETED, store.getTask(id).status);
            }
        }
    }

    @Test
    void staleDeletionCannotEraseAnUpdatedOrRecreatedTask() {
        var original = store.createTask("race", "agent", "client", "original");
        byte[] observed = RocksDBTaskStore.encode(original).getBytes(StandardCharsets.UTF_8);
        assertTrue(store.updateStatus("race", original.taskEpoch, Status.RUNNING, "progress"));
        assertFalse(store.deleteIfUnchanged("race", observed));
        var fresh = RocksDBTaskStore.encode(store.getTask("race")).getBytes(StandardCharsets.UTF_8);
        assertTrue(store.deleteIfUnchanged("race", fresh));
        assertNotNull(store.createTask("race", "agent", "client", "replacement"));
        assertFalse(store.deleteIfUnchanged("race", fresh));
        assertEquals("replacement", store.getTask("race").input);
    }

    @Test
    void duplicateTaskIdReturnsNull() {
        assertNotNull(store.createTask("dup", "a", "c", "{}"));
        assertNull(store.createTask("dup", "a", "c", "{}"));
    }

    @Test
    void updateStatusRejectsStaleEpoch() {
        TaskRecord rec = store.createTask("t-2", "a", "c", "{}");
        assertNotNull(rec);
        assertTrue(store.updateStatus("t-2", rec.taskEpoch, Status.RUNNING, null));
        // stale epoch (the record was written with rec.taskEpoch, now the same epoch but a
        // different status is fine — CAS is on epoch, not value) — a WRONG epoch must fail:
        assertNull(store.getTask("nonexistent"));
        org.junit.jupiter.api.Assertions.assertFalse(
            store.updateStatus("t-2", rec.taskEpoch + 1, Status.COMPLETED, "out"));
        // correct epoch completes and stores output
        assertTrue(store.updateStatus("t-2", rec.taskEpoch, Status.COMPLETED, "out"));
        assertEquals(Status.COMPLETED, store.getTask("t-2").status);
        assertEquals("out", store.getTask("t-2").output);
    }

    @Test
    void terminalStatusesCannotBeRegressedOrResurrected() {
        MetaBackedTaskStoreTest.assertTerminalTransitions(store);
    }

    @Test
    void contextIdPersistedAndSurvivesStatusUpdate() {
        TaskRecord rec = store.createTask("t-ctx", "a", "c", "{}", "conv-42");
        assertNotNull(rec);
        assertEquals("conv-42", store.getTask("t-ctx").contextId);
        assertTrue(store.updateStatus("t-ctx", rec.taskEpoch, Status.COMPLETED, "done"));
        assertEquals("conv-42", store.getTask("t-ctx").contextId);
    }

    @Test
    void expireStaleRemovesOnlyOldTasks() throws Exception {
        TaskRecord old = store.createTask("old-1", "agent-A", "c", "{}");
        store.createTask("new-1", "agent-B", "c", "{}");
        // age the first record by rewiring updatedAt through a direct re-create after closing? —
        // simpler: create, then sleep the clock forward virtually is not possible; use a large
        // TTL=0-equivalent: expireStale(-1) evicts updatedAt < now+1s => everything created now
        // has updatedAt ~now, so a NEGATIVE olderThanMs (deadline = now + |x|) evicts all.
        List<String> expired = store.expireStale(-60_000L);
        assertTrue(expired.contains("old-1"));
        assertTrue(expired.contains("new-1"));
        assertNull(store.getTask("old-1"));
        // positive TTL keeps fresh records
        TaskRecord fresh = store.createTask("fresh-2", "agent-C", "c", "{}");
        assertEquals(0, store.expireStale(60_000L).size());
        assertNotNull(store.getTask("fresh-2"));
    }

    @Test
    void listByAgentFiltersByStatus() {
        TaskRecord a1 = store.createTask("l-1", "agent-A", "c", "{}");
        store.createTask("l-2", "agent-A", "c", "{}");
        store.createTask("l-3", "agent-B", "c", "{}");
        store.updateStatus("l-1", a1.taskEpoch, Status.COMPLETED, "x");

        assertEquals(2, store.listByAgent("agent-A", null).size());
        assertEquals(1, store.listByAgent("agent-A", Status.COMPLETED).size());
        assertEquals(1, store.listByAgent("agent-B", null).size());
    }

    @Test
    void stateSurvivesReopen() {
        TaskRecord rec = store.createTask("persist-1", "a", "c", "payload", "conv-9");
        store.updateStatus("persist-1", rec.taskEpoch, Status.COMPLETED, "result");
        store.flush();
        store.close();

        RocksDBTaskStore reopened = new RocksDBTaskStore(dir.toString());
        try {
            TaskRecord loaded = reopened.getTask("persist-1");
            assertNotNull(loaded);
            assertEquals(Status.COMPLETED, loaded.status);
            assertEquals("result", loaded.output);
            assertEquals("conv-9", loaded.contextId);
        } finally {
            reopened.close();
        }
    }
}
