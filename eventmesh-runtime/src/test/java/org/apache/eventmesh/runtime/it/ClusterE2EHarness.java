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

package org.apache.eventmesh.runtime.it;

import org.apache.eventmesh.api.storage.MeshStoragePlugin;
import org.apache.eventmesh.client.cloudevents.CloudEventsClient;
import org.apache.eventmesh.runtime.boot.EventMeshApplication;
import org.apache.eventmesh.runtime.cluster.ClusterMembership;
import org.apache.eventmesh.runtime.cluster.ClusterSubscriptionStore;
import org.apache.eventmesh.runtime.cluster.MetaStore;
import org.apache.eventmesh.runtime.cluster.NacosMetaStore;
import org.apache.eventmesh.runtime.ingress.LoadMeter;
import org.apache.eventmesh.runtime.offset.InMemoryOffsetStore;

import java.io.IOException;
import java.net.HttpURLConnection;
import java.net.URL;
import java.net.URLEncoder;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.HashSet;
import java.util.List;
import java.util.Map;
import java.util.Properties;
import java.util.Set;
import java.util.concurrent.CopyOnWriteArrayList;
import java.util.concurrent.TimeUnit;
import java.util.function.BooleanSupplier;
import java.util.stream.Stream;

import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.Assumptions;
import org.junit.jupiter.api.BeforeEach;

import io.cloudevents.CloudEvent;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;

/**
 * Shared harness for the cluster (multi-instance) e2e suites: a real broker (Kafka, RocketMQ 4.x or
 * RocketMQ 5.x — see {@link ClusterStorageBackend}) + real Nacos MetaStore, instances booted
 * in-process (or as a SIGKILL-able child JVM), and the Java SDK ({@link CloudEventsClient}) driving
 * publish/subscribe over real HTTP.
 *
 * <p>Topology under test (two EventMesh instances by default, one shared broker + one shared Nacos):
 * <pre>
 *   instance A (localhost:20105) ─┐
 *   instance B (localhost:20205) ─┼─ broker (4 partitions/queues) + Nacos (/em/instances, /em/subs,
 *   instance C (localhost:20405) ─┘   /em/assignments)   (optional third member for rebalancing)
 * </pre>
 *
 * <p>Every test method gets a fresh test instance, hence a fresh {@link #topic} (unique runId) and
 * a clean {@code /em/instances/*} + {@code /em/subs/*} namespace in the shared Meta.</p>
 *
 * <p>Subclasses pick the backend by overriding {@link #backend()}. Everything backend-specific
 * (address, plugin class, partition count, whether EventMesh owns partitions at all) lives in
 * {@link ClusterStorageBackend}.</p>
 *
 * <p><b>Gated by {@code -Dit.nacos=host:port}</b> (a real MetaStore is required — the cluster
 * features under test need a shared store) and auto-skips when the selected broker is unreachable.
 * Run (Kafka):</p>
 * <pre>
 *   gradle :eventmesh-runtime:e2eTest5x \
 *     --tests "org.apache.eventmesh.runtime.it.*IntegrationTest" \
 *     -Dit.nacos=127.0.0.1:8848 -Dit.kafka.bootstrap=127.0.0.1:9092
 * </pre>
 * <p>RocketMQ 4.x runs through the isolated-classpath task, RocketMQ 5.x through e2eTest5x:</p>
 * <pre>
 *   gradle :eventmesh-runtime:e2eTest4  -Dit.nacos=127.0.0.1:8848 -Dit.namesrv=127.0.0.1:9876
 *   gradle :eventmesh-runtime:e2eTest5x -Dit.nacos=127.0.0.1:8848 -Dit.namesrv5=127.0.0.1:19876
 * </pre>
 */
abstract class ClusterE2EHarness {

    protected static final String NACOS = System.getProperty("it.nacos", "127.0.0.1:8848");
    private static final String STORAGE_PROPS_PREFIX = "eventmesh.offset.path";

    /**
     * Control-plane credential for the cluster E2E instances. {@code POST /internal/forward}
     * (cross-instance delivery) and {@code GET /session/recommend} both require an admin token;
     * without one, remote subscribers silently starve and recommend returns 403. The in-process
     * apps read {@code eventmesh.admin.token} from the JVM system properties, child JVMs are
     * handed it explicitly in {@link #spawnChildInstance}, and {@link #recommendVia} sends it as
     * a Bearer credential. Honour an operator-supplied value so -D overrides stay consistent.
     */
    protected static final String ADMIN_TOKEN = System.getProperty("eventmesh.admin.token", "e2e-admin-token");

    /** Prior value of {@code eventmesh.admin.token}, restored in tearDown so sibling tests are unaffected. */
    private String previousAdminToken;

    /** Storage backend under test — the single thing a concrete suite has to declare. */
    protected abstract ClusterStorageBackend backend();

    protected static final int PORT_A = 20105;
    protected static final int ADMIN_A = 20106;
    protected static final int PORT_B = 20205;
    protected static final int ADMIN_B = 20206;
    protected static final int PORT_C = 20405;
    protected static final int ADMIN_C = 20406;
    protected static final int PORT_CRASH = 20305;
    protected static final int ADMIN_CRASH = 20306;

    /** Mirrors ClusterMembership's heartbeat TTL (15s) used by enableCluster. */
    protected static final long HEARTBEAT_TTL_MS = 15_000L;
    /** Meta prefix of the partition-ownership table written by PartitionOwnership (CAS + fencing). */
    protected static final String ASSIGNMENT_PREFIX = "/em/assignments/";
    /** PartitionOwnership / heartbeat refresh period wired by EventMeshApplication.enableCluster. */
    protected static final long CLUSTER_CYCLE_MS = 5_000L;

    protected final String runId = "r" + System.nanoTime();
    protected final String topic = "em-lb-failover-" + runId;
    protected final String instanceA = "lb-A-" + runId;
    protected final String instanceB = "lb-B-" + runId;
    protected final String instanceC = "lb-C-" + runId;
    protected final String instanceCrash = "lb-crash-" + runId;

    protected final String urlA = "http://localhost:" + PORT_A;
    protected final String urlB = "http://localhost:" + PORT_B;
    protected final String urlC = "http://localhost:" + PORT_C;
    protected final String urlCrash = "http://localhost:" + PORT_CRASH;

    protected final ObjectMapper mapper = new ObjectMapper();
    protected final List<String> received = new CopyOnWriteArrayList<>();
    protected final List<CloudEventsClient> clients = new CopyOnWriteArrayList<>();

    protected Path dataRoot;
    protected MetaStore nacosProbe;
    protected EventMeshApplication appA;
    protected EventMeshApplication appB;
    protected EventMeshApplication appC;
    protected Process crashChild;

    @BeforeEach
    void setUp() throws Exception {
        assumeBackendUp();
        // Enable cross-instance forwarding (/internal/forward) + the admin-protected
        // /session/recommend for every app booted by this test. Restored in tearDown.
        previousAdminToken = System.getProperty("eventmesh.admin.token");
        System.setProperty("eventmesh.admin.token", ADMIN_TOKEN);
        dataRoot = Files.createTempDirectory("em-lb-" + backend().label());
        nacosProbe = new NacosMetaStore(NACOS);
        // Clean slate: drop any leftover /em/instances/* registrations (zombies from previous
        // runs of this class, or from the SIGKILLed crash child whose leave() never ran). A
        // zombie in the live set would steal partition assignments from the live instances
        // (PartitionAssigner spreads partitions over the whole live set).
        for (String key : new ArrayList<>(nacosProbe.getWithPrefix(ClusterMembership.INSTANCE_PREFIX).keySet())) {
            nacosProbe.delete(key);
        }
        // Same for stale /em/subs/* registrations: an SDK client that was shut down without
        // /events/unsubscribe (or whose instance died before the stale-client eviction ran)
        // leaves its subscription in Meta. Every instance mirrors that prefix, so a leftover
        // subscription makes the pull loop poll a dead topic — with one shared consumer across
        // topics, that churns the assignment and can starve the live topic's delivery.
        // NOTE: with nacos-client 2.1.1 only the REGISTERING client's deregister is honoured by
        // the server, so this sweep cannot remove entries owned by another process — it is
        // defence-in-depth for entries orphaned by a hard-killed test JVM. Entries owned by a
        // gracefully stopped instance are gone already: EventMeshApplication.shutdown() calls
        // ingress().dropAllClusterSubscriptions(), and a SIGKILLed instance's ephemeral
        // naming entries disappear with its connection.
        for (String key : new ArrayList<>(nacosProbe.getWithPrefix(ClusterSubscriptionStore.SUB_PREFIX).keySet())) {
            nacosProbe.delete(key);
        }

        // Real topic on the real broker (4 partitions/queues → the two instances split ownership
        // on client-assigned backends; on RocketMQ 5.x the count only widens broker-side POP
        // parallelism, EventMesh still polls all queues).
        MeshStoragePlugin bootstrap = newStorage("init");
        backend().createTopic(bootstrap, topic);
        bootstrap.shutdown();
        Thread.sleep(2_000L); // topic metadata settle
    }

    @AfterEach
    void tearDown() throws Exception {
        if (previousAdminToken == null) {
            System.clearProperty("eventmesh.admin.token");
        } else {
            System.setProperty("eventmesh.admin.token", previousAdminToken);
        }
        if (crashChild != null) {
            crashChild.destroyForcibly();
            crashChild.waitFor(10, TimeUnit.SECONDS);
            // Surface every child's log (dataRoot is deleted below) for post-mortem debugging.
            if (dataRoot != null) {
                try (Stream<Path> walk = Files.walk(dataRoot)) {
                    walk.filter(p -> p.getFileName().toString().endsWith("-child.log"))
                        .forEach(p -> dumpTail(p, 60));
                }
            }
        }
        for (CloudEventsClient c : clients) {
            try {
                c.shutdown();
            } catch (RuntimeException ignored) {
                // best-effort cleanup
            }
        }
        clients.clear();
        if (appC != null) {
            appC.shutdown();
        }
        if (appB != null) {
            appB.shutdown();
        }
        if (appA != null) {
            appA.shutdown();
        }
        if (dataRoot != null) {
            try (Stream<Path> walk = Files.walk(dataRoot)) {
                walk.sorted(java.util.Comparator.reverseOrder()).forEach(p -> {
                    try {
                        Files.deleteIfExists(p);
                    } catch (IOException ignored) {
                        // best-effort cleanup
                    }
                });
            }
        }
    }

    // ------------------------------------------------------------------------------------------------
    // instance lifecycle
    // ------------------------------------------------------------------------------------------------

    /**
     * Skip the test when the selected backend's broker is unreachable. Each suite therefore runs
     * only where its own infrastructure exists, instead of failing the ones that are not up.
     */
    protected void assumeBackendUp() {
        Assumptions.assumeTrue(backend().available(),
            "no " + backend().label() + " broker reachable at " + backend().address()
                + " — start one (docker) or pass -D" + backend().addressProperty());
    }

    protected Properties storageProps(String subdir) {
        Properties p = backend().connectionProperties();
        // Per-instance data dir → the pull-offset file (AlignPullOffset) survives a restart.
        p.setProperty(STORAGE_PROPS_PREFIX, dataRoot.resolve(subdir).resolve("offset").toString());
        return p;
    }

    protected MeshStoragePlugin newStorage(String subdir) throws Exception {
        // One fresh plugin per app: MeshStoragePlugin's @EventMeshSPI defaults to isSingleton=true,
        // so getExtension would hand every app in this JVM the SAME instance — after the first
        // app's shutdown closes its producer/consumer, later apps would reuse a dead plugin
        // (pullLoop: "This consumer has already been closed").
        MeshStoragePlugin storage = backend().newPlugin();
        storage.init(storageProps(subdir));
        return storage;
    }

    /**
     * Boot one clustered EventMeshApplication: real storage (backend-selected) + shared Nacos Meta
     * + LoadMeter wired BEFORE enableCluster so heartbeats carry load (recommend scoring) +
     * advertisedAddr set so /session/recommend and /events/subscribe can return instance URLs.
     */
    protected EventMeshApplication bootInstance(String instanceId, int port, int adminPort, String subdir)
            throws Exception {
        Properties props = storageProps(subdir);
        MeshStoragePlugin storage = backend().newPlugin();
        storage.init(props);
        EventMeshApplication app = new EventMeshApplication(storage, new InMemoryOffsetStore(), port, adminPort);
        app.runtime().withStorageConfig(props);
        // LoadMeter must exist before enableCluster: enableCluster wires the heartbeat's load
        // supplier from ingress().loadMeter() (null = heartbeats carry no load = neutral scores).
        app.runtime().ingress().withLoadMeter(new LoadMeter(() -> 0));
        System.setProperty("eventmesh.http.advertisedAddr", "localhost:" + port);
        try {
            app.enableCluster(new NacosMetaStore(NACOS), instanceId);
            app.withDeliveryState(new org.apache.eventmesh.runtime.state.RocksDBDeliveryStateStore(
                Files.createDirectories(dataRoot.resolve(subdir).resolve("delivery-state")).toString()));
            app.start();
        } finally {
            System.clearProperty("eventmesh.http.advertisedAddr");
        }
        return app;
    }

    /**
     * Spawn an EventMesh instance as a CHILD JVM (its own process, like {@code bin/start.sh}) so it
     * can be SIGKILLed for real — no shutdown hook, no {@code leave()}. Readiness = traffic port
     * accepting + heartbeat visible in the shared Meta. The child is torn down (forcibly) by
     * {@link #tearDown()}.
     */
    protected void spawnChildInstance(String instanceId, int port, int adminPort, String subdir) throws Exception {
        // main() boots RocksDB stores under eventmesh.offset.path — pre-create the dirs so the
        // child does not die on a missing parent directory before its traffic port opens.
        Path crashOffset = dataRoot.resolve(subdir).resolve("offset");
        Files.createDirectories(crashOffset);
        Files.createDirectories(crashOffset.getParent().resolve("delivery-state"));

        List<String> jvmArgs = new ArrayList<>();
        jvmArgs.add("-Deventmesh.storage.type=" + backend().storageType());
        // All three plugins read `namesrvAddr`; EventMeshApplication.main merges -D over
        // eventmesh.properties before calling storage.init, so this is the only address key needed.
        jvmArgs.add("-DnamesrvAddr=" + backend().address());
        jvmArgs.add("-Deventmesh.http.port=" + port);
        jvmArgs.add("-Deventmesh.admin.port=" + adminPort);
        jvmArgs.add("-Deventmesh.instance.id=" + instanceId);
        // The child needs the same control-plane credential for /internal/forward and
        // /session/recommend as the in-process apps (setUp sets it for the parent JVM).
        jvmArgs.add("-Deventmesh.admin.token=" + ADMIN_TOKEN);
        jvmArgs.add("-Deventmesh.meta.type=nacos");
        jvmArgs.add("-Deventmesh.meta.addr=" + NACOS);
        jvmArgs.add("-Deventmesh.http.advertisedAddr=localhost:" + port);
        jvmArgs.add("-Deventmesh.offset.path=" + crashOffset);

        spawnJavaChild(subdir + "-child.log", jvmArgs,
            "org.apache.eventmesh.runtime.boot.EventMeshApplication", java.util.List.of());

        // Readiness: traffic port accepting + heartbeat visible in the shared Meta.
        waitFor("child instance traffic port " + port, 90_000L,
            () -> E2EConfig.portOpen("localhost:" + port));
        waitForHeartbeats(instanceId);
    }

    /**
     * Start any {@code main(class)} in a child JVM on the test classpath (used for the SIGKILL-able
     * instance above and for client-side "crashed without unsubscribe" scenarios). The process is
     * remembered in {@link #crashChild} so {@link #tearDown()} always reaps it, and its output is
     * dumped there too.
     */
    protected void spawnJavaChild(String logName, List<String> jvmArgs, String mainClass, List<String> appArgs)
            throws Exception {
        List<String> cmd = new ArrayList<>();
        cmd.add(System.getProperty("java.home") + "/bin/java");
        cmd.add("-Xmx512m");
        cmd.add("-cp");
        cmd.add(System.getProperty("java.class.path"));
        cmd.addAll(jvmArgs);
        cmd.add(mainClass);
        cmd.addAll(appArgs);

        Path childLog = dataRoot.resolve(logName);
        ProcessBuilder pb = new ProcessBuilder(cmd)
            .redirectErrorStream(true)
            .redirectOutput(childLog.toFile());
        crashChild = pb.start();
        log("spawned child JVM ({}); log: {}", mainClass, childLog);
    }

    // ------------------------------------------------------------------------------------------------
    // SDK clients / traffic
    // ------------------------------------------------------------------------------------------------

    protected CloudEventsClient client(String baseUrl, String clientId) {
        CloudEventsClient c = CloudEventsClient.builder()
            .runtimeUrl(baseUrl).clientId(clientId).pollIntervalMs(500L).build();
        clients.add(c);
        return c;
    }

    protected void publishVia(String baseUrl, String idPrefix, int count) {
        publishVia(baseUrl, topic, idPrefix, count);
    }

    protected void publishVia(String baseUrl, String targetTopic, String idPrefix, int count) {
        CloudEventsClient pub = client(baseUrl, "pub-" + idPrefix);
        for (int i = 1; i <= count; i++) {
            CloudEvent e = CloudEventsClient.event(idPrefix + "-" + i, "it", "lb.e2e",
                ("payload-" + idPrefix + "-" + i).getBytes(StandardCharsets.UTF_8));
            assertTrue(pub.publish(targetTopic, e), "publish " + idPrefix + "-" + i + " should be accepted (202)");
        }
    }

    /** GET /session/recommend?clientId= → instanceUrl (empty string on error/non-2xx). */
    protected String recommendVia(String baseUrl, String clientId) {
        try {
            String url = baseUrl + "/session/recommend?clientId=" + URLEncoder.encode(clientId, StandardCharsets.UTF_8);
            HttpURLConnection conn = (HttpURLConnection) new URL(url).openConnection();
            conn.setRequestMethod("GET");
            conn.setConnectTimeout(5_000);
            conn.setReadTimeout(10_000);
            // /session/recommend is admin-protected; without the Bearer credential the server
            // answers 403 and every recommend assertion silently sees an empty instanceUrl.
            conn.setRequestProperty("Authorization", "Bearer " + ADMIN_TOKEN);
            if (conn.getResponseCode() >= 400) {
                return "";
            }
            JsonNode node = mapper.readTree(conn.getInputStream().readAllBytes());
            JsonNode instanceUrl = node.get("instanceUrl");
            return instanceUrl == null ? "" : instanceUrl.asText();
        } catch (Exception e) {
            log("recommendVia(%s) failed: %s", baseUrl, e.toString());
            return "";
        }
    }

    protected boolean isLiveUrl(String url) {
        return urlA.equals(url) || urlB.equals(url);
    }

    /**
     * POST raw bytes and return the HTTP status (0 on transport failure) — for driving the
     * malformed / oversized request paths the SDK refuses to build.
     */
    protected int postRaw(String baseUrl, String path, byte[] body, String contentType) {
        try {
            HttpURLConnection conn = (HttpURLConnection) new URL(baseUrl + path).openConnection();
            conn.setRequestMethod("POST");
            conn.setConnectTimeout(5_000);
            conn.setReadTimeout(30_000);
            conn.setDoOutput(true);
            conn.setRequestProperty("Content-Type", contentType);
            conn.getOutputStream().write(body);
            return conn.getResponseCode();
        } catch (Exception e) {
            log("postRaw(%s%s) failed: %s", baseUrl, path, e.toString());
            return 0;
        }
    }

    /** GET with an explicit method (for the 405 method-not-allowed path). */
    protected int requestRaw(String baseUrl, String path, String method) {
        try {
            HttpURLConnection conn = (HttpURLConnection) new URL(baseUrl + path).openConnection();
            conn.setRequestMethod(method);
            conn.setConnectTimeout(5_000);
            conn.setReadTimeout(30_000);
            return conn.getResponseCode();
        } catch (Exception e) {
            log("requestRaw(%s %s%s) failed: %s", method, baseUrl, path, e.toString());
            return 0;
        }
    }

    // ------------------------------------------------------------------------------------------------
    // cluster-state probes (read the shared Meta the instances coordinate through)
    // ------------------------------------------------------------------------------------------------

    protected void waitForHeartbeats(String... instanceIds) {
        waitFor("heartbeats of " + String.join(",", instanceIds) + " in Nacos", 40_000L, () -> {
            Map<String, String> live = nacosProbe.getWithPrefix(ClusterMembership.INSTANCE_PREFIX);
            for (String id : instanceIds) {
                if (!live.containsKey(ClusterMembership.INSTANCE_PREFIX + id)) {
                    return false;
                }
            }
            return true;
        });
    }

    /**
     * Current partition-ownership map for {@code targetTopic}: partition → owning instance id,
     * read straight from the Meta assignment table ({@code /em/assignments/<topic>#<p>}).
     * Partitions whose record is absent or released are omitted.
     *
     * <p>Always empty on broker-managed backends (RocketMQ 5.x POP): PartitionOwnership leaves such
     * topics in poll-all mode, so no assignment rows are ever written.</p>
     *
     * <p>Reads per key so a partition whose row is absent or released is simply skipped; the same
     * rows are also reachable through {@code getWithPrefix("/em/assignments/")}, which enumerates
     * the ConfigService key space server-side.</p>
     */
    protected Map<Integer, String> partitionOwners(String targetTopic) {
        Map<Integer, String> out = new java.util.HashMap<>();
        for (int p = 0; p < backend().ownershipPartitions(); p++) {
            String rec = nacosProbe.get(ASSIGNMENT_PREFIX + targetTopic + "#" + p);
            if (rec == null || rec.isEmpty()) {
                continue; // absent, or the released sentinel left by a release
            }
            int sep = rec.indexOf('|');
            String owner = sep > 0 ? rec.substring(sep + 1) : rec;
            if (!owner.isEmpty()) {
                out.put(p, owner);
            }
        }
        return out;
    }

    /** How many partitions EventMesh is expected to own on this backend (0 = broker-managed). */
    protected int partitions() {
        return backend().ownershipPartitions();
    }

    /** The cluster subscription record for (topic, clientId), or null when absent. */
    protected String clusterSubscription(String targetTopic, String clientId) {
        return nacosProbe.get(ClusterSubscriptionStore.SUB_PREFIX + targetTopic + "/" + clientId);
    }

    /**
     * Wait until the given client subscriptions are visible cluster-wide (and, on
     * client-assigned backends, partition ownership has settled) before publishing.
     *
     * <p>Replaces a fixed {@code Thread.sleep(6000)}: Nacos 2.x naming events are asynchronous, so
     * a remote instance can miss a subscription that is not yet in the shared Meta. Publishing in
     * that window loses events (the classic "20 published / 0 received" flake). A condition wait
     * is both faster in the common case and safe under a slow registry.</p>
     */
    protected void waitForSubscriptionsReady(long timeoutMs, String... clientIds) {
        waitFor("subscriptions visible cluster-wide: " + String.join(",", clientIds), timeoutMs, () -> {
            for (String id : clientIds) {
                if (clusterSubscription(topic, id) == null) {
                    return false;
                }
            }
            return true;
        });
        waitForCompleteOwnership(topic, timeoutMs);
    }

    /** Wait until every partition of {@code targetTopic} has exactly one live owner. */
    protected void waitForCompleteOwnership(String targetTopic, long timeoutMs) {
        if (!backend().ownsPartitions()) {
            log("skipping ownership wait for %s: %s consumes in broker-managed (poll-all) mode",
                targetTopic, backend().label());
            return;
        }
        waitFor("complete partition ownership of " + targetTopic, timeoutMs, () -> {
            Map<Integer, String> owners = partitionOwners(targetTopic);
            return owners.size() == backend().ownershipPartitions();
        });
    }

    /**
     * Wait until {@code survivorId} is the only thing left that can deliver {@code targetTopic}.
     *
     * <p>The two backends need different evidence, because the guarantee itself differs:</p>
     * <ul>
     *   <li><b>Client-assigned (Kafka, RocketMQ 4.x)</b> — the survivor must own <i>every</i>
     *       partition the stopped instance held. Until the Meta assignment table says so, those
     *       partitions are polled by nobody and anything published would just sit in the broker.</li>
     *   <li><b>Broker-managed (RocketMQ 5.x)</b> — there is no ownership to transfer: every live
     *       instance pops all queues, so takeover is complete the moment the dead instance leaves
     *       the live set. Waiting on {@code /em/assignments} here would hang forever (the table is
     *       never written for this backend) — that is the trap this method exists to avoid.</li>
     * </ul>
     */
    protected void waitForTakeover(String targetTopic, String survivorId, long timeoutMs) {
        if (!backend().ownsPartitions()) {
            waitFor("the stopped peer left the live set (" + backend().label()
                + " pops all queues, so takeover is immediate)", timeoutMs, () -> {
                    Map<String, String> live = nacosProbe.getWithPrefix(ClusterMembership.INSTANCE_PREFIX);
                    return live.containsKey(ClusterMembership.INSTANCE_PREFIX + survivorId);
                });
            return;
        }
        waitFor("the survivor took over every partition of the stopped instance", timeoutMs, () -> {
            Map<Integer, String> owners = partitionOwners(targetTopic);
            return owners.size() == backend().ownershipPartitions()
                && owners.values().stream().allMatch(survivorId::equals);
        });
    }

    /** How many partitions of {@code targetTopic} each instance currently owns. */
    protected Map<String, Integer> ownershipCounts(String targetTopic) {
        Map<String, Integer> counts = new java.util.HashMap<>();
        for (String owner : partitionOwners(targetTopic).values()) {
            counts.merge(owner, 1, Integer::sum);
        }
        return counts;
    }

    // ------------------------------------------------------------------------------------------------
    // misc helpers
    // ------------------------------------------------------------------------------------------------

    protected static void waitFor(String what, long timeoutMs, BooleanSupplier cond) {
        long deadline = System.nanoTime() + TimeUnit.MILLISECONDS.toNanos(timeoutMs);
        while (System.nanoTime() < deadline) {
            if (cond.getAsBoolean()) {
                return;
            }
            try {
                Thread.sleep(300L);
            } catch (InterruptedException ie) {
                Thread.currentThread().interrupt();
                throw new IllegalStateException("interrupted while waiting for: " + what);
            }
        }
        fail("timeout after " + timeoutMs + "ms waiting for: " + what);
    }

    protected static Set<String> distinct(List<String> ids) {
        return new HashSet<>(ids);
    }

    /** Assertion shorthands so subclasses need only static-import what they use. */
    protected static void assertTrue(boolean cond, String msg) {
        org.junit.jupiter.api.Assertions.assertTrue(cond, msg);
    }

    protected static void assertTrue(boolean cond) {
        org.junit.jupiter.api.Assertions.assertTrue(cond);
    }

    protected static void assertEquals(Object expected, Object actual, String msg) {
        org.junit.jupiter.api.Assertions.assertEquals(expected, actual, msg);
    }

    protected static void assertEquals(long expected, long actual, String msg) {
        org.junit.jupiter.api.Assertions.assertEquals(expected, actual, msg);
    }

    protected static void assertNotEquals(Object unexpected, Object actual, String msg) {
        org.junit.jupiter.api.Assertions.assertNotEquals(unexpected, actual, msg);
    }

    protected static void assertNull(Object actual, String msg) {
        org.junit.jupiter.api.Assertions.assertNull(actual, msg);
    }

    protected static void fail(String msg) {
        org.junit.jupiter.api.Assertions.fail(msg);
    }

    // ------------------------------------------------------------------------------------------------
    // docker helpers (infrastructure-outage tests; skipped when the CLI/container is unavailable)
    // ------------------------------------------------------------------------------------------------

    /**
     * Docker container backing the selected broker (override per backend with
     * {@code -Dit.<backend>.container=<name>} for non-local infra) and the MetaStore.
     */
    protected String brokerContainer() {
        return System.getProperty("it." + backend().label() + ".container", backend().brokerContainer());
    }

    protected static String nacosContainer() {
        return System.getProperty("it.nacos.container", "em-e2e-nacos");
    }

    /** True when the docker CLI exists and knows the container (the outage tests' precondition). */
    protected static boolean dockerCanRestart(String container) {
        try {
            Process p = new ProcessBuilder("docker", "inspect", container)
                .redirectErrorStream(true).start();
            return p.waitFor(30, TimeUnit.SECONDS) && p.exitValue() == 0;
        } catch (Exception e) {
            log("docker inspect {} unavailable: {}", container, e.toString());
            return false;
        }
    }

    /** Runs {@code docker restart} on the container — the outage window starts here. */
    protected static void dockerRestart(String container) throws Exception {
        Process p = new ProcessBuilder("docker", "restart", container)
            .redirectErrorStream(true).start();
        byte[] out = p.getInputStream().readAllBytes();
        assertTrue(p.waitFor(240, TimeUnit.SECONDS), "docker restart " + container + " timed out");
        assertEquals(0, p.exitValue(),
            "docker restart " + container + " failed: " + new String(out, StandardCharsets.UTF_8));
    }

    protected static void log(String format, Object... args) {
        System.out.printf("[ClusterE2E] " + format + "%n", args);
    }

    /** Print the last {@code lines} lines of a file to the test output (survives dataRoot cleanup). */
    protected static void dumpTail(Path file, int lines) {
        try {
            if (file != null && Files.exists(file)) {
                java.util.List<String> all = Files.readAllLines(file);
                int from = Math.max(0, all.size() - lines);
                log("---- %s (last %d lines) ----", file.getFileName(), all.size() - from);
                for (int i = from; i < all.size(); i++) {
                    System.out.printf("[child] %s%n", all.get(i));
                }
            }
        } catch (IOException e) {
            log("could not read %s: %s", file, e.toString());
        }
    }
}
