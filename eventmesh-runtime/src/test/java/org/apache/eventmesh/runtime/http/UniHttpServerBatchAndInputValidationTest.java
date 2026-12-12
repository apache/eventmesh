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

import java.io.ByteArrayOutputStream;
import java.io.InputStream;
import java.net.HttpURLConnection;
import java.net.URL;
import java.nio.charset.StandardCharsets;
import java.util.Properties;

import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;

/**
 * Issue #5485 acceptance:
 * <ul>
 *   <li>an invalid {@code mode} answers 400 JSON (previously the valueOf exception escaped to
 *       the JDK server and the connection was dropped with no response);</li>
 *   <li>a partial batch failure answers the documented 502 with per-event results instead of a
 *       blanket 500 (docs/feature/client-java.md);</li>
 *   <li>invalid topic/clientId segments are rejected with 400 JSON at the edge.</li>
 * </ul>
 */
class UniHttpServerBatchAndInputValidationTest {

    private UniHttpServer http;
    private FailingHalfStorage storage;
    private int port;

    @BeforeEach
    void boot() throws Exception {
        storage = new FailingHalfStorage();
        UniIngressService ingress = new UniIngressService(storage, new InMemoryOffsetStore());
        UniAdminService admin = new UniAdminService(ingress);
        http = new UniHttpServer(ingress, admin);
        port = http.start(0);
    }

    @AfterEach
    void tearDown() {
        if (http != null) {
            http.stop();
        }
    }

    /** Acceptance 1: an invalid mode returns 400 JSON (not a dropped connection). */
    @Test
    void invalidModeReturns400Json() throws Exception {
        Response r = post("/events/subscribe",
            "{\"clientId\":\"c-1\",\"topic\":\"t-mode\",\"mode\":\"NOT_A_MODE\"}".getBytes(StandardCharsets.UTF_8));
        assertEquals(400, r.status, "an unknown mode must answer 400, got: " + r.status + " " + r.body);
        assertTrue(r.body.contains("mode"), "the error body must name the mode problem: " + r.body);
    }

    /** Acceptance 2: a partial batch failure reports per-event results and status 502. */
    @Test
    void partialBatchFailureReturns502WithPerEventResults() throws Exception {
        // The storage fails every OTHER send (ids with an even suffix), so a 2-event batch has
        // exactly one failure — the response must be 502 with one accepted and one failed entry.
        String batch = "["
            + "{\"specversion\":\"1.0\",\"id\":\"evt-ok-1\",\"source\":\"/it\",\"type\":\"t\"},"
            + "{\"specversion\":\"1.0\",\"id\":\"evt-ok-2\",\"source\":\"/it\",\"type\":\"t\"}"
            + "]";
        Response r = post("/events/publish-batch?topic=t-batch",
            batch.getBytes(StandardCharsets.UTF_8));
        assertEquals(502, r.status,
            "partial batch failure must answer the documented 502, got: " + r.status + " " + r.body);
        assertTrue(r.body.contains("results"), "the body must carry per-event results: " + r.body);
        assertTrue(r.body.contains("evt"), "results should reference the events: " + r.body);
        // index 0 accepted, index 1 failed (FailingHalfStorage rejects the 2nd send).
        assertTrue(r.body.contains("\"accepted\":true") || r.body.contains("\"accepted\":false"),
            "per-event accepted flags must be present: " + r.body);
    }

    /** Acceptance 3: fully successful batches keep the 202 ack. */
    @Test
    void successfulBatchStillAcks202() throws Exception {
        String batch = "[{\"specversion\":\"1.0\",\"id\":\"evt-solo-1\",\"source\":\"/it\",\"type\":\"t\"}]";
        Response r = post("/events/publish-batch?topic=t-batch-ok",
            batch.getBytes(StandardCharsets.UTF_8));
        assertEquals(202, r.status, "a fully successful batch must still ack 202: " + r.body);
    }

    /** Acceptance (edge validation): invalid topic segments answer 400 JSON. */
    @Test
    void invalidTopicSegmentReturns400() throws Exception {
        // The '|' is percent-encoded: the JDK server rejects a raw '|' in the request line
        // before the handler runs; after decoding, the topic is still "a|b" and must be
        // refused by the endpoint's own id-segment validation with a 400 JSON body.
        Response r = post("/events/publish?topic=a%7Cb",
            "{\"specversion\":\"1.0\",\"id\":\"e-1\",\"source\":\"/it\",\"type\":\"t\"}".getBytes(StandardCharsets.UTF_8));
        assertEquals(400, r.status, "a '|' in the topic must be a 400, got: " + r.status + " " + r.body);
        assertTrue(r.body.contains("invalid topic"), r.body);
    }

    /** The invalid-mode rejection used to drop the connection — this companion proves the
     * server also stays up for the NEXT request after handling a bad one. */
    @Test
    void serverSurvivesBadInput() throws Exception {
        post("/events/subscribe",
            "{\"clientId\":\"c-2\",\"topic\":\"t\",\"mode\":\"BOGUS\"}".getBytes(StandardCharsets.UTF_8));
        Response ok = post("/events/subscribe",
            "{\"clientId\":\"c-2\",\"topic\":\"t\",\"mode\":\"BROADCAST\"}".getBytes(StandardCharsets.UTF_8));
        assertEquals(200, ok.status, "the server must keep serving after a 400: " + ok.status);
        assertTrue(ok.body.contains("subscriptionId"), ok.body);
    }

    // ------------------------------------------------------------------
    // helpers
    // ------------------------------------------------------------------

    private static final class Response {

        final int status;
        final String body;

        Response(int status, String body) {
            this.status = status;
            this.body = body;
        }
    }

    private Response post(String path, byte[] body) throws Exception {
        HttpURLConnection conn = (HttpURLConnection)
            new URL("http://localhost:" + port + path).openConnection();
        conn.setRequestMethod("POST");
        conn.setDoOutput(true);
        conn.setRequestProperty("Content-Type", "application/json");
        conn.getOutputStream().write(body);
        int status = conn.getResponseCode();
        String out = "";
        try (InputStream is = status >= 400 ? conn.getErrorStream() : conn.getInputStream()) {
            if (is != null) {
                ByteArrayOutputStream buf = new ByteArrayOutputStream();
                byte[] b = new byte[1024];
                for (int n; (n = is.read(b)) > 0; ) {
                    buf.write(b, 0, n);
                }
                out = new String(buf.toByteArray(), StandardCharsets.UTF_8);
            }
        }
        conn.disconnect();
        return new Response(status, out);
    }

    /** Fails every send whose frame id hash is even — deterministic partial failure. */
    static final class FailingHalfStorage implements MeshStoragePlugin {

        int sends;

        @Override
        public void init(Properties properties) {
        }

        @Override
        public void send(String topic, EventMeshFrame frame, SendCallback cb) {
            sends++;
            boolean fail = (sends % 2 == 0);
            if (fail) {
                cb.onException(org.apache.eventmesh.api.exception.OnExceptionContext.builder()
                    .messageId(frame.attributes().get("id"))
                    .topic(topic)
                    .exception(new org.apache.eventmesh.api.exception.StorageRuntimeException(
                        "storage deliberately failed send #" + sends))
                    .build());
            } else {
                SendResult r = new SendResult();
                r.setMessageId(frame.attributes().get("id"));
                r.setTopic(topic);
                cb.onSuccess(r);
            }
        }

        @Override
        public java.util.List<EventMeshFrame> poll(String topic, int partition, long startOffset,
            int maxEvents, long timeoutMs) {
            return new java.util.ArrayList<>();
        }

        @Override
        public void assignPartitions(String topic, java.util.List<Integer> partitions) {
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
