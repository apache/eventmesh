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
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.apache.eventmesh.api.storage.MeshStoragePlugin;
import org.apache.eventmesh.protocol.a2a.A2AClient;
import org.apache.eventmesh.runtime.boot.EventMeshApplication;
import org.apache.eventmesh.runtime.cluster.InMemoryMetaStore;
import org.apache.eventmesh.runtime.cluster.MetaStore;
import org.apache.eventmesh.runtime.offset.InMemoryOffsetStore;
import org.apache.eventmesh.runtime.state.MetaBackedTaskStore;
import org.apache.eventmesh.runtime.state.TaskStore;
import org.apache.eventmesh.runtime.state.TaskStore.Status;
import org.apache.eventmesh.runtime.state.TaskStore.TaskRecord;
import org.apache.eventmesh.runtime.state.fault.MetaPartitionSwitch;
import org.apache.eventmesh.storage.memory.MemoryMeshStoragePlugin;

import java.io.InputStream;
import java.io.OutputStream;
import java.net.HttpURLConnection;
import java.net.URL;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicInteger;

import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;

import io.cloudevents.CloudEvent;
import io.cloudevents.core.builder.CloudEventBuilder;

/**
 * Multi-instance HA verification for the A2A gateway (in-process form of issue #5347 D2b,
 * the Testcontainers variant stays tracked by that issue).
 *
 * <p>Two {@link EventMeshApplication} instances (A and B) share one storage plugin instance
 * (the stand-in for a shared broker) and one Meta store (the stand-in for shared Nacos).
 * Instance A hosts the submitting A2A gateway (REST); instance B hosts the agent (a second
 * {@link EventMeshA2ATransport} polling B's own ingress). Every task roundtrip therefore
 * crosses the instance boundary over the real EventMeshA2ATransport wire path.</p>
 *
 * <p>Scenario coverage (mirrors #5347, in-process):
 * <ol>
 *   <li><b>Happy path across instances</b>: client submits on A, agent answers on B, the task
 *       completes on A (the reply travels B &rarr; A over the shared bus).</li>
 *   <li><b>Meta outage on the submitting instance</b>: instance A's Meta view is partitioned
 *       (its {@link MetaPartitionSwitch} is open); a submit must surface the failure (5xx or a
 *       non-SUBMITTED reply), never a silent 202 for a task that was never durably created.
 *       B's view is unaffected — closing A's partition restores normal operation.</li>
 *   <li><b>Stale-epoch fencing</b>: a writer holding a stale {@code taskEpoch} (modeling the
 *       pre-restart instance) cannot flip a live task's status — {@link MetaStore#tryAcquire}
 *       CAS rejects it. This is the multi-instance write race the #5291-style epoch guards.</li>
 *   <li><b>Agent-card cross-instance visibility</b>: a card registered through A's gateway is
 *       visible on B (MetaAgentCardRegistry prefix watch over the shared Meta) — so a submit
 *       targeting that agent on B passes the registration guard.</li>
 * </ol></p>
 *
 * <p>The durable store is {@link MetaBackedTaskStore} over the shared Meta on BOTH instances
 * (cluster mode); no RocksDB local store is used, so every task write is observable through
 * either instance's view of the shared Meta.</p>
 */
class A2aMultiInstanceHaIntegrationTest {

    /** Instance A: hosts the gateway REST plane (auto port). */
    private EventMeshApplication appA;
    /** Instance B: hosts the agent transport (auto ports). */
    private EventMeshApplication appB;

    /** Shared storage: one plugin instance backing BOTH apps (the "shared broker"). */
    private MeshStoragePlugin sharedStorage;
    /** Shared Meta: one InMemoryMetaStore seen by both apps (the "shared Nacos"). */
    private InMemoryMetaStore realMeta;
    /** A's view of the Meta with an on-demand partition (A is the submitter). */
    private MetaPartitionSwitch metaOfA;
    /** B's direct view of the shared Meta (unpartitioned). */
    private MetaStore metaOfB;

    private EventMeshA2ATransport agentTransport;
    private int a2aPort;
    private String authToken;

    private static final long WAIT_TIMEOUT_MS = 15_000L;

    @BeforeEach
    void setUp() throws Exception {
        authToken = "ha-token-1";

        // Shared bus + shared Meta
        sharedStorage = new MemoryMeshStoragePlugin();
        sharedStorage.init(new java.util.Properties());
        sharedStorage.start();
        realMeta = new InMemoryMetaStore();
        metaOfA = new MetaPartitionSwitch(realMeta);
        metaOfB = realMeta;

        // Instance A: the submitting gateway. Cluster-shared TaskStore + MetaAgentCardRegistry,
        // reached through A's (partitionable) Meta view.
        appA = new EventMeshApplication(sharedStorage, new InMemoryOffsetStore(), 0, 0);
        MetaAgentCardRegistry registryA = new MetaAgentCardRegistry(metaOfA);
        TaskStore taskStoreA = new MetaBackedTaskStore(metaOfA);
        appA.withA2aGateway(0, taskStoreA, authToken, registryA);
        appA.start();
        a2aPort = appA.a2aGatewayPort();

        // Instance B: hosts the agent. Uses the shared storage; its A2A surface is only the
        // transport (no REST gateway needed) — but we still boot B's app with the SAME shared
        // plugin so B's ingress sees the topics A publishes (the shared bus).
        appB = new EventMeshApplication(sharedStorage, new InMemoryOffsetStore(), 0, 0);
        appB.start();

        // The agent on B: a transport polling B's ingress.
        agentTransport = new EventMeshA2ATransport(appB.runtime().ingress(), "a2a-agent-ha-b");
    }

    @AfterEach
    void tearDown() throws Exception {
        if (agentTransport != null) {
            try {
                agentTransport.shutdown();
            } catch (Exception ignored) {
                // best effort
            }
        }
        if (appB != null) {
            try {
                appB.shutdown();
            } catch (Exception ignored) {
                // best effort
            }
        }
        if (appA != null) {
            try {
                appA.shutdown();
            } catch (Exception ignored) {
                // best effort
            }
        }
    }

    @Test
    void peerStreamSeesCancellationOnTheSubmittingGateway() throws Exception {
        assertEquals(200, postJson("/a2a/agents", "{\"name\":\"remote-agent\"}"));
        var peer = new A2AGatewayServer(0, agentTransport, new MetaBackedTaskStore(metaOfB),
            new MetaAgentCardRegistry(metaOfB)).withToken(authToken);
        peer.start();
        try (A2AClient observer = observer(peer)) {
            var owner = appA.a2aGatewayService();
            final var pending = owner.submitTask("remote-cancel", "remote-agent", "pending", null);
            var states = new ArrayList<String>();
            observer.streamTaskStatus("remote-cancel", (id, state, data) -> {
                states.add(state);
                if (states.size() == 1) {
                    assertTrue(owner.cancelTask(id));
                }
                return true;
            });
            assertEquals(List.of("SUBMITTED", "CANCELLED"), states);
            assertEquals("CANCELLED", observer.getTaskStatus("remote-cancel").getState());
            assertTrue(pending.isDone());
        } finally {
            peer.shutdown();
        }
    }

    @Test
    void peerSharesRefreshesAcrossConcurrentStreams() throws Exception {
        var reads = new AtomicInteger();
        var store = new MetaBackedTaskStore(metaOfB) {
            @Override
            public TaskRecord getTask(String taskId) {
                reads.incrementAndGet();
                return super.getTask(taskId);
            }
        };
        var writer = new MetaBackedTaskStore(realMeta);
        var task = writer.createTask("shared-stream", "agent", "owner", "pending");
        var peer = new A2AGatewayServer(0, agentTransport, store, new MetaAgentCardRegistry(metaOfB)).withToken(authToken);
        peer.start();
        int count = 16;
        var ready = new CountDownLatch(count);
        try (var pool = java.util.concurrent.Executors.newVirtualThreadPerTaskExecutor()) {
            var clients = new ArrayList<java.util.concurrent.Future<List<String>>>();
            for (int index = 0; index < count; index++) {
                clients.add(pool.submit(() -> {
                    try (var client = observer(peer)) {
                        List<String> states = new ArrayList<>();
                        client.streamTaskStatus(task.taskId, (id, state, data) -> {
                            states.add(state);
                            if (states.size() == 1) {
                                ready.countDown();
                            }
                            return true;
                        });
                        return states;
                    }
                }));
            }
            assertTrue(ready.await(5, TimeUnit.SECONDS));
            int initial = reads.get();
            assertTrue(writer.updateStatus(task.taskId, task.taskEpoch, Status.COMPLETED, "done"));
            for (var client : clients) {
                assertEquals(List.of("SUBMITTED", "COMPLETED"), client.get(5, TimeUnit.SECONDS));
            }
            assertTrue(reads.get() - initial <= 2, "refreshes: " + (reads.get() - initial));
        } finally {
            peer.shutdown();
        }
    }

    @Test
    void peerRecoversFromReadFailureAndStopsPollingOnDisconnect() throws Exception {
        var reads = new AtomicInteger();
        var unexpectedRead = new CountDownLatch(1);
        var store = new MetaBackedTaskStore(metaOfB) {
            @Override
            public TaskRecord getTask(String taskId) {
                assertTrue(Thread.currentThread().isVirtual());
                int count = reads.incrementAndGet();
                if (count == 2) {
                    throw new IllegalStateException("transient read failure");
                }
                if (count > 3) {
                    unexpectedRead.countDown();
                }
                return super.getTask(taskId);
            }
        };
        var writer = new MetaBackedTaskStore(realMeta);
        final var record = writer.createTask("progress", "remote-agent", "owner", "pending");
        var peer = new A2AGatewayServer(0, agentTransport, store, new MetaAgentCardRegistry(metaOfB)).withToken(authToken);
        peer.start();
        try (A2AClient observer = observer(peer)) {
            var states = new ArrayList<String>();
            observer.streamTaskStatus("progress", (id, state, data) -> {
                states.add(state);
                if (states.size() == 1) {
                    assertTrue(writer.updateStatus(id, record.taskEpoch, Status.RUNNING, null));
                    return true;
                }
                return false;
            });
            assertEquals(List.of("SUBMITTED", "WORKING"), states);
            assertFalse(unexpectedRead.await(1500, TimeUnit.MILLISECONDS));
        } finally {
            peer.shutdown();
        }
    }

    @Test
    void concurrentSdkRetriesOnSeparateGatewaysPublishOnce() throws Exception {
        var bus = new A2AGatewayFailureModeTest.RecordingTransport();
        var cards = new MetaAgentCardRegistry(realMeta);
        var first = new A2AGatewayServer(0, bus, new MetaBackedTaskStore(realMeta), cards).withToken(authToken);
        var second = new A2AGatewayServer(0, bus, new MetaBackedTaskStore(metaOfB), cards).withToken(authToken);
        first.start();
        second.start();
        try (var caller = observer(first); var peer = observer(second);
             var workers = java.util.concurrent.Executors.newVirtualThreadPerTaskExecutor()) {
            caller.start();
            var left = workers.submit(() -> caller.sendTaskAsyncWithId("order-42", "observer", "pay"));
            var right = workers.submit(() -> peer.sendTaskAsyncWithId("order-42", "observer", "pay"));
            assertEquals("order-42", left.get(5, TimeUnit.SECONDS));
            assertEquals("order-42", right.get(5, TimeUnit.SECONDS));
            var conflict = org.junit.jupiter.api.Assertions.assertThrows(java.io.IOException.class,
                () -> peer.sendTaskAsyncWithId("order-42", "observer", "different"));
            assertTrue(conflict.getMessage().contains("409"));
            assertTrue(caller.cancelTask("order-42") || peer.cancelTask("order-42"));
            assertEquals("order-42", peer.sendTaskAsyncWithId("order-42", "observer", "pay"));
            assertEquals("CANCELLED", peer.getTaskStatus("order-42").getState());
            assertEquals(1, bus.publishedCount());
        } finally {
            second.shutdown();
            first.shutdown();
        }
    }

    @Test
    void peerStreamDoesNotFollowAReusedTaskId() throws Exception {
        var store = new MetaBackedTaskStore(metaOfB);
        store.createTask("reused", "remote-agent", "owner", "pending");
        var peer = new A2AGatewayServer(0, agentTransport, store, new MetaAgentCardRegistry(metaOfB)).withToken(authToken);
        peer.start();
        try (A2AClient observer = observer(peer)) {
            var states = new ArrayList<String>();
            observer.streamTaskStatus("reused", (id, state, data) -> {
                states.add(state);
                assertTrue(metaOfB.delete(MetaBackedTaskStore.PREFIX + id));
                var replacement = store.createTask(id, "remote-agent", "owner", "replacement");
                assertTrue(store.updateStatus(id, replacement.taskEpoch, Status.COMPLETED, "unrelated"));
                return true;
            });
            assertEquals(List.of("SUBMITTED"), states);
            assertEquals(Status.COMPLETED, store.getTask("reused").status);
        } finally {
            peer.shutdown();
        }
    }

    private A2AClient observer(A2AGatewayServer peer) {
        return A2AClient.builder().agentName("observer").bearerToken(authToken).socketTimeoutMs(6000)
            .gatewayUrl("http://127.0.0.1:" + peer.getPort()).build();
    }

    /**
     * Scenario 1: register the agent through A's REST plane, submit on A, the agent (on
     * instance B) replies, and the task completes on A. The roundtrip crosses both instances
     * over the real transport: A publishes the request onto the shared bus; B's agent poll
     * picks it up and publishes the reply back; A's per-task subscription completes the task.
     */
    @Test
    void crossInstanceTaskRoundtripCompletes() throws Exception {
        String agentName = "ha-echo-agent";
        int regCode = postJson("/a2a/agents",
            "{\"name\":\"" + agentName + "\",\"description\":\"ha\",\"version\":\"1.0.0\"}");
        assertEquals(200, regCode, "agent registration through A must succeed");

        attachEchoAgent(agentName);

        int submitCode = postJson("/a2a/tasks",
            "{\"targetAgent\":\"" + agentName + "\",\"message\":\"hello-ha\",\"sync\":false}");
        assertEquals(202, submitCode, "async submit must be accepted");
        String taskId = extractJsonField(lastBody, "taskId");
        assertNotNull(taskId, "submit reply must carry taskId: " + lastBody);

        TaskStore storeA = appA.a2aGatewayService().getTaskStore();
        TaskRecord rec = awaitStatus(storeA, taskId, Status.COMPLETED);
        assertNotNull(rec, "task must complete via the cross-instance reply");
        assertTrue(rec.output != null && rec.output.contains("hello-ha"),
            "reply payload must echo the request; got " + rec.output);
    }

    /**
     * Scenario 2: A's Meta view is partitioned mid-flight. A submit through A's REST plane
     * must surface the failure — the durable createTask cannot reach the shared Meta, so the
     * gateway answers 5xx (never a silent 202 SUBMITTED for a task that does not exist).
     * B's view of the shared Meta stays writable, and once the partition closes, submits
     * succeed again (recovery).
     */
    @Test
    void metaOutageOnSubmittingInstanceSurfacesFailureAndRecovers() throws Exception {
        String agentName = "ha-outage-agent";
        int regCode = postJson("/a2a/agents",
            "{\"name\":\"" + agentName + "\",\"description\":\"ha\",\"version\":\"1.0.0\"}");
        assertEquals(200, regCode, "registration happens while the Meta is up");

        attachEchoAgent(agentName);

        // Partition A's Meta view (writes throw).
        metaOfA.open();

        int code = postJson("/a2a/tasks",
            "{\"targetAgent\":\"" + agentName + "\",\"message\":\"during-outage\",\"sync\":false}");

        // The failure must be observable: createTask throws MetaPartitionException, the
        // gateway future completes exceptionally, and the HTTP layer must NOT ack 202
        // SUBMITTED (the task was never durably created — a 202 here would be the
        // "silently dropped" failure mode #5347 rules out).
        assertTrue(code >= 500,
            "submit under Meta outage must surface a server error, got " + code + " body=" + lastBody);

        // No task may exist in the shared store (B's direct view) for that failed submit:
        // scanning the shared Meta prefix, nothing was created during the outage window.
        assertTrue(realMeta.getWithPrefix(MetaBackedTaskStore.PREFIX).isEmpty(),
            "no durable task may be created while the submitting instance's Meta is partitioned");

        // Recovery: close the partition; the next submit completes normally.
        metaOfA.close();
        attachEchoAgent(agentName);
        int submitCode = postJson("/a2a/tasks",
            "{\"targetAgent\":\"" + agentName + "\",\"message\":\"after-recovery\",\"sync\":false}");
        assertEquals(202, submitCode, "submit after Meta recovery must be accepted");
        String taskId = extractJsonField(lastBody, "taskId");
        assertNotNull(taskId);
        TaskStore storeA = appA.a2aGatewayService().getTaskStore();
        TaskRecord rec = awaitStatus(storeA, taskId, Status.COMPLETED);
        assertNotNull(rec, "post-recovery task must complete");
        assertTrue(rec.output != null && rec.output.contains("after-recovery"),
            "post-recovery reply must echo; got " + rec.output);
    }

    /**
     * Scenario 3: stale-epoch fencing. A writer holding the pre-restart epoch (modeling the
     * crashed instance A trying to complete a task that instance B has since taken over)
     * must be rejected by the {@code taskEpoch} CAS: the shared record's status stays what
     * the fresh writer set, never what the stale writer attempted.
     */
    @Test
    void staleEpochWriterCannotFlipTaskStatus() throws Exception {
        String agentName = "ha-fence-agent";
        postJson("/a2a/agents",
            "{\"name\":\"" + agentName + "\",\"description\":\"ha\",\"version\":\"1.0.0\"}");
        attachEchoAgent(agentName);

        int submitCode = postJson("/a2a/tasks",
            "{\"targetAgent\":\"" + agentName + "\",\"message\":\"fence-me\",\"sync\":false}");
        assertEquals(202, submitCode);
        String taskId = extractJsonField(lastBody, "taskId");
        assertNotNull(taskId);

        TaskStore storeA = appA.a2aGatewayService().getTaskStore();
        TaskRecord rec = awaitStatus(storeA, taskId, Status.COMPLETED);
        assertNotNull(rec, "task must complete before the fencing attempt");
        assertEquals(Status.COMPLETED, rec.status);

        // The stale writer: same taskId, WRONG epoch (what a restarted instance that lost
        // its epoch cache would compute — anything but the current stored epoch).
        long staleEpoch = rec.taskEpoch - 1;
        MetaBackedTaskStore staleWriter = new MetaBackedTaskStore(metaOfB);
        boolean flipped = staleWriter.updateStatus(taskId, staleEpoch, Status.FAILED,
            "stale writer trying to flip the record");
        assertFalse(flipped, "a stale-epoch writer must NOT be able to flip the task status");

        // The shared record is unchanged (either instance's view sees COMPLETED).
        TaskRecord after = storeA.getTask(taskId);
        assertNotNull(after);
        assertEquals(Status.COMPLETED, after.status,
            "the live record must keep the fresh writer's status after a rejected stale write");
    }

    /**
     * Scenario 4: agent-card cross-instance visibility. A card registered through A's REST
     * plane lands in the shared Meta; B's {@link MetaAgentCardRegistry} (a fresh instance
     * with its own prefix watch — the same wiring a second runtime replica would use) must
     * observe it. This is the discovery half of multi-instance A2A: submits on B targeting
     * that agent pass the registration guard.
     */
    @Test
    void agentCardRegisteredOnAIsVisibleOnB() throws Exception {
        String agentName = "ha-discovery-agent";
        int regCode = postJson("/a2a/agents",
            "{\"name\":\"" + agentName + "\",\"description\":\"ha\",\"version\":\"1.0.0\"}");
        assertEquals(200, regCode, "registration through A must succeed");

        // B's registry: a fresh MetaAgentCardRegistry over the same shared Meta (B did not
        // boot an A2A gateway, so we construct the registry exactly as withA2aGateway would).
        MetaAgentCardRegistry registryB = new MetaAgentCardRegistry(metaOfB);

        assertTrue(registryB.isAgentRegistered(agentName),
            "a card registered via A must be visible through B's registry (shared Meta + watch)");

        // And the guard that gates submits uses that registry: the registration check a
        // submit on B would run (submitTaskInternal's first guard) is exactly
        // isAgentRegistered — pinned directly on B's registry above. A second never-registered
        // agent stays invisible on both sides (the negative half of the discovery contract).
        assertFalse(registryB.isAgentRegistered("never-registered-agent"));
        assertFalse(appA.a2aGatewayService().getAgentCardRegistry().isAgentRegistered("never-registered-agent"));
    }

    // ------------------------------------------------------------------
    // helpers
    // ------------------------------------------------------------------

    /**
     * Wires the echo agent onto instance B: subscribes to the agent request topic on B's
     * ingress and replies onto the gateway response topic (routed back through the shared
     * bus to A's per-task subscription).
     */
    private void attachEchoAgent(String agentName) throws Exception {
        String requestTopic = org.apache.eventmesh.protocol.a2a.A2ATopicFactory
            .agentRequestTopic("global", agentName);
        agentTransport.subscribe(requestTopic, (topic, event) -> {
            String taskId = event.getId();
            String message = event.getData() != null
                ? new String(event.getData().toBytes(), StandardCharsets.UTF_8) : "";
            String reply = "{\"echo\":\"" + message + "\"}";
            String gwId = appA.a2aGatewayService().getGatewayId();
            String responseTopic = org.apache.eventmesh.protocol.a2a.A2ATopicFactory
                .gatewayResponseTopic("global", gwId, taskId);
            try {
                CloudEvent resp = CloudEventBuilder.v1()
                    .withId(taskId)
                    .withType("org.apache.eventmesh.a2a.task.response")
                    .withSource(java.net.URI.create("agent/" + agentName))
                    .withDataContentType("application/json")
                    .withData(reply.getBytes(StandardCharsets.UTF_8))
                    .build();
                agentTransport.publish(responseTopic, resp);
            } catch (Exception e) {
                throw new RuntimeException(e);
            }
        });
    }

    /** Poll the shared store (through A's view) until the task reaches the target status. */
    private TaskRecord awaitStatus(TaskStore store, String taskId, Status target) throws Exception {
        long deadline = System.nanoTime() + TimeUnit.MILLISECONDS.toNanos(WAIT_TIMEOUT_MS);
        TaskRecord rec = null;
        while (System.nanoTime() < deadline) {
            rec = store.getTask(taskId);
            if (rec != null && rec.status == target) {
                return rec;
            }
            Thread.sleep(100);
        }
        return rec;
    }

    // tiny HTTP helpers (same shape as A2AEndToEndIntegrationTest)

    private String lastBody;

    private int postJson(String path, String body) throws Exception {
        HttpURLConnection conn = (HttpURLConnection) new URL(
            "http://127.0.0.1:" + a2aPort + path).openConnection();
        conn.setRequestMethod("POST");
        conn.setDoOutput(true);
        conn.setRequestProperty("Content-Type", "application/json");
        conn.setRequestProperty("Connection", "close");
        conn.setRequestProperty("Authorization", "Bearer " + authToken);
        try (OutputStream os = conn.getOutputStream()) {
            os.write(body.getBytes(StandardCharsets.UTF_8));
        }
        int code = conn.getResponseCode();
        try (InputStream is = code < 400 ? conn.getInputStream() : conn.getErrorStream()) {
            lastBody = is != null ? new String(is.readAllBytes(), StandardCharsets.UTF_8) : "";
        } catch (Exception ignored) {
            lastBody = "";
        }
        return code;
    }

    private static String extractJsonField(String json, String field) {
        int i = json.indexOf("\"" + field + "\"");
        if (i < 0) {
            return null;
        }
        int colon = json.indexOf(':', i + field.length() + 2);
        if (colon < 0) {
            return null;
        }
        int open = json.indexOf('"', colon + 1);
        if (open < 0) {
            return null;
        }
        int close = json.indexOf('"', open + 1);
        return close > open ? json.substring(open + 1, close) : null;
    }
}
