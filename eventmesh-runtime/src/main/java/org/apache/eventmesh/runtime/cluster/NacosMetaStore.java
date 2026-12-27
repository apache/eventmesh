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

import org.apache.eventmesh.runtime.meta.MetaKeys;
import org.apache.eventmesh.runtime.meta.MetaListener;
import org.apache.eventmesh.runtime.meta.MetaStore;
import org.apache.eventmesh.runtime.meta.MetaStoreUnavailableException;

import java.io.IOException;
import java.net.URI;
import java.net.http.HttpClient;
import java.net.http.HttpRequest;
import java.net.http.HttpResponse;
import java.time.Duration;
import java.util.HashMap;
import java.util.Map;
import java.util.Properties;

import com.alibaba.nacos.api.NacosFactory;
import com.alibaba.nacos.api.PropertyKeyConst;
import com.alibaba.nacos.api.config.ConfigService;
import com.alibaba.nacos.api.config.listener.Listener;
import com.alibaba.nacos.api.exception.NacosException;
import com.alibaba.nacos.api.naming.NamingService;
import com.alibaba.nacos.api.naming.listener.EventListener;
import com.alibaba.nacos.api.naming.listener.NamingEvent;
import com.alibaba.nacos.api.naming.pojo.Instance;
import com.alibaba.nacos.client.config.NacosConfigService;
import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;

import lombok.extern.slf4j.Slf4j;

/**
 * Nacos-backed {@link MetaStore} (§13.2 / §15.5). Uses <em>two</em> Nacos subsystems:
 * <ul>
 *   <li><b>NamingService</b> for the {@code /em/instances/} prefix — Nacos's native service registry
 *       gives a real cluster-wide list of live instances ({@code selectInstances}), which the
 *       ConfigService alone cannot (it has no prefix-scan). This is what makes multi-instance
 *       partition assignment correct: every instance sees the full live set, not just itself.</li>
 *   <li><b>ConfigService</b> for everything else (assignment tables {@code /em/assignments/*},
 *       offsets {@code /em/offsets/*}, ACL rules {@code /em/acl/rules}, rate-limit rules) — these
 *       are single-key get/put or per-key watch, which ConfigService handles fine.</li>
 * </ul>
 *
 * <p><b>Instance record</b>: {@code /em/instances/<instanceId>} → value {@code "<timestamp>|<address>"}.
 * On {@code put} this registers a NamingService instance (ip:port parsed from the address, metadata
 * carries instanceId/timestamp/address); {@code getWithPrefix("/em/instances/")} lists all registered
 * instances and reassembles the {@code timestamp|address} value; {@code delete} deregisters.</p>
 *
 * <p>Config records use publishConfigCas for atomic creation. Every ConfigService key space is
 * enumerated with paginated configuration search, independently of keys observed locally: a peer
 * or a restarted instance sees the same keys as the instance that wrote them.</p>
 */
@Slf4j
public class NacosMetaStore implements MetaStore {

    public static final String GROUP = "EVENTMESH-META";
    /** NamingService service name under which EventMesh runtime instances register. */
    public static final String SERVICE = "eventmesh-runtime";
    /** NamingService service name under which cluster-wide subscriptions register (§13.2.6). */
    public static final String SUB_SERVICE = "eventmesh-subs";
    /** Prefix routed to NamingService (instance discovery). Must match ClusterMembership.INSTANCE_PREFIX. */
    private static final String INSTANCE_PREFIX = "/em/instances/";
    /** Prefix routed to NamingService (cluster-wide subscription discovery). Must match ClusterSubscriptionStore.SUB_PREFIX. */
    private static final String SUB_PREFIX = "/em/subs/";
    private static final String AGENT_CARD_CHANGE_KEY = "/em/watch/agent-cards";

    /**
     * Pseudo endpoint of the single NamingService instance this runtime publishes for its
     * subscriptions. The endpoint only has to be unique per runtime (a client may publish one
     * instance per service); the payload lives in the metadata.
     */
    private static final String SUB_INSTANCE_IP = "127.0.0.1";
    private static final int SUB_INSTANCE_PORT = 0;
    private static final long GET_TIMEOUT_MS = 3000L;
    private static final String ENCODED_DATA_ID_PREFIX = "emv2";
    private static final String CREATE_PENDING = "eventmesh:pending-create:v1";

    private record ConfigWatchKey(String prefix, MetaListener listener) {
    }

    private final String[] servers;
    private final HttpClient searchClient = HttpClient.newBuilder().connectTimeout(Duration.ofMillis(GET_TIMEOUT_MS)).build();
    private final ObjectMapper mapper = new ObjectMapper();
    private final ConfigService config;
    private final NamingService naming;
    /** Last-observed subscription key→value snapshot, kept fresh by the NamingService watch; drives
     *  the per-key diff fired to {@link #subListeners}. */
    private final java.util.concurrent.ConcurrentHashMap<String, String> subSnapshot = new java.util.concurrent.ConcurrentHashMap<>();
    private final java.util.List<MetaListener> subListeners = new java.util.concurrent.CopyOnWriteArrayList<>();
    private final java.util.List<MetaListener> agentCardListeners = new java.util.concurrent.CopyOnWriteArrayList<>();
    private Map<String, String> agentCardSnapshot = Map.of();
    private Listener cardWatch;
    private final EventListener namingWatch = event -> refreshSubSnapshot(event instanceof NamingEvent change
        && change.getInstances() != null && change.getInstances().isEmpty());
    private final Map<ConfigWatchKey, Registration> configWatches = new java.util.concurrent.ConcurrentHashMap<>();
    /** Subscriptions this runtime owns (MetaStore key → encoded ClusterSub) — the naming payload. */
    private final java.util.Map<String, String> localSubs = new java.util.concurrent.ConcurrentHashMap<>();
    /** Identifies the one naming instance carrying {@link #localSubs} (stable for this JVM). */
    private final String subInstanceId = "subs-" + java.util.UUID.randomUUID();
    /** Whether {@link #subInstanceId} is currently registered (nothing to publish when it is empty). */
    private boolean subInstancePublished;
    /**
     * Instances THIS client registered (instanceId → the exact Instance object sent to Nacos).
     * Needed for deregistration: with nacos-client 2.1.1, {@code selectInstances(SERVICE, false)}
     * returns an EMPTY list on the very client that registered the instance (the all-instances
     * query never populates its local ServiceInfoHolder), so a lookup-based deregister silently
     * matches nothing and {@code leave()} becomes a no-op. Replaying the registered Instance
     * object deregisters reliably (verified against a live 2.1.1 server).
     */
    private final java.util.concurrent.ConcurrentHashMap<String, Instance> registeredInstances =
        new java.util.concurrent.ConcurrentHashMap<>();

    public NacosMetaStore(String serverAddr) throws NacosException {
        Properties props = new Properties();
        props.setProperty(PropertyKeyConst.SERVER_ADDR, serverAddr);
        this.servers = serverAddr.split(",");
        this.config = createConfigService(props);
        this.naming = createNamingService(props);
    }

    /** Separate so tests can substitute mocks. */
    protected ConfigService createConfigService(Properties props) throws NacosException {
        return new NacosConfigService(props);
    }

    /** Separate so tests can substitute mocks (same pattern as {@link #createConfigService}). */
    protected NamingService createNamingService(Properties props) throws NacosException {
        return NacosFactory.createNamingService(props);
    }

    @Override
    public void watch(String prefix, MetaListener listener) {
        // Instance-prefix watch isn't needed — ClusterMembership polls liveInstances() each cycle.
        if (SUB_PREFIX.equals(prefix) || prefix != null && prefix.startsWith(SUB_PREFIX)) {
            // Subscriptions → NamingService.subscribe gives a REAL watch (ConfigService is per-dataId,
            // no prefix-watch). One naming listener re-lists + diffs against subSnapshot, firing the
            // per-key onChange contract every registered subListener expects.
            synchronized (subListeners) {
                if (subListeners.isEmpty()) {
                    try {
                        naming.subscribe(SUB_SERVICE, namingWatch);
                    } catch (NacosException failure) {
                        throw new MetaStoreUnavailableException("Nacos subscription watch failed for " + SUB_SERVICE,
                            failure);
                    }
                }
                subListeners.add(listener);
            }
            return;
        }
        if (MetaKeys.AGENT_CARD_PREFIX.equals(prefix)) {
            registerAgentCardListener(listener);
            return;
        }
        // Other prefixes use ConfigService per-key listeners.
        try {
            String id = findDataId(prefix);
            Listener configWatch = new Listener() {

                @Override
                public void receiveConfigInfo(String configInfo) {
                    listener.onChange(prefix, configInfo, configInfo == null);
                }

                @Override
                public java.util.concurrent.Executor getExecutor() {
                    return null; // notify on nacos's callback thread
                }
            };
            config.addListener(id, GROUP, configWatch);
            configWatches.put(new ConfigWatchKey(prefix, listener),
                () -> config.removeListener(id, GROUP, configWatch));
        } catch (NacosException e) {
            throw new MetaStoreUnavailableException("Nacos addListener failed for " + prefix, e);
        }
    }

    @Override
    public void unwatch(String prefix, MetaListener listener) {
        try {
            if (prefix.startsWith(SUB_PREFIX)) {
                synchronized (subListeners) {
                    if (subListeners.remove(listener) && subListeners.isEmpty()) {
                        naming.unsubscribe(SUB_SERVICE, namingWatch);
                    }
                }
            } else if (MetaKeys.AGENT_CARD_PREFIX.equals(prefix)) {
                synchronized (agentCardListeners) {
                    if (agentCardListeners.remove(listener) && agentCardListeners.isEmpty()) {
                        config.removeListener(dataId(AGENT_CARD_CHANGE_KEY), GROUP, cardWatch);
                        cardWatch = null;
                    }
                }
            } else {
                Registration registration = configWatches.remove(new ConfigWatchKey(prefix, listener));
                if (registration != null) {
                    registration.close();
                }
            }
        } catch (NacosException | RuntimeException failure) {
            log.warn("Cannot detach Nacos watch for {}: {}", prefix, failure.toString());
        }
    }

    @Override
    public void put(String key, String value) {
        if (isInstanceKey(key)) {
            namingRegister(key, value);
            return;
        }
        if (isSubKey(key)) {
            namingSubRegister(key, value);
            return;
        }
        try {
            boolean published = config.publishConfig(findDataId(key), GROUP, value, "text");
            if (!published) {
                // A rejected publish is a failed write for every key space, not just the
                // checkpoint / agent-card prefixes (issue #5708: uniform write contract).
                throw new IllegalStateException("Nacos rejected write for " + key);
            }
            if (isAgentCardKey(key)) {
                publishAgentCardChange();
            }
        } catch (NacosException e) {
            // An unreachable ConfigService is "unavailable" for every prefix. Silently returning
            // would let a caller believe a write is durable when it never reached the store.
            throw new MetaStoreUnavailableException("Nacos write failed for " + key, e);
        }
    }

    @Override
    public boolean putIfAbsent(String key, String value) {
        CreateResult result = createIfAbsent(key, value);
        if (result == CreateResult.FAILED) {
            throw new MetaStoreUnavailableException("Nacos could not confirm create for " + key);
        }
        return result == CreateResult.CREATED;
    }

    /**
     * Nacos can acknowledge both concurrent inserts of an absent key. Bootstrap a shared,
     * recoverable marker first; only the CAS replacing that existing marker elects a writer.
     */
    @Override
    public CreateResult createIfAbsent(String key, String value) {
        if (isInstanceKey(key) || isSubKey(key) || CREATE_PENDING.equals(value)) {
            return CreateResult.FAILED;
        }
        try {
            String id = findDataId(key);
            String existing = config.getConfig(id, GROUP, GET_TIMEOUT_MS);
            if (existing != null && !CREATE_PENDING.equals(existing)) {
                return CreateResult.EXISTS;
            }
            if (existing == null && !config.publishConfigCas(id, GROUP, CREATE_PENDING, md5Hex(""))) {
                return confirmExisting(id);
            }
            if (config.publishConfigCas(id, GROUP, value, md5Hex(CREATE_PENDING))) {
                return CreateResult.CREATED;
            }
            return confirmExisting(id);
        } catch (InterruptedException interrupted) {
            Thread.currentThread().interrupt();
            return CreateResult.FAILED;
        } catch (NacosException failure) {
            log.warn("Nacos create failed for {}", key, failure);
            return CreateResult.FAILED;
        }
    }

    private CreateResult confirmExisting(String id) throws NacosException, InterruptedException {
        long deadline = System.nanoTime() + java.util.concurrent.TimeUnit.MILLISECONDS.toNanos(GET_TIMEOUT_MS);
        for (long delay = 10; delay <= 640; delay *= 2) {
            long remaining = java.util.concurrent.TimeUnit.NANOSECONDS.toMillis(deadline - System.nanoTime());
            if (remaining <= 0) {
                break;
            }
            String content = config.getConfig(id, GROUP, remaining);
            if (content != null && !CREATE_PENDING.equals(content)) {
                return CreateResult.EXISTS;
            }
            if (delay < 640) {
                Thread.sleep(delay);
            }
        }
        return CreateResult.FAILED;
    }

    @Override
    public String get(String key) {
        if (isInstanceKey(key)) {
            return namingList().get(key);
        }
        if (isSubKey(key)) {
            return namingSubList().get(key);
        }
        try {
            String v = readConfig(key);
            if (isCreationMarker(v)) {
                return null;
            }
            return v;
        } catch (NacosException e) {
            // An outage is not "key absent": every prefix reports it the same way.
            throw new MetaStoreUnavailableException("Nacos read failed for " + key, e);
        }
    }

    private String readConfig(String key) throws NacosException {
        String value = config.getConfig(dataId(key), GROUP, GET_TIMEOUT_MS);
        if (value != null || !canReadLegacy(key)) {
            return value;
        }
        return config.getConfig(legacyDataId(key), GROUP, GET_TIMEOUT_MS);
    }

    private String findDataId(String key) throws NacosException {
        String encoded = dataId(key);
        if (!canReadLegacy(key) || config.getConfig(encoded, GROUP, GET_TIMEOUT_MS) != null) {
            return encoded;
        }
        String legacy = legacyDataId(key);
        return config.getConfig(legacy, GROUP, GET_TIMEOUT_MS) == null ? encoded : legacy;
    }

    @Override
    public Map<String, String> getWithPrefix(String prefix) {
        if (prefix == null) {
            throw new IllegalArgumentException("prefix");
        }
        Map<String, String> out = new HashMap<>();
        // Instance and subscription records live in NamingService; every other key lives in
        // ConfigService. A prefix that merely spans one of those key spaces (for example "/em/")
        // is answered from both.
        if (overlaps(prefix, INSTANCE_PREFIX)) {
            // Real cluster-wide instance list via NamingService (the whole point of G6).
            putMatching(out, namingList(), prefix);
        }
        if (overlaps(prefix, SUB_PREFIX)) {
            // Real cluster-wide subscription list via NamingService.
            Map<String, String> subs = namingSubList();
            if (subListeners.isEmpty() && SUB_PREFIX.equals(prefix)) {
                subSnapshot.putAll(subs);
            }
            putMatching(out, subs, prefix);
        }
        if (!prefix.startsWith(INSTANCE_PREFIX) && !prefix.startsWith(SUB_PREFIX)) {
            // ConfigService has no native prefix scan, so ask the Nacos server for every dataId
            // under the prefix. The result is the server's state, not what this JVM happens to
            // have observed: peers and restarted instances enumerate the same keys.
            out.putAll(listConfigs(prefix));
        }
        return out;
    }

    /** True when {@code prefix} is inside {@code space} or spans it (e.g. "/em/" spans both). */
    private static boolean overlaps(String prefix, String space) {
        return space.startsWith(prefix) || prefix.startsWith(space);
    }

    private static void putMatching(Map<String, String> out, Map<String, String> entries, String prefix) {
        for (Map.Entry<String, String> e : entries.entrySet()) {
            if (e.getKey().startsWith(prefix)) {
                out.put(e.getKey(), e.getValue());
            }
        }
    }

    private Map<String, String> listConfigs(String prefix) {
        IOException failure = null;
        for (String address : servers) {
            try {
                return searchConfigs(address.trim(), prefix);
            } catch (IOException unavailable) {
                failure = unavailable;
            } catch (InterruptedException interrupted) {
                Thread.currentThread().interrupt();
                throw new IllegalStateException("Nacos config query interrupted", interrupted);
            }
        }
        throw new MetaStoreUnavailableException("Unable to enumerate Nacos keys under " + prefix, failure);
    }

    private Map<String, String> searchConfigs(String address, String prefix) throws IOException, InterruptedException {
        String root = address.contains("://") ? address : "http://" + address;
        if (URI.create(root).getPort() < 0) {
            root += ":8848";
        }
        Map<String, String> result = new HashMap<>();
        searchConfigs(root, prefix, legacyDataId(prefix), result, false);
        searchConfigs(root, prefix, dataId(encodedSearchPrefix(prefix)), result, true);
        return result;
    }

    private void searchConfigs(String root, String prefix, String idPrefix, Map<String, String> result,
        boolean encoded) throws IOException, InterruptedException {
        String query = root + "/nacos/v1/cs/configs?search=blur&group=" + GROUP
            + "&dataId=" + java.net.URLEncoder.encode(idPrefix + "*", java.nio.charset.StandardCharsets.UTF_8)
            + "&pageSize=100&pageNo=";
        int pages = 1;
        for (int number = 1; number <= pages; number++) {
            HttpRequest request = HttpRequest.newBuilder(URI.create(query + number))
                .timeout(Duration.ofMillis(GET_TIMEOUT_MS)).build();
            HttpResponse<byte[]> response = searchClient.send(request, HttpResponse.BodyHandlers.ofByteArray());
            if (response.statusCode() != 200) {
                throw new IOException("Nacos search returned HTTP " + response.statusCode());
            }
            JsonNode page = mapper.readTree(response.body());
            if (page == null || !page.path("pageItems").isArray() || !page.path("pagesAvailable").canConvertToInt()) {
                throw new IOException("Incomplete Nacos config page");
            }
            pages = page.get("pagesAvailable").asInt();
            for (JsonNode item : page.get("pageItems")) {
                String id = item.path("dataId").asText();
                if (id.startsWith(idPrefix) && GROUP.equals(item.path("group").asText())) {
                    if (!item.path("content").isTextual()) {
                        throw new IOException("Missing Nacos content for " + id);
                    }
                    String content = item.get("content").textValue();
                    String key = encoded ? decodeDataId(id) : prefix + id.substring(idPrefix.length());
                    if (key == null || !key.startsWith(prefix)) {
                        continue;
                    }
                    if (!isCreationMarker(content)) {
                        result.put(key, content);
                    }
                }
            }
        }
    }

    private static String encodedSearchPrefix(String prefix) {
        if (prefix.isEmpty() || prefix.endsWith("/")) {
            return prefix;
        }
        int slash = prefix.lastIndexOf('/');
        return slash < 0 ? "" : prefix.substring(0, slash + 1);
    }

    @Override
    public boolean delete(String key) {
        if (isInstanceKey(key)) {
            return namingDeregister(key);
        }
        if (isSubKey(key)) {
            return namingSubDeregister(key);
        }
        try {
            boolean ok = config.removeConfig(findDataId(key), GROUP);
            if (ok && isAgentCardKey(key)) {
                publishAgentCardChange();
            }
            return ok;
        } catch (NacosException e) {
            throw new MetaStoreUnavailableException("Nacos delete failed for " + key, e);
        }
    }

    private static boolean isAgentCardKey(String key) {
        return key.startsWith(MetaKeys.AGENT_CARD_PREFIX);
    }

    private void publishAgentCardChange() {
        try {
            boolean published = config.publishConfig(dataId(AGENT_CARD_CHANGE_KEY), GROUP,
                java.util.UUID.randomUUID().toString(), "text");
            if (!published) {
                log.warn("Nacos rejected AgentCard change notification; waiting for reconciliation");
            }
        } catch (NacosException e) {
            log.warn("Cannot publish AgentCard change notification; waiting for reconciliation", e);
        }
    }

    private void registerAgentCardListener(MetaListener listener) {
        synchronized (agentCardListeners) {
            if (agentCardListeners.isEmpty()) {
                watchAgentCardChanges();
            }
            agentCardListeners.add(listener);
            refreshAgentCardSnapshot();
        }
    }

    private void watchAgentCardChanges() {
        try {
            cardWatch = new Listener() {
                @Override
                public void receiveConfigInfo(String configInfo) {
                    refreshAgentCardSnapshot();
                }

                @Override
                public java.util.concurrent.Executor getExecutor() {
                    return null;
                }
            };
            config.addListener(dataId(AGENT_CARD_CHANGE_KEY), GROUP, cardWatch);
        } catch (NacosException e) {
            throw new MetaStoreUnavailableException("Cannot watch AgentCard registrations in Nacos", e);
        }
    }

    private void refreshAgentCardSnapshot() {
        synchronized (agentCardListeners) {
            Map<String, String> current;
            try {
                current = listConfigs(MetaKeys.AGENT_CARD_PREFIX);
            } catch (RuntimeException failure) {
                log.warn("Cannot refresh AgentCard registrations after a Nacos update", failure);
                return;
            }
            for (Map.Entry<String, String> entry : current.entrySet()) {
                if (!entry.getValue().equals(agentCardSnapshot.get(entry.getKey()))) {
                    notifyAgentCardListeners(entry.getKey(), entry.getValue(), false);
                }
            }
            for (String key : agentCardSnapshot.keySet()) {
                if (!current.containsKey(key)) {
                    notifyAgentCardListeners(key, null, true);
                }
            }
            agentCardSnapshot = current;
        }
    }

    private void notifyAgentCardListeners(String key, String value, boolean deleted) {
        for (MetaListener listener : agentCardListeners) {
            try {
                listener.onChange(key, value, deleted);
            } catch (RuntimeException failure) {
                log.warn("AgentCard listener failed for {}", key, failure);
            }
        }
    }

    @Override
    public boolean deleteIfValue(String key, String expectedValue) {
        if (key == null || expectedValue == null || CREATE_PENDING.equals(expectedValue)
            || isInstanceKey(key) || isSubKey(key)) {
            return false;
        }
        return tryAcquire(key, expectedValue, CREATE_PENDING);
    }

    @Override
    public boolean tryAcquire(String key, String expectedOldValue, String newValue) {
        if (isInstanceKey(key) || isSubKey(key)) {
            throw new UnsupportedOperationException("Nacos NamingService does not support atomic CAS for " + key);
        }
        if (expectedOldValue == null) {
            CreateResult result = createIfAbsent(key, newValue);
            if (result == CreateResult.FAILED) {
                throw new MetaStoreUnavailableException("Nacos could not confirm create for " + key);
            }
            return result == CreateResult.CREATED;
        }
        try {
            // Nacos 2.x publishConfigCas(dataId, group, content, casMd5): the server rejects the
            // publish unless its current content MD5 matches casMd5.
            String casMd5 = md5Hex(expectedOldValue);
            return config.publishConfigCas(findDataId(key), GROUP, newValue, casMd5);
        } catch (NacosException e) {
            // A CAS the store could not evaluate is "unavailable", never "lost the race":
            // returning false here would let a stale writer mistake an outage for a conflict
            // (issue #5708: uniform STRONG_CAS contract for every prefix).
            throw new MetaStoreUnavailableException("Nacos CAS failed for " + key, e);
        }
    }

    /** MD5 hex digest (lowercase, 32 chars). Nacos casMd5 is the MD5 of the expected content. */
    private static String md5Hex(String input) {
        try {
            java.security.MessageDigest md = java.security.MessageDigest.getInstance("MD5");
            byte[] digest = md.digest(input.getBytes(java.nio.charset.StandardCharsets.UTF_8));
            StringBuilder sb = new StringBuilder(32);
            for (byte b : digest) {
                sb.append(Character.forDigit((b >> 4) & 0xF, 16));
                sb.append(Character.forDigit(b & 0xF, 16));
            }
            return sb.toString();
        } catch (java.security.NoSuchAlgorithmException e) {
            throw new RuntimeException("MD5 not available", e);
        }
    }

    static String dataId(String key) {
        return ENCODED_DATA_ID_PREFIX + java.util.Arrays.stream(key.split("/", -1))
            .map(NacosMetaStore::b64).collect(java.util.stream.Collectors.joining("."));
    }

    static String decodeDataId(String id) {
        if (!id.startsWith(ENCODED_DATA_ID_PREFIX)) {
            return null;
        }
        String key = java.util.Arrays.stream(id.substring(ENCODED_DATA_ID_PREFIX.length()).split("[.]", -1))
            .map(NacosMetaStore::unb64).collect(java.util.stream.Collectors.joining("/"));
        return id.equals(dataId(key)) ? key : null;
    }

    private static String legacyDataId(String key) {
        return key.replace('/', '.').replace('#', '.');
    }

    private static boolean canReadLegacy(String key) {
        if (!key.startsWith("/em/") || !key.matches("[A-Za-z0-9_./#-]+")) {
            return false;
        }
        if (key.startsWith("/em/assignments/")) {
            return key.matches("/em/assignments/[^/#]+#[0-9]+");
        }
        if (key.startsWith("/em/offsets/")) {
            return key.matches("/em/offsets/[^/#]+#[^/#]+#-?[0-9]+");
        }
        return key.indexOf('/', 4) == key.lastIndexOf('/') && key.indexOf('#') < 0;
    }

    // ---- NamingService routing for /em/instances/* ----

    private static boolean isCreationMarker(String value) {
        return CREATE_PENDING.equals(value);
    }

    private static boolean isInstanceKey(String key) {
        return key != null && key.startsWith(INSTANCE_PREFIX);
    }

    private static boolean isSubKey(String key) {
        return key != null && key.startsWith(SUB_PREFIX);
    }

    // ---- NamingService routing for /em/subs/* (cluster-wide subscription discovery) ----

    /**
     * Publish this runtime's whole subscription set as ONE NamingService instance under
     * {@link #SUB_SERVICE}.
     *
     * <p><b>Why one instance for all subscriptions:</b> a nacos 2.1.1 client connection can publish
     * at most one instance per service — registering a second one silently REPLACES the first
     * (verified against a live server: three registrations with distinct ports end up as a single
     * instance; the same three posted over the HTTP API all survive). Registering one instance per
     * subscription therefore meant that a runtime with two subscribers only ever exposed the last
     * one to its peers, and the peers' mirror then dropped the other entry — the subscriber starved
     * with no error anywhere. Each subscription now rides in the instance metadata
     * ({@code sub:<base64 key> = <base64 value>}), so one registration per runtime carries them
     * all and a change is a cheap re-registration of the same instance.</p>
     */
    private void publishSubInstance(Map<String, String> subscriptions) {
        if (subscriptions.isEmpty()) {
            if (subInstancePublished) {
                try {
                    naming.deregisterInstance(SUB_SERVICE, subInstance());
                    subInstancePublished = false;
                } catch (NacosException e) {
                    throw new MetaStoreUnavailableException("Nacos subscription deregistration failed", e);
                }
            }
            return;
        }
        Instance inst = subInstance();
        Map<String, String> meta = new HashMap<>();
        for (Map.Entry<String, String> e : subscriptions.entrySet()) {
            meta.put("sub:" + b64(e.getKey()), b64(e.getValue()));
        }
        inst.setMetadata(meta);
        try {
            naming.registerInstance(SUB_SERVICE, inst);
            subInstancePublished = true;
        } catch (NacosException e) {
            throw new MetaStoreUnavailableException("Nacos subscription registration failed", e);
        }
    }

    private synchronized void namingSubRegister(String key, String value) {
        Map<String, String> next = new HashMap<>(localSubs);
        next.put(key, value);
        publishSubInstance(next);
        localSubs.put(key, value);
        subSnapshot.put(key, value);
    }

    private synchronized boolean namingSubDeregister(String key) {
        if (!localSubs.containsKey(key)) {
            return false;
        }
        Map<String, String> next = new HashMap<>(localSubs);
        next.remove(key);
        publishSubInstance(next);
        localSubs.remove(key);
        subSnapshot.remove(key);
        return true;
    }

    /** The single naming instance that carries this runtime's subscriptions. */
    private Instance subInstance() {
        Instance inst = new Instance();
        inst.setIp(SUB_INSTANCE_IP);
        inst.setPort(SUB_INSTANCE_PORT);
        inst.setInstanceId(subInstanceId);
        inst.setMetadata(new HashMap<>());
        return inst;
    }

    /** List all subscriptions and reassemble {@code key -> value} from every runtime's metadata. */
    private Map<String, String> namingSubList() {
        try {
            return readNamingSubscriptions();
        } catch (NacosException e) {
            // An unreachable NamingService is not "no subscriptions": report it like every other
            // read failure instead of returning an empty map.
            throw new MetaStoreUnavailableException("Nacos subscription read failed", e);
        }
    }

    private Map<String, String> readNamingSubscriptions() throws NacosException {
        Map<String, String> out = new HashMap<>();
        for (Instance inst : naming.selectInstances(SUB_SERVICE, true, false)) {
            Map<String, String> meta = inst.getMetadata();
            if (meta == null) {
                continue;
            }
            for (Map.Entry<String, String> e : meta.entrySet()) {
                if (e.getKey().startsWith("sub:")) {
                    String key = unb64(e.getKey().substring(4));
                    String value = unb64(e.getValue());
                    if (key != null && value != null) {
                        out.put(key, value);
                    }
                }
            }
            String key = meta.get("key");
            String value = meta.get("value");
            if (key != null && value != null) {
                out.put(key, value);
            }
        }
        return out;
    }

    private static String b64(String s) {
        return java.util.Base64.getUrlEncoder().withoutPadding()
            .encodeToString(s.getBytes(java.nio.charset.StandardCharsets.UTF_8));
    }

    private static String unb64(String s) {
        try {
            return new String(java.util.Base64.getUrlDecoder().decode(s),
                java.nio.charset.StandardCharsets.UTF_8);
        } catch (RuntimeException e) {
            return null;
        }
    }

    /**
     * Re-list subscriptions, diff against {@link #subSnapshot}, and fire per-key
     * {@link MetaListener#onChange} to every registered subListener. This is the bridge between
     * NamingService's "the instance set changed" event and the MetaStore per-key watch contract.
     */
    private synchronized void refreshSubSnapshot(boolean emptyEvent) {
        Map<String, String> latest;
        try {
            latest = readNamingSubscriptions();
            if (latest.isEmpty() && !subSnapshot.isEmpty()
                    && (!emptyEvent || !localSubs.isEmpty() || !naming.getAllInstances(SUB_SERVICE, false).isEmpty())) {
                return;
            }
        } catch (NacosException failure) {
            log.warn("Cannot confirm Nacos subscription snapshot: {}", failure.toString());
            return;
        }
        // Added / changed.
        for (Map.Entry<String, String> e : latest.entrySet()) {
            String prev = subSnapshot.put(e.getKey(), e.getValue());
            if (prev == null || !prev.equals(e.getValue())) {
                fireSubChange(e.getKey(), e.getValue(), false);
            }
        }
        for (String k : subSnapshot.keySet()) {
            if (!latest.containsKey(k)) {
                subSnapshot.remove(k);
                fireSubChange(k, null, true);
            }
        }
    }

    private void fireSubChange(String key, String value, boolean deleted) {
        for (MetaListener l : subListeners) {
            try {
                l.onChange(key, value, deleted);
            } catch (Exception e) {
                log.warn("sub listener error for {}: {}", key, e.toString());
            }
        }
    }

    /** Register (or refresh) one instance: value is "&lt;timestamp&gt;|&lt;address&gt;[|&lt;load...&gt;]". */
    private void namingRegister(String key, String value) {
        String instanceId = key.substring(INSTANCE_PREFIX.length());
        String[] parts = value.split("\\|", 2);
        String timestamp = parts.length > 0 ? parts[0] : "0";
        String rest = parts.length > 1 ? parts[1] : "";
        // §3.2 appends the load fields after the address ("<addr>|<active>|<inflow>|<outflow>|
        // <cpu>"). Strip them for the ip:port split so parsePort cannot turn the uncut tail into
        // a garbage port; the full value still rides in metadata for namingList() reassembly.
        // Shared with ClusterMembership.addressOf so the parsing stays in one testable place.
        String address = ClusterMembership.addressFromHeartbeat(value);
        if (address == null) {
            address = "";
        }
        String[] hp = address.split(":", 2);
        String ip = hp.length > 0 && !hp[0].isEmpty() ? hp[0] : "0.0.0.0";
        int port = hp.length > 1 ? parsePort(hp[1]) : 0;
        try {
            Instance inst = new Instance();
            inst.setIp(ip);
            inst.setPort(port);
            inst.setInstanceId(instanceId);
            Map<String, String> meta = new HashMap<>();
            meta.put("instanceId", instanceId);
            meta.put("timestamp", timestamp);
            meta.put("address", rest);
            inst.setMetadata(meta);
            naming.registerInstance(SERVICE, inst);
            registeredInstances.put(instanceId, inst);
        } catch (NacosException e) {
            // Re-throw so ClusterMembership.heartbeat() can detect the Meta outage and the
            // PartitionOwnership lease gate can stop polling (split-brain prevention). Swallowing
            // here would let a partitioned instance keep polling with a stale "self owns all" view.
            throw new MetaStoreUnavailableException("naming register failed for " + instanceId, e);
        }
    }

    /** List all instances and reassemble the heartbeat value ("ts|address[|load fields]") ClusterMembership expects. */
    private Map<String, String> namingList() {
        Map<String, String> out = new HashMap<>();
        try {
            for (Instance inst : naming.selectInstances(SERVICE, true, false)) {
                Map<String, String> meta = inst.getMetadata();
                String instanceId = meta != null ? meta.get("instanceId") : null;
                if (instanceId == null) {
                    instanceId = inst.getInstanceId();
                }
                if (instanceId == null) {
                    continue;
                }
                String timestamp = meta != null ? meta.getOrDefault("timestamp", "0") : "0";
                String address = meta != null ? meta.getOrDefault("address", inst.getIp() + ":" + inst.getPort())
                    : inst.getIp() + ":" + inst.getPort();
                out.put(INSTANCE_PREFIX + instanceId, timestamp + "|" + address);
            }
        } catch (NacosException e) {
            throw new MetaStoreUnavailableException("Nacos membership read failed", e);
        }
        return out;
    }

    /**
     * Deregister by instanceId. Deregisters the exact {@link Instance} object this client
     * registered (see {@link #registeredInstances}) instead of looking one up: with nacos-client
     * 2.1.1 {@code selectInstances(SERVICE, false)} returns an EMPTY list on the registering
     * client, so the lookup loop silently matched nothing and the departed instance lingered in
     * the live set until the server's 15s beat timeout — {@code /session/recommend} kept handing
     * out the dead instance's URL and {@link org.apache.eventmesh.runtime.cluster.PartitionAssigner}
     * kept spreading partitions over it. The listing scans remain as a fallback for instances
     * registered by a previous JVM (this store never saw the registration); the healthy-only scan
     * runs FIRST because — unlike the all-instances scan — it does see the local registration.
     */
    private boolean namingDeregister(String key) {
        String instanceId = key.substring(INSTANCE_PREFIX.length());
        try {
            Instance registered = registeredInstances.remove(instanceId);
            if (registered != null) {
                naming.deregisterInstance(SERVICE, registered);
                return true;
            }
            for (boolean healthyOnly : new boolean[] {true, false}) {
                for (Instance inst : naming.selectInstances(SERVICE, healthyOnly)) {
                    Map<String, String> meta = inst.getMetadata();
                    String iid = meta != null ? meta.get("instanceId") : null;
                    if (instanceId.equals(iid) || instanceId.equals(inst.getInstanceId())) {
                        // Deregister with the FULL Instance (instanceId + ip + port), not ip:port only:
                        // registrations carry an explicit instanceId, which Nacos 2.x uses as the
                        // ephemeral-instance key. An ip:port-only deregister builds a temp Instance
                        // with a null instanceId, matches nothing, and silently leaves a ZOMBIE in
                        // the live set — the dead instance keeps receiving partition assignments
                        // (PartitionAssigner spreads partitions over it) until its heartbeat TTL
                        // expires, starving subscribers on the partitions it "owns".
                        naming.deregisterInstance(SERVICE, inst);
                        return true;
                    }
                }
            }
            return false;
        } catch (NacosException e) {
            throw new MetaStoreUnavailableException("Nacos naming deregister failed for " + instanceId, e);
        }
    }

    private static int parsePort(String s) {
        try {
            return Integer.parseInt(s);
        } catch (NumberFormatException e) {
            return 0;
        }
    }
}
