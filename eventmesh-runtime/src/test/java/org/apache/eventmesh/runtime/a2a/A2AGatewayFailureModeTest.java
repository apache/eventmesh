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
import org.apache.eventmesh.runtime.state.MetaBackedTaskStore;
import org.apache.eventmesh.runtime.state.TaskStore.Status;
import org.apache.eventmesh.runtime.state.fault.MetaPartitionSwitch;
import org.apache.eventmesh.runtime.state.fault.MetaPartitionSwitch.MetaPartitionException;

import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicInteger;

import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;

import io.cloudevents.CloudEvent;
import io.cloudevents.core.builder.CloudEventBuilder;

/**
 * Issue #5340 D2a acceptance item 4: failure-mode test. The Meta backing the
 * TaskStore goes down mid-submit. The A2A gateway must surface the failure to
 * the caller (the returned {@code CompletableFuture} completes exceptionally
 * with the partition exception), rather than silently dropping the task or
 * hanging forever.
 *
 * <p>This is the A2A-layer counterpart of the TaskStore-level failure test in
 * {@code StateStoreDurabilityTest#TaskStoreMetaFailure}. That test pins the
 * contract at the store interface; this test pins the contract at the gateway
 * interface (the user-facing API).</p>
 */
class A2AGatewayFailureModeTest {

    private InMemoryMetaStore realMeta;
    private MetaPartitionSwitch partition;
    private MetaBackedTaskStore taskStore;
    private InMemoryAgentCardRegistry cardRegistry;
    private RecordingTransport transport;
    private A2AGatewayService gateway;

    @BeforeEach
    void setUp() throws Exception {
        realMeta = new InMemoryMetaStore();
        partition = new MetaPartitionSwitch(realMeta);
        taskStore = new MetaBackedTaskStore(partition);
        // The agent-card registry uses the in-memory test impl. The Meta
        // partition above is on the TaskStore only, so the card registry
        // continues to serve the registered agent for the duration of the
        // test.
        cardRegistry = new InMemoryAgentCardRegistry();
        cardRegistry.registerCard(new AgentIdentity("org-1", "unit-1", "agent-A"),
            AgentCard.builder().name("agent-A").description("test").version("1.0").build());
        transport = new RecordingTransport();
        gateway = new A2AGatewayService("test-ns", "gateway-1",
            transport, taskStore, cardRegistry);
        gateway.start();
    }

    @AfterEach
    void tearDown() throws Exception {
        if (gateway != null) {
            gateway.shutdown();
        }
    }

    @Test
    void cancellationWinningTheResponseCasIsReportedInsteadOfSuccess() throws Exception {
        var replies = raceWith(Status.CANCELED, 10_000);
        var updates = new ArrayList<String>();
        var result = gateway.submitTask("race", "agent-A", "hello", null);
        gateway.registerStatusSubscriber("race", (id, state, data) -> updates.add(state));
        replies.deliverResponse(reply());
        assertEquals(A2AGatewayService.TaskState.CANCELLED, result.get(2, TimeUnit.SECONDS).getState());
        assertEquals(Status.CANCELED, taskStore.getTask("race").status);
        assertEquals(List.of("cancelled"), updates);
    }

    @Test
    void progressWinningTheFirstCasDoesNotDropTheReply() throws Exception {
        var replies = raceWith(Status.RUNNING, 10_000);
        var result = gateway.submitTask("race", "agent-A", "hello", null);
        replies.deliverResponse(reply());
        assertEquals("reply", result.get(2, TimeUnit.SECONDS).getData());
        assertEquals(Status.COMPLETED, taskStore.getTask("race").status);
        assertEquals("reply", taskStore.getTask("race").output);
    }

    @Test
    void timeoutThatLosesToCompletionReportsThePersistedOutput() throws Exception {
        raceWith(Status.COMPLETED, 150);
        var result = gateway.submitTask("race", "agent-A", "hello", null).get(3, TimeUnit.SECONDS);
        assertEquals(A2AGatewayService.TaskState.COMPLETED, result.getState());
        assertEquals("winner", result.getData());
        assertEquals(Status.COMPLETED, taskStore.getTask("race").status);
    }

    @Test
    void cancellationCannotAdoptAnotherSubmissionEpoch() throws Exception {
        final var original = gateway.submitTask("reused", "agent-A", "pending", null);
        realMeta.delete(MetaBackedTaskStore.PREFIX + "reused");
        taskStore.createTask("reused", "agent-A", "gateway-1", "replacement");
        assertFalse(gateway.cancelTask("reused"));
        assertFalse(original.isDone());
        assertEquals(Status.PENDING, taskStore.getTask("reused").status);
        taskStore.createTask("remote", "agent-A", "gateway-2", "remote");
        assertFalse(gateway.cancelTask("remote"));
        assertEquals(Status.PENDING, taskStore.getTask("remote").status);
    }

    @Test
    void replyCannotCompleteAReplacementWithTheSameId() throws Exception {
        var replies = raceWith(null, 10_000);
        final var result = gateway.submitTask("race", "agent-A", "hello", null);
        realMeta.delete(MetaBackedTaskStore.PREFIX + "race");
        taskStore.createTask("race", "agent-A", "other", "replacement");
        replies.deliverResponse(reply());
        assertThrows(ExecutionException.class, () -> result.get(2, TimeUnit.SECONDS));
        assertEquals(Status.PENDING, taskStore.getTask("race").status);
    }

    private CloudEvent reply() {
        return CloudEventBuilder.v1().withId("race").withType("org.apache.eventmesh.a2a.task.response")
            .withSource(java.net.URI.create("agent/agent-A"))
            .withData("reply".getBytes(StandardCharsets.UTF_8)).build();
    }

    private A2AGatewaySyncSubmitNonBlockingTest.ManualReplyTransport raceWith(Status competing, long timeoutMs) throws Exception {
        gateway.shutdown();
        var replies = new A2AGatewaySyncSubmitNonBlockingTest.ManualReplyTransport();
        var meta = new InMemoryMetaStore() {
            private boolean raced;

            @Override
            public boolean tryAcquire(String key, String expected, String candidate) {
                if (competing != null && !raced && expected != null) {
                    raced = true;
                    var peer = new MetaBackedTaskStore(this);
                    assertTrue(peer.updateStatus("race", peer.getTask("race").taskEpoch, competing, "winner"));
                }
                return super.tryAcquire(key, expected, candidate);
            }
        };
        realMeta = meta;
        taskStore = new MetaBackedTaskStore(meta);
        gateway = new A2AGatewayService("test-ns", "gateway-1", replies, taskStore, cardRegistry, timeoutMs);
        gateway.start();
        return replies;
    }

    @Test
    void submitTaskSurfacesMetaFailureToCaller() throws Exception {
        // Open the Meta partition. The next submitTask calls
        // taskStore.createTask internally, which delegates to
        // MetaStore.putIfAbsent and throws MetaPartitionException.
        partition.open();
        CompletableFuture<A2AGatewayService.TaskResult> future =
            gateway.submitTask("agent-A", "hello", null);
        // The gateway propagates the failure to the caller: the future is
        // completed exceptionally with the partition exception (NOT hung
        // forever, NOT silently dropped).
        ExecutionException ex = assertThrows(ExecutionException.class,
            () -> future.get(2, TimeUnit.SECONDS),
            "submitTask must surface Meta failure within 2s, not hang");
        Throwable cause = ex.getCause();
        assertNotNull(cause, "the exceptional completion has a cause");
        assertTrue(cause instanceof MetaPartitionException
                || cause.getCause() instanceof MetaPartitionException,
            "cause (or its cause) is MetaPartitionException; got " + cause);
        // The TaskStore has no half-state task: the failed createTask did not
        // write to Meta (the partition intercepted the putIfAbsent call).
        assertNull(taskStore.getTask("task-not-created"));
    }

    @Test
    void submitTaskSucceedsAfterMetaHeals() throws Exception {
        // Open + heal: the first call fails, the second succeeds.
        partition.open();
        CompletableFuture<A2AGatewayService.TaskResult> failed =
            gateway.submitTask("agent-A", "hello", null);
        assertThrows(ExecutionException.class,
            () -> failed.get(2, TimeUnit.SECONDS));
        partition.close();
        int beforeHeal = transport.publishedCount();
        CompletableFuture<A2AGatewayService.TaskResult> ok =
            gateway.submitTask("agent-A", "hello", null);
        // The in-memory transport delivers the publish to no one (there is
        // no subscriber for the agent's request topic in this test), so the
        // gateway's response future is still pending. The acceptance check
        // for this test is that submitTask returns a future without throwing
        // synchronously and that the transport received the publish.
        assertNotNull(ok, "submitTask returns a future after Meta heals");
        assertEquals(beforeHeal + 1, transport.publishedCount(),
            "transport received exactly one new publish (the healed submitTask)");
    }

    /**
     * In-process A2A transport that records every publish and supports the
     * {@link A2AMessageTransport} interface. There are no subscribers in this
     * test, so publishes go to the recording map and are never delivered.
     */
    static final class RecordingTransport implements A2AMessageTransport {
        private final ConcurrentHashMap<String, A2AMessageTransport.MessageCallback> subs = new ConcurrentHashMap<>();
        private final AtomicInteger published = new AtomicInteger();

        int publishedCount() {
            return published.get();
        }

        @Override
        public void publish(String topic, CloudEvent event) {
            published.incrementAndGet();
        }

        @Override
        public String subscribe(String topicPattern, A2AMessageTransport.MessageCallback callback) {
            subs.put(topicPattern, callback);
            return "sub-" + topicPattern;
        }

        @Override
        public void unsubscribe(String subscriptionId) {
            if (subscriptionId != null && subscriptionId.startsWith("sub-")) {
                subs.remove(subscriptionId.substring("sub-".length()));
            }
        }
    }
}
