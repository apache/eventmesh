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

package org.apache.eventmesh.runtime.connector;

import org.apache.eventmesh.runtime.cluster.MetaStore;
import org.apache.eventmesh.runtime.security.gate.ConnectorAccessDeniedException;

import java.net.HttpURLConnection;
import java.net.URL;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.Collections;
import java.util.HashMap;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.Executors;
import java.util.concurrent.ScheduledExecutorService;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.function.LongSupplier;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;

import lombok.extern.slf4j.Slf4j;

/**
 * Dynamic connector scheduler (§8 control plane). Stores connector definitions and worker heartbeats
 * in {@link MetaStore}, deterministically assigns each connector to one live worker
 * ({@code workers[floorMod(id.hashCode(), n)]} — mirrors {@link org.apache.eventmesh.runtime.cluster.PartitionAssigner}),
 * and pushes {@code start}/{@code stop} to workers over HTTP.
 *
 * <p>Workers are connector-runtime processes that register + heartbeat via the admin API. They load
 * connector classes from their bundled fat image (startup classpath, {@code Class.forName}) — there
 * is no jar distribution (option ①). Pushes are idempotent: a worker no-ops on {@code /control/start}
 * for a connector already running, so duplicate pushes from multiple runtime instances (no leader
 * election in v1 — the assignment is deterministic, so every instance computes the same owner) are
 * harmless. A connector definition update (same owner, changed config) is pushed as {@code stop} +
 * {@code start}. Every assignment carries a fencing generation (#5382): starts are rejected by the
 * worker when they carry a superseded generation, and stops are fenced by the generation of the
 * assignment they revoke (#5445), so a delayed control message can neither start nor kill the
 * wrong generation.</p>
 */
@Slf4j
public class ConnectorScheduler {

    private static final String DEF_PREFIX = "/em/connectors/";
    private static final String WORKER_PREFIX = "/em/connector-workers/";

    private final MetaStore meta;
    private final long ttlMs;
    private final long intervalMs;
    private final LongSupplier clock;
    private final ObjectMapper mapper = new ObjectMapper();

    /** connectorId → last-pushed (ownerWorkerId, defJson). Drives reconcile diffs. */
    private final ConcurrentHashMap<String, Cached> assignmentCache = new ConcurrentHashMap<>();
    /** #5382: per-connector monotonic generation; bumped on every (re)assignment so a stale
     *  worker's delayed /control/start is rejected by the generation check. */
    private final ConcurrentHashMap<String, Long> generations = new ConcurrentHashMap<>();
    /** #5446: shared bearer token for the workers' fail-closed control plane. */
    private volatile String workerAdminToken = System.getProperty("connector.admin.token", "");
    private volatile boolean warnedMissingToken;

    /** #5446: set the bearer token the workers require on their control plane. */
    public ConnectorScheduler withWorkerAdminToken(String token) {
        this.workerAdminToken = token == null ? "" : token;
        return this;
    }

    private final AtomicBoolean running = new AtomicBoolean(false);

    /** #5304: optional unified security/quota/audit gate; null = allow all. */
    private volatile org.apache.eventmesh.runtime.security.gate.SecurityGate securityGate;

    public ConnectorScheduler withSecurityGate(
            org.apache.eventmesh.runtime.security.gate.SecurityGate gate) {
        this.securityGate = gate;
        return this;
    }

    private ScheduledExecutorService scheduler;

    public ConnectorScheduler(MetaStore meta, long ttlMs, long intervalMs, LongSupplier clock) {
        this.meta = meta;
        this.ttlMs = ttlMs;
        this.intervalMs = intervalMs;
        this.clock = clock;
    }

    public void start() {
        if (!running.compareAndSet(false, true)) {
            return;
        }
        scheduler = Executors.newSingleThreadScheduledExecutor(r -> {
            Thread t = new Thread(r, "em-connector-scheduler");
            t.setDaemon(true);
            return t;
        });
        scheduler.scheduleAtFixedRate(safe(this::reconcile), 0, intervalMs, TimeUnit.MILLISECONDS);
        log.info("connector scheduler started (tick={}ms, workerTtl={}ms)", intervalMs, ttlMs);
    }

    public void stop() {
        if (!running.compareAndSet(true, false)) {
            return;
        }
        if (scheduler != null) {
            scheduler.shutdownNow();
        }
    }

    // ---- connector CRUD ----

    public void createConnector(ConnectorDef def) {
        // #5304: connector CRUD goes through the unified gate when installed.
        org.apache.eventmesh.runtime.security.gate.SecurityGate gate = securityGate;
        if (gate != null) {
            org.apache.eventmesh.runtime.security.gate.RequestContext rc
                = org.apache.eventmesh.runtime.security.gate.RequestContext.builder(
                    org.apache.eventmesh.runtime.security.gate.RequestContext.Operation.CONNECTOR)
                .topic(def.getTopic())
                .clientId(def.getClientId())
                .source("connector")
                .build();
            org.apache.eventmesh.runtime.security.gate.GateDecision decision = gate.check(rc, null);
            if (!decision.isAllowed()) {
                throw new ConnectorAccessDeniedException(decision.getReason());
            }
        }
        meta.put(DEF_PREFIX + def.getId(), writeJson(def));
        reconcile();
    }

    public boolean deleteConnector(String id) {
        boolean existed = meta.delete(DEF_PREFIX + id);
        reconcile();
        return existed;
    }

    public List<ConnectorDef> listConnectors() {
        List<ConnectorDef> out = new ArrayList<>();
        for (String json : meta.getWithPrefix(DEF_PREFIX).values()) {
            try {
                out.add(mapper.readValue(json, ConnectorDef.class));
            } catch (Exception e) {
                log.warn("malformed connector def: {}", e.toString());
            }
        }
        return out;
    }

    public ConnectorDef getConnector(String id) {
        String json = meta.get(DEF_PREFIX + id);
        if (json == null) {
            return null;
        }
        try {
            return mapper.readValue(json, ConnectorDef.class);
        } catch (Exception e) {
            log.warn("malformed connector def {}: {}", id, e.toString());
            return null;
        }
    }

    /** connectorId → owner workerId (last reconciled), for admin/status. */
    public Map<String, String> assignments() {
        Map<String, String> out = new LinkedHashMap<>();
        assignmentCache.forEach((id, c) -> out.put(id, c.owner));
        return out;
    }

    // ---- worker registry ----

    /**
     * Explicit registration. Same effect as a heartbeat: refresh the worker entry and reconcile
     * immediately, because the worker's first heartbeat doubles as its registration.
     */
    public void registerWorker(String workerId, String address) {
        heartbeat(workerId, address);
    }

    /**
     * Worker liveness heartbeat. Refreshes the registry entry <b>and</b> reconciles, so a worker
     * calling only heartbeat still registers and receives its assignments immediately (the
     * connector worker and the HA drill both rely on "heartbeat re-registers").
     */
    public void heartbeat(String workerId, String address) {
        meta.put(WORKER_PREFIX + workerId, clock.getAsLong() + "|" + address);
        reconcile();
    }

    public void leaveWorker(String workerId) {
        meta.delete(WORKER_PREFIX + workerId);
        reconcile();
    }

    public List<Worker> liveWorkers() {
        long now = clock.getAsLong();
        List<Worker> out = new ArrayList<>();
        for (Map.Entry<String, String> e : meta.getWithPrefix(WORKER_PREFIX).entrySet()) {
            try {
                String val = e.getValue();
                int sep = val.indexOf('|');
                long ts = Long.parseLong(sep > 0 ? val.substring(0, sep) : val);
                if (now - ts <= ttlMs) {
                    String id = e.getKey().substring(WORKER_PREFIX.length());
                    String addr = sep > 0 ? val.substring(sep + 1) : null;
                    out.add(new Worker(id, addr));
                }
            } catch (NumberFormatException ignored) {
                // malformed heartbeat — ignore
            }
        }
        Collections.sort(out);
        return out;
    }

    // ---- reconcile ----

    private synchronized void reconcile() {
        Map<String, String> defJsons = meta.getWithPrefix(DEF_PREFIX);
        List<Worker> workers = liveWorkers();
        Map<String, String> addrById = new HashMap<>();
        for (Worker w : workers) {
            if (w.address != null) {
                addrById.put(w.id, w.address);
            }
        }

        // 1. Current defs: push start/stop diffs.
        for (Map.Entry<String, String> e : defJsons.entrySet()) {
            String id = e.getKey().substring(DEF_PREFIX.length());
            String defJson = e.getValue();
            Worker owner = workers.isEmpty() ? null
                : workers.get(Math.floorMod(id.hashCode(), workers.size()));
            String newOwnerId = owner == null ? null : owner.id;
            Cached cached = assignmentCache.get(id);
            String oldOwnerId = cached == null ? null : cached.owner;
            boolean defChanged = cached == null || !defJson.equals(cached.defJson);

            if (oldOwnerId != null && !oldOwnerId.equals(newOwnerId)) {
                // Old owner still alive → tell it to stop; if dead (no address), its connectors died with it.
                String addr = addrById.get(oldOwnerId);
                if (addr != null) {
                    // #5445: fence the stop with the generation of the assignment being revoked,
                    // so a delayed stop cannot kill a newer generation on that worker.
                    pushStop(addr, id, cached == null ? null : cached.generation);
                }
            }
            long oldGen = cached == null ? 0L : cached.generation;
            boolean ownerChanged = owner != null && !owner.id.equals(oldOwnerId);
            long gen = oldGen;
            if (ownerChanged || defChanged) {
                // #5382: any (re)assignment or def change bumps the fencing generation; only
                // the push carrying THIS gen may start the connector, and the worker rejects
                // any start with gen < its running gen (stale delayed control request).
                gen = generations.merge(id, 1L, Long::sum);
                if (owner != null) {
                    String withGen = injectGeneration(defJson, gen);
                    pushStart(owner.address, withGen);
                }
            }
            assignmentCache.put(id, new Cached(newOwnerId, defJson, gen));
        }

        // 2. Defs removed from Meta: stop on their last owner (if still alive).
        for (String id : new ArrayList<>(assignmentCache.keySet())) {
            if (!defJsons.containsKey(DEF_PREFIX + id)) {
                Cached cached = assignmentCache.remove(id);
                if (cached != null && cached.owner != null) {
                    String addr = addrById.get(cached.owner);
                    if (addr != null) {
                        pushStop(addr, id, cached.generation);
                    }
                }
            }
        }
    }

    private void pushStart(String workerAddress, String defJson) {
        if (workerAddress == null) {
            return;
        }
        String status = postJsonForStatus("http://" + workerAddress + "/control/start", defJson);
        if (status == null) {
            return;
        }
        if ("stale".equals(status)) {
            log.info("worker {} fenced out a stale start (superseded assignment)", workerAddress);
        } else {
            log.info("pushed start to {} ({} )", workerAddress, status);
        }
    }

    /**
     * Push a stop fenced by the generation of the assignment being revoked (#5445). A
     * {@code null} generation means the scheduler has no fencing information for this assignment.
     */
    private void pushStop(String workerAddress, String id, Long generation) {
        if (workerAddress == null) {
            return;
        }
        try {
            Map<String, Object> body = new HashMap<>();
            body.put("id", id);
            if (generation != null) {
                body.put("generation", generation);
            }
            String status = postJsonForStatus("http://" + workerAddress + "/control/stop",
                mapper.writeValueAsString(body));
            if (status == null) {
                return;
            }
            if ("stale".equals(status)) {
                log.info("worker {} fenced out a stale stop for {} (gen {})", workerAddress, id, generation);
            } else {
                log.info("pushed stop {} to {} ({})", id, workerAddress, status);
            }
        } catch (Exception e) {
            log.warn("stop body serialize failed for {}: {}", id, e.toString());
        }
    }

    /**
     * POST and read the control result.
     *
     * @return the {@code status} reported by the worker ({@code accepted}, {@code already-running},
     *         {@code stale}, {@code not-running}), or {@code null} when the call did not succeed
     */
    private String postJsonForStatus(String urlStr, String json) {
        HttpURLConnection conn = null;
        try {
            conn = (HttpURLConnection) new URL(urlStr).openConnection();
            conn.setRequestMethod("POST");
            conn.setRequestProperty("Content-Type", "application/json");
            // #5446: the worker's control plane is fail-closed and requires a bearer token.
            if (!workerAdminToken.isEmpty()) {
                conn.setRequestProperty("Authorization", "Bearer " + workerAdminToken);
            } else if (!warnedMissingToken) {
                warnedMissingToken = true;
                log.warn("connector.admin.token is not set — worker control planes will refuse these"
                    + " pushes (they answer 503/401 without a shared token)");
            }
            conn.setConnectTimeout(2000);
            conn.setReadTimeout(5000);
            conn.setDoOutput(true);
            try (java.io.OutputStream os = conn.getOutputStream()) {
                os.write(json.getBytes(StandardCharsets.UTF_8));
            }
            int code = conn.getResponseCode();
            if (code < 200 || code >= 300) {
                log.debug("POST {} returned {}", urlStr, code);
                return null;
            }
            JsonNode resp = mapper.readTree(conn.getInputStream().readAllBytes());
            return resp.has("status") ? resp.get("status").asText() : "ok";
        } catch (Exception e) {
            log.debug("POST {} failed: {}", urlStr, e.toString());
            return null;
        } finally {
            if (conn != null) {
                conn.disconnect();
            }
        }
    }

    /** #5382: merge the fencing generation into the def JSON envelope for /control/start. */
    private String injectGeneration(String defJson, long generation) {
        try {
            var definition = mapper.readValue(defJson, com.fasterxml.jackson.databind.node.ObjectNode.class);
            definition.put("generation", generation);
            return mapper.writeValueAsString(definition);
        } catch (com.fasterxml.jackson.core.JsonProcessingException invalid) {
            throw new IllegalArgumentException("Invalid connector definition", invalid);
        }
    }

    private String writeJson(ConnectorDef def) {
        try {
            return mapper.writeValueAsString(def);
        } catch (Exception e) {
            throw new RuntimeException("connector def serialize failed", e);
        }
    }

    private Runnable safe(Runnable r) {
        return () -> {
            try {
                r.run();
            } catch (Exception e) {
                log.warn("scheduler tick failed: {}", e.toString());
            }
        };
    }

    /** A live worker registration: id + HTTP address (host:port of its admin server). */
    public static class Worker implements Comparable<Worker> {

        public final String id;
        public final String address;

        public Worker(String id, String address) {
            this.id = id;
            this.address = address;
        }

        @Override
        public int compareTo(Worker o) {
            return id.compareTo(o.id);
        }
    }

    private static class Cached {

        final String owner;
        final String defJson;
        /** #5382: fencing generation of this assignment; only the holder of the CURRENT
         *  generation may run the connector. */
        final long generation;

        Cached(String owner, String defJson, long generation) {
            this.owner = owner;
            this.defJson = defJson;
            this.generation = generation;
        }
    }
}
