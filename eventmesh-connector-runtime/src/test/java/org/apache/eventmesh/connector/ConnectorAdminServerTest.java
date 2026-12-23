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

package org.apache.eventmesh.connector;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.net.URI;
import java.net.http.HttpClient;
import java.net.http.HttpRequest;
import java.net.http.HttpResponse;
import java.util.Collections;
import java.util.List;
import java.util.Map;
import java.util.Properties;

import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.Test;

import io.cloudevents.CloudEvent;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;

/**
 * Connector Runtime control plane: bearer-token authentication (fail-closed), loopback binding and
 * the connector-class allow-list (issue #5446).
 */
class ConnectorAdminServerTest {

    private static final ObjectMapper MAPPER = new ObjectMapper();
    private static final String FAKE_SOURCE =
        "org.apache.eventmesh.connector.ConnectorAdminServerTest$FakeSource";
    private static final String TOKEN = "s3cret-token";

    private ConnectorManager manager;
    private ConnectorAdminServer server;
    private String base;

    private void startServer() throws Exception {
        startServer(TOKEN);
    }

    private void startServer(String token) throws Exception {
        manager = new ConnectorManager(new FakeEndpoint(), new InMemoryOffsetStore());
        manager.allowConnectorClass(FAKE_SOURCE);
        server = new ConnectorAdminServer(manager, token, "127.0.0.1");
        base = "http://127.0.0.1:" + server.start(0);
    }

    @AfterEach
    void tearDown() {
        if (manager != null) {
            manager.stop();
        }
        if (server != null) {
            server.stop();
        }
    }

    // ---- helpers ----

    private HttpResponse<String> send(HttpClient http, String method, String path, String body,
        String authorization) throws Exception {
        HttpRequest.Builder builder = HttpRequest.newBuilder(URI.create(base + path))
            .header("Content-Type", "application/json");
        if (authorization != null) {
            builder.header("Authorization", authorization);
        }
        if ("POST".equals(method)) {
            builder.POST(HttpRequest.BodyPublishers.ofString(body == null ? "{}" : body));
        } else {
            builder.GET();
        }
        return http.send(builder.build(), HttpResponse.BodyHandlers.ofString());
    }

    private HttpResponse<String> authed(HttpClient http, String method, String path, String body)
        throws Exception {
        return send(http, method, path, body, "Bearer " + TOKEN);
    }

    private static String defJson(String className) throws Exception {
        ConnectorDef def = new ConnectorDef();
        def.setId("c1");
        def.setClassName(className);
        def.setMode("source");
        def.setTopic("t1");
        def.setClientId("c1");
        return MAPPER.writeValueAsString(def);
    }

    private static String defJson(long generation) throws Exception {
        ConnectorDef def = new ConnectorDef();
        def.setId("c1");
        def.setClassName(FAKE_SOURCE);
        def.setMode("source");
        def.setTopic("t1");
        def.setClientId("c1");
        def.setGeneration(generation);
        return MAPPER.writeValueAsString(def);
    }

    // ---- tests ----

    @Test
    void controlStartStopStatus() throws Exception {
        startServer();
        HttpClient http = HttpClient.newHttpClient();

        assertEquals(200, authed(http, "POST", "/control/start", defJson(FAKE_SOURCE)).statusCode());

        HttpResponse<String> status = authed(http, "GET", "/control/status", null);
        assertEquals(200, status.statusCode());
        JsonNode arr = MAPPER.readTree(status.body());
        assertEquals(1, arr.size());
        assertEquals("c1", arr.get(0).get("id").asText());
        assertTrue(arr.get(0).get("running").asBoolean());
        assertEquals("REPLAY_ONLY", arr.get(0).path("sourceCheckpointMode").asText());
        JsonNode health = MAPPER.readTree(authed(http, "GET", "/health", null).body());
        assertEquals("REPLAY_ONLY", health.at("/runtimes/0/sourceCheckpointMode").asText());

        assertEquals(200, authed(http, "POST", "/control/stop",
            MAPPER.writeValueAsString(Map.of("id", "c1"))).statusCode());
        assertEquals(0, MAPPER.readTree(authed(http, "GET", "/control/status", null).body()).size());
    }

    @Test
    void controlStartRejectsMissingId() throws Exception {
        startServer();
        HttpClient http = HttpClient.newHttpClient();
        assertEquals(400, authed(http, "POST", "/control/start", "{}").statusCode());
    }

    @Test
    void unauthenticatedRequestsAreRejected() throws Exception {
        // #5446: every endpoint is behind the bearer token — an attacker who can reach the port
        // must not be able to start/stop connectors or read offsets and metrics.
        startServer();
        HttpClient http = HttpClient.newHttpClient();

        assertEquals(401, send(http, "POST", "/control/start", defJson(FAKE_SOURCE), null).statusCode());
        assertEquals(401, send(http, "POST", "/control/stop", "{\"id\":\"c1\"}", null).statusCode());
        assertEquals(401, send(http, "GET", "/control/status", null, null).statusCode());
        assertEquals(401, send(http, "GET", "/offsets", null, null).statusCode());
        assertEquals(401, send(http, "GET", "/metrics", null, null).statusCode());
        assertEquals(401, send(http, "GET", "/health", null, null).statusCode());
        assertEquals(401, send(http, "GET", "/metrics", null, "Bearer wrong-token").statusCode());
        assertEquals(0, manager.size(), "nothing was started by the unauthenticated attempts");
    }

    @Test
    void withoutAConfiguredTokenThePlaneIsNotServed() throws Exception {
        // Fail-closed: no token configured means the control plane is not served at all.
        startServer(null);
        HttpClient http = HttpClient.newHttpClient();

        assertEquals(503, send(http, "POST", "/control/start", defJson(FAKE_SOURCE), null).statusCode());
        assertEquals(503, send(http, "GET", "/metrics", null, "Bearer anything").statusCode());
    }

    @Test
    void unknownConnectorClassIsRefused() throws Exception {
        // #5446: className is resolved with Class.forName, so an arbitrary class must never be
        // loaded — not even one that is on the classpath.
        startServer();
        HttpClient http = HttpClient.newHttpClient();

        HttpResponse<String> r = authed(http, "POST", "/control/start", defJson("java.lang.String"));
        assertEquals(403, r.statusCode());
        assertTrue(r.body().contains("not allowed"), r.body());
        assertEquals(0, manager.size());
    }

    @Test
    void allowedButWrongTypedClassIsRefused() throws Exception {
        startServer();
        manager.allowConnectorClass("java.lang.String");
        HttpClient http = HttpClient.newHttpClient();

        HttpResponse<String> r = authed(http, "POST", "/control/start", defJson("java.lang.String"));
        assertEquals(403, r.statusCode());
        assertTrue(r.body().contains("does not implement"), r.body());
    }

    @Test
    void allowListMatching() {
        ConnectorManager m = new ConnectorManager(null, null);
        assertFalse(m.isClassAllowed("org.apache.eventmesh.connector.file.source.FileSourceConnector"),
            "empty allow-list denies everything");
        assertFalse(m.isClassAllowed(null));

        m.allowConnectorClass("com.example.MySource");
        assertTrue(m.isClassAllowed("com.example.MySource"));
        assertFalse(m.isClassAllowed("com.example.Other"));

        m.allowConnectorClass("org.apache.eventmesh.connector.*");
        assertTrue(m.isClassAllowed("org.apache.eventmesh.connector.file.source.FileSourceConnector"));
        assertFalse(m.isClassAllowed("org.apache.eventmesh.evil.X"),
            "a package prefix must not match a sibling package with the same name start");

        m.allowConnectorClass("*");
        assertTrue(m.isClassAllowed("anything.At.All"));
    }

    @Test
    void controlEndpointsReportFencingOutcome() throws Exception {
        // #5445: the scheduler must be able to tell a fenced-out command from an applied one,
        // and a delayed stop must not kill a newer generation.
        startServer();
        HttpClient http = HttpClient.newHttpClient();

        assertEquals("accepted", postControl(http, "/control/start", defJson(1L)).get("status").asText());
        assertEquals("accepted", postControl(http, "/control/start", defJson(2L)).get("status").asText());

        JsonNode staleStop = postControl(http, "/control/stop", MAPPER.writeValueAsString(
            Map.of("id", "c1", "generation", 1L)));
        assertEquals("stale", staleStop.get("status").asText(), "a delayed stop for gen 1 is fenced out");
        assertEquals(1, statusSize(http), "the gen-2 connector keeps running");

        JsonNode acceptedStop = postControl(http, "/control/stop", MAPPER.writeValueAsString(
            Map.of("id", "c1", "generation", 2L)));
        assertEquals("accepted", acceptedStop.get("status").asText());
        assertEquals(0, statusSize(http));
    }

    private JsonNode postControl(HttpClient http, String path, String body) throws Exception {
        // #5446: the connector admin plane is fail-closed, so fencing tests must authenticate.
        HttpResponse<String> r = authed(http, "POST", path, body);
        assertEquals(200, r.statusCode());
        return MAPPER.readTree(r.body());
    }

    private int statusSize(HttpClient http) throws Exception {
        HttpResponse<String> r = authed(http, "GET", "/control/status", null);
        return MAPPER.readTree(r.body()).size();
    }

    // ---- fakes ----

    public static final class FakeSource implements SourceConnector {

        @Override
        public void init(Properties props) {
            // no-op
        }

        @Override
        public List<CloudEvent> poll() {
            return Collections.emptyList();
        }

        @Override
        public void commit(CloudEvent lastPublished) {
            // no-op
        }
    }

    public static final class FakeEndpoint implements EventMeshEndpoint {

        @Override
        public boolean publish(String topic, CloudEvent event) {
            return true;
        }

        @Override
        public List<PollEntry> pollForSink(String sinkClientId, int maxEvents, long timeoutMs) {
            return Collections.emptyList();
        }

        @Override
        public boolean ack(String deliveryId) {
            return true;
        }
    }
}
