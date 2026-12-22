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

import java.util.ArrayList;
import java.util.Collection;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Properties;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.atomic.AtomicLong;

import lombok.extern.slf4j.Slf4j;

/**
 * Manages {@link ConnectorRuntime} instances, keyed by connector id. Supports both:
 * <ul>
 *   <li><b>dynamic</b> — {@link #startConnector(String, ConnectorDef)} / {@link #stopConnector(String)},
 *       driven by the runtime's scheduler over {@code /control/*} (§8). The connector classes are
 *       loaded via {@code Class.forName} from the fat image's startup classpath.</li>
 *   <li><b>static</b> — {@link #add} + {@link #start()}, driven by {@code -D} flags at process start
 *       (backward-compatible fallback when not registered with a runtime).</li>
 * </ul>
 */
@Slf4j
public class ConnectorManager {

    private final EventMeshEndpoint endpoint;
    private final ConnectorOffsetStore offsetStore;
    private final Map<String, ConnectorRuntime> runtimes = new ConcurrentHashMap<>();
    private final AtomicLong staticIdGen = new AtomicLong();
    /**
     * #5446: connector classes this process may load. Empty by default — a class pushed over
     * {@code /control/start} is refused until it is explicitly allowed, because resolving an
     * arbitrary {@code className} with {@code Class.forName} runs its static initializer and lets a
     * caller construct any class on the connector classpath.
     */
    private final java.util.Set<String> allowedClassPatterns = ConcurrentHashMap.newKeySet();

    public ConnectorManager(EventMeshEndpoint endpoint, ConnectorOffsetStore offsetStore) {
        this.endpoint = endpoint;
        this.offsetStore = offsetStore;
    }

    // ---- connector class allow-list (#5446) ----

    /**
     * Allow a connector class. A pattern ending in {@code .*} allows that package and everything
     * under it; {@code *} alone allows anything (explicit, logged opt-out).
     */
    public void allowConnectorClass(String pattern) {
        if (pattern != null && !pattern.trim().isEmpty()) {
            allowedClassPatterns.add(pattern.trim());
        }
    }

    /** Allow a comma-separated list of patterns (see {@link #allowConnectorClass(String)}). */
    public void allowConnectorClasses(String csv) {
        if (csv == null) {
            return;
        }
        for (String p : csv.split(",")) {
            allowConnectorClass(p);
        }
    }

    public boolean isClassAllowed(String className) {
        if (className == null || className.isEmpty()) {
            return false;
        }
        for (String pattern : allowedClassPatterns) {
            if ("*".equals(pattern) || pattern.equals(className)) {
                return true;
            }
            if (pattern.endsWith(".*")) {
                String pkg = pattern.substring(0, pattern.length() - 1); // keep the trailing dot
                if (className.startsWith(pkg)) {
                    return true;
                }
            }
        }
        return false;
    }

    /**
     * Resolve a connector class after checking the allow-list and the expected SPI type, so an
     * unknown or wrong-typed class is never loaded or instantiated (#5446).
     */
    private Class<?> loadAllowed(String className, Class<?> expected) throws Exception {
        if (!isClassAllowed(className)) {
            throw new SecurityException("connector class not allowed: " + className
                + " (allow it with -Dconnector.class.allowlist=<class[,pkg.*]> or allowConnectorClass())");
        }
        Class<?> clazz = Class.forName(className);
        if (!expected.isAssignableFrom(clazz)) {
            throw new SecurityException("class " + className + " does not implement " + expected.getSimpleName());
        }
        return clazz;
    }

    // ---- dynamic (runtime-driven) ----

    /**
     * Outcome of a control command, so the scheduler can tell a fenced-out command from an applied
     * one (issue #5445).
     */
    public enum ControlResult {
        /** The command was applied. */
        ACCEPTED,
        /** Idempotent re-push of the generation already running; nothing changed. */
        ALREADY_RUNNING,
        /** Fenced out: the request carries a superseded assignment generation. */
        STALE,
        /** A stop for a connector this worker does not run. */
        NOT_RUNNING
    }

    /**
     * Monotonic high-water generation per connector — never removed, so it survives a stop and a
     * delayed start from a superseded assignment stays rejected (issues #5382 / #5445).
     */
    private final ConcurrentHashMap<String, Long> generationHighWater = new ConcurrentHashMap<>();
    /** #5382: the generation each connector currently runs at; absent = stopped (tombstoned). */
    private final ConcurrentHashMap<String, Long> runningGenerations = new ConcurrentHashMap<>();

    /**
     * #5382 / #5445: the start fencing decision, isolated for testability.
     *
     * <p>Accepts a start iff its generation is <b>newer</b> than the high-water mark, or equal to
     * it while that generation is still running (idempotent re-push). Equal-to-high-water after a
     * stop is rejected: that assignment was already revoked, so the start is a delayed duplicate.
     * A lower generation is always rejected.</p>
     */
    boolean shouldAcceptStart(String id, long incomingGen) {
        Long highWater = generationHighWater.get(id);
        if (highWater == null) {
            return true; // never seen → accept
        }
        if (incomingGen > highWater) {
            return true; // newer assignment supersedes
        }
        Long running = runningGenerations.get(id);
        return incomingGen == highWater && running != null && running.longValue() == highWater.longValue();
    }

    /**
     * #5445: the stop fencing decision. A stop may only revoke the assignment it was issued for,
     * so a delayed stop carrying an older generation than this worker has already seen is rejected
     * instead of killing the newer generation. A {@code null} generation is an unfenced legacy stop
     * and is accepted (the scheduler in this repo always sends one).
     */
    boolean shouldAcceptStop(String id, Long generation) {
        if (generation == null) {
            return true;
        }
        Long highWater = generationHighWater.get(id);
        return highWater == null || generation >= highWater;
    }

    /** Records the generation a connector now runs at (fencing bookkeeping, #5382). */
    void recordRunningGeneration(String id, long generation) {
        generationHighWater.merge(id, generation, Math::max);
        runningGenerations.put(id, generation);
    }

    /** Test accessor: the running generation of a connector (fencing, #5382); -1 when stopped. */
    public long runningGenerationForTest(String id) {
        Long g = runningGenerations.get(id);
        return g == null ? -1L : g;
    }

    /** Test accessor: the high-water generation of a connector, which survives a stop (#5445). */
    public long generationHighWaterForTest(String id) {
        Long g = generationHighWater.get(id);
        return g == null ? -1L : g;
    }

    /**
     * Build + start a connector by id. Idempotent: a no-op if {@code id} is already running at the
     * same generation (the runtime re-pushes start on its own restart; the worker must not restart
     * a healthy connector). Throws if the connector class cannot be loaded/initialised.
     *
     * @return {@link ControlResult#ACCEPTED}, {@link ControlResult#ALREADY_RUNNING} or
     *         {@link ControlResult#STALE} — never a silent no-op
     */
    public synchronized ControlResult startConnector(String id, ConnectorDef def) {
        // #5382: generation fencing — a delayed /control/start from a superseded assignment
        // (worker restart, membership change, def update) must NOT take over a connector that
        // already runs at a newer generation. The stale worker keeps its copy only until its
        // stop arrives; exactly one generation is authoritative.
        long incomingGen = def.getGeneration();
        if (!shouldAcceptStart(id, incomingGen)) {
            log.warn("rejecting stale start for connector {}: gen {} vs high-water gen {} (running gen {})"
                + " — superseded or already-revoked assignment", id, incomingGen,
                generationHighWater.get(id), runningGenerations.get(id));
            return ControlResult.STALE;
        }
        ConnectorRuntime existing = runtimes.get(id);
        if (existing != null && existing.isRunning()) {
            Long runningGen = runningGenerations.get(id);
            if (runningGen != null && incomingGen == runningGen) {
                log.debug("connector {} already running at gen {} — start no-op", id, incomingGen);
                return ControlResult.ALREADY_RUNNING;
            }
            // newer generation: fall through and stop the old runtime before rebuild
        }
        if (existing != null) {
            try {
                existing.stop();
            } catch (Exception ignored) {
                // best-effort cleanup before rebuild
            }
        }
        recordRunningGeneration(id, incomingGen);
        try {
            ConnectorRuntime rt = buildRuntime(def);
            rt.setOffsetStore(offsetStore);
            runtimes.put(id, rt);
            rt.start();
            log.info("connector started: id={} mode={} topic={} gen={}", id, def.getMode(),
                def.getTopic(), incomingGen);
            return ControlResult.ACCEPTED;
        } catch (SecurityException e) {
            // #5446: propagate the policy rejection unchanged so the control plane can answer 403.
            log.error("refused to start connector {}: {}", id, e.getMessage());
            throw e;
        } catch (Exception e) {
            log.error("failed to start connector {}: {}", id, e.toString(), e);
            throw new RuntimeException("start connector '" + id + "' failed: " + e.getMessage(), e);
        }
    }

    /** Unfenced stop (legacy schedulers that send no generation). */
    public synchronized ControlResult stopConnector(String id) {
        return stopConnector(id, null);
    }

    /**
     * Stop a connector, fenced by the assignment generation the request was issued for (#5445).
     *
     * <p>A stale stop is rejected so a delayed command cannot kill a newer generation. The
     * high-water mark is <b>kept</b> after the stop — it is a tombstone that keeps delayed older
     * starts rejected, while a newer generation may still start the connector.</p>
     */
    public synchronized ControlResult stopConnector(String id, Long generation) {
        if (!shouldAcceptStop(id, generation)) {
            log.warn("rejecting stale stop for connector {}: gen {} < high-water gen {}"
                + " — a delayed stop must not kill a newer generation", id, generation,
                generationHighWater.get(id));
            return ControlResult.STALE;
        }
        if (generation != null) {
            generationHighWater.merge(id, generation, Math::max);
        }
        ConnectorRuntime rt = runtimes.remove(id);
        runningGenerations.remove(id);
        if (rt == null) {
            return ControlResult.NOT_RUNNING;
        }
        try {
            rt.stop();
        } catch (Exception ignored) {
            // best-effort
        }
        log.info("connector stopped: id={} gen={}", id, generation);
        return ControlResult.ACCEPTED;
    }

    public List<Map<String, Object>> status() {
        List<Map<String, Object>> out = new ArrayList<>();
        runtimes.forEach((id, rt) -> {
            Map<String, Object> e = new LinkedHashMap<>();
            e.put("id", id);
            e.put("running", rt.isRunning());
            e.put("source", rt.hasSource());
            if (rt.hasSource()) {
                e.put("sourceCheckpointMode", rt.sourceCheckpointMode().name());
            }
            e.put("sink", rt.hasSink());
            e.put("sourcePublished", rt.getSourcePublishedCount());
            // #5442: operators must be able to alert on events the runtime could not publish and
            // on events it durably dead-lettered, otherwise a stalled/poison source is invisible.
            e.put("sourcePublishFailures", rt.getSourcePublishFailures());
            e.put("sourceQuarantined", rt.getSourceQuarantinedCount());
            e.put("trackedFailingEvents", rt.getTrackedFailingEventCount());
            e.put("sinkProcessed", rt.getSinkProcessedCount());
            out.add(e);
        });
        return out;
    }

    /** Build a {@link ConnectorRuntime} from a def: {@code Class.forName} source/sink + {@code init}. */
    @SuppressWarnings("unchecked")
    private ConnectorRuntime buildRuntime(ConnectorDef def) throws Exception {
        String mode = def.getMode() == null ? "source" : def.getMode();
        boolean isSource = "source".equalsIgnoreCase(mode) || "both".equalsIgnoreCase(mode);
        boolean isSink = "sink".equalsIgnoreCase(mode) || "both".equalsIgnoreCase(mode);

        Properties props = new Properties();
        if (def.getConfig() != null) {
            props.putAll(def.getConfig());
        }

        SourceConnector source = null;
        SinkConnector sink = null;
        if (isSource && def.getClassName() != null) {
            source = (SourceConnector) loadAllowed(def.getClassName(), SourceConnector.class)
                .getDeclaredConstructor().newInstance();
            source.init(props);
        }
        if (isSink) {
            String sinkClass = def.getSinkClass() != null ? def.getSinkClass() : def.getClassName();
            if (sinkClass != null) {
                sink = (SinkConnector) loadAllowed(sinkClass, SinkConnector.class)
                    .getDeclaredConstructor().newInstance();
                sink.init(props);
            }
        }
        if (source == null && sink == null) {
            throw new IllegalArgumentException("no source or sink created for mode=" + mode
                + " sourceClass=" + def.getClassName() + " sinkClass=" + def.getSinkClass());
        }

        String topic = def.getTopic() != null ? def.getTopic() : "default-topic";
        String clientId = def.getClientId() != null ? def.getClientId() : def.getId();
        ConnectorRuntime rt;
        if (source != null && sink != null) {
            rt = new ConnectorRuntime(source, sink, endpoint, topic, clientId, 100, 1000L);
        } else if (source != null) {
            rt = new ConnectorRuntime(source, endpoint, topic);
        } else {
            rt = new ConnectorRuntime(sink, endpoint, clientId, 100, 1000L);
        }
        // #5444: scope the runtime-managed checkpoint by the connector's stable identity, not by
        // the target topic — two connectors publishing into the same topic must not share it.
        rt.setConnectorId(def.getId());
        return rt;
    }

    // ---- static (-D driven, backward compatible) ----

    public ConnectorManager add(String id, ConnectorRuntime runtime) {
        // #5444: statically-registered runtimes get the same identity-scoped checkpoint as
        // dynamically-scheduled ones.
        runtime.setConnectorId(id);
        runtimes.put(id, runtime);
        return this;
    }

    public ConnectorManager add(ConnectorRuntime runtime) {
        return add("static-" + staticIdGen.incrementAndGet(), runtime);
    }

    /** Start all statically-registered runtimes. */
    public void start() {
        runtimes.values().forEach(rt -> {
            try {
                rt.start();
            } catch (Exception e) {
                log.error("failed to start connector runtime", e);
            }
        });
        log.info("connector manager started: {} runtime(s)", runtimes.size());
    }

    /** Stop all runtimes (static + dynamic). */
    public void stop() {
        runtimes.values().forEach(rt -> {
            try {
                rt.stop();
            } catch (Exception e) {
                log.warn("error stopping connector runtime", e);
            }
        });
        log.info("connector manager stopped");
    }

    public int size() {
        return runtimes.size();
    }

    public Collection<ConnectorRuntime> getRuntimes() {
        return runtimes.values();
    }
}
