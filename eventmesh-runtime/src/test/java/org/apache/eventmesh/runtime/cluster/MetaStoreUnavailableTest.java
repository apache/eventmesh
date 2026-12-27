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
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.apache.eventmesh.protocol.a2a.AgentIdentity;
import org.apache.eventmesh.protocol.a2a.model.AgentCard;
import org.apache.eventmesh.runtime.a2a.A2AGatewayHttpHandler;
import org.apache.eventmesh.runtime.a2a.A2AGatewayService;
import org.apache.eventmesh.runtime.a2a.InMemoryAgentCardRegistry;
import org.apache.eventmesh.runtime.admin.UniAdminServer;
import org.apache.eventmesh.runtime.admin.UniAdminService;
import org.apache.eventmesh.runtime.ingress.UniIngressService;
import org.apache.eventmesh.runtime.meta.MetaStoreUnavailableException;
import org.apache.eventmesh.runtime.offset.InMemoryOffsetStore;
import org.apache.eventmesh.runtime.offset.MetaBackedConnectorOffsetBackend;
import org.apache.eventmesh.runtime.state.MetaBackedDeadLetterStore;
import org.apache.eventmesh.runtime.state.MetaBackedTaskStore;

import java.lang.reflect.Proxy;
import java.net.InetSocketAddress;
import java.net.URI;
import java.net.http.HttpClient;
import java.net.http.HttpRequest;
import java.net.http.HttpResponse;
import java.nio.charset.StandardCharsets;
import java.time.Duration;
import java.util.Map;
import java.util.Properties;
import java.util.concurrent.ConcurrentHashMap;

import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.DisplayName;
import org.junit.jupiter.api.Test;

import io.cloudevents.CloudEvent;
import io.netty.buffer.Unpooled;
import io.netty.channel.embedded.EmbeddedChannel;
import io.netty.handler.codec.http.DefaultFullHttpRequest;
import io.netty.handler.codec.http.FullHttpRequest;
import io.netty.handler.codec.http.FullHttpResponse;
import io.netty.handler.codec.http.HttpMethod;
import io.netty.handler.codec.http.HttpResponseStatus;
import io.netty.handler.codec.http.HttpVersion;

import com.alibaba.nacos.api.config.ConfigService;
import com.alibaba.nacos.api.exception.NacosException;
import com.alibaba.nacos.api.naming.NamingService;
import com.sun.net.httpserver.HttpServer;

/**
 * Issue #5707: an unreachable MetaStore is "unavailable", never "absent".
 *
 * <p>During a Nacos outage every read must report the outage — uniformly across prefixes and
 * accessors — instead of returning {@code null}/empty. HTTP surfaces (A2A task GET/cancel/list,
 * admin connector offsets, connector scheduling) map the outage to 503 rather than 404 or an
 * empty listing.</p>
 */
public class MetaStoreUnavailableTest {

    private HttpServer searchServer;
    private String searchAddress;

    @BeforeEach
    void startSearchServer() throws Exception {
        searchServer = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
        searchServer.createContext("/nacos/v1/cs/configs", exchange -> {
            exchange.sendResponseHeaders(503, -1);
            exchange.close();
        });
        searchServer.start();
        searchAddress = "127.0.0.1:" + searchServer.getAddress().getPort();
    }

    @AfterEach
    void stopSearchServer() {
        if (searchServer != null) {
            searchServer.stop(0);
        }
    }

    @Test
    @DisplayName("a Nacos outage makes get() throw for every prefix instead of returning null")
    void nacosOutageGetThrowsForEveryPrefix() throws Exception {
        NacosMetaStore store = outageStore();
        for (String key : new String[] {
            "/em/tasks/t1", "/em/dlq/d1", "/em/agents/a1", "/em/sessions/s1", "/em/bindings/c1",
            "/em/assignments/orders#1", "/em/offsets/orders#c1#0", "/em/connector-offset/c1",
            "/em/ratelimit/rules", "/em/connector-generations/g1", "/em/instances/i1", "/em/subs/orders/c1"}) {
            assertThrows(MetaStoreUnavailableException.class, () -> store.get(key),
                "get(" + key + ") must report the outage, not null");
        }
    }

    @Test
    @DisplayName("a Nacos outage makes getWithPrefix() throw for every prefix instead of returning empty")
    void nacosOutageGetWithPrefixThrowsForEveryPrefix() throws Exception {
        NacosMetaStore store = outageStore();
        for (String prefix : new String[] {
            "/em/tasks/", "/em/dlq/", "/em/agents/", "/em/sessions/", "/em/bindings/",
            "/em/connector-offset/", "/em/assignments/", "/em/offsets/", "/em/ratelimit/",
            "/em/instances/", "/em/subs/", "/em/"}) {
            assertThrows(MetaStoreUnavailableException.class, () -> store.getWithPrefix(prefix),
                "getWithPrefix(" + prefix + ") must report the outage, not an empty map");
        }
    }

    @Test
    @DisplayName("the in-memory store still reports a confirmed absence as null / empty")
    void inMemoryStoreReportsAbsentAsNullOrEmpty() {
        InMemoryMetaStore store = new InMemoryMetaStore();
        assertNull(store.get("/em/tasks/missing"));
        assertTrue(store.getWithPrefix("/em/tasks/").isEmpty());
    }

    @Test
    @DisplayName("task and dead-letter stores surface the outage instead of null / false")
    void taskAndDeadLetterStoresSurfaceOutage() {
        FlakyMetaStore meta = new FlakyMetaStore();
        MetaBackedTaskStore tasks = new MetaBackedTaskStore(meta);
        MetaBackedDeadLetterStore dlq = new MetaBackedDeadLetterStore(meta);

        assertNull(tasks.getTask("t1"));
        assertFalse(dlq.isDeadLettered("d1"));

        meta.fail = true;
        assertThrows(MetaStoreUnavailableException.class, () -> tasks.getTask("t1"));
        assertThrows(MetaStoreUnavailableException.class, () -> dlq.isDeadLettered("d1"));
    }

    @Test
    @DisplayName("A2A task GET, cancel and list answer 503 during a Meta outage, not 404 or empty")
    void a2aHttpHandlerAnswers503DuringOutage() throws Exception {
        FlakyMetaStore meta = new FlakyMetaStore();
        MetaBackedTaskStore taskStore = new MetaBackedTaskStore(meta);
        InMemoryAgentCardRegistry cards = new InMemoryAgentCardRegistry();
        cards.registerCard(new AgentIdentity("org-1", "unit-1", "agent-A"),
            AgentCard.builder().name("agent-A").description("test").version("1.0").build());
        A2AGatewayService gateway = new A2AGatewayService("test-ns", "gateway-1",
            new NoopTransport(), taskStore, cards);
        gateway.start();
        EmbeddedChannel channel = new EmbeddedChannel(new A2AGatewayHttpHandler(gateway));
        try {
            gateway.submitTask("task-1", "agent-A", "hello", null);
            meta.fail = true;

            FullHttpResponse get = request(channel, HttpMethod.GET, "/a2a/tasks/task-1");
            assertEquals(HttpResponseStatus.SERVICE_UNAVAILABLE, get.status());
            assertTrue(body(get).contains("\"unavailable\""), body(get));

            FullHttpResponse cancel = request(channel, HttpMethod.DELETE, "/a2a/tasks/task-1");
            assertEquals(HttpResponseStatus.SERVICE_UNAVAILABLE, cancel.status());
            assertTrue(body(cancel).contains("\"unavailable\""), body(cancel));

            FullHttpResponse list = request(channel, HttpMethod.GET, "/a2a/tasks");
            assertEquals(HttpResponseStatus.SERVICE_UNAVAILABLE, list.status());
            assertTrue(body(list).contains("\"unavailable\""), body(list));
        } finally {
            channel.finishAndReleaseAll();
            gateway.shutdown();
        }
    }

    @Test
    @DisplayName("admin connector-offset and connector endpoints answer 503 during a Meta outage")
    void adminConnectorSurfacesAnswer503DuringOutage() throws Exception {
        FlakyMetaStore meta = new FlakyMetaStore();
        meta.fail = true;
        UniIngressService ingress = new UniIngressService(new NullStorage(), new InMemoryOffsetStore());
        ingress.withConnectorOffsetBackend(new MetaBackedConnectorOffsetBackend(meta));
        org.apache.eventmesh.runtime.connector.ConnectorScheduler scheduler =
            new org.apache.eventmesh.runtime.connector.ConnectorScheduler(meta, 15_000L, 5_000L, System::currentTimeMillis);
        UniAdminServer server = new UniAdminServer(new UniAdminService(ingress))
            .withConnectorScheduler(scheduler).withAdminToken("test-admin-token");
        int port = server.start(0);
        HttpClient client = HttpClient.newBuilder().connectTimeout(Duration.ofSeconds(5)).build();
        try {
            assertEquals(503, send(client, port, "GET", "/connector/offset", null));
            assertEquals(503, send(client, port, "GET", "/connector/offset?connectorId=c1", null));
            assertEquals(503, send(client, port, "POST", "/connector/offset",
                "{\"connectorId\":\"c1\",\"offset\":\"5\"}"));
            assertEquals(503, send(client, port, "GET", "/admin/connectors", null));
            assertEquals(503, send(client, port, "GET", "/admin/connector-workers", null));
        } finally {
            server.stop();
        }
    }

    private static int send(HttpClient client, int port, String method, String path, String body) throws Exception {
        HttpRequest.Builder b = HttpRequest.newBuilder(URI.create("http://127.0.0.1:" + port + path))
            .header("Authorization", "Bearer test-admin-token")
            .header("Content-Type", "application/json");
        if ("POST".equals(method)) {
            b.POST(HttpRequest.BodyPublishers.ofString(body == null ? "" : body));
        } else {
            b.GET();
        }
        return client.send(b.build(), HttpResponse.BodyHandlers.ofString()).statusCode();
    }

    private static FullHttpResponse request(EmbeddedChannel channel, HttpMethod method, String uri) {
        FullHttpRequest req = new DefaultFullHttpRequest(HttpVersion.HTTP_1_1, method, uri, Unpooled.buffer(0));
        channel.writeInbound(req);
        FullHttpResponse resp = channel.readOutbound();
        return resp;
    }

    private static String body(FullHttpResponse resp) {
        return resp.content().toString(StandardCharsets.UTF_8);
    }

    private NacosMetaStore outageStore() throws Exception {
        return new NacosMetaStore(searchAddress) {
            @Override
            protected ConfigService createConfigService(Properties props) {
                return (ConfigService) Proxy.newProxyInstance(ConfigService.class.getClassLoader(),
                    new Class<?>[] {ConfigService.class}, (proxy, method, args) -> {
                        if (method.getDeclaringClass() == Object.class) {
                            return method.invoke(this, args);
                        }
                        throw new NacosException(500, "unavailable");
                    });
            }

            @Override
            protected NamingService createNamingService(Properties props) {
                return (NamingService) Proxy.newProxyInstance(NamingService.class.getClassLoader(),
                    new Class<?>[] {NamingService.class}, (proxy, method, args) -> {
                        if (method.getDeclaringClass() == Object.class) {
                            return method.invoke(this, args);
                        }
                        throw new NacosException(500, "unavailable");
                    });
            }
        };
    }

    /** In-memory store that can be flipped into a Meta outage. */
    private static final class FlakyMetaStore extends InMemoryMetaStore {

        volatile boolean fail;

        @Override
        public String get(String key) {
            if (fail) {
                throw new MetaStoreUnavailableException("simulated Meta outage");
            }
            return super.get(key);
        }

        @Override
        public Map<String, String> getWithPrefix(String prefix) {
            if (fail) {
                throw new MetaStoreUnavailableException("simulated Meta outage");
            }
            return super.getWithPrefix(prefix);
        }

        @Override
        public void put(String key, String value) {
            if (fail) {
                throw new MetaStoreUnavailableException("simulated Meta outage");
            }
            super.put(key, value);
        }
    }

    private static final class NoopTransport implements org.apache.eventmesh.protocol.a2a.A2AMessageTransport {

        private final Map<String, MessageCallback> subs = new ConcurrentHashMap<>();

        @Override
        public void publish(String topic, CloudEvent event) {
            // no-op
        }

        @Override
        public String subscribe(String topicPattern, MessageCallback callback) {
            subs.put(topicPattern, callback);
            return "sub-" + topicPattern;
        }

        @Override
        public void unsubscribe(String subscriptionId) {
            if (subscriptionId != null && subscriptionId.startsWith("sub-")) {
                subs.remove(subscriptionId.substring("sub-".length()));
            }
        }
    }

    private static final class NullStorage implements org.apache.eventmesh.api.storage.MeshStoragePlugin {

        @Override
        public void init(Properties props) {
            // no-op
        }

        @Override
        public void send(String topic, org.apache.eventmesh.common.wire.EventMeshFrame frame,
            org.apache.eventmesh.api.SendCallback callback) {
            // no-op
        }

        @Override
        public java.util.List<org.apache.eventmesh.common.wire.EventMeshFrame> poll(
            String topic, int partition, long startOffset, int maxEvents, long timeoutMs) {
            return java.util.Collections.emptyList();
        }

        @Override
        public void assignPartitions(String topic, java.util.List<Integer> partitions) {
            // no-op
        }

        @Override
        public void commitOffset(String topic, int partition, long offset) {
            // no-op
        }

        @Override
        public int partitionCount(String topic) {
            return 0;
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
            // no-op
        }

        @Override
        public void shutdown() {
            // no-op
        }
    }
}
