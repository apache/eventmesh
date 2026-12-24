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

import org.apache.eventmesh.protocol.a2a.A2AMessageTransport;
import org.apache.eventmesh.protocol.a2a.AgentIdentity;
import org.apache.eventmesh.protocol.a2a.model.AgentCard;
import org.apache.eventmesh.runtime.cluster.InMemoryMetaStore;
import org.apache.eventmesh.runtime.security.FilterChain;
import org.apache.eventmesh.runtime.security.gate.QuotaManager.Resource;
import org.apache.eventmesh.runtime.security.gate.SecurityGate;
import org.apache.eventmesh.runtime.security.gate.TenantQuotaManager;
import org.apache.eventmesh.runtime.state.MetaBackedTaskStore;
import org.apache.eventmesh.runtime.state.RocksDBTaskStore;
import org.apache.eventmesh.runtime.state.TaskStore;
import org.apache.eventmesh.runtime.state.TaskStore.Status;
import org.apache.eventmesh.runtime.state.TaskStore.TaskRecord;

import java.nio.charset.StandardCharsets;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicLong;

import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import io.cloudevents.CloudEvent;
import io.cloudevents.core.builder.CloudEventBuilder;
import io.netty.buffer.Unpooled;
import io.netty.channel.embedded.EmbeddedChannel;
import io.netty.handler.codec.http.DefaultFullHttpRequest;
import io.netty.handler.codec.http.FullHttpRequest;
import io.netty.handler.codec.http.FullHttpResponse;
import io.netty.handler.codec.http.HttpMethod;
import io.netty.handler.codec.http.HttpResponseStatus;
import io.netty.handler.codec.http.HttpVersion;

/**
 * Issue #5483: the sync submit path must never block the Netty event loop.
 *
 * <p>The old handler called {@code future.get(10s)} directly on the I/O thread —
 * a slow agent stalled every other connection multiplexed on that loop. The
 * rewritten path completes the HTTP response from the future's callback
 * instead; Netty schedules cross-thread writes back onto the event loop, so
 * the client-visible semantics are unchanged while the I/O thread stays free.
 * </p>
 *
 * <p>This test pins the contract at the handler level with an
 * {@link EmbeddedChannel}: submitting before the agent replies must return
 * control to the caller immediately (no 10-second {@code .get}), and the 200
 * response appears only after the agent reply completes the future.</p>
 */
class A2AGatewaySyncSubmitNonBlockingTest {

    private ManualReplyTransport transport;
    private A2AGatewayService gateway;
    private EmbeddedChannel channel;

    @BeforeEach
    void setUp() throws Exception {
        InMemoryAgentCardRegistry cardRegistry = new InMemoryAgentCardRegistry();
        cardRegistry.registerCard(new AgentIdentity("org-1", "unit-1", "agent-A"),
            AgentCard.builder().name("agent-A").description("test").version("1.0").build());
        transport = new ManualReplyTransport();
        TaskStore taskStore = new InProcessTaskStore();
        gateway = new A2AGatewayService("test-ns", "gateway-1", transport, taskStore, cardRegistry);
        gateway.start();
        channel = new EmbeddedChannel(new A2AGatewayHttpHandler(gateway));
    }

    @AfterEach
    void tearDown() throws Exception {
        if (channel != null) {
            channel.finishAndReleaseAll();
            channel.close();
        }
        if (gateway != null) {
            gateway.shutdown();
        }
    }

    private FullHttpRequest submitRequest(String agent, boolean sync) {
        String body = "{\"targetAgent\":\"" + agent + "\",\"message\":\"ping\",\"sync\":" + sync + "}";
        return new DefaultFullHttpRequest(HttpVersion.HTTP_1_1, HttpMethod.POST, "/a2a/tasks",
            Unpooled.wrappedBuffer(body.getBytes(StandardCharsets.UTF_8)));
    }

    private FullHttpResponse soleResponse() {
        FullHttpResponse resp = channel.readOutbound();
        if (resp == null) {
            return null;
        }
        assertNull(channel.readOutbound(), "exactly one response expected");
        return resp;
    }

    private static String bodyOf(FullHttpResponse resp) {
        byte[] bytes = new byte[resp.content().readableBytes()];
        resp.content().readBytes(bytes);
        return new String(bytes, StandardCharsets.UTF_8);
    }

    @Test
    void restartRestoresRepliesAndCancellationWithoutRepublishing(@TempDir Path dir) throws Exception {
        gateway.shutdown();
        var cards = gateway.getAgentCardRegistry();
        var original = new RocksDBTaskStore(dir.toString());
        try {
            gateway = new A2AGatewayService("test-ns", "gateway-1", transport, original, cards);
            gateway.start();
            gateway.submitTask("waiting", "agent-A", "ping", null);
            gateway.submitTask("running", "agent-A", "ping", null);
            var task = original.getTask("running");
            assertTrue(original.updateStatus(task.taskId, task.taskEpoch, Status.RUNNING, null));
            original.createTask("foreign", "agent-A", "gateway-2", "other");
            var done = original.createTask("done", "agent-A", "gateway-1", "hello");
            assertTrue(original.updateStatus(done.taskId, done.taskEpoch, Status.COMPLETED, "original"));
            original.flush();
        } finally {
            gateway.shutdown();
            original.close();
        }
        var reopened = new RocksDBTaskStore(dir.toString());
        try {
            var resumed = new ManualReplyTransport();
            gateway = new A2AGatewayService("test-ns", "gateway-1", resumed, reopened, cards);
            gateway.start();
            gateway.start();
            assertEquals(4, resumed.subs.size());
            assertNull(resumed.lastPublishedTaskId);
            assertTrue(gateway.cancelTask("waiting"));
            assertEquals(Status.CANCELED, reopened.getTask("waiting").status);
            assertEquals(2, resumed.subs.size());
            resumed.deliverResponse(CloudEventBuilder.v1().withId("running")
                .withType("org.apache.eventmesh.a2a.task.response").withSource(java.net.URI.create("agent/agent-A"))
                .withData("reply".getBytes(StandardCharsets.UTF_8)).build());
            assertEquals(Status.COMPLETED, reopened.getTask("running").status);
            assertEquals("reply", reopened.getTask("running").output);
            assertEquals("original", reopened.getTask("done").output);
            assertEquals(Status.PENDING, reopened.getTask("foreign").status);
            assertTrue(resumed.subs.isEmpty());
        } finally {
            gateway.shutdown();
            reopened.close();
        }
    }

    @Test
    void startupFailsOverdueWorkWithoutSubscribingOrPublishing(@TempDir Path dir) throws Exception {
        gateway.shutdown();
        var store = new RocksDBTaskStore(dir.toString());
        try {
            store.createTask("overdue", "agent-A", "gateway-1", "ping");
            Thread.sleep(60);
            gateway = new A2AGatewayService("test-ns", "gateway-1", transport, store, gateway.getAgentCardRegistry(), 25);
            gateway.start();
            assertEquals(Status.FAILED, store.getTask("overdue").status);
            assertTrue(transport.subs.isEmpty());
            assertNull(transport.lastPublishedTaskId);
        } finally {
            gateway.shutdown();
            store.close();
        }
    }

    @Test
    void incompleteRecoveryRollsBackAndCanBeRetried(@TempDir Path dir) throws Exception {
        gateway.shutdown();
        var store = new RocksDBTaskStore(dir.toString());
        try {
            store.createTask("resume", "agent-A", "gateway-1", "ping");
            transport.rejectStatus = true;
            gateway = new A2AGatewayService("test-ns", "gateway-1", transport, store, gateway.getAgentCardRegistry());
            assertThrows(IllegalStateException.class, gateway::start);
            assertTrue(transport.subs.isEmpty());
            assertEquals(Status.PENDING, store.getTask("resume").status);
            transport.rejectStatus = false;
            gateway.start();
            assertEquals(2, transport.subs.size());
            assertTrue(gateway.cancelTask("resume"));
        } finally {
            gateway.shutdown();
            store.close();
        }
    }

    @Test
    void leaseScanDoesNotSubscribeWhileInitialCreateIsInFlight() throws Exception {
        gateway.shutdown();
        final var renewed = new java.util.concurrent.CountDownLatch(2);
        final var release = new java.util.concurrent.CountDownLatch(1);
        var meta = new InMemoryMetaStore() {
            @Override
            public CreateResult createIfAbsent(String key, String value) {
                var result = super.createIfAbsent(key, value);
                try {
                    assertTrue(release.await(8, TimeUnit.SECONDS));
                } catch (InterruptedException error) {
                    throw new IllegalStateException(error);
                }
                return result;
            }

            @Override
            public boolean tryAcquire(String key, String expected, String next) {
                boolean applied = super.tryAcquire(key, expected, next);
                if (applied) {
                    renewed.countDown();
                }
                return applied;
            }
        };
        var shared = new MetaBackedTaskStore(meta, System::currentTimeMillis, 600L);
        gateway = new A2AGatewayService("test-ns", "gateway-1", transport, shared, gateway.getAgentCardRegistry());
        gateway.start();
        try (var workers = java.util.concurrent.Executors.newVirtualThreadPerTaskExecutor()) {
            var submitted = workers.submit(() -> gateway.submitTask("initial", "agent-A", "request", null));
            try {
                assertTrue(renewed.await(5, TimeUnit.SECONDS));
                assertTrue(transport.subs.isEmpty());
            } finally {
                release.countDown();
            }
            var future = submitted.get(3, TimeUnit.SECONDS);
            assertEquals("initial", transport.lastPublishedTaskId);
            assertTrue(gateway.cancelTask("initial"));
            assertEquals(A2AGatewayService.TaskState.CANCELLED, future.get().getState());
        }
    }

    @Test
    void takeoverRestoresOriginalReplyRouteWithoutPublishingAndExpiresOverdueTasks() throws Exception {
        gateway.shutdown();
        var meta = new InMemoryMetaStore();
        var clock = new AtomicLong(System.currentTimeMillis());
        var lost = new MetaBackedTaskStore(meta, clock::get, 300L);
        final var active = lost.createTask("active", "agent-A", "original", "ping", null, 20_000L);
        lost.createTask("overdue", "agent-A", "original", "ping", null, 0L);
        clock.addAndGet(400L);
        var survivor = new MetaBackedTaskStore(meta, clock::get, 300L);
        gateway = new A2AGatewayService("test-ns", "different", transport, survivor, gateway.getAgentCardRegistry());
        gateway.start();
        long limit = System.nanoTime() + TimeUnit.SECONDS.toNanos(5);
        while ((transport.subs.size() != 2 || survivor.getTask("overdue").status != Status.FAILED)
                && System.nanoTime() < limit) {
            Thread.sleep(20);
        }
        assertEquals(Status.FAILED, survivor.getTask("overdue").status);
        assertEquals(2, transport.subs.size());
        assertTrue(transport.subs.keySet().stream().allMatch(topic -> topic.endsWith("/original/active")));
        assertFalse(lost.updateStatus("active", active.taskEpoch, Status.CANCELED, null));
        transport.deliverResponse(CloudEventBuilder.v1().withId("active").withType("reply")
            .withSource(java.net.URI.create("agent/agent-A")).build());
        assertEquals(Status.COMPLETED, lost.getTask("active").status);
        assertTrue(transport.subs.isEmpty());
        assertNull(transport.lastPublishedTaskId);
    }

    @Test
    void sharedMetaTasksAreNotAdoptedByGatewayIdAlone() throws Exception {
        gateway.shutdown();
        var shared = new MetaBackedTaskStore(new InMemoryMetaStore());
        shared.createTask("shared", "agent-A", "gateway-1", "ping");
        gateway = new A2AGatewayService("test-ns", "gateway-1", transport, shared, gateway.getAgentCardRegistry());
        gateway.start();
        assertTrue(transport.subs.isEmpty());
        assertEquals(Status.PENDING, shared.getTask("shared").status);
    }

    @Test
    void syncSubmitDoesNotBlockUntilAgentReplies() throws Exception {
        // 1. The submit arrives while the agent has NOT replied yet. The old
        // implementation blocked the event loop here for up to 10 seconds
        // (future.get) — this assertion fails against the old code and only
        // passes against the callback-based rewrite.
        long start = System.nanoTime();
        channel.writeInbound(submitRequest("agent-A", true));
        long elapsedMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - start);
        assertTrue(elapsedMs < 5_000,
            "writeInbound must return before the agent replies (took " + elapsedMs + "ms)");
        // No response yet: the future is pending, so nothing has been written.
        assertNull(channel.readOutbound(),
            "no HTTP response may be written while the task is pending");

        // 2. The agent's reply completes the future — delivered from the test
        // thread, a foreign thread with respect to the EmbeddedChannel, which
        // is exactly the production threading model.
        String taskId = transport.awaitTaskId(2, TimeUnit.SECONDS);
        assertNotNull(taskId, "submit must publish the request event");
        CloudEvent reply = CloudEventBuilder.v1()
            .withId(taskId)
            .withType("org.apache.eventmesh.a2a.task.response")
            .withSource(java.net.URI.create("agent/agent-A"))
            .withDataContentType("application/json")
            .withData("\"pong\"".getBytes(StandardCharsets.UTF_8))
            .build();
        transport.deliverResponse(reply);

        // 3. The 200 + COMPLETED appears (embedded event loop runs writes
        // inline from the calling thread).
        FullHttpResponse resp = soleResponse();
        assertNotNull(resp, "the completed task must produce an HTTP response");
        assertEquals(HttpResponseStatus.OK, resp.status());
        assertTrue(bodyOf(resp).contains("COMPLETED"),
            "sync response body must carry the COMPLETED state: " + bodyOf(resp));
    }

    @Test
    void lateResponseStillCompletesTaskAfterHttpDeadline() throws Exception {
        final var quota = installGate(20);
        final String taskId = submitAndAwaitHttpTimeout();
        assertEquals(1, quota.currentUsage("anonymous", Resource.BACKLOG));
        transport.deliverResponse(CloudEventBuilder.v1().withId(taskId)
            .withType("org.apache.eventmesh.a2a.task.response").withSource(java.net.URI.create("agent/agent-A"))
            .withData("late".getBytes(StandardCharsets.UTF_8)).build());
        assertEquals(Status.COMPLETED, gateway.getTaskStore().getTask(taskId).status);
        assertEquals(0, quota.currentUsage("anonymous", Resource.BACKLOG));
        assertTrue(transport.subs.isEmpty());
        channel.runPendingTasks();
        assertNull(channel.readOutbound());
    }

    @Test
    void gatewayCanStillFailAnUnansweredTaskAfterHttpDeadline() throws Exception {
        gateway.shutdown();
        gateway = new A2AGatewayService("test-ns", "gateway-1", transport, gateway.getTaskStore(),
            gateway.getAgentCardRegistry(), 1000);
        gateway.start();
        final var quota = installGate(20);
        final String taskId = submitAndAwaitHttpTimeout();
        assertEquals(1, quota.currentUsage("anonymous", Resource.BACKLOG));
        long deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(5);
        while (!transport.subs.isEmpty() && System.nanoTime() < deadline) {
            Thread.sleep(10);
        }
        assertEquals(Status.FAILED, gateway.getTaskStore().getTask(taskId).status);
        assertEquals(0, quota.currentUsage("anonymous", Resource.BACKLOG));
        assertTrue(transport.subs.isEmpty());
        channel.runPendingTasks();
        assertNull(channel.readOutbound());
    }

    private String submitAndAwaitHttpTimeout() throws Exception {
        channel.writeInbound(submitRequest("agent-A", true));
        final String taskId = transport.awaitTaskId(1, TimeUnit.SECONDS);
        long deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(3);
        while (channel.outboundMessages().isEmpty() && System.nanoTime() < deadline) {
            Thread.sleep(10);
            channel.runPendingTasks();
        }
        FullHttpResponse response = soleResponse();
        assertNotNull(response);
        try {
            assertEquals(HttpResponseStatus.GATEWAY_TIMEOUT, response.status());
        } finally {
            response.release();
        }
        assertEquals(Status.PENDING, gateway.getTaskStore().getTask(taskId).status);
        assertEquals(2, transport.subs.size());
        return taskId;
    }

    @Test
    void unconfirmedMetaCreatesAreNotBadRequests() throws Exception {
        var unavailable = new org.apache.eventmesh.runtime.cluster.InMemoryMetaStore() {
            @Override
            public CreateResult createIfAbsent(String key, String value) {
                return CreateResult.FAILED;
            }
        };
        channel.finishAndReleaseAll();
        gateway.shutdown();
        gateway = new A2AGatewayService("test-ns", "gateway-1", transport,
            new org.apache.eventmesh.runtime.state.MetaBackedTaskStore(unavailable), gateway.getAgentCardRegistry());
        gateway.start();
        channel = new EmbeddedChannel(new A2AGatewayHttpHandler(gateway));
        for (boolean sync : new boolean[] {true, false}) {
            channel.writeInbound(submitRequest("agent-A", sync));
            expectStatus(HttpResponseStatus.SERVICE_UNAVAILABLE);
        }
        assertTrue(transport.subs.isEmpty());
    }

    @Test
    void syncSubmitFailureAnswersWithoutBlocking() {
        // A rejected submit (unknown agent) completes the future exceptionally.
        // The old path called .get() on the event loop, the raw ExecutionException
        // fell into the generic 500 branch; the callback path unwraps the cause
        // and maps IllegalArgumentException to 400 — same behavior as async.
        channel.writeInbound(submitRequest("agent-X", true));
        FullHttpResponse resp = soleResponse();
        assertNotNull(resp, "a rejected submit must answer, not hang");
        assertEquals(HttpResponseStatus.BAD_REQUEST, resp.status(),
            "unknown-agent rejection must surface as 400, not 500/hang");
        assertTrue(bodyOf(resp).contains("agent-X"),
            "the 400 must name the unknown agent: " + bodyOf(resp));
    }

    @Test
    void asyncSubmitStillAnswers202Immediately() {
        channel.writeInbound(submitRequest("agent-A", false));
        FullHttpResponse resp = soleResponse();
        assertNotNull(resp, "async submit must answer immediately");
        assertEquals(HttpResponseStatus.ACCEPTED, resp.status());
        assertTrue(bodyOf(resp).contains("task-async-"),
            "async ack body must carry the taskId: " + bodyOf(resp));
    }

    @Test
    void oneSlotGateTracksAsyncWorkRatherThanHttpRequests() throws Exception {
        final var quota = installGate();
        channel.writeInbound(new DefaultFullHttpRequest(HttpVersion.HTTP_1_1, HttpMethod.POST, "/a2a/tasks",
            Unpooled.copiedBuffer("{}", StandardCharsets.UTF_8)));
        expectStatus(HttpResponseStatus.BAD_REQUEST);
        assertEquals(0, quota.currentUsage("anonymous", Resource.BACKLOG));
        channel.writeInbound(submitRequest("missing", false));
        expectStatus(HttpResponseStatus.BAD_REQUEST);
        assertEquals(0, quota.currentUsage("anonymous", Resource.BACKLOG));

        channel.writeInbound(submitRequest("agent-A", false));
        expectStatus(HttpResponseStatus.ACCEPTED);
        assertEquals(1, quota.currentUsage("anonymous", Resource.BACKLOG));
        channel.writeInbound(submitRequest("agent-A", true));
        expectStatus(HttpResponseStatus.TOO_MANY_REQUESTS);
        assertEquals(1, quota.currentUsage("anonymous", Resource.BACKLOG));
        assertTrue(gateway.cancelTask(transport.awaitTaskId(1, TimeUnit.SECONDS)));
        assertEquals(0, quota.currentUsage("anonymous", Resource.BACKLOG));

        channel.writeInbound(submitRequest("agent-A", false));
        expectStatus(HttpResponseStatus.ACCEPTED);
        assertEquals(1, quota.currentUsage("anonymous", Resource.BACKLOG));
        channel.finishAndReleaseAll();
        assertEquals(1, quota.currentUsage("anonymous", Resource.BACKLOG));
        gateway.shutdown();
        assertEquals(0, quota.currentUsage("anonymous", Resource.BACKLOG));
    }

    @Test
    void serviceTimeoutReleasesAsyncCapacity() throws Exception {
        gateway.shutdown();
        gateway = new A2AGatewayService("test-ns", "gateway-1", transport, gateway.getTaskStore(),
            gateway.getAgentCardRegistry(), 300);
        gateway.start();
        final var quota = installGate();
        channel.writeInbound(submitRequest("agent-A", false));
        expectStatus(HttpResponseStatus.ACCEPTED);
        long deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(5);
        while (quota.currentUsage("anonymous", Resource.BACKLOG) > 0 && System.nanoTime() < deadline) {
            Thread.sleep(10);
        }
        assertEquals(0, quota.currentUsage("anonymous", Resource.BACKLOG));
        assertEquals(Status.FAILED, gateway.getTaskStore().getTask(transport.awaitTaskId(1, TimeUnit.SECONDS)).status);
    }

    @Test
    void synchronousTaskReturnsItsSlotWhenAgentReplies() throws Exception {
        var quota = installGate();
        channel.writeInbound(submitRequest("agent-A", true));
        assertEquals(1, quota.currentUsage("anonymous", Resource.BACKLOG));
        transport.deliverResponse(CloudEventBuilder.v1().withId(transport.awaitTaskId(1, TimeUnit.SECONDS))
            .withType("org.apache.eventmesh.a2a.task.response").withSource(java.net.URI.create("agent/agent-A"))
            .withData("done".getBytes(StandardCharsets.UTF_8)).build());
        expectStatus(HttpResponseStatus.OK);
        assertEquals(0, quota.currentUsage("anonymous", Resource.BACKLOG));
    }

    private TenantQuotaManager installGate() {
        return installGate(10_000);
    }

    private TenantQuotaManager installGate(long waitMs) {
        channel.finishAndReleaseAll();
        var quota = new TenantQuotaManager(100, 100, 100, 1, 60_000);
        channel = new EmbeddedChannel(new A2AGatewayHttpHandler(gateway, waitMs)
            .withSecurityGate(new SecurityGate(new FilterChain(), quota, null)));
        return quota;
    }

    private void expectStatus(HttpResponseStatus status) {
        FullHttpResponse response = soleResponse();
        assertNotNull(response);
        try {
            assertEquals(status, response.status());
        } finally {
            response.release();
        }
    }

    @Test
    void boundedTaskCacheEvictsWhenCapReached() {
        A2AGatewayService.BoundedTaskCache<String> cache =
            new A2AGatewayService.BoundedTaskCache<>(3);
        cache.put("t1", "p1");
        cache.put("t2", "p2");
        cache.put("t3", "p3");
        assertEquals("p1", cache.get("t1"));
        // The fourth insert trips the cap: some entry is evicted, the cache never exceeds 3.
        cache.put("t4", "p4");
        int surviving = 0;
        for (String id : new String[] {"t1", "t2", "t3", "t4"}) {
            if (cache.get(id) != null) {
                surviving++;
            }
        }
        assertEquals(3, surviving, "cache must hold at most 3 entries after eviction");
        assertEquals("p4", cache.get("t4"), "the newly inserted entry must survive");
    }

    @Test
    void cancellationRetainsTheOriginalEpochWhenHistoryIsEvicted() throws Exception {
        gateway.shutdown();
        gateway = new A2AGatewayService("test-ns", "gateway-1", transport, gateway.getTaskStore(),
            gateway.getAgentCardRegistry(), 10_000, 1);
        gateway.start();
        final var result = gateway.submitTask("active", "agent-A", "pending", "parent");
        assertEquals("parent", gateway.getTaskStatus("active").getParentTaskId());
        gateway.submitTask("other", "agent-A", "pending", "another-parent");
        assertNull(gateway.getTaskStatus("active").getParentTaskId());
        assertTrue(gateway.cancelTask("active"));
        assertEquals(Status.CANCELED, gateway.getTaskStore().getTask("active").status);
        assertEquals(A2AGatewayService.TaskState.CANCELLED, result.get(1, TimeUnit.SECONDS).getState());
        assertTrue(gateway.cancelTask("other"));
        assertTrue(transport.subs.isEmpty());
    }

    /**
     * Transport that publishes nothing and delivers nothing on its own: the
     * response callback for the gateway's per-task response topic is parked,
     * and the test triggers the delivery manually at the moment of its
     * choosing. The reply is delivered from the test thread — a foreign
     * thread with respect to the EmbeddedChannel, which is exactly the
     * production threading model.
     */
    static final class ManualReplyTransport implements A2AMessageTransport {
        private final ConcurrentHashMap<String, MessageCallback> subs = new ConcurrentHashMap<>();
        private volatile String lastPublishedTaskId;
        private boolean rejectStatus;

        @Override
        public void publish(String topic, CloudEvent event) {
            lastPublishedTaskId = event.getId();
        }

        @Override
        public String subscribe(String topicPattern, MessageCallback callback) {
            if (rejectStatus && topicPattern.contains("/status/")) {
                throw new IllegalStateException("status subscription unavailable");
            }
            subs.put(topicPattern, callback);
            return "sub-" + topicPattern;
        }

        @Override
        public void unsubscribe(String subscriptionId) {
            if (subscriptionId != null && subscriptionId.startsWith("sub-")) {
                subs.remove(subscriptionId.substring("sub-".length()));
            }
        }

        String awaitTaskId(long timeout, TimeUnit unit) throws InterruptedException {
            long deadlineNanos = System.nanoTime() + unit.toNanos(timeout);
            String id = lastPublishedTaskId;
            while (id == null && System.nanoTime() < deadlineNanos) {
                Thread.sleep(10);
                id = lastPublishedTaskId;
            }
            return id;
        }

        void deliverResponse(CloudEvent reply) {
            // The response topic ends with /response/{gatewayId}/{taskId}; the
            // status topic ends with /status/{gatewayId}/{taskId} — both end with
            // the taskId, so match on the exact response topic segment, not the suffix.
            for (java.util.Map.Entry<String, MessageCallback> e : subs.entrySet()) {
                if (e.getKey().contains("/response/") && e.getKey().endsWith("/" + reply.getId())) {
                    e.getValue().onMessage(e.getKey(), reply);
                    return;
                }
            }
            throw new IllegalStateException("no response subscription for task " + reply.getId());
        }
    }

    /** In-process TaskStore mirroring the A2AGatewayServiceTest stub. */
    static final class InProcessTaskStore implements TaskStore {
        private final ConcurrentHashMap<String, TaskRecord> table = new ConcurrentHashMap<>();
        private final AtomicLong epoch = new AtomicLong();

        @Override
        public TaskRecord createTask(String taskId, String agentId, String clientId, String input) {
            long now = System.currentTimeMillis();
            long e = epoch.incrementAndGet();
            TaskRecord rec = new TaskRecord(taskId, agentId, clientId, Status.PENDING,
                now, now, input, null, e);
            return table.putIfAbsent(taskId, rec) == null ? rec : null;
        }

        @Override
        public TaskRecord getTask(String taskId) {
            return table.get(taskId);
        }

        @Override
        public boolean updateStatus(String taskId, long expectedTaskEpoch, Status newStatus, String output) {
            TaskRecord rec = table.get(taskId);
            if (rec == null || rec.taskEpoch != expectedTaskEpoch) {
                return false;
            }
            rec.status = newStatus;
            rec.updatedAtMs = System.currentTimeMillis();
            rec.output = output;
            return true;
        }

        @Override
        public List<TaskRecord> listByAgent(String agentId, Status statusFilter) {
            List<TaskRecord> out = new ArrayList<>();
            for (TaskRecord r : table.values()) {
                if (!r.agentId.equals(agentId)) {
                    continue;
                }
                if (statusFilter != null && r.status != statusFilter) {
                    continue;
                }
                out.add(r);
            }
            return out;
        }

        @Override
        public List<TaskRecord> listByClient(String clientId, Status statusFilter) {
            List<TaskRecord> out = new ArrayList<>();
            for (TaskRecord r : table.values()) {
                if (!r.clientId.equals(clientId)) {
                    continue;
                }
                if (statusFilter != null && r.status != statusFilter) {
                    continue;
                }
                out.add(r);
            }
            return out;
        }

        @Override
        public List<String> expireStale(long olderThanMs) {
            long deadline = System.currentTimeMillis() - olderThanMs;
            List<String> expired = new ArrayList<>();
            for (TaskRecord r : table.values()) {
                if (r.updatedAtMs < deadline) {
                    expired.add(r.taskId);
                }
            }
            for (String id : expired) {
                table.remove(id);
            }
            return expired;
        }

        @Override
        public void flush() {
        }

        @Override
        public void close() {
            table.clear();
        }
    }
}
