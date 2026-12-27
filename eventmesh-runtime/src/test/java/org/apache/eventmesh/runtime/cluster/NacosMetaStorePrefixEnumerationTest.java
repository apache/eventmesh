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

package org.apache.eventmesh.runtime.cluster;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.apache.eventmesh.runtime.offset.MetaBackedConnectorOffsetBackend;
import org.apache.eventmesh.runtime.session.SessionRegistry;

import java.lang.reflect.Proxy;
import java.net.InetSocketAddress;
import java.net.URLDecoder;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.Properties;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.Executors;
import java.util.concurrent.atomic.AtomicBoolean;

import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.DisplayName;
import org.junit.jupiter.api.Test;

import com.alibaba.nacos.api.config.ConfigService;
import com.alibaba.nacos.api.naming.NamingService;
import com.alibaba.nacos.api.naming.pojo.Instance;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.sun.net.httpserver.HttpServer;

/**
 * Issue #5706: {@code getWithPrefix} must return the server-side contents for every prefix the
 * MetaStore contract covers. A peer or a restarted instance — one that has not itself written or
 * read the keys — used to get an empty map for {@code /em/agents/}, {@code /em/sessions/},
 * {@code /em/bindings/} and {@code /em/connector-offset/} because enumeration fell back to a
 * process-local key set.
 */
public class NacosMetaStorePrefixEnumerationTest {

    private final ObjectMapper mapper = new ObjectMapper();
    private final Map<String, String> configs = new ConcurrentHashMap<>();
    private final List<Instance> namingInstances = new ArrayList<>();
    private final AtomicBoolean failSearch = new AtomicBoolean();
    private HttpServer server;
    private String address;

    @BeforeEach
    void startServer() throws Exception {
        server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
        server.setExecutor(Executors.newFixedThreadPool(2));
        server.createContext("/nacos/v1/cs/configs", exchange -> {
            if (failSearch.get()) {
                exchange.sendResponseHeaders(503, -1);
                exchange.close();
                return;
            }
            Map<String, String> params = queryParams(exchange.getRequestURI().getQuery());
            String dataId = params.getOrDefault("dataId", "");
            String idPrefix = dataId.endsWith("*") ? dataId.substring(0, dataId.length() - 1) : dataId;
            int pageSize = Integer.parseInt(params.getOrDefault("pageSize", "100"));
            int pageNo = Integer.parseInt(params.getOrDefault("pageNo", "1"));
            List<Map<String, String>> matching = new ArrayList<>();
            configs.forEach((id, content) -> {
                if (id.startsWith(idPrefix)) {
                    Map<String, String> item = new HashMap<>();
                    item.put("group", NacosMetaStore.GROUP);
                    item.put("dataId", id);
                    item.put("content", content);
                    matching.add(item);
                }
            });
            int pages = Math.max(1, (matching.size() + pageSize - 1) / pageSize);
            int from = Math.min(matching.size(), (pageNo - 1) * pageSize);
            int to = Math.min(matching.size(), from + pageSize);
            Map<String, Object> page = new HashMap<>();
            page.put("pagesAvailable", pages);
            page.put("pageItems", matching.subList(from, to));
            byte[] body = mapper.writeValueAsBytes(page);
            exchange.getResponseHeaders().add("Content-Type", "application/json");
            exchange.sendResponseHeaders(200, body.length);
            exchange.getResponseBody().write(body);
            exchange.close();
        });
        server.start();
        address = "127.0.0.1:" + server.getAddress().getPort();
    }

    @AfterEach
    void stopServer() {
        server.stop(0);
    }

    @Test
    @DisplayName("a peer / restarted instance enumerates agents, sessions, bindings and connector offsets")
    void peerEnumeratesSessionAndConnectorOffsetKeys() throws Exception {
        NacosMetaStore writer = store();
        writer.put("/em/agents/a1", "{\"agentId\":\"a1\",\"status\":\"READY\",\"load\":0,\"capacity\":4,\"hb\":1}");
        writer.put("/em/sessions/s1", "{\"clientId\":\"c1\",\"agentId\":\"a1\",\"lastActiveAt\":1}");
        writer.put("/em/bindings/c1", "{\"agentId\":\"a1\",\"boundAt\":1}");
        new MetaBackedConnectorOffsetBackend(writer).put("c1", "42");

        // A fresh store has observed none of these keys locally.
        NacosMetaStore reader = store();
        assertEquals(Map.of("/em/agents/a1", "{\"agentId\":\"a1\",\"status\":\"READY\",\"load\":0,\"capacity\":4,\"hb\":1}"),
            reader.getWithPrefix("/em/agents/"));
        assertEquals(Map.of("/em/sessions/s1", "{\"clientId\":\"c1\",\"agentId\":\"a1\",\"lastActiveAt\":1}"),
            reader.getWithPrefix("/em/sessions/"));
        assertEquals(Map.of("/em/bindings/c1", "{\"agentId\":\"a1\",\"boundAt\":1}"),
            reader.getWithPrefix("/em/bindings/"));
        assertEquals(Map.of("/em/connector-offset/c1", "42"), reader.getWithPrefix("/em/connector-offset/"));

        // ... and the stores built on top of them see the same records.
        assertEquals(Map.of("c1", "42"), new MetaBackedConnectorOffsetBackend(reader).all());
        assertEquals(List.of("a1"), new SessionRegistry(reader, 30_000L).listAgents().stream()
            .map(record -> record.getAgentId()).toList());
        assertEquals("a1", new SessionRegistry(reader, 30_000L).binding("c1").getAgentId());
    }

    @Test
    @DisplayName("a peer expires sessions and removes bindings it did not create")
    void peerMaintainsSessionsAndBindings() throws Exception {
        NacosMetaStore writer = store();
        SessionRegistry writerSessions = new SessionRegistry(writer, 30_000L, () -> 1_000L);
        writerSessions.registerAgent("a1", "parent", List.of(), 4);
        writerSessions.bind("c1", "a1");
        writerSessions.putSession("s1", "c1", "a1");

        NacosMetaStore peer = store();
        SessionRegistry peerSessions = new SessionRegistry(peer, 30_000L, () -> 100_000L);
        assertEquals(List.of("s1"), peerSessions.expireStaleSessions(30_000L));
        assertTrue(peer.getWithPrefix(SessionRegistry.SESSION_PREFIX).isEmpty());

        writerSessions.bind("c2", "a1");
        peerSessions.removeBindingsForAgent("a1");
        assertTrue(peer.getWithPrefix(SessionRegistry.BINDING_PREFIX).isEmpty());
    }

    @Test
    @DisplayName("every ConfigService prefix is enumerated server-side, not just a whitelist")
    void everyConfigPrefixIsEnumeratedServerSide() throws Exception {
        NacosMetaStore writer = store();
        writer.put("/em/assignments/orders#0", "7|instance-a");
        writer.put("/em/offsets/orders#0#group#7", "7");
        writer.put("/em/ratelimit/rules", "[]");
        writer.put("/em/connector-generations/g1", "3");

        NacosMetaStore reader = store();
        assertEquals(Map.of("/em/assignments/orders#0", "7|instance-a"), reader.getWithPrefix("/em/assignments/"));
        assertEquals(Map.of("/em/offsets/orders#0#group#7", "7"), reader.getWithPrefix("/em/offsets/"));
        assertEquals(Map.of("/em/ratelimit/rules", "[]"), reader.getWithPrefix("/em/ratelimit/"));
        assertEquals(Map.of("/em/connector-generations/g1", "3"), reader.getWithPrefix("/em/connector-generations/"));
    }

    @Test
    @DisplayName("a prefix ending inside a segment still matches encoded keys")
    void partialSegmentPrefixIsEnumeratedServerSide() throws Exception {
        NacosMetaStore writer = store();
        writer.put("/em/assignments/orders#0", "1:1|node-a");
        writer.put("/em/assignments/orders#1", "1:2|node-b");
        writer.put("/em/assignments/orders-archive#0", "1:3|node-c");
        writer.put("/em/assignments/orders/v2#0", "1:4|node-d");

        NacosMetaStore reader = store();
        assertEquals(Map.of(
            "/em/assignments/orders#0", "1:1|node-a",
            "/em/assignments/orders#1", "1:2|node-b"), reader.getWithPrefix("/em/assignments/orders#"));
    }

    @Test
    @DisplayName("a prefix spanning the naming and config key spaces returns both")
    void prefixSpanningNamingAndConfigReturnsBoth() throws Exception {
        Instance instance = new Instance();
        instance.setInstanceId("i1");
        instance.setIp("10.0.0.1");
        instance.setPort(8080);
        Map<String, String> meta = new HashMap<>();
        meta.put("instanceId", "i1");
        meta.put("timestamp", "123");
        meta.put("address", "10.0.0.1:8080");
        instance.setMetadata(meta);
        namingInstances.add(instance);

        store().put("/em/tasks/t1", "v1|payload");

        NacosMetaStore reader = store();
        Map<String, String> all = reader.getWithPrefix("/em/");
        assertEquals("123|10.0.0.1:8080", all.get("/em/instances/i1"));
        assertEquals("v1|payload", all.get("/em/tasks/t1"));
    }

    @Test
    @DisplayName("a failed server-side enumeration is reported, never silently empty")
    void enumerationFailureIsReported() throws Exception {
        failSearch.set(true);
        NacosMetaStore reader = store();
        assertThrows(IllegalStateException.class, () -> reader.getWithPrefix("/em/agents/"));
        assertThrows(IllegalStateException.class, () -> reader.getWithPrefix("/em/connector-offset/"));
        assertNotNull(reader); // the store itself is usable; only the failed read throws
    }

    private static Map<String, String> queryParams(String query) {
        Map<String, String> params = new HashMap<>();
        if (query == null) {
            return params;
        }
        for (String pair : query.split("&")) {
            int eq = pair.indexOf('=');
            if (eq > 0) {
                params.put(pair.substring(0, eq), URLDecoder.decode(pair.substring(eq + 1), StandardCharsets.UTF_8));
            }
        }
        return params;
    }

    private NacosMetaStore store() throws Exception {
        return new NacosMetaStore(address) {
            @Override
            protected ConfigService createConfigService(Properties props) {
                return (ConfigService) Proxy.newProxyInstance(ConfigService.class.getClassLoader(),
                    new Class<?>[] {ConfigService.class}, (proxy, method, args) -> {
                        String dataId = (String) args[0];
                        return switch (method.getName()) {
                            case "getConfig" -> configs.get(dataId);
                            case "publishConfig" -> {
                                configs.put(dataId, (String) args[2]);
                                yield true;
                            }
                            case "publishConfigCas" -> {
                                String expected = (String) args[3];
                                String current = configs.get(dataId);
                                String md5 = current == null ? "" : md5Hex(current);
                                if (md5.equals(expected)) {
                                    configs.put(dataId, (String) args[2]);
                                    yield true;
                                }
                                yield false;
                            }
                            case "removeConfig" -> configs.remove(dataId) != null;
                            case "addListener", "removeListener" -> null;
                            default -> throw new AssertionError(method);
                        };
                    });
            }

            @Override
            protected NamingService createNamingService(Properties props) {
                return (NamingService) Proxy.newProxyInstance(NamingService.class.getClassLoader(),
                    new Class<?>[] {NamingService.class}, (proxy, method, args) -> switch (method.getName()) {
                        case "selectInstances", "getAllInstances" -> new ArrayList<>(namingInstances);
                        case "registerInstance", "deregisterInstance", "subscribe", "unsubscribe" -> null;
                        default -> throw new AssertionError(method);
                    });
            }
        };
    }

    private static String md5Hex(String input) {
        try {
            java.security.MessageDigest md = java.security.MessageDigest.getInstance("MD5");
            byte[] digest = md.digest(input.getBytes(StandardCharsets.UTF_8));
            StringBuilder sb = new StringBuilder(32);
            for (byte b : digest) {
                sb.append(Character.forDigit((b >> 4) & 0xF, 16));
                sb.append(Character.forDigit(b & 0xF, 16));
            }
            return sb.toString();
        } catch (java.security.NoSuchAlgorithmException e) {
            throw new RuntimeException(e);
        }
    }
}
