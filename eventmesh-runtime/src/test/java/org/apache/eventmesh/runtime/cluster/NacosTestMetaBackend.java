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

import java.io.IOException;
import java.lang.reflect.Proxy;
import java.net.InetSocketAddress;
import java.net.URLDecoder;
import java.nio.charset.StandardCharsets;
import java.security.MessageDigest;
import java.security.NoSuchAlgorithmException;
import java.util.ArrayList;
import java.util.Comparator;
import java.util.HashMap;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Properties;
import java.util.concurrent.CopyOnWriteArrayList;
import java.util.concurrent.Executors;
import java.util.concurrent.atomic.AtomicBoolean;

import com.alibaba.nacos.api.config.ConfigService;
import com.alibaba.nacos.api.config.listener.Listener;
import com.alibaba.nacos.api.exception.NacosException;
import com.alibaba.nacos.api.naming.NamingService;
import com.alibaba.nacos.api.naming.listener.EventListener;
import com.alibaba.nacos.api.naming.listener.NamingEvent;
import com.alibaba.nacos.api.naming.pojo.Instance;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.sun.net.httpserver.HttpExchange;
import com.sun.net.httpserver.HttpServer;

/**
 * In-process Nacos backend shared by multiple independent {@link NacosMetaStore} clients.
 *
 * <p>The fake models the parts the MetaStore contract depends on: atomic md5 CAS on existing
 * values, Nacos' duplicate absent-key insert behaviour (which is why {@code createIfAbsent} bootstraps
 * a recoverable marker), server-side paginated configuration search, NamingService instance
 * registration and listener delivery. It is a contract-test double, not a Nacos server emulator.</p>
 */
public final class NacosTestMetaBackend implements AutoCloseable {

    private static final String CREATE_PENDING = "eventmesh:pending-create:v1";

    private final ObjectMapper mapper = new ObjectMapper();
    private final Object lock = new Object();
    private final Map<String, String> configs = new LinkedHashMap<>();
    private final Map<String, List<Listener>> configListeners = new HashMap<>();
    private final Map<String, Map<String, Instance>> namingInstances = new LinkedHashMap<>();
    private final Map<String, List<EventListener>> namingListeners = new HashMap<>();
    private final AtomicBoolean failReads = new AtomicBoolean();
    private final AtomicBoolean failWrites = new AtomicBoolean();
    private final AtomicBoolean failWatch = new AtomicBoolean();
    private final java.util.concurrent.ExecutorService searchExecutor = Executors.newFixedThreadPool(2);
    private final HttpServer server;
    private final String address;

    public NacosTestMetaBackend() {
        try {
            server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
            server.setExecutor(searchExecutor);
            server.createContext("/nacos/v1/cs/configs", this::handleSearch);
            server.start();
            address = "127.0.0.1:" + server.getAddress().getPort();
        } catch (IOException failure) {
            throw new IllegalStateException("Cannot start Nacos test backend", failure);
        }
    }

    public String address() {
        return address;
    }

    public void failReads(boolean fail) {
        failReads.set(fail);
    }

    public void failWrites(boolean fail) {
        failWrites.set(fail);
    }

    public void failWatch(boolean fail) {
        failWatch.set(fail);
    }

    public NacosMetaStore newStore() {
        try {
            return new NacosMetaStore(address) {
                @Override
                protected ConfigService createConfigService(Properties props) {
                    return configService();
                }

                @Override
                protected NamingService createNamingService(Properties props) {
                    return namingService();
                }
            };
        } catch (NacosException failure) {
            throw new IllegalStateException("Cannot create test Nacos client", failure);
        }
    }

    private ConfigService configService() {
        return (ConfigService) Proxy.newProxyInstance(ConfigService.class.getClassLoader(),
            new Class<?>[] {ConfigService.class}, (proxy, method, args) -> {
                switch (method.getName()) {
                    case "toString":
                        return "NacosTestConfigService";
                    case "hashCode":
                        return System.identityHashCode(proxy);
                    case "equals":
                        return proxy == args[0];
                    case "getConfig":
                        return getConfig((String) args[0]);
                    case "publishConfig":
                        publishConfig((String) args[0], (String) args[2]);
                        return true;
                    case "publishConfigCas":
                        return publishConfigCas((String) args[0], (String) args[2], (String) args[3]);
                    case "removeConfig":
                        return removeConfig((String) args[0]);
                    case "addListener":
                        addListener((String) args[0], (Listener) args[2]);
                        return null;
                    case "removeListener":
                        removeListener((String) args[0], (Listener) args[2]);
                        return null;
                    default:
                        throw new AssertionError(method);
                }
            });
    }

    private NamingService namingService() {
        return (NamingService) Proxy.newProxyInstance(NamingService.class.getClassLoader(),
            new Class<?>[] {NamingService.class}, (proxy, method, args) -> {
                switch (method.getName()) {
                    case "toString":
                        return "NacosTestNamingService";
                    case "hashCode":
                        return System.identityHashCode(proxy);
                    case "equals":
                        return proxy == args[0];
                    case "registerInstance":
                        registerInstance((String) args[0], (Instance) args[1]);
                        return null;
                    case "deregisterInstance":
                        deregisterInstance((String) args[0], (Instance) args[1]);
                        return null;
                    case "selectInstances":
                    case "getAllInstances":
                        return listInstances((String) args[0]);
                    case "subscribe":
                        subscribe((String) args[0], (EventListener) args[1]);
                        return null;
                    case "unsubscribe":
                        unsubscribe((String) args[0], (EventListener) args[1]);
                        return null;
                    default:
                        throw new AssertionError(method);
                }
            });
    }

    private String getConfig(String dataId) throws NacosException {
        if (failReads.get()) {
            throw new NacosException(500, "config read unavailable");
        }
        synchronized (lock) {
            return configs.get(dataId);
        }
    }

    private void publishConfig(String dataId, String content) throws NacosException {
        if (failWrites.get()) {
            throw new NacosException(500, "config write unavailable");
        }
        synchronized (lock) {
            configs.put(dataId, content);
        }
        notifyConfig(dataId, content);
    }

    private boolean publishConfigCas(String dataId, String content, String expectedMd5) throws NacosException {
        if (failWrites.get()) {
            throw new NacosException(500, "config CAS unavailable");
        }
        boolean changed;
        synchronized (lock) {
            String current = configs.get(dataId);
            String currentMd5 = md5Hex(current == null ? "" : current);
            if (currentMd5.equals(expectedMd5)) {
                configs.put(dataId, content);
                changed = true;
            } else if (md5Hex("").equals(expectedMd5)
                    && (current == null || CREATE_PENDING.equals(current))) {
                // Nacos may acknowledge concurrent absent-key CAS inserts on different nodes.
                // Replacing the shared marker still lets exactly one marker -> value CAS win.
                configs.put(dataId, content);
                changed = true;
            } else {
                changed = false;
            }
        }
        if (changed) {
            notifyConfig(dataId, content);
        }
        return changed;
    }

    private boolean removeConfig(String dataId) throws NacosException {
        if (failWrites.get()) {
            throw new NacosException(500, "config delete unavailable");
        }
        boolean removed;
        synchronized (lock) {
            removed = configs.remove(dataId) != null;
        }
        if (removed) {
            notifyConfig(dataId, null);
        }
        return removed;
    }

    private void addListener(String dataId, Listener listener) throws NacosException {
        if (failWatch.get()) {
            throw new NacosException(500, "config watch unavailable");
        }
        synchronized (lock) {
            configListeners.computeIfAbsent(dataId, ignored -> new CopyOnWriteArrayList<>()).add(listener);
        }
    }

    private void removeListener(String dataId, Listener listener) {
        synchronized (lock) {
            List<Listener> listeners = configListeners.get(dataId);
            if (listeners != null) {
                listeners.remove(listener);
            }
        }
    }

    private void notifyConfig(String dataId, String content) {
        List<Listener> listeners;
        synchronized (lock) {
            listeners = new ArrayList<>(configListeners.getOrDefault(dataId, List.of()));
        }
        for (Listener listener : listeners) {
            listener.receiveConfigInfo(content);
        }
    }

    private void registerInstance(String service, Instance instance) throws NacosException {
        if (failWrites.get()) {
            throw new NacosException(500, "naming write unavailable");
        }
        synchronized (lock) {
            namingInstances.computeIfAbsent(service, ignored -> new LinkedHashMap<>())
                .put(instanceKey(instance), instance);
        }
        fireNaming(service);
    }

    private void deregisterInstance(String service, Instance instance) throws NacosException {
        if (failWrites.get()) {
            throw new NacosException(500, "naming delete unavailable");
        }
        boolean removed;
        synchronized (lock) {
            Map<String, Instance> instances = namingInstances.get(service);
            removed = instances != null && instances.remove(instanceKey(instance)) != null;
        }
        if (removed) {
            fireNaming(service);
        }
    }

    private List<Instance> listInstances(String service) throws NacosException {
        if (failReads.get()) {
            throw new NacosException(500, "naming read unavailable");
        }
        synchronized (lock) {
            Map<String, Instance> instances = namingInstances.get(service);
            if (instances == null) {
                return new ArrayList<>();
            }
            return new ArrayList<>(instances.values());
        }
    }

    private void subscribe(String service, EventListener listener) throws NacosException {
        if (failWatch.get()) {
            throw new NacosException(500, "naming watch unavailable");
        }
        synchronized (lock) {
            namingListeners.computeIfAbsent(service, ignored -> new CopyOnWriteArrayList<>()).add(listener);
        }
    }

    private void unsubscribe(String service, EventListener listener) {
        synchronized (lock) {
            List<EventListener> listeners = namingListeners.get(service);
            if (listeners != null) {
                listeners.remove(listener);
            }
        }
    }

    private void fireNaming(String service) {
        List<EventListener> listeners;
        List<Instance> instances;
        synchronized (lock) {
            listeners = new ArrayList<>(namingListeners.getOrDefault(service, List.of()));
            instances = new ArrayList<>(namingInstances.getOrDefault(service, Map.of()).values());
        }
        NamingEvent event = new NamingEvent(service, instances);
        for (EventListener listener : listeners) {
            listener.onEvent(event);
        }
    }

    private static String instanceKey(Instance instance) {
        if (instance.getInstanceId() != null) {
            return "id:" + instance.getInstanceId();
        }
        return "addr:" + instance.getIp() + ":" + instance.getPort();
    }

    private void handleSearch(HttpExchange exchange) throws IOException {
        try {
            if (failReads.get()) {
                exchange.sendResponseHeaders(503, -1);
                return;
            }
            Map<String, String> params = queryParams(exchange.getRequestURI().getRawQuery());
            String requested = params.getOrDefault("dataId", "");
            String idPrefix = requested.endsWith("*")
                ? requested.substring(0, requested.length() - 1) : requested;
            int pageSize = Integer.parseInt(params.getOrDefault("pageSize", "100"));
            int pageNo = Integer.parseInt(params.getOrDefault("pageNo", "1"));
            List<Map<String, String>> matching = new ArrayList<>();
            synchronized (lock) {
                configs.forEach((id, content) -> {
                    if (id.startsWith(idPrefix)) {
                        Map<String, String> item = new LinkedHashMap<>();
                        item.put("group", NacosMetaStore.GROUP);
                        item.put("dataId", id);
                        item.put("content", content);
                        matching.add(item);
                    }
                });
            }
            matching.sort(Comparator.comparing(item -> item.get("dataId")));
            int pages = Math.max(1, (matching.size() + pageSize - 1) / pageSize);
            int from = Math.min(matching.size(), (pageNo - 1) * pageSize);
            int to = Math.min(matching.size(), from + pageSize);
            Map<String, Object> page = new LinkedHashMap<>();
            page.put("pagesAvailable", pages);
            page.put("pageItems", matching.subList(from, to));
            byte[] body = mapper.writeValueAsBytes(page);
            exchange.getResponseHeaders().add("Content-Type", "application/json");
            exchange.sendResponseHeaders(200, body.length);
            exchange.getResponseBody().write(body);
        } finally {
            exchange.close();
        }
    }

    private static Map<String, String> queryParams(String query) {
        Map<String, String> params = new HashMap<>();
        if (query == null) {
            return params;
        }
        for (String pair : query.split("&")) {
            int eq = pair.indexOf('=');
            if (eq > 0) {
                params.put(pair.substring(0, eq),
                    URLDecoder.decode(pair.substring(eq + 1), StandardCharsets.UTF_8));
            }
        }
        return params;
    }

    private static String md5Hex(String input) {
        try {
            MessageDigest md = MessageDigest.getInstance("MD5");
            byte[] digest = md.digest(input.getBytes(StandardCharsets.UTF_8));
            StringBuilder sb = new StringBuilder(32);
            for (byte b : digest) {
                sb.append(Character.forDigit((b >> 4) & 0xF, 16));
                sb.append(Character.forDigit(b & 0xF, 16));
            }
            return sb.toString();
        } catch (NoSuchAlgorithmException failure) {
            throw new IllegalStateException("MD5 unavailable", failure);
        }
    }

    @Override
    public void close() {
        server.stop(0);
        searchExecutor.shutdownNow();
    }
}
