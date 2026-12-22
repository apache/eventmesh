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

import java.io.IOException;
import java.io.OutputStream;
import java.net.InetSocketAddress;
import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;

import com.fasterxml.jackson.databind.ObjectMapper;
import com.sun.net.httpserver.HttpExchange;
import com.sun.net.httpserver.HttpServer;

import lombok.extern.slf4j.Slf4j;

/**
 * Lightweight admin HTTP endpoint for the Connector Runtime process. Aggregates health/offsets/
 * metrics across all connector runtimes managed by a {@link ConnectorManager}.
 *
 * <p><b>Security posture (issue #5446).</b> This plane can start arbitrary connector classes and
 * stop any connector, so it is fail-closed like the EventMesh Runtime admin plane:</p>
 * <ul>
 *   <li>every endpoint requires {@code Authorization: Bearer <connector.admin.token>}; with no
 *       token configured the plane answers {@code 503} instead of serving anything;</li>
 *   <li>the listener binds <b>loopback</b> by default ({@code connector.admin.bind}); dynamic worker
 *       mode, where the EventMesh Runtime pushes control commands over the network, needs an
 *       explicit bind address plus a shared token;</li>
 *   <li>{@code /control/start} only accepts connector classes on the manager's allow-list.</li>
 * </ul>
 */
@Slf4j
public class ConnectorAdminServer {

    private final ConnectorManager manager;
    private final ObjectMapper mapper = new ObjectMapper();
    private final String token;
    private final String bindAddress;
    private HttpServer server;

    public ConnectorAdminServer(ConnectorManager manager) {
        this(manager, System.getProperty("connector.admin.token"),
            System.getProperty("connector.admin.bind", "127.0.0.1"));
    }

    public ConnectorAdminServer(ConnectorManager manager, String token, String bindAddress) {
        this.manager = manager;
        this.token = token;
        this.bindAddress = bindAddress == null || bindAddress.isEmpty() ? "127.0.0.1" : bindAddress;
    }

    public int start(int port) throws IOException {
        server = HttpServer.create(new InetSocketAddress(bindAddress, port), 0);
        server.createContext("/health", guarded(this::health));
        server.createContext("/offsets", guarded(this::offsets));
        server.createContext("/metrics", guarded(this::metrics));
        server.createContext("/control/start", guarded(this::controlStart));
        server.createContext("/control/stop", guarded(this::controlStop));
        server.createContext("/control/status", guarded(this::controlStatus));
        server.setExecutor(java.util.concurrent.Executors.newVirtualThreadPerTaskExecutor());
        server.start();
        int bound = server.getAddress().getPort();
        if (token == null || token.isEmpty()) {
            log.error("connector admin started on {}:{} WITHOUT a token — every endpoint answers 503"
                + " until -Dconnector.admin.token is set", bindAddress, bound);
        } else {
            log.info("connector admin started on {}:{} (bearer token required)", bindAddress, bound);
        }
        return bound;
    }

    /**
     * Fail-closed guard for every admin context: no configured token means the plane is not served
     * at all; a missing or wrong bearer token is {@code 401}.
     */
    private com.sun.net.httpserver.HttpHandler guarded(com.sun.net.httpserver.HttpHandler delegate) {
        return exchange -> {
            if (token == null || token.isEmpty()) {
                writeJson(exchange, 503, err("connector admin token is not configured — refusing to serve"
                    + " the control plane (set -Dconnector.admin.token)"));
                return;
            }
            String auth = exchange.getRequestHeaders().getFirst("Authorization");
            if (!isAuthorized(auth)) {
                writeJson(exchange, 401, err("unauthorized"));
                return;
            }
            delegate.handle(exchange);
        };
    }

    private boolean isAuthorized(String authorization) {
        if (authorization == null) {
            return false;
        }
        byte[] expected = ("Bearer " + token).getBytes(java.nio.charset.StandardCharsets.UTF_8);
        byte[] actual = authorization.getBytes(java.nio.charset.StandardCharsets.UTF_8);
        return java.security.MessageDigest.isEqual(expected, actual);
    }

    public void stop() {
        if (server != null) {
            server.stop(0);
        }
    }

    private void health(HttpExchange exchange) throws IOException {
        List<Map<String, Object>> runtimes = new ArrayList<>();
        for (ConnectorRuntime rt : manager.getRuntimes()) {
            Map<String, Object> r = new LinkedHashMap<>();
            r.put("running", rt.isRunning());
            r.put("source", rt.hasSource());
            if (rt.hasSource()) {
                r.put("sourceCheckpointMode", rt.sourceCheckpointMode().name());
            }
            r.put("sink", rt.hasSink());
            runtimes.add(r);
        }
        Map<String, Object> out = new LinkedHashMap<>();
        out.put("runtimes", runtimes);
        out.put("count", manager.size());
        writeJson(exchange, 200, out);
    }

    private void offsets(HttpExchange exchange) throws IOException {
        Map<String, String> all = new LinkedHashMap<>();
        for (ConnectorRuntime rt : manager.getRuntimes()) {
            if (rt.getOffsetStore() != null) {
                all.putAll(rt.getOffsetStore().all());
            }
        }
        writeJson(exchange, 200, all);
    }

    private void metrics(HttpExchange exchange) throws IOException {
        long totalPublished = 0;
        long totalProcessed = 0;
        long totalPublishFailures = 0;
        long totalQuarantined = 0;
        for (ConnectorRuntime rt : manager.getRuntimes()) {
            totalPublished += rt.getSourcePublishedCount();
            totalProcessed += rt.getSinkProcessedCount();
            // #5442: surface unpublishable + dead-lettered events so operators can alert on them
            totalPublishFailures += rt.getSourcePublishFailures();
            totalQuarantined += rt.getSourceQuarantinedCount();
        }
        Map<String, Object> out = new LinkedHashMap<>();
        out.put("totalSourcePublished", totalPublished);
        out.put("totalSinkProcessed", totalProcessed);
        out.put("totalSourcePublishFailures", totalPublishFailures);
        out.put("totalSourceQuarantined", totalQuarantined);
        writeJson(exchange, 200, out);
    }

    // ---- dynamic control (runtime-driven, §8) ----

    private void controlStart(HttpExchange exchange) throws IOException {
        if (!"POST".equals(exchange.getRequestMethod())) {
            writeJson(exchange, 405, err("method not allowed"));
            return;
        }
        try {
            ConnectorDef def = mapper.readValue(exchange.getRequestBody().readAllBytes(), ConnectorDef.class);
            if (def.getId() == null || def.getId().isEmpty()) {
                writeJson(exchange, 400, err("missing id"));
                return;
            }
            // #5445: report the fencing outcome so the scheduler can tell a stale (rejected)
            // command from an applied one.
            ConnectorManager.ControlResult result = manager.startConnector(def.getId(), def);
            writeJson(exchange, 200, controlResult(result));
        } catch (SecurityException e) {
            // #5446: a class outside the allow-list is a policy rejection, not a server error.
            writeJson(exchange, 403, err("start refused: " + e.getMessage()));
        } catch (Exception e) {
            writeJson(exchange, 500, err("start failed: " + e.getMessage()));
        }
    }

    private void controlStop(HttpExchange exchange) throws IOException {
        if (!"POST".equals(exchange.getRequestMethod())) {
            writeJson(exchange, 405, err("method not allowed"));
            return;
        }
        try {
            com.fasterxml.jackson.databind.JsonNode body = mapper.readTree(exchange.getRequestBody().readAllBytes());
            String id = body.has("id") ? body.get("id").asText() : null;
            if (id == null) {
                writeJson(exchange, 400, err("missing id"));
                return;
            }
            // #5445: the stop is fenced by the generation of the assignment it revokes. Absent
            // generation = legacy unfenced stop (accepted, but logged by the manager).
            Long generation = body.has("generation") && !body.get("generation").isNull()
                ? body.get("generation").asLong() : null;
            ConnectorManager.ControlResult result = manager.stopConnector(id, generation);
            writeJson(exchange, 200, controlResult(result));
        } catch (Exception e) {
            writeJson(exchange, 500, err("stop failed: " + e.getMessage()));
        }
    }

    private static Map<String, Object> controlResult(ConnectorManager.ControlResult result) {
        Map<String, Object> m = new LinkedHashMap<>();
        m.put("status", result.name().toLowerCase(java.util.Locale.ROOT).replace('_', '-'));
        m.put("result", result.name());
        return m;
    }

    private void controlStatus(HttpExchange exchange) throws IOException {
        writeJson(exchange, 200, manager.status());
    }

    private static Map<String, Object> err(String msg) {
        Map<String, Object> m = new LinkedHashMap<>();
        m.put("error", msg);
        return m;
    }

    private void writeJson(HttpExchange exchange, int status, Object body) throws IOException {
        byte[] out = mapper.writeValueAsBytes(body);
        exchange.getResponseHeaders().add("Content-Type", "application/json");
        exchange.sendResponseHeaders(status, out.length);
        try (OutputStream os = exchange.getResponseBody()) {
            os.write(out);
        } finally {
            exchange.close();
        }
    }
}
