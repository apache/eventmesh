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
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.io.IOException;
import java.net.InetSocketAddress;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.Collections;
import java.util.List;

import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;

import com.sun.net.httpserver.HttpServer;

class RemoteOffsetStoreAuthTest {

    private HttpServer server;
    private final List<String> authHeaders = Collections.synchronizedList(new ArrayList<>());

    @BeforeEach
    void startServer() throws IOException {
        server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
        server.createContext("/connector/offset", exchange -> {
            authHeaders.add(exchange.getRequestHeaders().getFirst("Authorization"));
            exchange.getRequestBody().readAllBytes();
            byte[] body = exchange.getRequestMethod().equals("POST")
                ? "{}".getBytes(StandardCharsets.UTF_8)
                : "{\"offset\":\"42\"}".getBytes(StandardCharsets.UTF_8);
            exchange.sendResponseHeaders(200, body.length);
            exchange.getResponseBody().write(body);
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

    private String baseUrl() {
        return "http://127.0.0.1:" + server.getAddress().getPort();
    }

    @Test
    void sendsBearerTokenOnEveryAdminCall() {
        RemoteOffsetStore store = new RemoteOffsetStore(baseUrl(), "s3cret");

        store.put("connector-1", "7");
        assertEquals("42", store.get("connector-1"));
        assertTrue(store.all().isEmpty());
        assertTrue(store.isAvailable());

        assertEquals(4, authHeaders.size());
        for (String header : authHeaders) {
            assertEquals("Bearer s3cret", header);
        }
    }

    @Test
    void omitsAuthorizationHeaderWhenTokenIsBlank() {
        RemoteOffsetStore store = new RemoteOffsetStore(baseUrl(), "");

        assertTrue(store.isAvailable());

        assertEquals(1, authHeaders.size());
        assertNull(authHeaders.get(0));
    }
}
