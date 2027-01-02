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

package org.apache.eventmesh.runtime.boot;

import org.apache.eventmesh.api.storage.MeshStoragePlugin;
import org.apache.eventmesh.runtime.admin.UniAdminServer;
import org.apache.eventmesh.runtime.admin.UniAdminService;
import org.apache.eventmesh.runtime.cluster.DeliveryTopology;
import org.apache.eventmesh.runtime.http.UniHttpServer;
import org.apache.eventmesh.runtime.offset.OffsetStore;
import org.apache.eventmesh.runtime.security.SecretResolver;
import org.apache.eventmesh.spi.EventMeshExtensionFactory;

import java.util.Properties;

import lombok.extern.slf4j.Slf4j;

/**
 * Unified startup entry (§7 {@code EventMeshApplication}). Boots the {@link UniRuntime} (data path),
 * the traffic {@link UniHttpServer}, and the independent {@link UniAdminServer} as one process with
 * a single graceful-shutdown hook. This is the only {@code main} for the new architecture.
 *
 * <p>Config via system properties: {@code eventmesh.storage.type} (memory by default; kafka/rocketmq/rocketmq5 for a real broker),
 * {@code eventmesh.http.port}, {@code eventmesh.admin.port}, {@code eventmesh.offset.path}.
 */
@Slf4j
public class EventMeshApplication {

    private final UniRuntime runtime;
    private final int httpPort;
    private final int adminPort;

    private UniHttpServer httpServer;
    private UniAdminServer adminServer;
    private int trafficBoundPort = -1;
    private int adminBoundPort = -1;

    private org.apache.eventmesh.runtime.cluster.ClusterCoordinator clusterCoordinator;
    private org.apache.eventmesh.runtime.cluster.DynamicConfigWatcher configWatcher;
    private org.apache.eventmesh.runtime.cluster.ClusterSubscriptionStore clusterSubs;
    private org.apache.eventmesh.runtime.a2a.MetaAgentCardRegistry ownedCardRegistry;
    private org.apache.eventmesh.runtime.cluster.ClusterMembership clusterMembership;
    private org.apache.eventmesh.runtime.cluster.PartitionOwnership partitionOwnership;

    /** #5381: the traffic-plane security gate (null = no gate installed). */
    private org.apache.eventmesh.runtime.security.gate.SecurityGate securityGate;

    /** #5378: the durable delivery-state store, closed on shutdown. */
    private org.apache.eventmesh.runtime.state.RocksDBDeliveryStateStore durableDeliveryState;
    private java.util.concurrent.ScheduledExecutorService heartbeatScheduler;
    private String selfInstanceId;
    private String advertisedAddr;
    private javax.net.ssl.SSLContext sslContext;
    private org.apache.eventmesh.runtime.http.UniWsServer wsServer;
    private int wsPort = -1;
    private int wsBoundPort = -1;
    private org.apache.eventmesh.runtime.connector.ConnectorScheduler connectorScheduler;
    /** #5405: optional A2A gateway (Netty REST plane) booted with the main process. */
    private org.apache.eventmesh.runtime.a2a.A2AGatewayServer a2aGateway;
    private org.apache.eventmesh.runtime.a2a.EventMeshA2ATransport a2aTransport;
    private org.apache.eventmesh.runtime.state.TaskStore a2aTaskStore;
    /** #5411: optional legacy SDK gRPC bridge (Publisher/Consumer/Heartbeat on port 10205). */
    private org.apache.eventmesh.runtime.grpc.EventMeshGrpcServer grpcBridge;
    private int grpcPort = -1;
    private org.apache.eventmesh.runtime.session.AgentRegistrar agentRegistrar;
    private org.apache.eventmesh.runtime.session.Matchmaker matchmaker;
    private org.apache.eventmesh.runtime.session.SessionRouter sessionRouter;

    /** #5381 / #5452: install the SecurityGate on the traffic HTTP path. */
    public EventMeshApplication withSecurityGate(org.apache.eventmesh.runtime.security.gate.SecurityGate gate) {
        this.securityGate = gate;
        return this;
    }

    /** Enable HTTPS on the traffic port (§13.4.1). Chain before {@link #start()}. */
    public EventMeshApplication withTls(javax.net.ssl.SSLContext sslContext) {
        this.sslContext = sslContext;
        return this;
    }

    /** Require client certificate auth (mTLS) on the traffic port. Needs a truststore-backed SSLContext. */
    public EventMeshApplication withClientAuth(boolean needClientAuth) {
        this.needClientAuth = needClientAuth;
        return this;
    }

    private boolean needClientAuth;

    /** Wire the v2 agent control-plane registrar (enables {@code POST /agent/*}, §5.2). */
    public EventMeshApplication withAgentRegistrar(org.apache.eventmesh.runtime.session.AgentRegistrar agentRegistrar) {
        this.agentRegistrar = agentRegistrar;
        return this;
    }

    /**
     * #5480: explicit control-plane credential for the {@code /agent/*} + {@code /session/*}
     * endpoints — overrides {@code -Deventmesh.security.adminToken} for embedders that boot the
     * session layer programmatically (tests / in-process apps) without touching global system
     * properties. Null keeps the system-property behaviour (unset = fail-closed 503).
     */
    public EventMeshApplication withControlPlaneToken(String token) {
        this.controlPlaneToken = token;
        return this;
    }

    private String controlPlaneToken;

    /** Wire the v2 session matchmaker (enables {@code POST /session/open|close}, §5②⑤). */
    public EventMeshApplication withMatchmaker(org.apache.eventmesh.runtime.session.Matchmaker matchmaker) {
        this.matchmaker = matchmaker;
        return this;
    }

    /**
     * Wire the v2 session router (enables {@code POST /session/stream/{sessionId}} SSE, §5③). The
     * {@link org.apache.eventmesh.runtime.session.ChannelStrategy} passed to {@code SessionRouter}'s
     * constructor determines the lite-topology for mode-1 streaming calls (e.g.
     * {@code AgentAnchoredStrategy}). Mode 2 (publish/subscribe) is configured via the
     * {@code sessionStreamParent} parameter on the 6-arg constructor.
     *
     * <p>The shipped {@code main()} does NOT auto-wire the session layer; an embedder wires all three
     * pieces (agent registrar + matchmaker + session router) before {@link #start()}. Pattern:</p>
     * <pre>{@code
     *   UniIngressService ingress = app.runtime().ingress();
     *   SessionRegistry registry = new SessionRegistry(metaStore, 30_000L);
     *   app.withAgentRegistrar(new AgentRegistrar(registry,
     *       p -> ingress.createLiteTopic(p, "init", 1), agentParent, clientParent));
     *   app.withMatchmaker(new Matchmaker(registry, BrokerGroupHealth.alwaysHealthy(), 1_800_000L));
     *   // Mode 1 only (streaming call via agent):
     *   app.withSessionRouter(new SessionRouter(ingress, registry,
     *       new AgentAnchoredStrategy(clientParent), 120_000L));
     *   // Mode 2 (pub/sub session stream, no agent):
     *   app.withSessionRouter(new SessionRouter(ingress, registry,
     *       new AgentAnchoredStrategy(clientParent), 120_000L, 300_000L, sessionParent));
     * }</pre>
     */
    public EventMeshApplication withSessionRouter(org.apache.eventmesh.runtime.session.SessionRouter sessionRouter) {
        this.sessionRouter = sessionRouter;
        // Load meter reads active stream count from the session router; wire it to ingress so
        // publish/SSE points account inflow/outflow bytes (§3.2).
        org.apache.eventmesh.runtime.metrics.LoadMeter lm =
            new org.apache.eventmesh.runtime.metrics.LoadMeter(sessionRouter::activeStreamCount);
        runtime.ingress().withLoadMeter(lm);
        return this;
    }

    /**
     * Enable the WebSocket push transport (§7.2 / §15.6 default main transport) on {@code port}
     * (0 = auto-select). Reuses the traffic-port {@link #sslContext} for wss:// when TLS is enabled.
     */
    public EventMeshApplication withWs(int port) {
        this.wsPort = port;
        return this;
    }

    /** Enable dynamic connector scheduling (§8). {@code metaStore} holds defs + worker registry. */
    public EventMeshApplication withConnectorScheduler(
            org.apache.eventmesh.runtime.connector.ConnectorScheduler scheduler) {
        this.connectorScheduler = scheduler;
        return this;
    }

    /** #5405: the live gateway service (null before {@link #start()} or when not enabled). */
    public org.apache.eventmesh.runtime.a2a.A2AGatewayService a2aGatewayService() {
        return a2aGateway == null ? null : a2aGateway.getGatewayService();
    }

    /** #5405: the gateway's actually bound port (resolves auto-select {@code 0}); -1 when off. */
    public int a2aGatewayPort() {
        return a2aGateway == null ? -1 : a2aGateway.getPort();
    }

    /**
     * Enable the A2A gateway (issue #5405): boots a Netty REST plane ({@code /a2a/*}) on
     * {@code port}, bridged onto the runtime ingress via the REAL transport
     * ({@code EventMeshA2ATransport} → CloudEvents-over-MQ), with {@code taskStore} for
     * durable task state and an optional bearer {@code token} (null = open, dev mode).
     *
     * <p>Must be called before {@link #start()}. The gateway shuts down with the application.</p>
     */
    public EventMeshApplication withA2aGateway(int port,
            org.apache.eventmesh.runtime.state.TaskStore taskStore, String token) {
        // #5482: default registry is in-memory (D1); -Deventmesh.a2a.registry=meta with a
        // wired MetaStore selects the cluster-shared MetaAgentCardRegistry. A "meta" request
        // without a wired MetaStore fails fast (never a silent fallback that looks healthy but
        // only stores cards locally).
        String registryType = System.getProperty("eventmesh.a2a.registry", "memory");
        org.apache.eventmesh.runtime.a2a.AgentCardRegistry registry;
        if ("meta".equalsIgnoreCase(registryType)) {
            org.apache.eventmesh.runtime.meta.MetaStore meta = runtime.clusterMeta();
            if (meta == null) {
                throw new IllegalStateException(
                    "eventmesh.a2a.registry=meta requires a shared MetaStore: enableCluster()"
                        + " must be wired before the A2A gateway (eventmesh.meta.type/addr).");
            }
            ownedCardRegistry = new org.apache.eventmesh.runtime.a2a.MetaAgentCardRegistry(meta);
            registry = ownedCardRegistry;
        } else if ("memory".equalsIgnoreCase(registryType)) {
            registry = new org.apache.eventmesh.runtime.a2a.InMemoryAgentCardRegistry();
        } else {
            throw new IllegalArgumentException(
                "unknown eventmesh.a2a.registry=" + registryType + " (expected memory|meta)");
        }
        return withA2aGateway(port, taskStore, token, registry);
    }

    /**
     * #5482: full-control wiring — register an embedder-supplied {@link AgentCardRegistry}
     * (e.g. the Meta-backed one) instead of the default in-memory registry.
     */
    public EventMeshApplication withA2aGateway(int port,
            org.apache.eventmesh.runtime.state.TaskStore taskStore, String token,
            org.apache.eventmesh.runtime.a2a.AgentCardRegistry registry) {
        this.a2aTransport = new org.apache.eventmesh.runtime.a2a.EventMeshA2ATransport(
            runtime.ingress(), "a2a-gw-" + httpPort);
        this.a2aTaskStore = taskStore;
        this.a2aGateway = new org.apache.eventmesh.runtime.a2a.A2AGatewayServer(
            port, a2aTransport, taskStore, registry);
        if (token != null && !token.isEmpty()) {
            a2aGateway.withToken(token);
        }
        return this;
    }

    /**
     * #5411: enable the legacy SDK gRPC compatibility bridge (PublisherService /
     * ConsumerService / HeartbeatService on {@code port}, 0 = auto-select). Must be called
     * before {@link #start()}; the bridge shuts down with the application.
     */
    public EventMeshApplication withGrpcBridge(int port) {
        this.grpcPort = port;
        return this;
    }

    /** #5411: the live gRPC bridge (null before {@link #start()} or when not enabled). */
    public org.apache.eventmesh.runtime.grpc.EventMeshGrpcServer grpcBridge() {
        return grpcBridge;
    }

    public EventMeshApplication(MeshStoragePlugin storage, OffsetStore offsetStore, int httpPort, int adminPort) {
        // #5338: read delivery topology from system property (with documented default).
        // Missing / blank -> LOCAL_STICKY_PULL (backward compatible). Unknown value -> fail-fast
        // IllegalArgumentException (DeliveryTopology.fromConfig) so a typo never silently degrades.
        DeliveryTopology topology = DeliveryTopology.fromConfig(
            System.getProperty("eventmesh.delivery.topology", ""));
        this.runtime = new UniRuntime(storage, offsetStore, 200L, 500L, 100, 500L, topology, "standalone", null);
        this.httpPort = httpPort;
        this.adminPort = adminPort;
    }

    public EventMeshApplication withDeliveryState(org.apache.eventmesh.runtime.state.RocksDBDeliveryStateStore store) {
        runtime.ingress().dispatcher().withStateStore(store);
        durableDeliveryState = store;
        return this;
    }

    /** Enable multi-instance coordination via a Meta-backed ClusterCoordinator (§13.2). */
    public void enableCluster(org.apache.eventmesh.runtime.meta.MetaStore metaStore, String selfInstanceId) {
        if (clusterMembership != null) {
            throw new IllegalStateException("Cluster already enabled");
        }
        try {
            configureCluster(metaStore, selfInstanceId);
        } catch (RuntimeException | Error failure) {
            stopClusterWatches();
            if (heartbeatScheduler != null) {
                heartbeatScheduler.shutdownNow();
            }
            if (partitionOwnership != null) {
                partitionOwnership.stop();
            }
            if (clusterMembership != null) {
                clusterMembership.leave();
            }
            throw failure;
        }
    }

    private void configureCluster(org.apache.eventmesh.runtime.meta.MetaStore metaStore, String selfInstanceId) {
        this.selfInstanceId = selfInstanceId;

        // §13.2 cluster model: partition-owned pull + cross-instance forwarding.
        // - Each instance pulls only the partitions it OWNS (Meta CAS + fencing token, see
        //   PartitionOwnership) and dispatches every polled event through the ClusterCoordinator:
        //   subscribers on this instance are delivered locally, subscribers registered on another
        //   instance are forwarded to their home instance via HttpForwarder (POST /internal/forward).
        // - Subscribers stay pinned to one instance through the instanceUrl returned by
        //   /events/subscribe, so SDK poll+ack always land on the instance holding the subscription;
        //   that instance then routes by the cluster-wide subscription view (ClusterSubscriptionStore).
        // - Membership heartbeat keeps /session/recommend able to score instances globally by load.

        org.apache.eventmesh.runtime.cluster.FencingToken selfToken =
            new org.apache.eventmesh.runtime.cluster.FencingToken();

        // 1. ClusterMembership — heartbeat value carries the fencing token + load snapshot.
        this.clusterMembership = new org.apache.eventmesh.runtime.cluster.ClusterMembership(
            metaStore, selfInstanceId, selfInstanceId, 15_000L, System::currentTimeMillis, selfToken);
        // The heartbeat below starts with an initial delay of 0, so it can fire BEFORE start() has
        // resolved the advertised address (startupInternal sets it right before the traffic server
        // binds). Until then the membership carried the instance id as its "address", and the first
        // beats therefore published ip=<instanceId>, port=0 — an unroutable registration that peers
        // mirror in their instance table (and could pick as a /internal/forward or /session/recommend
        // target). Resolve the same address the traffic server will use, BEFORE scheduling.
        String selfAddr = System.getProperty("eventmesh.http.advertisedAddr", "");
        clusterMembership.setSelfAddress(selfAddr.isEmpty()
            ? org.apache.eventmesh.common.util.IPUtils.getLocalAddress() + ":" + httpPort
            : selfAddr);
        org.apache.eventmesh.runtime.metrics.LoadMeter lm = runtime.ingress().loadMeter();
        if (lm != null) {
            this.clusterMembership.withLoadSupplier(() -> {
                lm.sample();
                return lm.snapshot().toString();
            });
        }

        // 2. Periodic heartbeat scheduler (fixes #5288: heartbeat was never scheduled, so
        //    /session/recommend never saw this instance).
        this.heartbeatScheduler = java.util.concurrent.Executors.newSingleThreadScheduledExecutor(r -> {
            Thread t = new Thread(r, "em-heartbeat");
            t.setDaemon(true);
            return t;
        });
        heartbeatScheduler.scheduleAtFixedRate(
            clusterMembership::heartbeat, 0, 5_000L, java.util.concurrent.TimeUnit.MILLISECONDS);

        // 3. PartitionOwnership — wires CAS + fencing, drives ownedPartitions(topic) for the pull loop.
        this.partitionOwnership = new org.apache.eventmesh.runtime.cluster.PartitionOwnership(
            clusterMembership, metaStore, runtime.storage(), selfInstanceId,
            5_000L, System::currentTimeMillis, selfToken);
        partitionOwnership.start(runtime.ingress()::activeTopicsClustered);
        runtime.ingress().withPartitionOwnership(partitionOwnership);

        // 4. Dynamic config hot-reload.
        configWatcher = new org.apache.eventmesh.runtime.cluster.DynamicConfigWatcher(metaStore, runtime.ingress());
        configWatcher.start();

        // 6. #5376: cluster-wide subscription routing. The partition owner's poll loop must see
        // subscribers that connected to OTHER instances: the ClusterSubscriptionStore mirrors
        // /em/subs/* from the shared Meta (prefix watch), and the ClusterCoordinator routes each
        // polled event to local targets (deliverLocal) or remote ones (HttpForwarder ->
        // POST /internal/forward on the subscriber's instance). Without this wiring the owner
        // dispatched through its LOCAL SubscriptionManager only and remote subscribers starved.
        clusterSubs = new org.apache.eventmesh.runtime.cluster.ClusterSubscriptionStore(metaStore);
        String internalToken = System.getProperty("eventmesh.admin.token");
        if (internalToken == null || internalToken.isEmpty()) {
            // #5453: /internal/forward is fail-closed without a token, so cross-instance
            // forwarding cannot work until the operator configures one. Say so at boot.
            log.error("cluster forwarding disabled: POST /internal/forward requires "
                + "-Deventmesh.admin.token=<secret>; remote subscribers will not receive events");
        }
        org.apache.eventmesh.runtime.cluster.ClusterCoordinator coordinator =
            new org.apache.eventmesh.runtime.cluster.ClusterCoordinator(
                selfInstanceId, clusterSubs,
                runtime.ingress()::deliverLocal,
                new org.apache.eventmesh.runtime.cluster.HttpForwarder(
                    clusterMembership, internalToken, internalPort()));
        runtime.ingress().withCluster(coordinator);

        // 5. #5359: flip the runtime's pull topology to PARTITION_OWNED_PULL and inject the shared
        // MetaStore BEFORE runtime.start() runs, so the pull loop consults this PartitionOwnership
        // (ownedPartitions) instead of polling every partition on every instance (duplicate
        // consumption). UniRuntime.startPartitionOwnership then reuses the injected meta instead of
        // building a second, divergent ownership state machine.
        runtime.withClusterMeta(metaStore);
        runtime.withTopology(org.apache.eventmesh.runtime.cluster.DeliveryTopology.PARTITION_OWNED_PULL);

        log.info("cluster enabled (sticky + partition fencing): instance={} token={}",
            selfInstanceId, selfToken);
    }

    /**
     * #5453: the port peers serve {@code POST /internal/forward} on ({@code -Deventmesh.internal.port}).
     * -1 (default) keeps it on the traffic port, protected by the mandatory internal token.
     */
    private static int internalPort() {
        try {
            return Integer.parseInt(System.getProperty("eventmesh.internal.port", "-1"));
        } catch (NumberFormatException e) {
            log.warn("invalid eventmesh.internal.port, falling back to the traffic port: {}", e.toString());
            return -1;
        }
    }

    /** Start runtime + traffic HTTP + admin HTTP. Rolls back partial startup on failure (#5359). */
    public void start() throws Exception {
        try {
            startupInternal();
        } catch (Exception | Error failure) {
            // #5359: a half-started process (runtime scheduler up, HTTP down) is worse than a
            // clean exit - release ports, stop schedulers and rethrow so bin/start.sh surfaces it.
            log.error("startup failed, rolling back: {}", failure.toString(), failure);
            try {
                shutdown();
            } catch (RuntimeException cleanupFailure) {
                failure.addSuppressed(cleanupFailure);
            }
            throw failure;
        }
    }

    private void startupInternal() throws Exception {
        // #5359: single-line effective configuration so an operator can audit a running
        // deployment from the log (which topology / meta / storage actually took effect).
        log.info("startup effective config: topology={} metaWired={} wsPort={} tls={}",
            runtime.topology(), runtime.clusterMeta() != null
                ? runtime.clusterMeta().getClass().getSimpleName() : "none",
            wsPort, sslContext != null);
        runtime.start();
        runtime.ingress().registerRuntimeGauges();
        UniAdminService adminService = new UniAdminService(runtime.ingress());
        httpServer = new UniHttpServer(runtime.ingress(), adminService);
        if (securityGate != null) {
            httpServer.withSecurityGate(securityGate);
        }
        if (sslContext != null) {
            httpServer.withTls(sslContext);
            if (needClientAuth) {
                httpServer.withClientAuth(true);
            }
        }
        // Advertised address: -Deventmesh.http.advertisedAddr=host:port (empty by default).
        // Only when the operator explicitly sets it do we surface an instanceUrl for client pinning
        // (§3.4) — empty keeps the client using whatever baseUrl it connected with (localhost in tests,
        // or the LB address). ClusterMembership still needs a routable self-address for cross-instance
        // forwarding; fall back to localIP:httpPort there only (forwarding path, not advertised to
        // clients).
        String advertised = System.getProperty("eventmesh.http.advertisedAddr", "");
        this.advertisedAddr = advertised;
        httpServer.withAdvertisedAddr(advertised);
        String forwardAddr = advertised.isEmpty()
            ? org.apache.eventmesh.common.util.IPUtils.getLocalAddress() + ":" + httpPort
            : advertised;
        if (clusterMembership != null) {
            clusterMembership.setSelfAddress(forwardAddr);
            httpServer.withClusterMembership(clusterMembership);
        }
        // #5453: /internal/forward never shares the public traffic port when a dedicated
        // internal listener is configured, and always requires the internal token.
        httpServer.withInternalPort(internalPort());
        httpServer.withInternalToken(System.getProperty("eventmesh.admin.token"));
        // #5455: bind credentials to identities so the ACL principal and the quota key come from
        // the credential instead of the caller-supplied emtenantid / clientId.
        org.apache.eventmesh.runtime.security.gate.StaticIdentityResolver identities =
            org.apache.eventmesh.runtime.security.gate.StaticIdentityResolver.fromSystemProperty();
        if (identities.size() > 0) {
            httpServer.withIdentityResolver(identities);
            log.info("credential identity binding enabled: {} credential(s) across tenant(s) {}",
                identities.size(), identities.tenants());
        } else {
            log.warn("no credential identity binding configured ({}): the ACL principal and quota key "
                + "stay request-derived — set -D{}=token=tenant[:clientId],...",
                org.apache.eventmesh.runtime.security.gate.StaticIdentityResolver.IDENTITIES_PROPERTY,
                org.apache.eventmesh.runtime.security.gate.StaticIdentityResolver.IDENTITIES_PROPERTY);
        }
        // #5454/#5480: the agent/session control plane needs its own credential — either the
        // administrative token or per-client/agent identity-map credentials; without either every
        // /agent/* and /session/* endpoint answers 503.
        if ((agentRegistrar != null || matchmaker != null || sessionRouter != null)
            && controlPlaneToken == null
            && System.getProperty("eventmesh.security.adminToken") == null
            && System.getProperty("eventmesh.admin.token") == null
            && System.getProperty(
                org.apache.eventmesh.runtime.security.gate.StaticIdentityResolver.IDENTITIES_PROPERTY) == null) {
            log.error("agent/session control plane is LOCKED: set -Deventmesh.security.adminToken=<secret> "
                + "or -D{}=token=tenant[:client],... to enable /agent/* and /session/*",
                org.apache.eventmesh.runtime.security.gate.StaticIdentityResolver.IDENTITIES_PROPERTY);
        }
        if (controlPlaneToken != null) {
            httpServer.withAdminToken(controlPlaneToken);
        }
        if (agentRegistrar != null) {
            httpServer.withAgentRegistrar(agentRegistrar);
        }
        if (matchmaker != null) {
            httpServer.withMatchmaker(matchmaker);
        }
        if (sessionRouter != null) {
            httpServer.withSessionRouter(sessionRouter);
        }
        trafficBoundPort = httpServer.start(httpPort);
        adminServer = new UniAdminServer(adminService);
        if (connectorScheduler != null) {
            adminServer.withConnectorScheduler(connectorScheduler);
        }
        adminBoundPort = adminServer.start(adminPort);
        if (connectorScheduler != null) {
            connectorScheduler.start();
        }
        if (wsPort >= 0) {
            wsServer = new org.apache.eventmesh.runtime.http.UniWsServer(runtime.ingress());
            if (sslContext != null) {
                wsServer.withTls(sslContext).withClientAuth(needClientAuth);
            }
            // #5452: the WebSocket plane is an ingress path too — authenticate the handshake.
            if (securityGate != null) {
                wsServer.withSecurityGate(securityGate);
            }
            wsBoundPort = wsServer.start(wsPort);
        }
        // #5405: optional A2A gateway plane, started after the core servers so the ingress
        // it bridges onto is fully up. TaskExpirer keeps the durable task store bounded.
        if (a2aGateway != null) {
            a2aGateway.start();
            org.apache.eventmesh.runtime.a2a.TaskExpirer expirer =
                new org.apache.eventmesh.runtime.a2a.TaskExpirer(a2aTaskStore,
                    org.apache.eventmesh.runtime.a2a.TaskExpirer.DEFAULT_IDLE_TTL_MS,
                    org.apache.eventmesh.runtime.a2a.TaskExpirer.DEFAULT_SCAN_INTERVAL_MS,
                    ids -> org.apache.eventmesh.runtime.a2a.A2AMetrics.add(
                        org.apache.eventmesh.runtime.a2a.A2AMetrics.TASKS_EXPIRED, ids.size()));
            a2aGateway.getGatewayService().setTaskExpirer(expirer);
            expirer.start();
            log.info("A2A gateway started: port={} taskStore={} auth={}",
                a2aGateway.getPort(), a2aTaskStore.getClass().getSimpleName(), "enabled");
        }
        // #5411: optional legacy SDK gRPC bridge, started after the core servers so the ingress
        // it bridges onto is fully up. Pushes share the v2 delivery engine (WAL + retry/DLQ).
        // #5484: the bridge is no longer an unauthenticated SSRF-grade open plane — a token is
        // required and the webhook URL policy is deny-by-default.
        if (grpcPort >= 0) {
            String grpcToken = System.getProperty("eventmesh.grpc.token", "");
            if (grpcToken.isEmpty()) {
                throw new IllegalStateException("eventmesh.grpc.port=" + grpcPort
                    + " requires -Deventmesh.grpc.token=<secret>: the legacy gRPC bridge must not"
                    + " start as an unauthenticated publish/subscribe plane");
            }
            // #5484: webhook URL policy from -Deventmesh.grpc.webhook.allowHosts / .allowPorts /
            // .allowPrivate (deny-by-default like the agent tool's UrlGuard).
            org.apache.eventmesh.common.util.UrlGuard webhookGuard = new org.apache.eventmesh.common.util.UrlGuard(
                splitCsv(System.getProperty("eventmesh.grpc.webhook.allowHosts", "")),
                Boolean.parseBoolean(System.getProperty("eventmesh.grpc.webhook.allowPrivate", "false")),
                parseIntCsv(System.getProperty("eventmesh.grpc.webhook.allowPorts", "80,443"),
                    java.util.Set.of(80, 443)),
                "eventmesh.grpc.webhook.allowHosts");
            grpcBridge = new org.apache.eventmesh.runtime.grpc.EventMeshGrpcServer(
                runtime.ingress(), grpcPort,
                (url, body, headers) -> {
                    try {
                        // #5484: re-validate on every POST — the URL is only as trustworthy as the
                        // subscribe-time check, and a per-call guard also covers config changes.
                        // Redirects are never followed: a public URL must not bounce the push to an
                        // internal address the policy would have rejected.
                        webhookGuard.validate(java.net.URI.create(url));
                        java.net.HttpURLConnection conn =
                            (java.net.HttpURLConnection) new java.net.URL(url).openConnection();
                        conn.setRequestMethod("POST");
                        conn.setDoOutput(true);
                        conn.setInstanceFollowRedirects(false);
                        conn.setConnectTimeout(3_000);
                        conn.setReadTimeout(10_000);
                        for (java.util.Map.Entry<String, String> h : headers.entrySet()) {
                            conn.setRequestProperty(h.getKey(), h.getValue());
                        }
                        try (java.io.OutputStream os = conn.getOutputStream()) {
                            os.write(body);
                        }
                        return conn.getResponseCode();
                    } catch (java.io.IOException e) {
                        throw new IllegalStateException("webhook POST failed: " + e.getMessage(), e);
                    }
                },
                event -> event.getData() == null ? new byte[0] : event.getData().toBytes())
                .withToken(grpcToken)
                .withWebhookGuard(webhookGuard);
            // #5484: the bridge shares the traffic port's TLS material when configured — the
            // bearer token rides plaintext HTTP/2 otherwise, which is only acceptable inside a
            // trusted network or over TLS.
            if (sslContext != null) {
                grpcBridge.withTls(grpcTlsContext());
            }
            grpcBridge.start();
            log.info("legacy gRPC bridge started: port={} auth=bearer token webhookAllowHosts={}",
                grpcBridge.port(), System.getProperty("eventmesh.grpc.webhook.allowHosts", ""));
        }
        log.info("EventMeshApplication started: traffic port={} admin port={} ws port={} a2a={} grpc={}",
            trafficBoundPort, adminBoundPort, wsBoundPort, a2aGateway != null, grpcBridge != null);
    }

    private void stopClusterWatches() {
        if (configWatcher != null) {
            configWatcher.close();
        }
        if (clusterSubs != null) {
            clusterSubs.close();
        }
        if (ownedCardRegistry != null) {
            ownedCardRegistry.close();
        }
    }

    /** Graceful shutdown: admin → traffic → runtime (flush offsets, release storage). */
    public void shutdown() {
        if (adminServer != null) {
            adminServer.stop();
        }
        if (httpServer != null) {
            httpServer.stop();
        }
        if (wsServer != null) {
            wsServer.stop();
        }
        // #5411: stop the gRPC bridge before the runtime so in-flight stream pushes settle.
        if (grpcBridge != null) {
            try {
                grpcBridge.stop();
            } catch (RuntimeException e) {
                log.warn("gRPC bridge shutdown: {}", e.toString());
            }
        }
        // #5405: gateway first (unsubscribes its transport), then its stores.
        if (a2aGateway != null) {
            try {
                a2aGateway.shutdown();
            } catch (Exception e) {
                log.warn("A2A gateway shutdown: {}", e.toString());
            }
        }
        if (a2aTransport != null) {
            a2aTransport.shutdown();
        }
        if (a2aTaskStore != null) {
            a2aTaskStore.flush();
            a2aTaskStore.close();
        }
        if (sessionRouter != null) {
            sessionRouter.shutdown();
        }
        // Deregister this instance's subscriptions from the shared Meta BEFORE leaving the
        // cluster. Traffic is already stopped (servers above), so no new subscription can arrive;
        // dropping the rest now keeps the entry from outliving the instance — peers mirror that
        // prefix and would keep forwarding to this (dead) URL and pulling partitions for topics
        // whose only subscriber lived here. Must run while this instance's own Meta client is
        // still alive: with nacos-client 2.1.1 a foreign client's deregister is silently ignored.
        try {
            runtime.ingress().dropAllClusterSubscriptions();
        } finally {
            stopClusterWatches();
        }
        // §13.6.4 step 5 / G12: release the partition lease so peers re-assume ownership without
        // waiting for the TTL (15s) to expire — minimises the handover gap on graceful shutdown.
        if (heartbeatScheduler != null) {
            heartbeatScheduler.shutdownNow();
        }
        if (partitionOwnership != null) {
            partitionOwnership.stop();
        }
        if (clusterMembership != null) {
            clusterMembership.leave();
        }
        if (connectorScheduler != null) {
            connectorScheduler.stop();
        }
        runtime.shutdown();
        // #5378: flush + close the durable delivery-state store so in-flight records survive the
        // shutdown for restart recovery (crash-recovery contract of ReliableDispatcher.recover()).
        if (durableDeliveryState != null) {
            durableDeliveryState.close();
        }
        log.info("EventMeshApplication stopped");
    }

    public UniRuntime runtime() {
        return runtime;
    }

    public int trafficPort() {
        return trafficBoundPort;
    }

    public int adminPort() {
        return adminBoundPort;
    }

    /**
     * @return the actual bound WebSocket push port, or -1 if the WS transport isn't enabled.
     */
    public int wsPort() {
        return wsBoundPort;
    }

    /** Split a comma-separated system property into a trimmed, empty-entry-free Set. */
    private static java.util.Set<String> splitCsv(String value) {
        java.util.Set<String> out = new java.util.LinkedHashSet<>();
        if (value == null || value.isBlank()) {
            return out;
        }
        for (String part : value.split(",")) {
            String trimmed = part.trim();
            if (!trimmed.isEmpty()) {
                out.add(trimmed);
            }
        }
        return out;
    }

    /** Split a comma-separated ports property; empty/blank entries fall back to the default. */
    private static java.util.Set<Integer> parseIntCsv(String value, java.util.Set<Integer> defaults) {
        java.util.Set<Integer> out = new java.util.LinkedHashSet<>();
        if (value != null && !value.isBlank()) {
            for (String part : value.split(",")) {
                String trimmed = part.trim();
                if (trimmed.isEmpty()) {
                    continue;
                }
                try {
                    out.add(Integer.parseInt(trimmed));
                } catch (NumberFormatException e) {
                    throw new IllegalArgumentException(
                        "port allow-list contains a non-numeric entry: " + trimmed, e);
                }
            }
        }
        return out.isEmpty() ? defaults : out;
    }

    /**
     * #5484: netty SslContext for the gRPC bridge, rebuilt from the same
     * {@code eventmesh.tls.keystore} material the traffic port uses (grpc-netty needs a netty
     * SslContext, not a javax SSLContext).
     */
    private io.grpc.netty.shaded.io.netty.handler.ssl.SslContext grpcTlsContext() {
        String keystore = System.getProperty("eventmesh.tls.keystore", "");
        if (keystore.isEmpty()) {
            return null;
        }
        try {
            char[] pass = SecretResolver.resolve("eventmesh.tls.keystore.password").toCharArray();
            // The shared eventmesh.tls.* material is a PKCS12/JKS keystore; netty's
            // SslContextBuilder only accepts PEM pairs or a KeyManagerFactory, so build the
            // KMF from the keystore exactly like TlsContextFactory does for the traffic port.
            java.security.KeyStore keyStore = java.security.KeyStore.getInstance("PKCS12");
            try (java.io.InputStream is = new java.io.FileInputStream(keystore)) {
                keyStore.load(is, pass);
            }
            javax.net.ssl.KeyManagerFactory kmf =
                javax.net.ssl.KeyManagerFactory.getInstance(
                    javax.net.ssl.KeyManagerFactory.getDefaultAlgorithm());
            kmf.init(keyStore, pass);

            io.grpc.netty.shaded.io.netty.handler.ssl.SslContextBuilder builder =
                io.grpc.netty.shaded.io.grpc.netty.GrpcSslContexts.configure(
                    io.grpc.netty.shaded.io.netty.handler.ssl.SslContextBuilder.forServer(kmf));

            String trust = System.getProperty("eventmesh.tls.truststore", "");
            if (!trust.isEmpty()) {
                char[] trustPass = SecretResolver.resolve("eventmesh.tls.truststore.password")
                    .toCharArray();
                java.security.KeyStore trustStore = java.security.KeyStore.getInstance("PKCS12");
                try (java.io.InputStream is = new java.io.FileInputStream(trust)) {
                    trustStore.load(is, trustPass);
                }
                javax.net.ssl.TrustManagerFactory tmf =
                    javax.net.ssl.TrustManagerFactory.getInstance(
                        javax.net.ssl.TrustManagerFactory.getDefaultAlgorithm());
                tmf.init(trustStore);
                builder.trustManager(tmf);
            }
            return builder.build();
        } catch (Exception e) {
            throw new IllegalStateException("cannot build gRPC TLS context from "
                + "eventmesh.tls.keystore=" + keystore + ": " + e.getMessage(), e);
        }
    }

    public static void main(String[] args) throws Exception {
        String storageType = System.getProperty("eventmesh.storage.type", "memory");
        int httpPort = Integer.getInteger("eventmesh.http.port", 10105);
        final int adminPort = Integer.getInteger("eventmesh.admin.port", 10106);
        final String offsetPath = System.getProperty("eventmesh.offset.path", "./data/offset");

        // Cluster config (optional): -Deventmesh.meta.type=nacos -Deventmesh.meta.addr=localhost:8848
        final String metaType = System.getProperty("eventmesh.meta.type", "");
        final String metaAddr = System.getProperty("eventmesh.meta.addr", "");
        String selfInstance = System.getProperty("eventmesh.instance.id",
            java.net.InetAddress.getLocalHost().getHostAddress() + ":" + httpPort);

        MeshStoragePlugin storage = EventMeshExtensionFactory.getExtension(MeshStoragePlugin.class, storageType);
        if (storage == null) {
            throw new IllegalStateException("no MeshStoragePlugin for '" + storageType
                + "' (check META-INF/eventmesh/org.apache.eventmesh.api.storage.MeshStoragePlugin)");
        }
        // Load eventmesh.properties (from classpath — conf/ is on -cp) and let -D system
        // properties override it. UniRuntime.start passes these to storage.init; previously it
        // passed empty Properties, which forced the kafka/rocketmq default (localhost:9092).
        Properties props = new Properties();
        try (java.io.InputStream is = EventMeshApplication.class.getClassLoader()
                .getResourceAsStream("eventmesh.properties")) {
            if (is != null) {
                props.load(is);
                log.info("loaded eventmesh.properties ({} keys)", props.size());
            }
        } catch (java.io.IOException e) {
            log.warn("failed to load eventmesh.properties: {}", e.toString());
        }
        props.putAll(System.getProperties());

        // MetaStore: real (Nacos) when configured for multi-instance coordination; InMemory
        // otherwise. Always created so ConnectorScheduler can run (single-instance keeps defs +
        // worker registry in-process). `clustered` gates the offset-tier + ClusterCoordinator only.
        boolean clustered = !metaType.isEmpty() && !metaAddr.isEmpty();
        org.apache.eventmesh.runtime.meta.MetaStore metaStore;
        if (clustered) {
            // #5356: in cluster mode an unknown meta type must fail fast — an in-memory store
            // here would silently isolate this instance (no shared assignments, no fencing).
            if (!"nacos".equalsIgnoreCase(metaType)) {
                throw new IllegalStateException("unsupported eventmesh.meta.type='" + metaType
                    + "': cluster mode requires a shared MetaStore (supported: nacos)");
            }
            metaStore = new org.apache.eventmesh.runtime.cluster.NacosMetaStore(metaAddr);
            log.info("meta store: type={} addr={}", metaType, metaAddr);
        } else {
            // Single-instance (LOCAL_STICKY_PULL default): in-process store is the documented,
            // intended mode — ConnectorScheduler keeps defs + worker registry local.
            metaStore = new org.apache.eventmesh.runtime.cluster.InMemoryMetaStore();
            log.info("meta store: in-memory (single-instance; cluster coordination disabled)");
        }
        // Offset store: local RocksDB by default (the deliver/ack progress layer). The remote Meta
        // tier (MetaBackedOffsetStore) is OPT-IN via -Deventmesh.offset.meta=true — it writes every
        // (topic#clientId#partition) offset to Meta every 1s, which scales poorly (millions of keys)
        // and isn't load-bearing for takeover on the rocketmq5 backend (POP gives broker-side
        // at-least-once; pullAndDispatch passes startOffset=-1 so the storage plugin self-resumes).
        // See docs/eventmesh-architecture-refinement.md §2 (offset path-②).
        org.apache.eventmesh.runtime.offset.OffsetStore offsets;
        org.apache.eventmesh.runtime.offset.RocksDBOffsetStore localOffsets =
            new org.apache.eventmesh.runtime.offset.RocksDBOffsetStore(offsetPath);
        boolean offsetMeta = Boolean.parseBoolean(System.getProperty("eventmesh.offset.meta", "false"));
        if (clustered && offsetMeta) {
            offsets = new org.apache.eventmesh.runtime.cluster.MetaBackedOffsetStore(localOffsets, metaStore, 1000L);
            log.info("offset store: meta-backed (remote tier ON, flush=1s) — opt-in via eventmesh.offset.meta=true");
        } else {
            offsets = localOffsets;
            log.info("offset store: local RocksDB (meta tier off)");
        }

        EventMeshApplication app = new EventMeshApplication(storage, offsets, httpPort, adminPort);
        app.runtime().withStorageConfig(props);

        // #5378: durable delivery-state + DLQ ledger for the DEFAULT bootstrap. Without this the
        // dispatcher runs on InMemoryDeliveryStateStore: a crash loses every in-flight
        // (pulled-but-unACKed) delivery and the DLQ has no cluster-visible ledger.
        // RocksDB under the same data path as the offsets; the Meta-backed DLQ ledger only in
        // clustered mode (single-instance keeps the legacy sink-only path).
        org.apache.eventmesh.runtime.state.RocksDBDeliveryStateStore deliveryState =
            new org.apache.eventmesh.runtime.state.RocksDBDeliveryStateStore(
                new java.io.File(offsetPath).getParentFile().getAbsolutePath() + java.io.File.separator + "delivery-state");
        org.apache.eventmesh.runtime.state.MetaBackedDeadLetterStore dlqLedger = null;
        if (clustered) {
            dlqLedger = new org.apache.eventmesh.runtime.state.MetaBackedDeadLetterStore(metaStore);
            app.runtime().ingress().dispatcher().withDeadLetterStore(dlqLedger);
        }
        log.info("delivery-state store: RocksDB({}); dlq-ledger: {}",
            deliveryState.getClass().getSimpleName(),
            dlqLedger != null ? "MetaBackedDeadLetterStore" : "none (single-instance; DLQ sink only)");
        // #5444: connector checkpoints (the remote side of the Connector Runtime's offset store)
        // must survive a Runtime restart, and must be visible to every instance so a connector that
        // is rescheduled onto another Runtime resumes from its last committed position instead of
        // replaying the source from the beginning. Clustered → Meta (durable + shared);
        // single-instance → local RocksDB (durable, not shared).
        org.apache.eventmesh.runtime.offset.ConnectorOffsetBackend connectorOffsets;
        if (clustered) {
            connectorOffsets = new org.apache.eventmesh.runtime.offset.MetaBackedConnectorOffsetBackend(metaStore);
        } else {
            connectorOffsets = new org.apache.eventmesh.runtime.offset.RocksDbConnectorOffsetBackend(
                new java.io.File(offsetPath).getParentFile().getAbsolutePath()
                    + java.io.File.separator + "connector-offsets");
        }
        app.runtime().ingress().withConnectorOffsetBackend(connectorOffsets);
        log.info("connector checkpoint store: {}", connectorOffsets.getClass().getSimpleName());
        // Dynamic connector scheduling (§8) — always on. InMemory defs/workers single-instance;
        // Nacos-shared across the cluster.
        org.apache.eventmesh.runtime.connector.ConnectorScheduler connectorScheduler =
            new org.apache.eventmesh.runtime.connector.ConnectorScheduler(metaStore, 15_000L, 5_000L,
                System::currentTimeMillis);
        app.withConnectorScheduler(connectorScheduler);

        // #5452: build the ingress security profile from configuration and install it on every
        // ingress path. Before this, main() only forwarded a gate an embedder had injected, so a
        // binary started here served every endpoint unauthenticated while the code and docs read as
        // if it were protected.
        org.apache.eventmesh.runtime.security.SecurityProfile security =
            org.apache.eventmesh.runtime.security.SecurityProfile.fromSystemProperties();
        if (security.isConfigured()) {
            app.withSecurityGate(security.gate());
            connectorScheduler.withSecurityGate(security.gate());
        }
        log.info("security profile: mode={} {}", security.mode(), security.summary());

        // Multi-instance coordination only when real Meta is configured.
        if (clustered) {
            app.enableCluster(metaStore, selfInstance);
        }

        app.withDeliveryState(deliveryState);

        // TLS (optional, §13.4.1): -Deventmesh.tls.keystore=<path> [+ .password / .truststore / .truststore.password / .protocol]
        String tlsKeystore = System.getProperty("eventmesh.tls.keystore", "");
        if (!tlsKeystore.isEmpty()) {
            char[] tlsPass = SecretResolver.resolve("eventmesh.tls.keystore.password").toCharArray();
            String tlsTrust = System.getProperty("eventmesh.tls.truststore", "");
            char[] tlsTrustPass = SecretResolver.resolve("eventmesh.tls.truststore.password").toCharArray();
            String tlsProto = System.getProperty("eventmesh.tls.protocol", "TLSv1.3");
            javax.net.ssl.SSLContext ctx =
                org.apache.eventmesh.runtime.http.TlsContextFactory.fromKeystore(
                    tlsKeystore, tlsPass, tlsTrust.isEmpty() ? null : tlsTrust,
                    tlsTrust.isEmpty() ? tlsPass : tlsTrustPass, tlsProto);
            app.withTls(ctx);
            // mTLS (§13.4.1): -Deventmesh.tls.needClientAuth=true + truststore → require client cert.
            boolean needClientAuth = Boolean.parseBoolean(System.getProperty("eventmesh.tls.needClientAuth", "false"));
            if (needClientAuth) {
                if (tlsTrust.isEmpty()) {
                    log.warn("eventmesh.tls.needClientAuth=true but no truststore configured — client auth cannot verify certs; ignoring");
                } else {
                    app.withClientAuth(true);
                    log.info("mTLS client-auth enabled on traffic port: truststore={}", tlsTrust);
                }
            }
            log.info("TLS enabled on traffic port: keystore={} protocol={} clientAuth={}", tlsKeystore, tlsProto, needClientAuth);
        }

        // WebSocket push transport (optional, §15.6): -Deventmesh.ws.port=8082 (0 = auto, omit = disabled)
        int wsPort = Integer.getInteger("eventmesh.ws.port", -1);
        if (wsPort >= 0) {
            app.withWs(wsPort);
            log.info("WebSocket push transport enabled on port {}", wsPort);
        }

        // Legacy SDK gRPC bridge (optional, issue #5411): -Deventmesh.grpc.port=10205 (0 = auto,
        // omit/negative = disabled - opt-in like the WS port; keeps the 1.x default warm).
        // #5484: the bridge now REQUIRES -Deventmesh.grpc.token — it publishes/subscribes through
        // the same ingress as the HTTP plane, so an unauthenticated port is an open plane.
        int grpcPort = Integer.getInteger("eventmesh.grpc.port", -1);
        if (grpcPort >= 0) {
            if (System.getProperty("eventmesh.grpc.token", "").isEmpty()) {
                throw new IllegalStateException("eventmesh.grpc.port=" + grpcPort
                    + " requires -Deventmesh.grpc.token=<secret>: the legacy gRPC bridge must not"
                    + " start as an unauthenticated publish/subscribe plane");
            }
            app.withGrpcBridge(grpcPort);
            log.info("legacy gRPC bridge enabled on port {} (bearer token required)", grpcPort);
        }

        // A2A gateway (optional, issue #5405): -Deventmesh.a2a.enabled=true, port 10108 by
        // default. #5452: a token is now REQUIRED — an open task-submission plane is no longer a
        // supported configuration.
        // Task store: local RocksDB under the same data dir by default; the Meta-backed store
        // (cluster-visible) when -Deventmesh.a2a.taskstore=meta and a real Meta is configured.
        if (Boolean.parseBoolean(System.getProperty("eventmesh.a2a.enabled", "false"))) {
            int a2aPort = Integer.getInteger("eventmesh.a2a.port", 10108);
            String a2aToken = System.getProperty("eventmesh.a2a.token", "");
            if (a2aToken.isEmpty()) {
                throw new IllegalStateException("eventmesh.a2a.enabled=true requires"
                    + " -Deventmesh.a2a.token=<token>: the A2A gateway must not start as an open"
                    + " task-submission plane");
            }
            org.apache.eventmesh.runtime.state.TaskStore a2aTasks;
            if ("meta".equalsIgnoreCase(System.getProperty("eventmesh.a2a.taskstore", ""))
                    && metaStore != null && clustered) {
                long leaseMs = Long.getLong("eventmesh.a2a.taskLeaseMs", 0L);
                a2aTasks = new org.apache.eventmesh.runtime.state.MetaBackedTaskStore(metaStore,
                    System::currentTimeMillis, leaseMs);
            } else {
                String a2aDataDir = new java.io.File(offsetPath).getParentFile().getAbsolutePath()
                    + java.io.File.separator + "a2a-tasks";
                a2aTasks = new org.apache.eventmesh.runtime.state.RocksDBTaskStore(a2aDataDir);
            }
            app.withA2aGateway(a2aPort, a2aTasks, a2aToken);
            log.info("A2A gateway enabled: port={} taskStore={} auth=bearer token",
                a2aPort, a2aTasks.getClass().getSimpleName());
        }

        // v2 streaming sessions are NOT auto-wired here: the channel strategy is an explicit choice,
        // so an embedder wires the session layer via builders before start(), passing the strategy as a
        // parameter (no -D). See withSessionRouter's javadoc and LiteStreamCallIntegrationTest for the
        // launcher pattern.

        Runtime.getRuntime().addShutdownHook(new Thread(app::shutdown, "eventmesh-shutdown"));
        app.start();
        log.info("EventMeshApplication running (storage={}, offsetPath={}). Ctrl+C to stop.", storageType, offsetPath);
        Thread.currentThread().join();
    }
}
