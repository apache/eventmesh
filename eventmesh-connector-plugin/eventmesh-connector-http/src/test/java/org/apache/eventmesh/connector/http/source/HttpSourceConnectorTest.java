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

package org.apache.eventmesh.connector.http.source;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.io.IOException;
import java.io.OutputStream;
import java.net.HttpURLConnection;
import java.net.URL;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.List;
import java.util.Properties;

import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import io.cloudevents.CloudEvent;

/**
 * HTTP Source contract (issue #5443): the webhook acknowledges only after the payload is durable,
 * {@code poll()} is non-destructive, {@code commit()} retires only the accepted prefix, and both
 * the body size and the backlog are bounded.
 */
class HttpSourceConnectorTest {

    @TempDir
    Path tmp;

    private HttpSourceConnector source;

    @AfterEach
    void tearDown() {
        if (source != null) {
            source.stop();
        }
    }

    private HttpSourceConnector start(String spoolName, String... extra) {
        Properties props = new Properties();
        props.setProperty("connector.port", "0");
        props.setProperty("connector.path", "/webhook");
        props.setProperty("connector.spoolDir", tmp.resolve(spoolName).toString());
        for (int i = 0; i < extra.length; i += 2) {
            props.setProperty(extra[i], extra[i + 1]);
        }
        HttpSourceConnector connector = new HttpSourceConnector();
        connector.init(props);
        return connector;
    }

    private int post(HttpSourceConnector connector, String body) throws IOException {
        HttpURLConnection conn = (HttpURLConnection) new URL(
            "http://127.0.0.1:" + connector.boundPort() + "/webhook").openConnection();
        conn.setRequestMethod("POST");
        conn.setDoOutput(true);
        try (OutputStream os = conn.getOutputStream()) {
            os.write(body.getBytes(StandardCharsets.UTF_8));
        }
        int status = conn.getResponseCode();
        conn.disconnect();
        return status;
    }

    private static String dataOf(CloudEvent event) {
        return new String(event.getData().toBytes(), StandardCharsets.UTF_8);
    }

    @Test
    void postedBodyIsPolledAsEvent() throws Exception {
        source = start("basic");

        assertEquals(200, post(source, "hello-http"));

        List<CloudEvent> events = source.poll();
        assertEquals(1, events.size(), "posted body must surface as exactly one event");
        assertEquals("hello-http", dataOf(events.get(0)));
        assertNotNull(events.get(0).getId());
        assertFalse(events.get(0).getId().isEmpty());
    }

    @Test
    void pollIsNonDestructiveAndIdsAreStable() throws Exception {
        source = start("non-destructive");
        post(source, "one");

        List<CloudEvent> first = source.poll();
        List<CloudEvent> second = source.poll();

        assertEquals(1, first.size());
        assertEquals(1, second.size(), "poll() must not consume the spooled payload");
        assertEquals(first.get(0).getId(), second.get(0).getId(), "ids are stable across polls");
        assertEquals(1, source.pendingCount());
    }

    @Test
    void commitRetiresOnlyTheAcceptedPrefix() throws Exception {
        source = start("prefix");
        post(source, "one");
        post(source, "two");
        post(source, "three");

        List<CloudEvent> batch = source.poll();
        assertEquals(3, batch.size());

        source.commit(batch.get(0));

        List<CloudEvent> remaining = source.poll();
        assertEquals(2, remaining.size(), "only the committed prefix is retired");
        assertEquals("two", dataOf(remaining.get(0)));
        assertEquals("three", dataOf(remaining.get(1)));
    }

    @Test
    void publishFailureAfterBatchDrainPreservesTheRest() throws Exception {
        // The runtime publishes a polled batch and stops at the first event EventMesh refuses.
        // Everything from that event on must still be spooled for the next poll.
        source = start("failure");
        post(source, "one");
        post(source, "two");
        post(source, "three");

        List<CloudEvent> batch = source.poll();
        source.commit(batch.get(0)); // only "one" was accepted

        List<CloudEvent> retry = source.poll();
        assertEquals(2, retry.size(), "the failed event and everything after it survive");
        assertEquals("two", dataOf(retry.get(0)));
        assertEquals("three", dataOf(retry.get(1)));
    }

    @Test
    void acknowledgedPayloadSurvivesRestart() throws Exception {
        HttpSourceConnector first = start("restart");
        assertEquals(200, post(first, "before-crash"));
        assertEquals(1, first.pendingCount());
        first.stop();

        // A new process over the same spool dir must still deliver the acknowledged payload.
        source = start("restart");
        List<CloudEvent> recovered = source.poll();
        assertEquals(1, recovered.size(), "payload acknowledged before the restart is recovered");
        assertEquals("before-crash", dataOf(recovered.get(0)));
    }

    @Test
    void committedPayloadIsNotRecoveredAfterRestart() throws Exception {
        HttpSourceConnector first = start("committed");
        post(first, "done");
        post(first, "not-done");
        List<CloudEvent> batch = first.poll();
        first.commit(batch.get(0));
        first.stop();

        source = start("committed");
        List<CloudEvent> recovered = source.poll();
        assertEquals(1, recovered.size());
        assertEquals("not-done", dataOf(recovered.get(0)));
    }

    @Test
    void oversizedBodyIsRejectedWith413() throws Exception {
        source = start("too-big", "connector.maxBodyBytes", "16");

        assertEquals(413, post(source, "x".repeat(64)));

        assertTrue(source.poll().isEmpty(), "a rejected payload is never spooled");
        assertEquals(1, source.rejectedCount());
    }

    @Test
    void backlogFullReturns503InsteadOfAccepting() throws Exception {
        source = start("backlog", "connector.maxPending", "1");

        assertEquals(200, post(source, "one"));
        assertEquals(503, post(source, "two"), "backpressure instead of an unbounded queue");

        assertEquals(1, source.poll().size());
        assertEquals(1, source.rejectedCount());
    }

    @Test
    void spoolFilesAreRemovedOnCommit() throws Exception {
        source = start("files");
        post(source, "one");
        post(source, "two");
        List<CloudEvent> batch = source.poll();

        source.commit(batch.get(1));

        assertEquals(0, source.pendingCount());
        try (java.util.stream.Stream<Path> files = Files.list(source.spoolDir())) {
            assertEquals(0, files.filter(p -> p.getFileName().toString().endsWith(".body")).count());
        }
    }
}
