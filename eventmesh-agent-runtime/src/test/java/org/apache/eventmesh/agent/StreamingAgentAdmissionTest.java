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

package org.apache.eventmesh.agent;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.apache.eventmesh.agent.llm.LlmClient;
import org.apache.eventmesh.agent.llm.LlmCompletion;
import org.apache.eventmesh.agent.llm.ToolSpec;
import org.apache.eventmesh.agent.tool.ToolRegistry;
import org.apache.eventmesh.client.cloudevents.CloudEventsClient;
import org.apache.eventmesh.common.stream.StreamChunk;
import org.apache.eventmesh.common.stream.StreamRequest;
import org.apache.eventmesh.common.wire.WireCodecs;

import java.io.OutputStream;
import java.lang.reflect.Method;
import java.net.InetSocketAddress;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CopyOnWriteArrayList;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.function.Consumer;

import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;

import com.sun.net.httpserver.HttpServer;

/**
 * Issue #5451: the agent stream path must have admission control, its session counter must be
 * exception-safe, and a terminal chunk must be delivered when a failure is reported.
 */
class StreamingAgentAdmissionTest {

    private HttpServer server;
    private final List<byte[]> published = new CopyOnWriteArrayList<>();
    private final AtomicInteger publishAttempts = new AtomicInteger();
    private volatile int publishStatus = 202;

    @BeforeEach
    void startFakeRuntime() throws Exception {
        server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
        server.createContext("/events/lite/publish-bytes", exchange -> {
            byte[] body = exchange.getRequestBody().readAllBytes();
            publishAttempts.incrementAndGet();
            published.add(body);
            exchange.sendResponseHeaders(publishStatus, -1);
            try (OutputStream os = exchange.getResponseBody()) {
                os.write(new byte[0]);
            }
            exchange.close();
        });
        server.start();
    }

    @AfterEach
    void stopFakeRuntime() {
        if (server != null) {
            server.stop(0);
        }
        System.clearProperty("agent.stream.maxConcurrent");
        System.clearProperty("agent.stream.minIntervalMs");
    }

    private StreamingAgent agent(LlmClient llm, ConversationMemory memory) {
        CloudEventsClient client = CloudEventsClient.builder()
            .runtimeUrl("http://127.0.0.1:" + server.getAddress().getPort())
            .clientId("agent-test")
            .build();
        return new StreamingAgent(client, "agent-parent", "agent-1", llm, memory, new ToolRegistry());
    }

    private static byte[] requestFrame(String sessionId) {
        return WireCodecs.get().encode(StreamRequest.builder()
            .sessionId(sessionId)
            .replyTo("client-parent#client.c1")
            .prompt("hello")
            .model("test-model")
            .build());
    }

    private static void handle(StreamingAgent agent, byte[] frame) throws Exception {
        Method m = StreamingAgent.class.getDeclaredMethod("handleRequest", byte[].class);
        m.setAccessible(true);
        m.invoke(agent, frame);
    }

    private List<StreamChunk> chunks() {
        return published.stream().map(b -> WireCodecs.get().decodeChunk(b)).toList();
    }

    @Test
    void requestAtCapacityIsRejectedWithATerminalChunk() throws Exception {
        System.setProperty("agent.stream.maxConcurrent", "1");
        CountDownLatch inLlm = new CountDownLatch(1);
        CountDownLatch release = new CountDownLatch(1);

        StreamingAgent agent = agent(new BlockingLlm(inLlm, release), new NoopMemory());

        Thread first = new Thread(() -> {
            try {
                handle(agent, requestFrame("agent-1:s1"));
            } catch (Exception e) {
                throw new RuntimeException(e);
            }
        });
        first.start();
        assertTrue(inLlm.await(10, TimeUnit.SECONDS), "the first request must reach the LLM");
        assertEquals(1, agent.activeSessions(), "the first request must be counted as in flight");

        // The second request must be refused rather than queued behind the first one.
        handle(agent, requestFrame("agent-1:s2"));

        assertEquals(1, agent.rejectedStreamCount(), "the second request must be rejected");
        assertEquals(1, agent.activeSessions(), "a rejected request must not occupy a session slot");
        StreamChunk terminal = chunks().get(chunks().size() - 1);
        assertTrue(terminal.isDone(), "the rejection must be answered with a terminal chunk");
        assertTrue(terminal.getError() != null && terminal.getError().contains("agent busy"),
            "the terminal chunk must explain the rejection: " + terminal.getError());

        release.countDown();
        first.join(10_000);
        assertEquals(0, agent.activeSessions(), "the counter must return to zero");
    }

    @Test
    void sessionCounterIsReleasedWhenHistoryLookupThrows() throws Exception {
        StreamingAgent agent = agent(new EchoLlm(), new ThrowingMemory());

        handle(agent, requestFrame("agent-1:s1"));

        assertEquals(0, agent.activeSessions(),
            "an exception before the LLM call must not leak the in-flight session counter");
        assertEquals(1, agent.acceptedStreamCount());
        StreamChunk terminal = chunks().get(chunks().size() - 1);
        assertTrue(terminal.isDone(), "the failure must still be answered with a terminal chunk");
    }

    @Test
    void terminalChunkIsRetriedWhenTheRuntimeRejectsThePublish() throws Exception {
        publishStatus = 500;
        StreamingAgent agent = agent(new FailingLlm(), new NoopMemory());

        handle(agent, requestFrame("agent-1:s1"));

        assertTrue(publishAttempts.get() >= 2,
            "the terminal chunk must be retried when the first publish does not reach the runtime, attempts="
                + publishAttempts.get());
        assertEquals(0, agent.activeSessions(), "the counter must return to zero");
    }

    @Test
    void undecodableFrameIsDroppedWithoutLeakingTheCounter() throws Exception {
        StreamingAgent agent = agent(new EchoLlm(), new NoopMemory());

        handle(agent, new byte[] {1, 2, 3, 4});

        assertEquals(0, agent.activeSessions(), "an undecodable frame must not touch the counter");
        assertEquals(1, agent.rejectedStreamCount(), "an undecodable frame must be counted as rejected");
    }

    private static final class NoopMemory implements ConversationMemory {

        @Override
        public List<Map<String, String>> get(String conversationId) {
            return new java.util.ArrayList<>();
        }

        @Override
        public void appendTurn(String conversationId, String userPrompt, String assistantAnswer) {
            // no-op
        }
    }

    private static final class ThrowingMemory implements ConversationMemory {

        @Override
        public List<Map<String, String>> get(String conversationId) {
            throw new IllegalStateException("history store unavailable");
        }

        @Override
        public void appendTurn(String conversationId, String userPrompt, String assistantAnswer) {
            // no-op
        }
    }

    private static final class EchoLlm implements LlmClient {

        @Override
        public void stream(List<Map<String, String>> messages, String model, Consumer<String> chunkCb) {
            chunkCb.accept("hi");
        }

        @Override
        public LlmCompletion chat(List<Map<String, String>> messages, List<ToolSpec> tools, String model) {
            return new LlmCompletion("hi", null);
        }
    }

    private static final class FailingLlm implements LlmClient {

        @Override
        public void stream(List<Map<String, String>> messages, String model, Consumer<String> chunkCb)
            throws Exception {
            throw new IllegalStateException("llm unavailable");
        }

        @Override
        public LlmCompletion chat(List<Map<String, String>> messages, List<ToolSpec> tools, String model)
            throws Exception {
            throw new IllegalStateException("llm unavailable");
        }
    }

    private static final class BlockingLlm implements LlmClient {

        private final CountDownLatch entered;
        private final CountDownLatch release;

        private BlockingLlm(CountDownLatch entered, CountDownLatch release) {
            this.entered = entered;
            this.release = release;
        }

        @Override
        public void stream(List<Map<String, String>> messages, String model, Consumer<String> chunkCb)
            throws Exception {
            entered.countDown();
            assertTrue(release.await(15, TimeUnit.SECONDS), "the test must release the LLM call");
            chunkCb.accept("hi");
        }

        @Override
        public LlmCompletion chat(List<Map<String, String>> messages, List<ToolSpec> tools, String model) {
            return new LlmCompletion("hi", null);
        }
    }
}
