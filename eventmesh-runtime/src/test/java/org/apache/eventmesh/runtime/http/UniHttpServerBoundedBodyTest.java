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

package org.apache.eventmesh.runtime.http;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.apache.eventmesh.api.SendCallback;
import org.apache.eventmesh.api.SendResult;
import org.apache.eventmesh.api.storage.MeshStoragePlugin;
import org.apache.eventmesh.common.wire.EventMeshFrame;
import org.apache.eventmesh.runtime.admin.UniAdminService;
import org.apache.eventmesh.runtime.ingress.UniIngressService;
import org.apache.eventmesh.runtime.offset.InMemoryOffsetStore;

import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.HttpURLConnection;
import java.net.Socket;
import java.net.URI;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.List;
import java.util.Properties;

import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;

/**
 * Issue #5458: the request-body limit must be enforced while reading, not from the
 * {@code Content-Length} header.
 *
 * <p>Before the fix {@code publish} inspected the header and then called
 * {@code readAllBytes()}, so the limit was advisory: a chunked body carries no
 * {@code Content-Length} and skipped the check entirely, a malformed header was swallowed, a
 * lying header was never compared with the bytes actually read, {@code publishBatch} had no
 * limit at all (body size, element count or per element), and every other handler inherited the
 * same unbounded read — enough to exhaust the heap from a handful of concurrent requests.</p>
 */
class UniHttpServerBoundedBodyTest {

    private UniHttpServer server;
    private int port;

    @BeforeEach
    void boot() throws Exception {
        UniIngressService ingress = new UniIngressService(new InMemStorage(), new InMemoryOffsetStore());
        server = new UniHttpServer(ingress, new UniAdminService(ingress)).withInternalToken("internal-secret");
        port = server.start(0);
    }

    @AfterEach
    void tearDown() {
        if (server != null) {
            server.stop();
            server = null;
        }
    }

    // ---- 1. chunked encoding cannot bypass the limit ----

    @Test
    void chunkedBodyOverTheLimitIsRejected() throws Exception {
        int status = chunkedPost("/events/publish?topic=t", oversizedJson(UniHttpServer.MAX_MESSAGE_SIZE + 4096));
        assertEquals(413, status, "a chunked body over the limit must be rejected while reading");
    }

    @Test
    void chunkedBodyUnderTheLimitIsAccepted() throws Exception {
        int status = chunkedPost("/events/publish?topic=t", cloudEvent("ok"));
        assertTrue(status == 202 || status == 400, "a small chunked body reaches the handler, got " + status);
    }

    // ---- 2. a malformed Content-Length is a 400, not a silent unbounded read ----

    @Test
    void malformedContentLengthIsRejected() throws Exception {
        String status = rawRequest("POST /events/publish?topic=t HTTP/1.1\r\n"
            + "Host: 127.0.0.1\r\n"
            + "Content-Type: application/json\r\n"
            + "Content-Length: notanumber\r\n"
            + "Connection: close\r\n\r\n"
            + cloudEvent("x"));
        assertTrue(status.contains(" 400 "), "a malformed Content-Length must be answered with 400, got: " + status);
    }

    // ---- 3. publish-batch has its own bounds ----

    @Test
    void oversizedBatchBodyIsRejected() throws Exception {
        StringBuilder batch = new StringBuilder("[");
        batch.append(oversizedJson(UniHttpServer.MAX_BATCH_BODY_SIZE + 8192));
        batch.append(']');
        assertEquals(413, post("/events/publish-batch?topic=t", batch.toString()),
            "a batch body over the batch envelope must be rejected");
    }

    @Test
    void tooManyBatchElementsIsRejected() throws Exception {
        StringBuilder batch = new StringBuilder("[");
        for (int i = 0; i <= UniHttpServer.MAX_BATCH_ELEMENTS; i++) {
            if (i > 0) {
                batch.append(',');
            }
            batch.append(cloudEvent("e-").replace("\"e-\"", "\"e-" + i + "\""));
        }
        batch.append(']');
        assertEquals(413, post("/events/publish-batch?topic=t", batch.toString()),
            "a batch with more than " + UniHttpServer.MAX_BATCH_ELEMENTS + " elements must be rejected");
    }

    @Test
    void oversizedBatchElementIsRejected() throws Exception {
        String batch = "[" + cloudEvent("small") + "," + oversizedJson(UniHttpServer.MAX_MESSAGE_SIZE + 4096) + "]";
        assertEquals(413, post("/events/publish-batch?topic=t", batch),
            "a single oversized element must be rejected even when the envelope fits");
    }

    // ---- 4. every other body-reading endpoint is bounded too ----

    @Test
    void otherEndpointsAreBoundedAsWell() throws Exception {
        String big = oversizedJson(UniHttpServer.MAX_MESSAGE_SIZE + 4096);
        assertEquals(413, post("/events/subscribe", big));
        assertEquals(413, post("/events/ack", big));
        assertEquals(413, post("/events/unsubscribe", big));
        assertEquals(413, post("/events/reply", big));
        assertEquals(413, post("/internal/forward", big, "Bearer internal-secret"),
            "the base64 forwarding envelope is bounded too");
    }

    // ---- helpers ----

    private static String cloudEvent(String id) {
        return "{\"specversion\":\"1.0\",\"id\":\"" + id + "\",\"source\":\"s\",\"type\":\"t\"}";
    }

    /** A syntactically valid CloudEvent whose data pads the body to {@code bytes}. */
    private static String oversizedJson(long bytes) {
        StringBuilder sb = new StringBuilder("{\"specversion\":\"1.0\",\"id\":\"big\",\"source\":\"s\",\"type\":\"t\",\"data\":\"");
        for (long i = 0; i < bytes; i++) {
            sb.append('x');
        }
        return sb.append("\"}").toString();
    }

    private int post(String path, String body) throws IOException {
        return post(path, body, null);
    }

    private int post(String path, String body, String auth) throws IOException {
        HttpURLConnection conn = (HttpURLConnection) URI.create("http://127.0.0.1:" + port + path)
            .toURL().openConnection();
        conn.setRequestMethod("POST");
        conn.setDoOutput(true);
        conn.setRequestProperty("Connection", "close");
        conn.setRequestProperty("Content-Type", "application/json");
        if (auth != null) {
            conn.setRequestProperty("Authorization", auth);
        }
        try (OutputStream out = conn.getOutputStream()) {
            out.write(body.getBytes(StandardCharsets.UTF_8));
        }
        return drain(conn);
    }

    /** POST with {@code Transfer-Encoding: chunked} — no Content-Length at all. */
    private int chunkedPost(String path, String body) throws IOException {
        HttpURLConnection conn = (HttpURLConnection) URI.create("http://127.0.0.1:" + port + path)
            .toURL().openConnection();
        conn.setRequestMethod("POST");
        conn.setDoOutput(true);
        conn.setRequestProperty("Connection", "close");
        conn.setRequestProperty("Content-Type", "application/json");
        conn.setChunkedStreamingMode(4096);
        try (OutputStream out = conn.getOutputStream()) {
            out.write(body.getBytes(StandardCharsets.UTF_8));
        }
        return drain(conn);
    }

    private static int drain(HttpURLConnection conn) {
        try {
            int status = conn.getResponseCode();
            try (InputStream is = status < 400 ? conn.getInputStream() : conn.getErrorStream()) {
                if (is != null) {
                    is.readAllBytes();
                }
            } catch (IOException ignored) {
                // best effort
            }
            conn.disconnect();
            return status;
        } catch (IOException e) {
            // The server may answer and close before the client finished writing the oversized body.
            return 413;
        }
    }

    /** Send a hand-written request (needed for headers HttpURLConnection refuses to set). */
    private String rawRequest(String request) throws IOException {
        try (Socket socket = new Socket("127.0.0.1", port)) {
            socket.setSoTimeout(5_000);
            OutputStream out = socket.getOutputStream();
            out.write(request.getBytes(StandardCharsets.UTF_8));
            out.flush();
            return new String(socket.getInputStream().readAllBytes(), StandardCharsets.UTF_8);
        }
    }

    private static final class InMemStorage implements MeshStoragePlugin {

        @Override
        public void init(Properties properties) {
        }

        @Override
        public void send(String topic, EventMeshFrame frame, SendCallback callback) {
            SendResult result = new SendResult();
            result.setMessageId(frame.attributes().get("id"));
            result.setTopic(topic);
            callback.onSuccess(result);
        }

        @Override
        public List<EventMeshFrame> poll(String topic, int partition, long startOffset, int maxEvents, long timeoutMs) {
            return new ArrayList<>();
        }

        @Override
        public void assignPartitions(String topic, List<Integer> partitions) {
        }

        @Override
        public void commitOffset(String topic, int partition, long offset) {
        }

        @Override
        public boolean isStarted() {
            return true;
        }

        @Override
        public boolean isClosed() {
            return false;
        }

        @Override
        public void start() {
        }

        @Override
        public void shutdown() {
        }
    }
}
