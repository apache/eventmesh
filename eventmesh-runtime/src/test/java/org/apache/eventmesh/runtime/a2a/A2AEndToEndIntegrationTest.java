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
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.apache.eventmesh.api.storage.MeshStoragePlugin;
import org.apache.eventmesh.protocol.a2a.A2AClient;
import org.apache.eventmesh.runtime.boot.EventMeshApplication;
import org.apache.eventmesh.runtime.offset.InMemoryOffsetStore;
import org.apache.eventmesh.runtime.state.TaskStore.Status;
import org.apache.eventmesh.spi.EventMeshExtensionFactory;

import java.io.InputStream;
import java.io.OutputStream;
import java.net.HttpURLConnection;
import java.net.URL;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicReference;

import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;

import io.cloudevents.CloudEvent;
import io.cloudevents.core.builder.CloudEventBuilder;

/**
 * Issue #5482 acceptance (E2E on the stock runtime): <b>register, submit, agent reply,
 * COMPLETED</b> — over the real {@code UniIngressService} + {@code EventMeshA2ATransport}
 * (memory storage plugin, live pull-loop), not an in-process fake transport.
 *
 * <p>Reproduces the exact stock-runtime failure chain fixed here:
 * <ol>
 *   <li>no agent-registration path → {@code POST /a2a/tasks} always answered 400
 *       "Target agent not registered";</li>
 *   <li>wildcard {@code .../response/{gw}/+} subscriptions never matched a concrete
 *       {@code .../{gw}/{taskId}} publish (the ingress routes by literal topic key) →
 *       replies never reached the gateway;</li>
 *   <li>the callback key derived from the CE subject degenerated to {@code "default"}
 *       → every reply was dropped.</li>
 * </ol>
 * The agent side in this test is a second {@code EventMeshA2ATransport} polling the agent
 * request topic on the SAME runtime — the wire path is real end-to-end.</p>
 */
class A2AEndToEndIntegrationTest {

    private EventMeshApplication app;
    private EventMeshA2ATransport agentTransport;
    private Path taskDir;
    private int a2aPort;
    private String authToken;

    @BeforeEach
    void setUp() throws Exception {
        taskDir = Files.createTempDirectory("a2a-e2e-tasks");
        MeshStoragePlugin storage =
            EventMeshExtensionFactory.getExtension(MeshStoragePlugin.class, "memory");
        assertNotNull(storage, "memory storage plugin required (testImplementation dependency)");
        authToken = "e2e-token-1";
        app = new EventMeshApplication(storage, new InMemoryOffsetStore(), 0, 0);
        app.withA2aGateway(0,
            new org.apache.eventmesh.runtime.state.RocksDBTaskStore(taskDir.toString()),
            authToken);
        app.start();
        a2aPort = app.a2aGatewayPort();

        // The "agent": a second transport on the same ingress, subscribing to its request topic.
        agentTransport = new EventMeshA2ATransport(app.runtime().ingress(), "a2a-agent-e2e");
    }

    @Test
    void sdkSyncSubmitShouldNotReturnAnAsyncReceipt() throws Exception {
        assertEquals(200, postJson("/a2a/agents", "{\"name\":\"echo-sdk\"}", true));
        try (A2AClient client = A2AClient.builder().gatewayUrl("http://127.0.0.1:" + a2aPort)
            .agentName("echo-sdk").bearerToken(authToken).socketTimeoutMs(8000).build()) {
            client.setRequestHandler((taskId, message) -> "reply-" + message);
            client.setTransport(agentTransport);
            A2AClient.TaskResult result = client.sendTaskSync("echo-sdk", "hey", null);
            assertEquals("COMPLETED", result.getState());
            assertNotNull(result.getTaskId());
            assertEquals("reply-hey", result.getData());
            assertEquals("reply-hey", client.getTaskStatus(result.getTaskId()).getData());
            assertTrue(result.getTaskId().startsWith("task-"));
            assertEquals("COMPLETED", client.sendTask("echo-sdk", "again").get(10, TimeUnit.SECONDS).getState());
            assertEquals(false, client.cancelTask(result.getTaskId()));
            java.io.IOException missing = org.junit.jupiter.api.Assertions.assertThrows(java.io.IOException.class,
                () -> client.getTaskStatus("no-such-task"));
            assertTrue(missing.getMessage().contains("404"));
        }
    }

    @Test
    void sdkAsyncSubmitReturnsBeforeAnAgentReplies() throws Exception {
        assertEquals(200, postJson("/a2a/agents", "{\"name\":\"idle-sdk\"}", true));
        try (A2AClient client = A2AClient.builder().gatewayUrl("http://127.0.0.1:" + a2aPort)
            .agentName("idle-sdk").bearerToken(authToken).socketTimeoutMs(3000).build()) {
            String taskId = client.sendTaskAsync("idle-sdk", "hi", "parent");
            assertNotNull(taskId);
            assertEquals("SUBMITTED", client.getTaskStatus(taskId).getState());
            assertEquals("parent", client.getTaskStatus(taskId).getParentTaskId());
            assertTrue(client.cancelTask(taskId));
            assertEquals("CANCELLED", client.getTaskStatus(taskId).getState());
        }
    }

    @AfterEach
    void tearDown() throws Exception {
        if (agentTransport != null) {
            agentTransport.shutdown();
        }
        if (app != null) {
            try {
                app.shutdown();
            } catch (Exception ignored) {
                // best effort
            }
        }
    }

    @Test
    void rollingReplicaCloseLeavesTheOtherSdkDiscoverable() throws Exception {
        String url = "http://127.0.0.1:" + a2aPort;
        try (var survivor = A2AClient.builder().agentName("rolling").gatewayUrl(url).bearerToken(authToken).build()) {
            try (var old = A2AClient.builder().agentName("rolling").gatewayUrl(url).bearerToken(authToken).build()) {
                old.start();
                survivor.start();
                assertEquals(1, survivor.listAgents().stream().filter("rolling"::equals).count());
            }
            assertTrue(survivor.listAgents().contains("rolling"));
            assertEquals(404, postJson("/a2a/agents/rolling/heartbeat", "{}", true));
        }
        assertFalse(app.a2aGatewayService().getAgentCardRegistry().isAgentRegistered("rolling"));
    }

    @Test
    void sdkRenewsTheRoutingNameAndDeregistersOnClose() throws Exception {
        var card = org.apache.eventmesh.protocol.a2a.model.AgentCard.builder().name("display-name").description("sample").build();
        String agent = "sdk-echo";
        AtomicReference<String> token = new AtomicReference<>("incorrect");
        try (A2AClient client = A2AClient.builder().gatewayUrl("http://127.0.0.1:" + a2aPort)
            .agentName(agent).agentCard(card).heartbeatInterval(400).bearerToken(token::get).socketTimeoutMs(3000).build()) {
            Exception denied = assertThrows(Exception.class, client::start);
            assertTrue(denied.getMessage().contains("401"), denied::getMessage);
            token.set(authToken);
            client.start();
            assertEquals("display-name", card.getName());
            var registered = app.a2aGatewayService().getAgentCardRegistry().getCard(agent);
            assertNotNull(registered);
            assertEquals("sample", registered.getDescription());
            Thread.sleep(1800);
            assertTrue(client.listAgents().contains(agent));
            token.set("incorrect");
            long deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(5);
            while (app.a2aGatewayService().getAgentCardRegistry().isAgentRegistered(agent) && System.nanoTime() < deadline) {
                Thread.sleep(50);
            }
            assertFalse(app.a2aGatewayService().getAgentCardRegistry().isAgentRegistered(agent));
            token.set(authToken);
            client.registerAgentCard();
            assertTrue(client.listAgents().contains(agent));
        }
        assertFalse(app.a2aGatewayService().getAgentCardRegistry().isAgentRegistered(agent));
    }

    @Test
    void failedDeregistrationIsReportedAndCloseIsIdempotent() throws Exception {
        AtomicReference<String> token = new AtomicReference<>(authToken);
        try (A2AClient client = A2AClient.builder().gatewayUrl("http://127.0.0.1:" + a2aPort)
            .agentName("rejected-delete").bearerToken(token::get).build()) {
            client.registerAgentCard();
            token.set("incorrect");
            Exception denied = assertThrows(Exception.class, client::shutdown);
            assertTrue(denied.getMessage().contains("401"), denied::getMessage);
        }
    }

    @Test
    void gatewayAcceptsBothCardEnvelopesAndFlatTtl() throws Exception {
        assertEquals(200, postJson("/a2a/agents", "{\"card\":{\"name\":\"wrapped\"},\"ttlMs\":1234}", true),
            () -> lastResponseBody);
        assertTrue(lastResponseBody.contains("\"ttlMs\":1234"));
        assertEquals(200, postJson("/a2a/agents", "{\"name\":\"flat\",\"ttlMs\":4567}", true));
        assertTrue(lastResponseBody.contains("\"ttlMs\":4567"));
        assertEquals(400, postJson("/a2a/agents", "{\"card\":null}", true));
    }

    @Test
    void registerSubmitReplyComplete() throws Exception {
        String agentName = "echo-e2e";
        // 1. REGISTER the agent through the REST plane (#5482 contract: POST /a2a/agents).
        int regCode = postJson("/a2a/agents",
            "{\"name\":\"" + agentName + "\",\"description\":\"echo\",\"version\":\"1.0.0\"}",
            true);
        assertEquals(200, regCode, "agent registration must succeed via POST /a2a/agents");

        // Verify listing sees it.
        String listBody = getJson("/a2a/agents", true);
        assertTrue(listBody.contains(agentName), "registered agent must appear in GET /a2a/agents");

        // 2. The agent subscribes to its request topic on the real ingress and echoes back.
        String requestTopic = org.apache.eventmesh.protocol.a2a.A2ATopicFactory
            .agentRequestTopic("global", agentName);
        agentTransport.subscribe(requestTopic, (topic, event) -> {
            String taskId = event.getId();
            String message = event.getData() != null
                ? new String(event.getData().toBytes(), StandardCharsets.UTF_8) : "";
            String reply = "{\"echo\":\"" + message + "\"}";
            String gwId = app.a2aGatewayService().getGatewayId();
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

        // 3. SUBMIT a task through the REST plane (async).
        int submitCode = postJson("/a2a/tasks",
            "{\"targetAgent\":\"" + agentName + "\",\"message\":\"hello-e2e\",\"sync\":false}",
            true);
        assertEquals(202, submitCode, "async task submission must be accepted");
        String submitBody = lastResponseBody;
        String taskId = extractJsonField(submitBody, "taskId");
        assertNotNull(taskId, "submit response must carry a taskId: " + submitBody);

        // 4. Wait for the agent reply to complete the task (poll the gateway's snapshot).
        org.apache.eventmesh.runtime.state.TaskStore store =
            app.a2aGatewayService().getTaskStore();
        long deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(30);
        org.apache.eventmesh.runtime.state.TaskStore.TaskRecord rec = null;
        while (System.nanoTime() < deadline) {
            rec = store.getTask(taskId);
            if (rec != null && rec.status == Status.COMPLETED) {
                break;
            }
            Thread.sleep(100);
        }
        assertNotNull(rec, "task record must exist in the store");
        assertEquals(Status.COMPLETED, rec.status,
            "task must reach COMPLETED via the agent reply; got " + (rec == null ? "null" : rec.status)
                + " (taskId=" + taskId + ")");
        assertNotNull(rec.output, "completed task must carry the reply payload");
        assertTrue(rec.output.contains("hello-e2e"),
            "reply payload must echo the request: " + rec.output);
    }

    // ------------------------------------------------------------------
    // tiny HTTP helpers
    // ------------------------------------------------------------------

    @Test
    void sdkSeesCancellationAndCanReopenTheTerminalStream() throws Exception {
        assertEquals(200, postJson("/a2a/agents", "{\"name\":\"stream-sdk\"}", true));
        try (A2AClient client = streamingClient()) {
            String task = client.sendTaskAsync("stream-sdk", "message", null);
            java.util.List<String> states = new java.util.ArrayList<>();
            client.streamTaskStatus(task, (id, state, data) -> {
                assertEquals(task, id);
                states.add(state);
                if (states.size() == 1) {
                    assertTrue(app.a2aGatewayService().cancelTask(task));
                }
                return true;
            });
            assertEquals(java.util.List.of("SUBMITTED", "CANCELLED"), states);
            states.clear();
            client.streamTaskStatus(task, (id, state, data) -> states.add(state));
            assertEquals(java.util.List.of("CANCELLED"), states);
        }
    }

    @Test
    void sdkStopsWithoutDrainingAnOpenResponse() throws Exception {
        assertEquals(200, postJson("/a2a/agents", "{\"name\":\"stream-sdk\"}", true));
        try (A2AClient client = streamingClient()) {
            String task = client.sendTaskAsync("stream-sdk", "pending", null);
            for (int attempt = 0; attempt < 3; attempt++) {
                client.streamTaskStatus(task, (id, state, data) -> false);
            }
            assertTrue(client.cancelTask(task));
        }
    }

    private A2AClient streamingClient() {
        return A2AClient.builder().gatewayUrl("http://127.0.0.1:" + a2aPort)
            .agentName("stream-sdk").bearerToken(authToken).socketTimeoutMs(4000).build();
    }

    private String lastResponseBody;

    private int postJson(String path, String body, boolean withAuth) throws Exception {
        HttpURLConnection conn = (HttpURLConnection) new URL(
            "http://127.0.0.1:" + a2aPort + path).openConnection();
        conn.setRequestMethod("POST");
        conn.setDoOutput(true);
        conn.setRequestProperty("Content-Type", "application/json");
        conn.setRequestProperty("Connection", "close");
        if (withAuth) {
            conn.setRequestProperty("Authorization", "Bearer " + authToken);
        }
        try (OutputStream os = conn.getOutputStream()) {
            os.write(body.getBytes(StandardCharsets.UTF_8));
        }
        int code = conn.getResponseCode();
        try (InputStream is = code < 400 ? conn.getInputStream() : conn.getErrorStream()) {
            lastResponseBody = is != null ? new String(is.readAllBytes(), StandardCharsets.UTF_8) : "";
        } catch (Exception ignored) {
            lastResponseBody = "";
        }
        return code;
    }

    private String getJson(String path, boolean withAuth) throws Exception {
        HttpURLConnection conn = (HttpURLConnection) new URL(
            "http://127.0.0.1:" + a2aPort + path).openConnection();
        conn.setRequestMethod("GET");
        conn.setRequestProperty("Connection", "close");
        if (withAuth) {
            conn.setRequestProperty("Authorization", "Bearer " + authToken);
        }
        int code = conn.getResponseCode();
        try (InputStream is = code < 400 ? conn.getInputStream() : conn.getErrorStream()) {
            return is != null ? new String(is.readAllBytes(), StandardCharsets.UTF_8) : "";
        }
    }

    private static String extractJsonField(String json, String field) {
        // minimal "field":"value" extraction (values are simple ids in this test)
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
