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

package org.apache.eventmesh.runtime.controlplane;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.apache.eventmesh.runtime.cluster.ClusterMembership;
import org.apache.eventmesh.runtime.cluster.ClusterSub;
import org.apache.eventmesh.runtime.cluster.ClusterSubscriptionStore;
import org.apache.eventmesh.runtime.cluster.MetaStore;
import org.apache.eventmesh.runtime.cluster.MetaStoreUnavailableException;
import org.apache.eventmesh.runtime.offset.MetaBackedConnectorOffsetBackend;
import org.apache.eventmesh.runtime.session.SessionRegistry;
import org.apache.eventmesh.runtime.state.MetaBackedDeadLetterStore;
import org.apache.eventmesh.runtime.state.MetaBackedTaskStore;
import org.apache.eventmesh.runtime.state.TaskStore.Status;
import org.apache.eventmesh.runtime.state.TaskStore.TaskRecord;
import org.apache.eventmesh.runtime.subscription.DistributionMode;

import java.util.ArrayList;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CopyOnWriteArrayList;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import java.util.concurrent.atomic.AtomicLong;

import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.function.Executable;

/**
 * Backend-independent semantic contract for {@link ControlPlaneStore} (issue #5708).
 *
 * <p>Every test runs against both {@code InMemoryMetaStore} and {@code NacosMetaStore} through the
 * same fixture abstraction. The Nacos fixture is an independent client talking to a shared fake
 * backend, including its duplicate absent-key insert behaviour and paginated server-side search.</p>
 */
abstract class AbstractControlPlaneContractTest {

    interface Faults {

        void failReads(boolean fail);

        void failWrites(boolean fail);

        void failWatch(boolean fail);
    }

    interface Fixture extends AutoCloseable {

        ControlPlaneStore newStore();

        MetaStore newRawMeta();

        AtomicLong clock();

        Faults faults();

        @Override
        void close();
    }

    private Fixture fixture;

    protected abstract Fixture createFixture();

    @BeforeEach
    void create() {
        fixture = createFixture();
    }

    @AfterEach
    void destroy() {
        fixture.close();
    }

    @Test
    void membershipRenewCarriesAddressAndEpochAndLeaseExpires() {
        ControlPlaneStore writer = fixture.newStore();
        final ControlPlaneStore reader = fixture.newStore();

        MembershipLeaseStore.MembershipLease renewed = writer.membership().renew(
            "inst-a", "10.0.0.1:8080", 1_900L);
        assertEquals("inst-a", renewed.instanceId());
        assertEquals("10.0.0.1:8080", renewed.address());
        assertEquals(1_900L, renewed.heartbeatAtMs());
        assertEquals(ControlPlaneEpoch.of(1_900L), renewed.epoch());
        writer.membership().renew("inst-b", "10.0.0.2:8080", 1_000L);

        MembershipLeaseStore.MembershipLease member = reader.membership().lease("inst-a");
        assertNotNull(member);
        assertEquals("inst-a", member.instanceId());
        assertEquals("10.0.0.1:8080", member.address());
        assertEquals(ControlPlaneEpoch.of(1_900L), member.epoch());
        assertNull(reader.membership().lease("missing"));

        List<MembershipLeaseStore.MembershipLease> all = reader.membership().leases();
        assertEquals(2, all.size());
        assertEquals("inst-a", all.get(0).instanceId());
        assertEquals("inst-b", all.get(1).instanceId());

        List<MembershipLeaseStore.MembershipLease> live = reader.membership().liveLeases(2_000L, 200L);
        assertEquals(1, live.size());
        assertEquals("inst-a", live.get(0).instanceId());

        assertTrue(writer.membership().leave("inst-a"));
        assertFalse(writer.membership().leave("inst-a"));
        assertNull(reader.membership().lease("inst-a"));
    }

    @Test
    void assignmentCompareAndSetHasOneWinnerAcrossInstancesAndIsFenced() throws Exception {
        String topic = "orders/v2";
        ControlPlaneStore reader = fixture.newStore();
        int claimers = 6;
        Map<String, ControlPlaneEpoch> epochs = new HashMap<>();
        List<Future<Boolean>> claims = new ArrayList<>();
        CountDownLatch start = new CountDownLatch(1);
        ExecutorService pool = Executors.newFixedThreadPool(claimers);
        try {
            for (int index = 0; index < claimers; index++) {
                String owner = "owner-" + index;
                ControlPlaneEpoch epoch = new ControlPlaneEpoch(7L, index + 1L);
                epochs.put(owner, epoch);
                AssignmentStore.PartitionAssignment next = new AssignmentStore.PartitionAssignment(
                    topic, 0, owner, epoch);
                ControlPlaneStore store = fixture.newStore();
                claims.add(pool.submit(() -> {
                    start.await();
                    return store.assignments().compareAndSet(topic, 0, null, next);
                }));
            }
            start.countDown();
            int winners = 0;
            for (Future<Boolean> claim : claims) {
                winners += claim.get() ? 1 : 0;
            }
            assertEquals(1, winners);
        } finally {
            pool.shutdownNow();
        }

        AssignmentStore.PartitionAssignment claimed = reader.assignments().assignment(topic, 0);
        assertNotNull(claimed);
        String winner = claimed.ownerInstanceId();
        assertEquals(epochs.get(winner), claimed.epoch());
        AssignmentStore.PartitionAssignment late = new AssignmentStore.PartitionAssignment(
            topic, 0, "late-owner", new ControlPlaneEpoch(99L, 1L));
        assertFalse(reader.assignments().compareAndSet(topic, 0, null, late));
        assertFalse(reader.assignments().release(topic, 0,
            new AssignmentStore.PartitionAssignment(topic, 0, "wrong-owner", claimed.epoch())));
        assertFalse(reader.assignments().release(topic, 0,
            new AssignmentStore.PartitionAssignment(topic, 0, winner, claimed.epoch().nextGeneration())));
        assertTrue(reader.assignments().release(topic, 0, claimed));
        assertNull(reader.assignments().assignment(topic, 0));
        assertFalse(reader.assignments().release(topic, 0, claimed));

        AssignmentStore.PartitionAssignment next = new AssignmentStore.PartitionAssignment(
            topic, 0, "next-owner", new ControlPlaneEpoch(100L, 1L));
        assertTrue(reader.assignments().compareAndSet(topic, 0, null, next));
        assertEquals("next-owner", reader.assignments().assignment(topic, 0).ownerInstanceId());

        claim(reader, "topic-a", 0, "a0", 1L);
        claim(reader, "topic-a", 1, "a1", 1L);
        claim(reader, "topic-a-extra", 0, "extra", 1L);
        claim(reader, "topic-a/child", 0, "child", 1L);
        List<AssignmentStore.PartitionAssignment> assigned = reader.assignments().assignments("topic-a");
        assertEquals(2, assigned.size());
        assertEquals(0, assigned.get(0).partition());
        assertEquals(1, assigned.get(1).partition());
    }

    private static void claim(ControlPlaneStore store, String topic, int partition, String owner, long epoch) {
        AssignmentStore.PartitionAssignment assignment = new AssignmentStore.PartitionAssignment(
            topic, partition, owner, ControlPlaneEpoch.of(epoch));
        assertTrue(store.assignments().compareAndSet(topic, partition, null, assignment));
    }

    @Test
    void taskCreationIsAtomicAndStatusTransitionsAreGenerationFenced() throws Exception {
        fixture.clock().set(1_000L);
        final ControlPlaneStore store = fixture.newStore();
        ControlPlaneStore reader = fixture.newStore();

        TaskLedger.VersionedTask created = reader.tasks().create(
            "task-1", "agent-a", "client-a", "input", "context");
        assertNotNull(created);
        assertEquals(Status.PENDING, created.task().status);
        assertEquals(created.task().taskEpoch, created.epoch().epoch());
        assertEquals(1_000L, created.epoch().generation());
        assertNull(reader.tasks().create("task-1", "agent-a", "client-a", "other", null));

        TaskLedger.VersionedTask read = store.tasks().task("task-1");
        assertNotNull(read);
        assertEquals(created.epoch(), read.epoch());
        assertEquals("input", read.task().input);
        assertEquals("context", read.task().contextId);
        assertNull(store.tasks().task("missing"));

        ControlPlaneEpoch wrongGeneration = new ControlPlaneEpoch(created.epoch().epoch(),
            created.epoch().generation() + 1L);
        assertFalse(store.tasks().transition("task-1", wrongGeneration, Status.RUNNING, null));
        assertFalse(store.tasks().transition("task-1",
            new ControlPlaneEpoch(created.epoch().epoch() + 1L, created.epoch().generation()),
            Status.RUNNING, null));

        assertTrue(store.tasks().transition("task-1", created.epoch(), Status.RUNNING, null));
        TaskLedger.VersionedTask running = store.tasks().task("task-1");
        assertEquals(Status.RUNNING, running.task().status);
        assertEquals(created.epoch().epoch(), running.epoch().epoch());
        assertTrue(running.epoch().isNewerThan(created.epoch()));
        assertFalse(reader.tasks().transition("task-1", created.epoch(), Status.COMPLETED, "stale"));
        assertEquals(1, reader.tasks().tasksForAgent("agent-a", Status.RUNNING).size());
        assertEquals(1, reader.tasks().tasksForClient("client-a", null).size());
        assertTrue(reader.tasks().transition("task-1", running.epoch(), Status.COMPLETED, "done"));
        assertEquals("done", reader.tasks().task("task-1").task().output);
        assertFalse(reader.tasks().transition("task-1",
            reader.tasks().task("task-1").epoch(), Status.RUNNING, null));
        assertEquals(1, reader.tasks().tasksForAgent("agent-a", Status.COMPLETED).size());

        int concurrentCreates = 5;
        CountDownLatch start = new CountDownLatch(1);
        ExecutorService pool = Executors.newFixedThreadPool(concurrentCreates);
        try {
            List<Future<TaskLedger.VersionedTask>> creates = new ArrayList<>();
            for (int index = 0; index < concurrentCreates; index++) {
                ControlPlaneStore contender = fixture.newStore();
                String suffix = Integer.toString(index);
                creates.add(pool.submit(() -> {
                    start.await();
                    return contender.tasks().create("race-task", "agent-a", "client-a", suffix, null);
                }));
            }
            start.countDown();
            int createdCount = 0;
            for (Future<TaskLedger.VersionedTask> create : creates) {
                createdCount += create.get() == null ? 0 : 1;
            }
            assertEquals(1, createdCount);
        } finally {
            pool.shutdownNow();
        }
    }

    @Test
    void checkpointsSupportUnconditionalAndCompareAndSetWrites() {
        ControlPlaneStore store = fixture.newStore();
        final ControlPlaneStore reader = fixture.newStore();

        CheckpointStore.Checkpoint stored = store.checkpoints().put("connector-b", "12");
        assertEquals("connector-b", stored.connectorId());
        assertEquals("12", stored.offset());
        assertEquals(ControlPlaneEpoch.ZERO, stored.epoch());
        store.checkpoints().put("connector-a", "7");
        assertEquals("12", reader.checkpoints().checkpoint("connector-b").offset());
        assertNull(reader.checkpoints().checkpoint("missing"));
        Map<String, CheckpointStore.Checkpoint> checkpoints = reader.checkpoints().checkpoints();
        assertEquals(2, checkpoints.size());
        assertEquals("connector-a", checkpoints.keySet().iterator().next());

        assertTrue(store.checkpoints().compareAndSet("connector-a", "7", "9"));
        assertFalse(store.checkpoints().compareAndSet("connector-a", "7", "10"));
        assertEquals("9", reader.checkpoints().checkpoint("connector-a").offset());
        assertTrue(reader.checkpoints().compareAndSet("new-connector", null, "1"));
        assertFalse(reader.checkpoints().compareAndSet("new-connector", null, "2"));
        assertEquals("1", store.checkpoints().checkpoint("new-connector").offset());
    }

    @Test
    void deadLettersAreSharedSortedAndFirstWriteWins() {
        ControlPlaneStore store = fixture.newStore();
        ControlPlaneStore reader = fixture.newStore();

        assertTrue(store.deadLetters().record("delivery-b", "dlq-b", 2L));
        assertTrue(reader.deadLetters().record("delivery-a", "dlq-a", 1L));
        assertTrue(reader.deadLetters().record("delivery-a", "dlq-a-other", 99L));
        DeadLetterLedger.DeadLetter deadLetter = store.deadLetters().deadLetter("delivery-a");
        assertNotNull(deadLetter);
        assertEquals("dlq-a", deadLetter.dlqTopic());
        assertEquals(1L, deadLetter.dlqOffset());
        assertEquals(ControlPlaneEpoch.ZERO, deadLetter.epoch());
        assertTrue(store.deadLetters().isDeadLettered("delivery-a"));
        assertFalse(store.deadLetters().isDeadLettered("missing"));
        assertNull(store.deadLetters().deadLetter("missing"));

        List<DeadLetterLedger.DeadLetter> deadLetters = store.deadLetters().deadLetters();
        assertEquals(2, deadLetters.size());
        assertEquals("delivery-a", deadLetters.get(0).deliveryId());
        assertEquals("delivery-b", deadLetters.get(1).deliveryId());
        assertFalse(store.deadLetters().record(null, "dlq", 0L));
    }

    @Test
    void subscriptionsRoundTripIncludingSlashAndReservedTopic() {
        ControlPlaneStore store = fixture.newStore();
        final ControlPlaneStore reader = fixture.newStore();

        SubscriptionRegistry.Subscription first = store.subscriptions().put(
            "orders", "client-a", "node-a", DistributionMode.BROADCAST, "");
        assertEquals(ControlPlaneEpoch.ZERO, first.epoch());
        store.subscriptions().put("orders/v2", "client/b", "node-b", DistributionMode.LOAD_BALANCE, "type:foo");
        store.subscriptions().put("#v2", "client-c", "node-c", DistributionMode.BROADCAST, "subject:bar");

        SubscriptionRegistry.Subscription point = reader.subscriptions().subscription("orders/v2", "client/b");
        assertNotNull(point);
        assertEquals("node-b", point.instanceId());
        assertEquals(DistributionMode.LOAD_BALANCE, point.mode());
        assertEquals("type:foo", point.filterSpec());
        assertNull(reader.subscriptions().subscription("orders", "missing"));

        List<SubscriptionRegistry.Subscription> orders = reader.subscriptions().subscriptions("orders");
        assertEquals(1, orders.size());
        assertEquals("client-a", orders.get(0).clientId());
        List<SubscriptionRegistry.Subscription> all = reader.subscriptions().subscriptions();
        assertEquals(3, all.size());
        assertEquals("node-a", reader.subscriptions().instanceOf("client-a"));
        assertEquals("node-b", reader.subscriptions().instanceOf("orders/v2", "client/b"));
        assertNull(reader.subscriptions().instanceOf("missing"));

        store.subscriptions().put("dup", "client-a", "node-z", DistributionMode.BROADCAST, "");
        assertNull(reader.subscriptions().instanceOf("client-a"));
        assertTrue(store.subscriptions().remove("dup", "client-a"));
        assertEquals("node-a", reader.subscriptions().instanceOf("client-a"));
        assertTrue(store.subscriptions().remove("orders/v2", "client/b"));
        assertFalse(store.subscriptions().remove("orders/v2", "client/b"));
        assertEquals(2, reader.subscriptions().subscriptions().size());
    }

    @Test
    void agentRegistryWritesSessionRegistryCompatibleRecordsAndFencesUpdates() {
        ControlPlaneStore store = fixture.newStore();
        final ControlPlaneStore reader = fixture.newStore();
        final MetaStore raw = fixture.newRawMeta();

        AgentRegistry.RegisteredAgent registered = store.agents().register(
            "agent-1", "parent-1", List.of("model-a"), 4, 5_000L);
        assertEquals(AgentRegistry.STATUS_PENDING, registered.status());
        assertEquals(0, registered.load());
        assertEquals(ControlPlaneEpoch.of(5_000L), registered.epoch());
        assertTrue(store.agents().register("agent-0", "parent-0", List.of(), 1, 4_000L) != null);

        AgentRegistry.RegisteredAgent read = reader.agents().agent("agent-1");
        assertNotNull(read);
        assertEquals("parent-1", read.parent());
        assertEquals(List.of("model-a"), read.capabilities());
        assertEquals(4, read.capacity());
        assertEquals(5_000L, read.heartbeatAtMs());
        assertNull(reader.agents().agent("missing"));

        List<AgentRegistry.RegisteredAgent> agents = reader.agents().agents();
        assertEquals(2, agents.size());
        assertEquals("agent-0", agents.get(0).agentId());
        assertEquals("agent-1", agents.get(1).agentId());

        assertTrue(store.agents().update("agent-1", registered.epoch(), AgentRegistry.STATUS_READY, 2, 6_000L));
        assertFalse(store.agents().update("agent-1", registered.epoch(), AgentRegistry.STATUS_PENDING, 0, 7_000L));
        assertFalse(store.agents().update("agent-1",
            new ControlPlaneEpoch(6_000L, 0L), AgentRegistry.STATUS_PENDING, 0, 6_000L));
        assertEquals(AgentRegistry.STATUS_READY, reader.agents().agent("agent-1").status());
        assertEquals(6_000L, reader.agents().agent("agent-1").heartbeatAtMs());
        assertFalse(store.agents().update("missing", ControlPlaneEpoch.ZERO, AgentRegistry.STATUS_READY, 0, 1L));

        SessionRegistry legacy = new SessionRegistry(raw, 30_000L);
        assertNotNull(legacy.agent("agent-1"));
        assertTrue(legacy.agent("agent-1").getCapabilities().contains("model-a"));
        assertEquals(AgentRegistry.STATUS_READY, legacy.agent("agent-1").getStatus());

        assertTrue(store.agents().unregister("agent-1"));
        assertFalse(store.agents().unregister("agent-1"));
        assertNull(reader.agents().agent("agent-1"));
    }

    @Test
    void configWatchIsExactCachedAndSurvivesAnOutage() {
        ControlPlaneStore store = fixture.newStore();
        MetaStore raw = fixture.newRawMeta();
        String key = ConfigWatch.RATE_LIMIT_RULES;
        String longerKey = key + "-extra";
        CopyOnWriteArrayList<ConfigWatch.ConfigChange> changes = new CopyOnWriteArrayList<>();

        final ConfigWatch.Registration watch = store.config().watch(key, changes::add);
        raw.put(longerKey, "ignored");
        raw.put(key, "[]");

        assertEquals(1, changes.size());
        ConfigWatch.ConfigChange first = changes.get(0);
        assertEquals(key, first.key());
        assertEquals("[]", first.value());
        assertFalse(first.deleted());
        assertEquals(ControlPlaneEpoch.ZERO, first.epoch());
        assertEquals("[]", store.config().cachedValue(key));
        assertEquals("[]", store.config().value(key));

        raw.put(key, "[{\"topic\":\"orders\"}]");
        assertEquals(2, changes.size());
        assertEquals("[{\"topic\":\"orders\"}]", changes.get(1).value());
        assertEquals("[{\"topic\":\"orders\"}]", store.config().cachedValue(key));

        fixture.faults().failReads(true);
        assertThrows(MetaStoreUnavailableException.class, () -> store.config().value(key));
        assertEquals("[{\"topic\":\"orders\"}]", store.config().cachedValue(key));
        fixture.faults().failReads(false);

        assertTrue(raw.delete(key));
        assertFalse(raw.delete(key));
        assertEquals(3, changes.size());
        assertTrue(changes.get(2).deleted());
        assertNull(store.config().cachedValue(key));
        assertNull(store.config().value(key));

        watch.close();
        watch.close();
        raw.put(key, "after-close");
        assertEquals(3, changes.size());
    }

    @Test
    void backendFailuresAreReportedAndRecover() {
        fixture.clock().set(5_000L);
        ControlPlaneStore store = fixture.newStore();
        final MetaStore raw = fixture.newRawMeta();
        TaskLedger.VersionedTask task = store.tasks().create(
            "fault-task", "agent-a", "client-a", "input", null);
        assertNotNull(task);
        store.membership().renew("fault-inst", "127.0.0.1:8080", 5_000L);
        store.subscriptions().put("fault-topic", "client-a", "node-a", DistributionMode.BROADCAST, "");
        store.agents().register("fault-agent", "parent", List.of(), 1, 5_000L);
        store.checkpoints().put("fault-connector", "1");
        AssignmentStore.PartitionAssignment assignment = new AssignmentStore.PartitionAssignment(
            "fault-topic", 0, "node-a", ControlPlaneEpoch.of(1L));
        assertTrue(store.assignments().compareAndSet("fault-topic", 0, null, assignment));
        raw.put("/em/ratelimit/fault", "value");

        fixture.faults().failReads(true);
        List<Executable> reads = List.of(
            () -> store.membership().lease("fault-inst"),
            () -> store.membership().leases(),
            () -> store.membership().liveLeases(5_000L, 1_000L),
            () -> store.assignments().assignment("fault-topic", 0),
            () -> store.assignments().assignments("fault-topic"),
            () -> store.tasks().task("fault-task"),
            () -> store.tasks().tasksForAgent("agent-a", null),
            () -> store.tasks().tasksForClient("client-a", null),
            () -> store.checkpoints().checkpoint("fault-connector"),
            () -> store.checkpoints().checkpoints(),
            () -> store.deadLetters().isDeadLettered("delivery"),
            () -> store.deadLetters().deadLetter("delivery"),
            () -> store.deadLetters().deadLetters(),
            () -> store.subscriptions().subscription("fault-topic", "client-a"),
            () -> store.subscriptions().subscriptions("fault-topic"),
            () -> store.subscriptions().subscriptions(),
            () -> store.subscriptions().instanceOf("client-a"),
            () -> store.subscriptions().instanceOf("fault-topic", "client-a"),
            () -> store.agents().agent("fault-agent"),
            () -> store.agents().agents(),
            () -> store.config().value("/em/ratelimit/fault"));
        for (Executable read : reads) {
            assertThrows(MetaStoreUnavailableException.class, read);
        }
        fixture.faults().failReads(false);

        AssignmentStore.PartitionAssignment nextAssignment = new AssignmentStore.PartitionAssignment(
            "fault-topic", 0, "node-b", new ControlPlaneEpoch(2L, 1L));
        fixture.faults().failWrites(true);
        List<Executable> writes = List.of(
            () -> store.membership().renew("fault-inst", "127.0.0.1:8080", 6_000L),
            () -> store.membership().leave("fault-inst"),
            () -> store.assignments().compareAndSet("fault-topic", 0, assignment, nextAssignment),
            () -> store.tasks().create("fault-task-2", "agent-a", "client-a", "input", null),
            () -> store.tasks().transition("fault-task", task.epoch(), Status.RUNNING, null),
            () -> store.checkpoints().put("fault-connector-2", "1"),
            () -> store.checkpoints().compareAndSet("fault-connector", "1", "2"),
            () -> store.deadLetters().record("fault-delivery", "fault-dlq", 1L),
            () -> store.subscriptions().put("fault-topic-2", "client-a", "node-a",
                DistributionMode.BROADCAST, ""),
            () -> store.subscriptions().remove("fault-topic", "client-a"),
            () -> store.agents().register("fault-agent-2", "parent", List.of(), 1, 6_000L),
            () -> store.agents().update("fault-agent",
                new ControlPlaneEpoch(5_000L, 0L), AgentRegistry.STATUS_READY, 1, 6_000L),
            () -> store.agents().unregister("fault-agent"));
        for (Executable write : writes) {
            assertThrows(MetaStoreUnavailableException.class, write);
        }
        fixture.faults().failWrites(false);

        fixture.faults().failWatch(true);
        assertThrows(MetaStoreUnavailableException.class,
            () -> store.config().watch("/em/ratelimit/watch-fail", change -> {
            }));
        fixture.faults().failWatch(false);

        assertEquals(Status.PENDING, store.tasks().task("fault-task").task().status);
        assertTrue(store.tasks().transition("fault-task", task.epoch(), Status.RUNNING, null));
        raw.put("/em/ratelimit/recovered", "ok");
        assertEquals("ok", store.config().value("/em/ratelimit/recovered"));
    }

    @Test
    void facadeReadsAndWritesTheExistingControlPlaneWireFormats() {
        MetaStore raw = fixture.newRawMeta();
        final ControlPlaneStore store = fixture.newStore();
        fixture.clock().set(9_000L);

        raw.put(ClusterMembership.INSTANCE_PREFIX + "legacy-node",
            "1234|10.0.0.9:9000|0|0|0|0.5");
        raw.put("/em/assignments/legacy#2", "5:7|legacy-owner");
        TaskRecord task = new MetaBackedTaskStore(raw, fixture.clock()::get).createTask(
            "legacy-task", "agent", "client", "input", "context");
        assertNotNull(task);
        raw.put(MetaBackedConnectorOffsetBackend.PREFIX + "legacy-connector", "42");
        raw.put(MetaBackedDeadLetterStore.PREFIX + "legacy-delivery", "legacy-dlq:1");
        raw.put(ClusterSubscriptionStore.key("legacy/topic", "legacy/client"),
            new ClusterSub("legacy/client", "node", DistributionMode.BROADCAST, "").encode());
        new SessionRegistry(raw, 30_000L).registerAgent("legacy-agent", "parent", List.of("model"), 2);
        raw.put("/em/ratelimit/legacy", "[]");

        MembershipLeaseStore.MembershipLease member = store.membership().lease("legacy-node");
        assertEquals("10.0.0.9:9000", member.address());
        assertEquals(ControlPlaneEpoch.of(1_234L), member.epoch());

        AssignmentStore.PartitionAssignment assignment = store.assignments().assignment("legacy", 2);
        assertEquals("legacy-owner", assignment.ownerInstanceId());
        assertEquals(new ControlPlaneEpoch(5L, 7L), assignment.epoch());

        assertEquals("legacy-task", store.tasks().task("legacy-task").task().taskId);
        assertEquals("42", store.checkpoints().checkpoint("legacy-connector").offset());
        DeadLetterLedger.DeadLetter deadLetter = store.deadLetters().deadLetter("legacy-delivery");
        assertEquals("legacy-dlq", deadLetter.dlqTopic());
        assertEquals(1L, deadLetter.dlqOffset());
        SubscriptionRegistry.Subscription subscription = store.subscriptions()
            .subscription("legacy/topic", "legacy/client");
        assertEquals("node", subscription.instanceId());
        assertEquals("parent", store.agents().agent("legacy-agent").parent());
        assertEquals("[]", store.config().value("/em/ratelimit/legacy"));
    }
}
