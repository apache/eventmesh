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

import java.io.IOException;
import java.net.InetSocketAddress;
import java.net.URLDecoder;
import java.nio.charset.StandardCharsets;
import java.util.HashMap;
import java.util.Map;

import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.sun.net.httpserver.HttpServer;

/**
 * The source checkpoint key is {@code <connectorId>#source}; the {@code #} must be percent-encoded
 * in the {@code connectorId} query parameter or it is interpreted as a URL fragment and the GET
 * silently queries the wrong key (issuing a replay after failover).
 */
class RemoteOffsetStoreKeyEncodingTest {

    private static final ObjectMapper MAPPER = new ObjectMapper();

    private HttpServer server;
    private final Map<String, String> stored = new HashMap<>();

    @BeforeEach
    void startServer() throws IOException {
        server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
        server.createContext("/connector/offset", exchange -> {
            if ("POST".equals(exchange.getRequestMethod())) {
                JsonNode body = MAPPER.readTree(exchange.getRequestBody().readAllBytes());
                stored.put(body.get("connectorId").asText(), body.get("offset").asText());
                byte[] resp = "{}".getBytes(StandardCharsets.UTF_8);
                exchange.sendResponseHeaders(200, resp.length);
                exchange.getResponseBody().write(resp);
            } else {
                String rawQuery = exchange.getRequestURI().getRawQuery();
                String connectorId = null;
                if (rawQuery != null) {
                    for (String pair : rawQuery.split("&")) {
                        String[] kv = pair.split("=", 2);
                        if ("connectorId".equals(kv[0]) && kv.length == 2) {
                            connectorId = URLDecoder.decode(kv[1], StandardCharsets.UTF_8);
                        }
                    }
                }
                // Mimic a real HTTP server: the fragment is never sent, so an unencoded '#' would
                // arrive here as the truncated prefix and miss the stored checkpoint.
                byte[] resp;
                if (connectorId == null) {
                    resp = MAPPER.writeValueAsBytes(Map.of("offsets", stored));
                } else {
                    String offset = stored.getOrDefault(connectorId, "");
                    resp = MAPPER.writeValueAsBytes(Map.of("connectorId", connectorId, "offset", offset));
                }
                exchange.sendResponseHeaders(200, resp.length);
                exchange.getResponseBody().write(resp);
            }
            exchange.close();
        });
        server.start();
    }

    @AfterEach
    void stopServer() {
        if (server != null) {
            server.stop(0);
        }
    }

    @Test
    void roundTripsKeyContainingFragmentDelimiter() {
        RemoteOffsetStore store = new RemoteOffsetStore("http://127.0.0.1:" + server.getAddress().getPort(), "t");
        String key = "ha-file-source#source";

        store.put(key, "file-abc-5");

        assertEquals("file-abc-5", store.get(key));
        assertEquals("file-abc-5", store.all().get(key));
    }
}
