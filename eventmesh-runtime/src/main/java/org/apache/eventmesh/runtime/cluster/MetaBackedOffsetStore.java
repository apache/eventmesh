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

import org.apache.eventmesh.common.util.ThrottledLog;
import org.apache.eventmesh.runtime.offset.OffsetStore;

import java.util.Map;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.Executors;
import java.util.concurrent.ScheduledExecutorService;
import java.util.concurrent.TimeUnit;

import lombok.extern.slf4j.Slf4j;

/**
 * Two-tier offset store (§13.2.4): a local {@link OffsetStore} (RocksDB) as the fast write path +
 * crash-recovery source, plus an asynchronous remote copy in {@link MetaStore} so a clientId that
 * migrates to another instance resumes from the cluster-wide progress (zero replay).
 *
 * <p>Write path: {@code local.writeOffset} immediately (sub-ms), then mark the key dirty; a
 * background flusher batch-writes dirty keys to Meta every {@code flushIntervalMs} (write
 * off-loading so Meta isn't hammered per-ACK). Read path on takeover: {@code max(local, remote)} —
 * Meta is the cluster-wide truth, local may be ahead if a flush is in flight.</p>
 *
 * <p>When Meta is unavailable the flusher logs and keeps the dirty set; local RocksDB still serves
 * reads/writes, so the runtime degrades to local-only without losing progress (§13.2.9).</p>
 */
/**
 * Two-tier offset store: local RocksDB plus an async remote copy in MetaStore.
 * Reserved for the deferred {@code PARTITION_OWNED_PULL} delivery topology
 * (issue #5309); not wired in the current {@code LOCAL_STICKY_PULL} default.
 * Will be removed once the topology lands.
 */
@Deprecated(forRemoval = true)
@Slf4j
public class MetaBackedOffsetStore implements OffsetStore {

    private static final String META_PREFIX = "/em/offsets/";

    private final OffsetStore local;
    private final MetaStore meta;
    private final long flushIntervalMs;
    private final ScheduledExecutorService flusher;
    private final ConcurrentHashMap<String, Long> dirty = new ConcurrentHashMap<>();
    /** Meta write/read failures repeat every flush cycle while Meta is unreachable. */
    private final ThrottledLog flushFailures = new ThrottledLog();
    private final ThrottledLog readFailures = new ThrottledLog();

    public MetaBackedOffsetStore(OffsetStore local, MetaStore meta, long flushIntervalMs) {
        this.local = local;
        this.meta = meta;
        this.flushIntervalMs = flushIntervalMs;
        this.flusher = Executors.newSingleThreadScheduledExecutor(r -> {
            Thread t = new Thread(r, "em-offset-meta-flush");
            t.setDaemon(true);
            return t;
        });
        this.flusher.scheduleWithFixedDelay(this::flushDirty, flushIntervalMs, flushIntervalMs, TimeUnit.MILLISECONDS);
    }

    @Override
    public long readOffset(String topic, String clientId, int partition) {
        long localOff = local.readOffset(topic, clientId, partition);
        long remoteOff = readRemote(topic, clientId, partition);
        return Math.max(localOff, remoteOff);
    }

    @Override
    public boolean writeOffset(String topic, String clientId, int partition, long offset) {
        boolean persisted = local.writeOffset(topic, clientId, partition, offset);
        if (persisted) {
            dirty.put(metaKey(topic, clientId, partition), offset);
        }
        return persisted;
    }

    @Override
    public Map<String, Long> readAllOffsets(String topic) {
        // Admin view: local is sufficient (it mirrors every write); remote is only ahead for keys
        // this instance never owned, which aren't this instance's business to report.
        return local.readAllOffsets(topic);
    }

    @Override
    public java.util.Set<String> readAllTopics() {
        // Delegate to local — it mirrors every write and is the crash-recovery source.
        return local.readAllTopics();
    }

    @Override
    public void flush() {
        local.flush();
        flushDirty();
    }

    @Override
    public void close() {
        flusher.shutdownNow();
        try {
            flush();
        } catch (Exception e) {
            log.warn("final offset flush to meta failed: {}", e.toString());
        }
        local.close();
    }

    /** Push the dirty offset set to Meta; keys that fail stay dirty for the next cycle. */
    private void flushDirty() {
        if (dirty.isEmpty()) {
            return;
        }
        for (Map.Entry<String, Long> e : dirty.entrySet()) {
            try {
                long flushed = e.getValue();
                meta.put(e.getKey(), Long.toString(flushed));
                // Two-arg remove: only clear the entry when it still holds the value we just
                // flushed. A concurrent writeOffset() between the read above and this point
                // replaces the entry with a newer offset; a one-arg remove would drop that
                // newer value's dirty mark and the offset would never reach Meta again (it
                // would stay at the older value until the next write to the same key).
                dirty.remove(e.getKey(), flushed);
            } catch (Exception ex) {
                // keep dirty — retry next cycle. Meta being down doesn't block local writes,
                // but a persistently failing flush means cluster-wide progress stops advancing,
                // so report it (throttled: it repeats every cycle).
                if (flushFailures.shouldLog()) {
                    log.warn("offset meta flush failed for {} ({} more suppressed): {}",
                        e.getKey(), flushFailures.suppressed(), ex.toString());
                }
            }
        }
    }

    private long readRemote(String topic, String clientId, int partition) {
        try {
            String v = meta.get(metaKey(topic, clientId, partition));
            return v == null ? -1L : Long.parseLong(v);
        } catch (Exception e) {
            if (readFailures.shouldLog()) {
                log.warn("offset meta read failed for {}#{}#{} ({} more suppressed): {}",
                    topic, clientId, partition, readFailures.suppressed(), e.toString());
            }
            return -1L;
        }
    }

    private static String metaKey(String topic, String clientId, int partition) {
        return META_PREFIX + OffsetStore.buildKey(topic, clientId, partition);
    }
}
