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
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.apache.eventmesh.runtime.cluster.InMemoryMetaStore;
import org.apache.eventmesh.runtime.state.TaskStore.Status;
import org.apache.eventmesh.runtime.state.TaskStore.TaskRecord;

import java.nio.charset.StandardCharsets;
import java.util.Base64;
import java.util.List;
import java.util.concurrent.atomic.AtomicLong;

import org.junit.jupiter.api.Test;

/**
 * Sub-PR C: contract test for the production {@link MetaBackedTaskStore}. The shared
 * interface contract is asserted by {@link TaskStoreTest}; this test covers the production
 * behaviour: cluster-shared visibility, epoch CAS rejection of stale writers, and the
 * opaque-input round trip (input strings containing the {@code '|'} separator or newlines
 * must survive encode/decode).
 */
class MetaBackedTaskStoreTest {

    @Test
    void legacyRecordsCoexistWithContextAwareTasksAndCanBeUpdated() {
        var meta = new InMemoryMetaStore();
        var store = new MetaBackedTaskStore(meta);
        meta.put(MetaBackedTaskStore.PREFIX + "old", wire("b2xk|YQ==|Yw==|PENDING|31|10|20|aW4=|"));
        meta.put(MetaBackedTaskStore.PREFIX + "done", wire("ZG9uZQ==|YQ==|Yw==|COMPLETED|32|10|20|aW4=|b3V0"));
        store.createTask("new", "a", "c", "input", "context");
        assertEquals(3, store.listByClient("c", null).size());
        assertEquals(3, store.listByAgent("a", null).size());
        assertEquals("context", store.getTask("new").contextId);
        assertEquals("out", store.getTask("done").output);
        TaskRecord pending = store.getTask("old");
        assertNull(pending.contextId);
        assertNull(pending.output);
        assertEquals("in", pending.input);
        assertFalse(store.updateStatus("old", 30, Status.COMPLETED, "stale"));
        assertTrue(store.updateStatus("old", 31, Status.COMPLETED, "result"));
        assertEquals("result", store.getTask("old").output);
        assertNull(store.getTask("old").contextId);
    }

    @Test
    void malformedOrUnsupportedTaskRecordsAreStillRejected() {
        var meta = new InMemoryMetaStore();
        var store = new MetaBackedTaskStore(meta);
        String eightFields = "b2xk|YQ==|Yw==|PENDING|31|10|20|aW4=";
        for (String value : List.of(wire(eightFields), wire(eightFields + "|||"), "v2|unknown")) {
            meta.put(MetaBackedTaskStore.PREFIX + "old", value);
            assertThrows(IllegalStateException.class, () -> store.getTask("old"));
        }
    }

    private static String wire(String payload) {
        return "v1|" + Base64.getEncoder().encodeToString(payload.getBytes(StandardCharsets.UTF_8));
    }

    @Test
    void createThenGetRoundTrips() {
        TaskStore store = new MetaBackedTaskStore(new InMemoryMetaStore());
        TaskRecord t = store.createTask("task-1", "agent-A", "client-C", "{\"prompt\":\"hi\"}");
        assertNotNull(t);
        assertEquals("task-1", t.taskId);
        assertEquals(Status.PENDING, t.status);
        TaskRecord back = store.getTask("task-1");
        assertNotNull(back);
        assertEquals(Status.PENDING, back.status);
        assertEquals(t.taskEpoch, back.taskEpoch);
    }

    @Test
    void storesWithIdenticalClocksCannotWriteToRecreatedTasks() {
        var meta = new InMemoryMetaStore();
        var first = new MetaBackedTaskStore(meta, () -> 100L);
        var peer = new MetaBackedTaskStore(meta, () -> 100L);
        var original = first.createTask("reuse", "agent", "one", "input");
        assertTrue(meta.delete(MetaBackedTaskStore.PREFIX + "reuse"));
        var replacement = peer.createTask("reuse", "agent", "two", "other");
        assertFalse(first.updateStatus("reuse", original.taskEpoch, Status.COMPLETED, "old"));
        assertTrue(peer.updateStatus("reuse", replacement.taskEpoch, Status.COMPLETED, "new"));
    }

    @Test
    void expiredLeaseCanOnlyBeClaimedOnceAndFencesEarlierWriter() throws Exception {
        var meta = new InMemoryMetaStore();
        var now = new java.util.concurrent.atomic.AtomicLong(100L);
        var first = new MetaBackedTaskStore(meta, now::get, 300L);
        var peer = new MetaBackedTaskStore(meta, now::get, 300L);
        var other = new MetaBackedTaskStore(meta, now::get, 300L);
        final var original = first.createTask("shared", "agent", "route", "input", "context", 1200L);
        assertTrue(peer.refreshLeases().isEmpty());
        now.set(300L);
        assertEquals(1, first.refreshLeases().size());
        now.set(500L);
        assertTrue(peer.refreshLeases().isEmpty());
        now.set(600L);
        assertFalse(first.updateStatus("shared", original.taskEpoch, Status.COMPLETED, "late"));
        try (var pool = java.util.concurrent.Executors.newVirtualThreadPerTaskExecutor()) {
            var left = pool.submit(peer::refreshLeases);
            var right = pool.submit(other::refreshLeases);
            var leases = new java.util.ArrayList<>(left.get());
            leases.addAll(right.get());
            assertEquals(1, leases.size());
            assertEquals(1300L, leases.getFirst().deadline());
        }
        assertFalse(first.updateStatus("shared", original.taskEpoch, Status.FAILED, "old"));
        assertTrue(peer.updateStatus("shared", original.taskEpoch, Status.COMPLETED, "reply")
            ^ other.updateStatus("shared", original.taskEpoch, Status.COMPLETED, "reply"));
        assertEquals("context", first.getTask("shared").contextId);
        assertTrue(first.refreshLeases().isEmpty());
    }

    @Test
    void duplicateCreateReturnsNull() {
        TaskStore store = new MetaBackedTaskStore(new InMemoryMetaStore());
        assertNotNull(store.createTask("task-1", "a", "c", "{}"));
        assertNull(store.createTask("task-1", "a", "c", "{}"),
            "duplicate taskId must not overwrite the existing record");
    }

    @Test
    void updateStatusWithMatchingEpochSucceeds() {
        TaskStore store = new MetaBackedTaskStore(new InMemoryMetaStore());
        TaskRecord t = store.createTask("task-1", "a", "c", "{}");
        assertTrue(store.updateStatus("task-1", t.taskEpoch, Status.RUNNING, null));
        assertEquals(Status.RUNNING, store.getTask("task-1").status);
        assertTrue(store.updateStatus("task-1", t.taskEpoch, Status.COMPLETED, "{\"ok\":true}"));
        TaskRecord done = store.getTask("task-1");
        assertEquals(Status.COMPLETED, done.status);
        assertEquals("{\"ok\":true}", done.output);
    }

    @Test
    void updateStatusWithStaleEpochIsRejected() {
        TaskStore store = new MetaBackedTaskStore(new InMemoryMetaStore());
        TaskRecord t = store.createTask("task-1", "a", "c", "{}");
        store.updateStatus("task-1", t.taskEpoch, Status.RUNNING, null);
        // A different epoch (simulating a stale writer) must be rejected.
        assertFalse(store.updateStatus("task-1", t.taskEpoch + 7L, Status.COMPLETED, "{}"));
        assertEquals(Status.RUNNING, store.getTask("task-1").status);
    }

    @Test
    void terminalStatusesCannotBeRegressedOrResurrected() {
        assertTerminalTransitions(new MetaBackedTaskStore(new InMemoryMetaStore()));
    }

    static void assertTerminalTransitions(TaskStore store) {
        for (Status terminal : List.of(Status.COMPLETED, Status.FAILED, Status.CANCELED)) {
            TaskRecord task = store.createTask(terminal.name(), "agent", "client", "input");
            assertTrue(store.updateStatus(task.taskId, task.taskEpoch, terminal, "original"));
            for (Status next : Status.values()) {
                if (terminal != Status.CANCELED || next != Status.CANCELED) {
                    assertFalse(store.updateStatus(task.taskId, task.taskEpoch, next, "late"));
                }
            }
            assertEquals(terminal, store.getTask(task.taskId).status);
            assertEquals("original", store.getTask(task.taskId).output);
        }
    }

    @Test
    void cancellationBetweenReadAndCasWinsOverCompletion() {
        class RacingMetaStore extends InMemoryMetaStore {
            private Runnable afterRead;

            @Override
            public String get(String key) {
                String snapshot = super.get(key);
                Runnable action = afterRead;
                if (action != null) {
                    afterRead = null;
                    action.run();
                }
                return snapshot;
            }
        }

        var shared = new RacingMetaStore();
        var writer = new MetaBackedTaskStore(shared);
        var peer = new MetaBackedTaskStore(shared);
        TaskRecord task = writer.createTask("race", "agent", "client", "input");
        shared.afterRead = () -> assertTrue(peer.updateStatus(task.taskId, task.taskEpoch, Status.CANCELED, null));
        assertFalse(writer.updateStatus(task.taskId, task.taskEpoch, Status.COMPLETED, "late"));
        assertEquals(Status.CANCELED, writer.getTask(task.taskId).status);
    }

    @Test
    void clusterSharedTwoInstancesSeeSameTask() {
        InMemoryMetaStore meta = new InMemoryMetaStore();
        TaskStore a = new MetaBackedTaskStore(meta);
        TaskStore b = new MetaBackedTaskStore(meta);
        TaskRecord t = a.createTask("task-1", "a", "c", "{}");
        // Instance B reads the record through its own getTask
        TaskRecord taskB = b.getTask("task-1");
        assertNotNull(taskB);
        assertEquals(t.taskEpoch, taskB.taskEpoch);
    }

    @Test
    void listByAgentFiltersByAgentAndStatus() {
        TaskStore store = new MetaBackedTaskStore(new InMemoryMetaStore());
        TaskRecord a1 = store.createTask("a-1", "agent-A", "c", "{}");
        store.createTask("a-2", "agent-A", "c", "{}");
        store.createTask("b-1", "agent-B", "c", "{}");
        store.updateStatus("a-1", a1.taskEpoch, Status.RUNNING, null);
        assertEquals(2, store.listByAgent("agent-A", null).size());
        assertEquals(1, store.listByAgent("agent-A", Status.RUNNING).size());
        assertEquals(1, store.listByAgent("agent-A", Status.PENDING).size());
        assertEquals(1, store.listByAgent("agent-B", null).size());
    }

    @Test
    void expireStaleRemovesOldRecords() {
        // Injected clock: no wall-clock sleep, so this cannot race a slow runner. The old
        // version slept 30ms and then expired everything older than 1ms — under load the
        // updateStatus below could land more than 1ms before expireStale, which removed
        // "new" too and failed on macOS.
        AtomicLong now = new AtomicLong(1_000_000L);
        TaskStore store = new MetaBackedTaskStore(new InMemoryMetaStore(), now::get);

        store.createTask("old", "a", "c", "{}");
        store.createTask("new", "a", "c", "{}");

        // "old" stays at t0; "new" is refreshed well after the expiry window opens.
        now.addAndGet(30_000L);
        store.updateStatus("new", store.getTask("new").taskEpoch, Status.RUNNING, null);

        // Window 10s: "old" is 30s old, "new" is 0s old.
        List<String> expired = store.expireStale(10_000L);
        assertEquals(1, expired.size());
        assertEquals("old", expired.get(0));
        assertNull(store.getTask("old"));
        assertNotNull(store.getTask("new"));
    }

    @Test
    void terminalSweepPreservesANewGenerationWithTheSameId() {
        var shared = new InMemoryMetaStore() {
            @Override
            public boolean deleteIfValue(String key, String expected) {
                assertTrue(delete(key));
                var peer = new MetaBackedTaskStore(this);
                assertNotNull(peer.createTask("race", "agent", "client", "replacement"));
                return super.deleteIfValue(key, expected);
            }
        };
        var store = new MetaBackedTaskStore(shared);
        var task = store.createTask("race", "agent", "client", "original");
        assertTrue(store.updateStatus("race", task.taskEpoch, Status.COMPLETED, "done"));
        assertTrue(store.expireTerminal(-60_000).isEmpty());
        assertEquals("replacement", store.getTask("race").input);
    }

    @Test
    void reaperDoesNotDeleteAnUpdateAfterTheScan() {
        class RacingMetaStore extends InMemoryMetaStore {
            private Runnable afterScan;

            @Override
            public java.util.Map<String, String> getWithPrefix(String prefix) {
                var snapshot = super.getWithPrefix(prefix);
                if (afterScan != null) {
                    Runnable update = afterScan;
                    afterScan = null;
                    update.run();
                }
                return snapshot;
            }
        }

        var shared = new RacingMetaStore();
        AtomicLong clock = new AtomicLong(1000);
        var reaper = new MetaBackedTaskStore(shared, clock::get);
        var writer = new MetaBackedTaskStore(shared, clock::get);
        TaskRecord task = writer.createTask("race", "agent", "client", "input");
        clock.addAndGet(2000);
        shared.afterScan = () -> assertTrue(writer.updateStatus("race", task.taskEpoch, Status.RUNNING, "fresh"));
        assertTrue(reaper.expireStale(1000).isEmpty());
        assertEquals("fresh", writer.getTask("race").output);
        clock.addAndGet(2000);
        assertEquals(List.of("race"), reaper.expireStale(1000));
        assertTrue(reaper.expireStale(1000).isEmpty());
        assertNotNull(writer.createTask("race", "agent", "client", "new"));
        assertFalse(writer.updateStatus("race", task.taskEpoch, Status.COMPLETED, "old"));
    }

    @Test
    void expireStaleKeepsRecordsUpdatedInsideTheWindow() {
        // The boundary the sleep-based version could not test reliably: a record refreshed
        // inside the window survives even when its creation is far older.
        AtomicLong now = new AtomicLong(1_000_000L);
        TaskStore store = new MetaBackedTaskStore(new InMemoryMetaStore(), now::get);
        store.createTask("t", "a", "c", "{}");

        now.addAndGet(60_000L);
        store.updateStatus("t", store.getTask("t").taskEpoch, Status.RUNNING, null);

        assertEquals(0, store.expireStale(10_000L).size(), "refreshed inside the window must survive");
        assertNotNull(store.getTask("t"));

        now.addAndGet(60_000L);
        assertEquals(1, store.expireStale(10_000L).size(), "stale after the window passes");
        assertNull(store.getTask("t"));
    }

    @Test
    void opaqueInputWithPipeAndNewlineRoundTrips() {
        TaskStore store = new MetaBackedTaskStore(new InMemoryMetaStore());
        String weird = "{\"a\":\"b|c\\nd\"}";
        TaskRecord t = store.createTask("task-1", "a", "c", weird);
        assertEquals(weird, store.getTask("task-1").input);
        assertTrue(store.updateStatus("task-1", t.taskEpoch, Status.COMPLETED, weird));
        assertEquals(weird, store.getTask("task-1").output);
    }
}
