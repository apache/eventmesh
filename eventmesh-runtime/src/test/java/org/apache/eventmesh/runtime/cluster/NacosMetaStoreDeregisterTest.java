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
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.apache.eventmesh.runtime.meta.MetaStore;
import org.apache.eventmesh.runtime.subscription.DistributionMode;

import java.lang.reflect.InvocationHandler;
import java.lang.reflect.Method;
import java.lang.reflect.Proxy;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.Properties;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.CopyOnWriteArrayList;

import org.junit.jupiter.api.DisplayName;
import org.junit.jupiter.api.Test;

import com.alibaba.nacos.api.config.ConfigService;
import com.alibaba.nacos.api.naming.NamingService;
import com.alibaba.nacos.api.naming.listener.EventListener;
import com.alibaba.nacos.api.naming.listener.NamingEvent;
import com.alibaba.nacos.api.naming.pojo.Instance;

/**
 * Regression test for the graceful-leave bug in {@link NacosMetaStore}: {@code delete()} of an
 * instance key must actually deregister the Nacos registration.
 *
 * <p>With nacos-client 2.1.1, {@code selectInstances(service, false)} returns an EMPTY list on the
 * very client that registered the instance (verified against a live 2.1.1 server — the
 * all-instances query never populates the client's local ServiceInfoHolder). The original
 * lookup-based deregister therefore matched nothing and {@link ClusterMembership#leave()} became a
 * silent no-op: the departed instance stayed in the live set until the server's 15s beat timeout,
 * so {@code /session/recommend} kept recommending a dead instance and the partition assigner kept
 * spreading partitions over it.
 *
 * <p>The fake {@link NamingService} below mirrors that quirk exactly: {@code selectInstances} is
 * hard-wired to return an empty list, so the local-registration test can only pass if
 * deregistration replays the registered {@link Instance} instead of looking it up.
 */
public class NacosMetaStoreDeregisterTest {

    private static final String INSTANCE_KEY = "/em/instances/lb-A-r123";
    private static final String HEARTBEAT_VALUE = "1792000000000|localhost:20105|0|0|0|0.01";

    @Test
    void removesConfigAndNamingWatchesOnlyWhenNoLongerNeeded() throws Exception {
        Map<String, com.alibaba.nacos.api.config.listener.Listener> listeners = new HashMap<>();
        var store = watchableCardStore("127.0.0.1:8848", new HashMap<>(), listeners);
        List<Boolean> deletions = new ArrayList<>();
        var handle = store.subscribe("/em/ratelimit/rules", (key, value, deleted) -> deletions.add(deleted));
        var callback = listeners.values().iterator().next();
        callback.receiveConfigInfo(null);
        handle.close();
        handle.close();
        callback.receiveConfigInfo("[]");
        assertTrue(listeners.isEmpty());
        assertEquals(List.of(true), deletions);
        Fixture fixture = Fixture.create();
        var first = new ClusterSubscriptionStore(fixture.store);
        var second = new ClusterSubscriptionStore(fixture.store);
        first.close();
        assertTrue(fixture.naming.subscriptionListener != null);
        second.close();
        assertTrue(fixture.naming.subscriptionListener == null);
    }

    @Test
    void emptyNamingSnapshotRemovesTheFinalRemoteSubscription() throws Exception {
        Fixture writer = Fixture.create();
        Fixture observer = Fixture.create();
        var local = new ClusterSubscriptionStore(writer.store);
        local.put("orders", "client", "node", DistributionMode.BROADCAST, null);
        Instance published = writer.naming.registered.getLast();
        observer.naming.listable.add(published);
        var remote = new ClusterSubscriptionStore(observer.store);
        assertEquals("node", remote.instanceOf("orders", "client"));

        var empty = new NamingEvent(NacosMetaStore.SUB_SERVICE, List.of());
        observer.naming.listable.clear();
        observer.naming.serverInstances = List.of(published);
        observer.naming.subscriptionListener.onEvent(empty);
        assertEquals("node", remote.instanceOf("orders", "client"));
        observer.naming.rejectLookup = true;
        observer.naming.subscriptionListener.onEvent(empty);
        assertEquals("node", remote.instanceOf("orders", "client"));

        assertTrue(local.remove("orders", "client"));
        observer.naming.rejectLookup = false;
        observer.naming.serverInstances = List.of();
        observer.naming.subscriptionListener.onEvent(new NamingEvent(NacosMetaStore.SUB_SERVICE, List.of(published)));
        assertEquals("node", remote.instanceOf("orders", "client"));
        observer.naming.subscriptionListener.onEvent(empty);
        assertTrue(remote.topics().isEmpty());
    }

    @Test
    void subscriptionPublicationFailureDoesNotCommitTheNextNamingSnapshot() throws Exception {
        final Fixture fixture = Fixture.create();
        var store = new ClusterSubscriptionStore(fixture.store);
        fixture.naming.rejectSubscriptions = true;
        assertThrows(IllegalStateException.class,
            () -> store.put("ghost", "client", "node", DistributionMode.BROADCAST, null));
        assertTrue(store.topics().isEmpty());
        fixture.naming.rejectSubscriptions = false;
        store.put("orders", "client", "node", DistributionMode.BROADCAST, null);
        assertEquals(1, fixture.naming.registered.getLast().getMetadata().size());
        assertEquals("node", store.instanceOf("orders", "client"));
        fixture.naming.rejectSubscriptions = true;
        assertThrows(IllegalStateException.class, () -> store.remove("orders", "client"));
        assertEquals("node", store.instanceOf("orders", "client"));
        fixture.naming.rejectSubscriptions = false;
        assertTrue(store.remove("orders", "client"));
        assertTrue(store.topics().isEmpty());
        assertEquals(1, fixture.naming.deregistered.size());
    }

    @Test
    @DisplayName("delete() deregisters the exact Instance this client registered (no listing lookup)")
    void deleteDeregistersRegisteredInstanceWithoutListingLookup() throws Exception {
        Fixture fx = Fixture.create();

        fx.store.put(INSTANCE_KEY, HEARTBEAT_VALUE);

        // The registration carried the full identity the deregistration needs.
        assertEquals(1, fx.naming.registered.size(), "put() must register exactly one instance");
        Instance registered = fx.naming.registered.get(0);
        assertEquals("lb-A-r123", registered.getInstanceId());
        assertEquals("localhost", registered.getIp());
        assertEquals(20105, registered.getPort());

        assertTrue(fx.store.delete(INSTANCE_KEY),
            "delete() must succeed for a locally registered instance");

        // The whole point: deregister happened even though selectInstances() returns nothing.
        assertEquals(1, fx.naming.deregistered.size(),
            "delete() must deregister even when the instance listing is empty (nacos-client 2.1.1 quirk)");
        Instance gone = fx.naming.deregistered.get(0);
        assertEquals("lb-A-r123", gone.getInstanceId());
        assertEquals("localhost", gone.getIp());
        assertEquals(20105, gone.getPort());
        assertEquals("eventmesh-runtime", fx.naming.deregisteredServices.get(0));
    }

    @Test
    @DisplayName("delete() falls back to the listing for instances registered by a previous JVM")
    void deleteFallsBackToListingForForeignRegistrations() throws Exception {
        final Fixture fx = Fixture.create();
        // A previous JVM registered lb-old (this store never saw the registration): only the
        // server-side listing knows about it.
        Instance foreign = new Instance();
        foreign.setIp("localhost");
        foreign.setPort(20105);
        foreign.setInstanceId("lb-old");
        Map<String, String> meta = new HashMap<>();
        meta.put("instanceId", "lb-old");
        foreign.setMetadata(meta);
        fx.naming.listable.add(foreign);

        assertTrue(fx.store.delete("/em/instances/lb-old"));
        assertEquals(1, fx.naming.deregistered.size(),
            "listing fallback must deregister the foreign instance");
        assertEquals("lb-old", fx.naming.deregistered.get(0).getInstanceId());
    }

    @Test
    @DisplayName("delete() is a no-op (false) for an instance that is neither local nor listed")
    void deleteReturnsFalseForUnknownInstance() throws Exception {
        Fixture fx = Fixture.create();
        assertTrue(!fx.store.delete("/em/instances/never-registered"));
        assertTrue(fx.naming.deregistered.isEmpty(),
            "unknown instance must not trigger a deregister call");
    }

    // ---------------------------------------------------------------------------------------------
    // test doubles
    // ---------------------------------------------------------------------------------------------

    @Test
    void coldRegistryLoadsCardsFromAnotherNacosClient() throws Exception {
        var configs = new java.util.concurrent.ConcurrentHashMap<String, String>();
        var server = com.sun.net.httpserver.HttpServer.create(new java.net.InetSocketAddress("127.0.0.1", 0), 0);
        var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
        server.createContext("/nacos/v1/cs/configs", exchange -> {
            var page = mapper.createObjectNode().put("pagesAvailable", 1);
            var items = page.putArray("pageItems");
            configs.forEach((id, value) -> items.addObject().put("group", NacosMetaStore.GROUP)
                .put("dataId", id).put("content", value));
            byte[] body = mapper.writeValueAsBytes(page);
            exchange.sendResponseHeaders(200, body.length);
            exchange.getResponseBody().write(body);
            exchange.close();
        });
        server.start();
        try {
            String address = "127.0.0.1:" + server.getAddress().getPort();
            var writer = new org.apache.eventmesh.runtime.a2a.MetaAgentCardRegistry(cardStore(address, configs));
            writer.registerCard(new org.apache.eventmesh.protocol.a2a.AgentIdentity("org", "unit", "agent.one"),
                org.apache.eventmesh.protocol.a2a.model.AgentCard.builder().name("agent.one").version("1").build());
            var reader = new org.apache.eventmesh.runtime.a2a.MetaAgentCardRegistry(cardStore(address, configs));
            assertEquals("agent.one", reader.getCard("agent.one").getName());
            server.removeContext("/nacos/v1/cs/configs");
            org.junit.jupiter.api.Assertions.assertThrows(IllegalStateException.class,
                () -> new org.apache.eventmesh.runtime.a2a.MetaAgentCardRegistry(cardStore(address, configs)));
        } finally {
            server.stop(0);
        }
    }

    @Test
    void activeRegistryTracksAgentCardChangesFromAnotherClient() throws Exception {
        var configs = new ConcurrentHashMap<String, String>();
        var listeners = new ConcurrentHashMap<String, com.alibaba.nacos.api.config.listener.Listener>();
        var server = com.sun.net.httpserver.HttpServer.create(new java.net.InetSocketAddress("127.0.0.1", 0), 0);
        var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
        server.createContext("/nacos/v1/cs/configs", exchange -> {
            String query = exchange.getRequestURI().getQuery();
            var page = mapper.createObjectNode().put("pagesAvailable", 1);
            var items = page.putArray("pageItems");
            String encodedPrefix = NacosMetaStore.dataId("/em/agent-cards/");
            String idPrefix = query.contains(encodedPrefix + "*") ? encodedPrefix : ".em.agent-cards.";
            configs.forEach((id, value) -> {
                if (id.startsWith(idPrefix)) {
                    items.addObject().put("group", NacosMetaStore.GROUP).put("dataId", id).put("content", value);
                }
            });
            byte[] body = mapper.writeValueAsBytes(page);
            exchange.sendResponseHeaders(200, body.length);
            exchange.getResponseBody().write(body);
            exchange.close();
        });
        server.start();
        try {
            String address = "127.0.0.1:" + server.getAddress().getPort();
            var writer = watchableCardStore(address, configs, new ConcurrentHashMap<>());
            var reader = watchableCardStore(address, configs, listeners);
            var registry = new org.apache.eventmesh.runtime.a2a.MetaAgentCardRegistry(reader);
            String key = "/em/agent-cards/agent.live";
            String notification = NacosMetaStore.dataId("/em/watch/agent-cards");

            writer.put(key, mapper.writeValueAsString(Map.of("name", "agent.live", "version", "1")));
            listeners.get(notification).receiveConfigInfo("added");
            assertTrue(registry.isAgentRegistered("agent.live"));
            assertTrue(registry.listAgentIds().contains("agent.live"));

            writer.put(key, mapper.writeValueAsString(Map.of("name", "agent.live", "version", "2")));
            listeners.get(notification).receiveConfigInfo("updated");
            assertEquals("2", registry.getCard("agent.live").getVersion());

            assertTrue(writer.delete(key));
            listeners.get(notification).receiveConfigInfo("removed");
            assertTrue(!registry.isAgentRegistered("agent.live"));
            assertTrue(!registry.listAgentIds().contains("agent.live"));
        } finally {
            server.stop(0);
        }
    }

    @Test
    void agentCardPutReportsNacosWriteFailure() throws Exception {
        var store = new NacosMetaStore("unused:8848") {
            @Override
            protected ConfigService createConfigService(Properties props) {
                return (ConfigService) Proxy.newProxyInstance(ConfigService.class.getClassLoader(),
                    new Class<?>[] {ConfigService.class}, (proxy, method, args) -> {
                        if (method.getName().equals("publishConfig")) {
                            return false;
                        }
                        if (method.getName().equals("getConfig")) {
                            return null;
                        }
                        throw new AssertionError(method);
                    });
            }

            @Override
            protected NamingService createNamingService(Properties props) {
                return null;
            }
        };

        org.junit.jupiter.api.Assertions.assertThrows(IllegalStateException.class,
            () -> store.put("/em/agent-cards/rejected", "{}"));
    }

    private static NacosMetaStore watchableCardStore(String address, Map<String, String> configs,
            Map<String, com.alibaba.nacos.api.config.listener.Listener> listeners) throws Exception {
        return new NacosMetaStore(address) {
            @Override
            protected ConfigService createConfigService(Properties props) {
                return (ConfigService) Proxy.newProxyInstance(ConfigService.class.getClassLoader(),
                    new Class<?>[] {ConfigService.class}, (proxy, method, args) -> {
                        String dataId = (String) args[0];
                        return switch (method.getName()) {
                            case "getConfig" -> configs.get(dataId);
                            case "removeListener" -> {
                                listeners.remove(dataId, args[2]);
                                yield null;
                            }
                            case "addListener" -> {
                                listeners.put(dataId, (com.alibaba.nacos.api.config.listener.Listener) args[2]);
                                yield null;
                            }
                            case "publishConfig" -> {
                                configs.put(dataId, (String) args[2]);
                                yield true;
                            }
                            case "removeConfig" -> configs.remove(dataId) != null;
                            default -> throw new AssertionError(method);
                        };
                    });
            }

            @Override
            protected NamingService createNamingService(Properties props) {
                return null;
            }
        };
    }

    private static NacosMetaStore cardStore(String address, Map<String, String> configs) throws Exception {
        return watchableCardStore(address, configs, new ConcurrentHashMap<>());
    }

    @Test
    void taskCreationUsesOneAtomicWriteAndSurfacesBackendFailure() throws Exception {
        var values = new java.util.concurrent.ConcurrentHashMap<String, String>();
        var store = new NacosMetaStore("unused:8848") {
            @Override
            protected ConfigService createConfigService(Properties props) {
                return (ConfigService) Proxy.newProxyInstance(ConfigService.class.getClassLoader(),
                    new Class<?>[] {ConfigService.class}, (proxy, method, args) -> {
                        String key = (String) args[0];
                        if (method.getName().equals("getConfig")) {
                            return values.get(key);
                        }
                        assertEquals("publishConfigCas", method.getName());
                        String marker = "eventmesh:pending-create:v1";
                        String value = (String) args[2];
                        if (marker.equals(value)) {
                            values.putIfAbsent(key, value);
                            return true;
                        }
                        return !key.equals(NacosMetaStore.dataId("/em/tasks/rejected")) && values.replace(key, marker, value);
                    });
            }

            @Override
            protected NamingService createNamingService(Properties props) {
                return null;
            }
        };
        var tasks = new org.apache.eventmesh.runtime.state.MetaBackedTaskStore(store);
        try (var pool = java.util.concurrent.Executors.newFixedThreadPool(2)) {
            var first = pool.submit(() -> tasks.createTask("shared", "agent", "client", "one"));
            var second = pool.submit(() -> tasks.createTask("shared", "agent", "client", "two"));
            assertTrue((first.get() == null) != (second.get() == null));
        }
        assertEquals(MetaStore.CreateResult.EXISTS, store.createIfAbsent("/em/tasks/shared", "other"));
        assertEquals(MetaStore.CreateResult.FAILED, store.createIfAbsent("/em/tasks/rejected", "other"));
        org.junit.jupiter.api.Assertions.assertNull(store.get("/em/tasks/rejected"));
        values.put(".em.tasks.interrupted", "eventmesh:pending-create:v1");
        assertEquals(MetaStore.CreateResult.CREATED, store.createIfAbsent("/em/tasks/interrupted", "recovered"));
        org.junit.jupiter.api.Assertions.assertThrows(IllegalStateException.class,
            () -> tasks.createTask("rejected", "agent", "client", "three"));
    }

    @Test
    void conditionalTaskExpiryIsAtomicAndAllowsRecreation() throws Exception {
        var current = new java.util.concurrent.atomic.AtomicReference<>("fresh");
        var store = new NacosMetaStore("unused:8848") {
            @Override
            protected ConfigService createConfigService(Properties props) {
                return (ConfigService) Proxy.newProxyInstance(ConfigService.class.getClassLoader(),
                    new Class<?>[] {ConfigService.class}, (proxy, method, args) -> {
                        if (method.getName().equals("getConfig")) {
                            return current.get();
                        }
                        assertEquals("publishConfigCas", method.getName());
                        String snapshot = current.get();
                        byte[] bytes = snapshot.getBytes(java.nio.charset.StandardCharsets.UTF_8);
                        String expected = java.util.HexFormat.of().formatHex(java.security.MessageDigest.getInstance("MD5").digest(bytes));
                        return expected.equals(args[3]) && current.compareAndSet(snapshot, (String) args[2]);
                    });
            }

            @Override
            protected NamingService createNamingService(Properties props) {
                return null;
            }
        };
        String key = "/em/tasks/expiry";
        assertEquals(false, store.deleteIfValue(key, "stale"));
        assertEquals("fresh", store.get(key));
        assertTrue(store.deleteIfValue(key, "fresh"));
        org.junit.jupiter.api.Assertions.assertNull(store.get(key));
        assertEquals(false, store.deleteIfValue(key, "fresh"));
        assertEquals(MetaStore.CreateResult.CREATED, store.createIfAbsent(key, "recreated"));
        assertEquals(false, store.deleteIfValue(key, "fresh"));
        assertEquals("recreated", store.get(key));
    }

    @Test
    void checkpointBackendSeesRejectedWritesAndUnavailableReads() throws Exception {
        var store = new NacosMetaStore("test-server:8848") {
            @Override
            protected ConfigService createConfigService(Properties props) {
                return (ConfigService) Proxy.newProxyInstance(ConfigService.class.getClassLoader(),
                    new Class<?>[] {ConfigService.class}, (proxy, method, args) -> {
                        if (method.getName().equals("getConfig")) {
                            throw new com.alibaba.nacos.api.exception.NacosException(500, "unavailable");
                        }
                        return false;
                    });
            }

            @Override
            protected NamingService createNamingService(Properties props) {
                return null;
            }
        };
        var backend = new org.apache.eventmesh.runtime.offset.MetaBackedConnectorOffsetBackend(store);
        // A rejected publish is still a failed write (false); a read that cannot reach the store
        // is unavailable (#5707), not a silent null.
        org.junit.jupiter.api.Assertions.assertFalse(backend.put("file#source", "43"));
        org.junit.jupiter.api.Assertions.assertThrows(
            org.apache.eventmesh.runtime.meta.MetaStoreUnavailableException.class,
            () -> backend.get("file#source"));
    }

    /** A NacosMetaStore wired to in-process fakes + the recorder to assert against. */
    private static final class Fixture {

        final NacosMetaStore store;
        final RecordingNamingService naming;

        private Fixture(NacosMetaStore store, RecordingNamingService naming) {
            this.store = store;
            this.naming = naming;
        }

        static Fixture create() throws Exception {
            RecordingNamingService recorder = new RecordingNamingService();
            NamingService proxy = (NamingService) Proxy.newProxyInstance(
                NamingService.class.getClassLoader(),
                new Class<?>[] {NamingService.class},
                recorder);
            NacosMetaStore store = new NacosMetaStore("test-server:8848") {

                @Override
                protected ConfigService createConfigService(Properties props) {
                    return fakeConfigService();
                }

                @Override
                protected NamingService createNamingService(Properties props) {
                    return proxy;
                }
            };
            return new Fixture(store, recorder);
        }
    }

    /**
     * Records register/deregister calls. {@code selectInstances} ALWAYS returns {@link #listable}
     * (empty unless seeded) — mirroring nacos-client 2.1.1, where the registering client's own
     * all-instances listing comes back empty.
     */
    private static final class RecordingNamingService implements InvocationHandler {

        private boolean rejectSubscriptions;
        private EventListener subscriptionListener;
        private List<Instance> serverInstances;
        private boolean rejectLookup;

        private final List<Instance> registered = new CopyOnWriteArrayList<>();
        private final List<Instance> deregistered = new CopyOnWriteArrayList<>();
        private final List<String> deregisteredServices = new CopyOnWriteArrayList<>();
        private final List<Instance> listable = new ArrayList<>();

        @Override
        public Object invoke(Object proxy, Method method, Object[] args) throws Throwable {
            if (rejectSubscriptions && ("registerInstance".equals(method.getName()) || "deregisterInstance".equals(method.getName()))
                    && NacosMetaStore.SUB_SERVICE.equals(args[0])) {
                throw new com.alibaba.nacos.api.exception.NacosException(500, "subscription write failed");
            }
            switch (method.getName()) {
                case "unsubscribe":
                    assertEquals(subscriptionListener, args[1]);
                    subscriptionListener = null;
                    return null;
                case "subscribe":
                    subscriptionListener = (EventListener) args[1];
                    return null;
                case "registerInstance":
                    if (args != null && args.length == 2 && args[1] instanceof Instance) {
                        registered.add((Instance) args[1]);
                    }
                    return null;
                case "deregisterInstance":
                    deregisteredServices.add((String) args[0]);
                    deregistered.add((Instance) args[1]);
                    return null;
                case "selectInstances":
                    return new ArrayList<>(listable);
                case "getAllInstances":
                    if (rejectLookup) {
                        throw new com.alibaba.nacos.api.exception.NacosException(500, "unavailable");
                    }
                    return serverInstances != null && Boolean.FALSE.equals(args[1]) ? serverInstances : new ArrayList<>(listable);
                case "toString":
                    return "RecordingNamingService";
                case "hashCode":
                    return System.identityHashCode(proxy);
                case "equals":
                    return proxy == args[0];
                default:
                    return defaultFor(method.getReturnType());
            }
        }

        private static Object defaultFor(Class<?> type) {
            if (type == boolean.class) {
                return false;
            }
            if (type == int.class) {
                return 0;
            }
            if (type == long.class) {
                return 0L;
            }
            if (type == void.class) {
                return null;
            }
            if (!type.isPrimitive()) {
                return null;
            }
            throw new IllegalStateException("unexpected primitive return type: " + type);
        }
    }

    /** ConfigService fake: the instance-key paths under test never touch the config service. */
    private static ConfigService fakeConfigService() {
        InvocationHandler handler = (proxy, method, args) -> {
            switch (method.getName()) {
                case "toString":
                    return "FakeConfigService";
                case "hashCode":
                    return System.identityHashCode(proxy);
                case "equals":
                    return proxy == args[0];
                default:
                    return method.getReturnType() == boolean.class ? Boolean.FALSE : null;
            }
        };
        return (ConfigService) Proxy.newProxyInstance(
            ConfigService.class.getClassLoader(),
            new Class<?>[] {ConfigService.class},
            handler);
    }

    @Test
    void dataIdEncodingIsInjectiveReversibleAndPrefixSearchable() {
        List<String> keys = List.of("/em/assignments/orders#1", "/em/assignments/orders/1",
            "/em/tasks/a%2Fb", "/em/tasks/café", "/em/agent-cards/a.b");
        List<String> ids = keys.stream().map(NacosMetaStore::dataId).toList();
        assertEquals(keys.size(), new java.util.HashSet<>(ids).size());
        for (int index = 0; index < keys.size(); index++) {
            assertEquals(keys.get(index), NacosMetaStore.decodeDataId(ids.get(index)));
        }
        String prefix = NacosMetaStore.dataId("/em/agent-cards/");
        assertTrue(NacosMetaStore.dataId("/em/agent-cards/agent").startsWith(prefix));
        assertTrue(!NacosMetaStore.dataId("/em/agent-card/agent").startsWith(prefix));
    }

    @Test
    void legacyDataIdReadsAndMutationsKeepUsingTheLegacyRecord() throws Exception {
        var values = new java.util.concurrent.ConcurrentHashMap<String, String>();
        var store = new NacosMetaStore("unused:8848") {
            @Override
            protected ConfigService createConfigService(Properties props) {
                return (ConfigService) Proxy.newProxyInstance(ConfigService.class.getClassLoader(),
                    new Class<?>[] {ConfigService.class}, (proxy, method, args) -> switch (method.getName()) {
                        case "getConfig" -> values.get((String) args[0]);
                        case "removeConfig" -> values.remove((String) args[0]) != null;
                        case "publishConfigCas" -> {
                            String key = (String) args[0];
                            String current = values.get(key);
                            String expected = (String) args[3];
                            if (md5Hex(current == null ? "" : current).equals(expected)) {
                                values.put(key, (String) args[2]);
                                yield true;
                            }
                            if (md5Hex("").equals(expected)
                                    && (current == null || "eventmesh:pending-create:v1".equals(current))) {
                                values.put(key, (String) args[2]);
                                yield true;
                            }
                            yield false;
                        }
                        default -> throw new AssertionError(method);
                    });
            }

            @Override
            protected NamingService createNamingService(Properties props) {
                return null;
            }
        };
        values.put(".em.assignments.orders.1", "before");
        assertEquals("before", store.get("/em/assignments/orders#1"));
        org.junit.jupiter.api.Assertions.assertNull(store.get("/em/assignments/orders/1"));
        assertTrue(store.tryAcquire("/em/assignments/orders/1", null, "distinct"));
        assertTrue(store.tryAcquire("/em/assignments/orders#1", "before", "after"));
        assertEquals("after", values.get(".em.assignments.orders.1"));
        assertTrue(store.delete("/em/assignments/orders#1"));
        assertEquals("distinct", store.get("/em/assignments/orders/1"));
        values.put(".em.assignments.orders.1", "legacy");
        assertEquals("legacy", store.get("/em/assignments/orders#1"));
        assertEquals(org.apache.eventmesh.runtime.meta.MetaStore.CreateResult.EXISTS,
            store.createIfAbsent("/em/assignments/orders#1", "ignored"));
    }

    @Test
    void encodedPrefixSearchDecodesNestedKeysAndKeepsLegacySearch() throws Exception {
        var server = com.sun.net.httpserver.HttpServer.create(new java.net.InetSocketAddress("127.0.0.1", 0), 0);
        var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
        server.createContext("/nacos/v1/cs/configs", exchange -> {
            String query = exchange.getRequestURI().getQuery();
            var page = mapper.createObjectNode().put("pagesAvailable", 1);
            var items = page.putArray("pageItems");
            if (query.contains("dataId=.em.tasks.*")) {
                items.addObject().put("group", NacosMetaStore.GROUP).put("dataId", ".em.tasks.legacy")
                    .put("content", "old");
            } else {
                items.addObject().put("group", NacosMetaStore.GROUP)
                    .put("dataId", NacosMetaStore.dataId("/em/tasks/a/b#c%")).put("content", "new");
            }
            byte[] body = mapper.writeValueAsBytes(page);
            exchange.sendResponseHeaders(200, body.length);
            exchange.getResponseBody().write(body);
            exchange.close();
        });
        server.start();
        try {
            var store = new NacosMetaStore("127.0.0.1:" + server.getAddress().getPort()) {
                @Override
                protected ConfigService createConfigService(Properties props) {
                    return fakeConfigService();
                }

                @Override
                protected NamingService createNamingService(Properties props) {
                    return null;
                }
            };
            assertEquals(Map.of("/em/tasks/legacy", "old", "/em/tasks/a/b#c%", "new"),
                store.getWithPrefix("/em/tasks/"));
        } finally {
            server.stop(0);
        }
    }

    @Test
    void coldSchedulerFindsExistingDefinitionsAndWorkersAcrossPages() throws Exception {
        var server = com.sun.net.httpserver.HttpServer.create(new java.net.InetSocketAddress("127.0.0.1", 0), 0);
        var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
        var deleted = new java.util.concurrent.atomic.AtomicBoolean();
        server.createContext("/nacos/v1/cs/configs", exchange -> {
            String query = exchange.getRequestURI().getQuery();
            boolean tasks = query.contains("dataId=.em.tasks.*");
            boolean workers = query.contains("dataId=.em.connector-workers.*");
            String id = query.contains("pageNo=2") ? "two" : "one";
            var page = mapper.createObjectNode();
            page.put("pagesAvailable", workers || deleted.get() ? 1 : 2);
            var items = page.putArray("pageItems");
            if (!deleted.get()) {
                if (query.contains("dataId=" + NacosMetaStore.dataId("/em/tasks/") + "*")) {
                    items.addObject().put("group", NacosMetaStore.GROUP)
                        .put("dataId", NacosMetaStore.dataId("/em/tasks/level/" + id + "#%"))
                        .put("content", id);
                }
                if (tasks) {
                    items.addObject().put("group", NacosMetaStore.GROUP).put("dataId", ".em.tasks." + id).put("content", id);
                }
                items.addObject().put("group", NacosMetaStore.GROUP)
                    .put("dataId", workers ? ".em.connector-workers.worker.1" : ".em.connectors." + id)
                    .put("content", workers ? "1000|localhost:8888" : mapper.writeValueAsString(Map.of("id", id)));
            }
            byte[] body = mapper.writeValueAsBytes(page);
            exchange.sendResponseHeaders(200, body.length);
            exchange.getResponseBody().write(body);
            exchange.close();
        });
        server.start();
        try {
            var store = new NacosMetaStore("127.0.0.1:" + server.getAddress().getPort()) {
                @Override
                protected ConfigService createConfigService(Properties props) {
                    return fakeConfigService();
                }

                @Override
                protected NamingService createNamingService(Properties props) {
                    return null;
                }
            };
            var scheduler = new org.apache.eventmesh.runtime.connector.ConnectorScheduler(store, 15000, 5000, () -> 1001L);
            assertEquals(List.of("one", "two"), scheduler.listConnectors().stream().map(def -> def.getId()).sorted().toList());
            assertEquals("worker.1", scheduler.liveWorkers().getFirst().id);
            assertEquals(Map.of("/em/tasks/one", "one", "/em/tasks/two", "two",
                "/em/tasks/level/one#%", "one", "/em/tasks/level/two#%", "two"), store.getWithPrefix("/em/tasks/"));
            deleted.set(true);
            assertTrue(scheduler.listConnectors().isEmpty());
            assertTrue(scheduler.liveWorkers().isEmpty());
            server.removeContext("/nacos/v1/cs/configs");
            org.junit.jupiter.api.Assertions.assertThrows(IllegalStateException.class, scheduler::listConnectors);
        } finally {
            server.stop(0);
        }
    }

    private static String md5Hex(String input) {
        try {
            byte[] digest = java.security.MessageDigest.getInstance("MD5")
                .digest(input.getBytes(java.nio.charset.StandardCharsets.UTF_8));
            StringBuilder sb = new StringBuilder(32);
            for (byte b : digest) {
                sb.append(Character.forDigit((b >> 4) & 0xF, 16));
                sb.append(Character.forDigit(b & 0xF, 16));
            }
            return sb.toString();
        } catch (java.security.NoSuchAlgorithmException failure) {
            throw new IllegalStateException(failure);
        }
    }
}
