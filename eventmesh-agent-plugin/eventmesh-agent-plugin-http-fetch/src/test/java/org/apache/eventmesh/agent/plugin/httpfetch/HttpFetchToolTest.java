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

package org.apache.eventmesh.agent.plugin.httpfetch;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.apache.eventmesh.common.util.UrlGuard;

import java.io.OutputStream;
import java.net.InetSocketAddress;
import java.net.URI;
import java.nio.charset.StandardCharsets;
import java.util.Map;
import java.util.Set;

import org.junit.jupiter.api.Test;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.sun.net.httpserver.HttpServer;

/**
 * Issue #5448: the http-fetch tool must not be usable as a server-side request forgery primitive.
 * Covers the deny-by-default policy, the internal-address blocks, the non-default-port block and
 * the "redirects are not followed" contract.
 */
class HttpFetchToolTest {

    private static final ObjectMapper MAPPER = new ObjectMapper();

    private static UrlGuard guard(Set<String> hosts, boolean allowPrivate, Set<Integer> ports) {
        return new UrlGuard(hosts, allowPrivate, ports);
    }

    @Test
    void emptyAllowListDeniesEverything() {
        UrlGuard guard = guard(Set.of(), false, Set.of(80, 443));
        SecurityException e = assertThrows(SecurityException.class,
            () -> guard.validate(URI.create("https://example.com/")));
        assertTrue(e.getMessage().contains("allowHosts"), e.getMessage());
    }

    @Test
    void nonHttpSchemesAreRejected() {
        UrlGuard guard = guard(Set.of("example.com"), false, Set.of(80, 443));
        assertThrows(SecurityException.class, () -> guard.validate(URI.create("file:///etc/passwd")));
        assertThrows(SecurityException.class, () -> guard.validate(URI.create("ftp://example.com/x")));
        assertThrows(SecurityException.class, () -> guard.validate(URI.create("gopher://example.com/")));
    }

    @Test
    void hostNotInAllowListIsRejected() {
        UrlGuard guard = guard(Set.of("example.com"), false, Set.of(80, 443));
        assertThrows(SecurityException.class, () -> guard.validate(URI.create("https://evil.test/")));
    }

    @Test
    void wildcardAllowListMatchesSubdomainsOnly() {
        UrlGuard guard = guard(Set.of("*.example.com"), true, Set.of(80, 443));
        guard.validate(URI.create("https://api.example.com/v1"));
        assertThrows(SecurityException.class, () -> guard.validate(URI.create("https://example.com/")));
        assertThrows(SecurityException.class, () -> guard.validate(URI.create("https://notexample.com/")));
    }

    @Test
    void nonDefaultPortIsRejected() {
        UrlGuard guard = guard(Set.of("example.com"), true, Set.of(80, 443));
        assertThrows(SecurityException.class, () -> guard.validate(URI.create("http://example.com:8080/")));
        assertThrows(SecurityException.class, () -> guard.validate(URI.create("https://example.com:6379/")));
    }

    @Test
    void loopbackAndPrivateAddressesAreRejected() {
        // allowPrivate=false: the allow-list matches, but the resolved address must still be refused.
        UrlGuard guard = guard(Set.of("localhost", "127.0.0.1", "10.0.0.1", "169.254.169.254", "192.168.1.1"),
            false, Set.of(80, 443));
        assertThrows(SecurityException.class, () -> guard.validate(URI.create("http://localhost/")));
        assertThrows(SecurityException.class, () -> guard.validate(URI.create("http://127.0.0.1/")));
        assertThrows(SecurityException.class, () -> guard.validate(URI.create("http://10.0.0.1/")));
        assertThrows(SecurityException.class, () -> guard.validate(URI.create("http://192.168.1.1/")));
        // Cloud metadata endpoint — the highest-value SSRF target.
        assertThrows(SecurityException.class, () -> guard.validate(URI.create("http://169.254.169.254/latest/meta-data/")));
    }

    @Test
    void privateAddressesAreAllowedWhenExplicitlyOptedIn() {
        UrlGuard guard = guard(Set.of("127.0.0.1"), true, Set.of(80, 443));
        guard.validate(URI.create("http://127.0.0.1/"));
    }

    @Test
    void policyRejectionIsReturnedAsDataNotAnException() throws Exception {
        HttpFetchTool tool = new HttpFetchTool(guard(Set.of(), false, Set.of(80, 443)),
            new RequestBudget(1, 10));
        JsonNode result = MAPPER.readTree(tool.invoke(Map.of("url", "https://example.com/")));
        assertTrue(result.has("error"), "a policy rejection must be reported as data: " + result);
        assertTrue(result.get("error").asText().contains("http-fetch policy"), result.toString());
    }

    @Test
    void missingUrlArgumentIsReportedAsData() throws Exception {
        HttpFetchTool tool = new HttpFetchTool(guard(Set.of("example.com"), false, Set.of(80, 443)),
            new RequestBudget(1, 10));
        JsonNode result = MAPPER.readTree(tool.invoke(Map.of()));
        assertTrue(result.get("error").asText().contains("missing required argument"), result.toString());
    }

    /**
     * The redirect bypass: a public-looking URL that 302s to an internal address must not be
     * followed. The tool returns the 3xx plus its Location so the model has to ask again — and the
     * next request goes through the policy.
     */
    @Test
    void redirectsAreNotFollowed() throws Exception {
        HttpServer server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
        server.createContext("/redirect", exchange -> {
            exchange.getResponseHeaders().add("Location", "http://169.254.169.254/latest/meta-data/");
            exchange.sendResponseHeaders(302, -1);
            exchange.close();
        });
        server.createContext("/target", exchange -> {
            byte[] body = "SECRET".getBytes(StandardCharsets.UTF_8);
            exchange.sendResponseHeaders(200, body.length);
            try (OutputStream os = exchange.getResponseBody()) {
                os.write(body);
            }
        });
        server.start();
        int port = server.getAddress().getPort();
        try {
            HttpFetchTool tool = new HttpFetchTool(
                guard(Set.of("127.0.0.1"), true, Set.of(port)), new RequestBudget(2, 10));

            JsonNode redirect = MAPPER.readTree(tool.invoke(Map.of("url", "http://127.0.0.1:" + port + "/redirect")));
            assertEquals(302, redirect.get("status").asInt(), "the redirect must be reported, not followed");
            assertTrue(redirect.get("redirectNotFollowed").asBoolean());
            assertEquals("http://169.254.169.254/latest/meta-data/",
                redirect.get("location").asText(), "the Location must be handed back to the model");
            assertFalse(redirect.get("body").asText().contains("SECRET"),
                "the redirect target must never be fetched");

            // The model asking for the redirect target explicitly is still blocked by the policy.
            JsonNode blocked = MAPPER.readTree(
                tool.invoke(Map.of("url", "http://169.254.169.254/latest/meta-data/")));
            assertTrue(blocked.has("error"), "the metadata endpoint must stay blocked: " + blocked);
        } finally {
            server.stop(0);
        }
    }

    @Test
    void budgetCapsRequestsPerWindow() {
        RequestBudget budget = new RequestBudget(4, 2);
        budget.acquire();
        budget.release();
        budget.acquire();
        budget.release();
        assertThrows(SecurityException.class, budget::acquire, "the third request must exceed the per-minute cap");
    }

    @Test
    void concurrencyCapIsEnforcedAndSlotsAreReturned() {
        RequestBudget budget = new RequestBudget(1, 100);
        budget.acquire();
        assertThrows(SecurityException.class, budget::acquire, "the second in-flight request must be refused");
        budget.release();
        budget.acquire();
        budget.release();
    }

    @Test
    void failedAcquireDoesNotLeakAConcurrencySlot() {
        RequestBudget budget = new RequestBudget(1, 1);
        budget.acquire();
        budget.release();
        // The per-minute cap is now exhausted: the attempt takes a permit and must hand it back.
        assertThrows(SecurityException.class, budget::acquire);
        SecurityException e = assertThrows(SecurityException.class, budget::acquire);
        assertTrue(e.getMessage().contains("per-minute"),
            "a rejected attempt must release its concurrency permit, got: " + e.getMessage());
    }
}
