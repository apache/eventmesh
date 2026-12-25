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

package org.apache.eventmesh.runtime.security.gate;

import org.apache.eventmesh.runtime.security.gate.QuotaManager.Resource;

import java.util.Iterator;
import java.util.Map;
import java.util.Objects;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.atomic.AtomicLong;

/**
 * In-memory per-tenant quota tracker (issue #5304 default implementation). Limits are uniform
 * across tenants and set once at construction; per-tenant overrides are a Meta-backed follow-up
 * (the constructor signature intentionally leaves room).
 *
 * <p>THROUGHPUT uses a fixed window ({@code windowMs}); counters reset lazily on the next
 * acquire after the window rolls. CONNECTIONS / SUBSCRIPTIONS / BACKLOG are gauge-style —
 * acquire/release must be paired or the usage leaks.</p>
 *
 * <h2>Accounting guarantees (issue #5459)</h2>
 * <ul>
 *   <li><b>No unbounded key growth.</b> Entries idle for {@code idleTtlMs} (default 10 minutes)
 *       are evicted, and the map is capped at {@code maxTrackedKeys} (default 100000); a caller
 *       cannot mint an unbounded number of {@code Usage} objects by varying its
 *       {@code clientId}.</li>
 *   <li><b>No negative gauges.</b> {@link #release} clamps at zero and never releases more than
 *       the key currently holds, so a double or oversized release cannot inflate the effective
 *       limit.</li>
 *   <li><b>Atomic window rollover.</b> The reset and the increment happen under the same lock,
 *       so units charged in the new window cannot be wiped by a late reset.</li>
 * </ul>
 *
 * <p>Thread-safe.</p>
 */
public final class TenantQuotaManager implements QuotaManager {

    /** Default idle time after which a key's accounting is dropped. */
    public static final long DEFAULT_IDLE_TTL_MS = 10 * 60 * 1000L;
    /** Default cap on tracked keys. */
    public static final int DEFAULT_MAX_TRACKED_KEYS = 100_000;

    private final long maxConnections;
    private final long maxSubscriptions;
    private final long maxThroughputPerWindow;
    private final long maxBacklog;
    private final long windowMs;
    private final long idleTtlMs;
    private final int maxTrackedKeys;

    private final ConcurrentHashMap<String, Usage> usage = new ConcurrentHashMap<>();

    private static final class Usage {

        final AtomicLong connections = new AtomicLong();
        final AtomicLong subscriptions = new AtomicLong();
        final AtomicLong backlog = new AtomicLong();
        final AtomicLong throughput = new AtomicLong();
        volatile long windowStart = System.currentTimeMillis();
        volatile long lastTouched = System.currentTimeMillis();

        synchronized void rollWindow(long windowMs, long now) {
            if (now - windowStart >= windowMs) {
                throughput.set(0);
                windowStart = now;
            }
        }

        boolean isIdle(long cutoff) {
            return lastTouched < cutoff
                && connections.get() == 0
                && subscriptions.get() == 0
                && backlog.get() == 0;
        }

        /**
         * True when this key holds no quota at all: no gauge units and no throughput charged in
         * the current window (#5700). Only such keys may be evicted by the key cap.
         */
        boolean holdsNothing(long windowMs, long now) {
            return connections.get() == 0
                && subscriptions.get() == 0
                && backlog.get() == 0
                && (throughput.get() == 0 || now - windowStart >= windowMs);
        }
    }

    public TenantQuotaManager(long maxConnections, long maxSubscriptions,
                              long maxThroughputPerWindow, long maxBacklog, long windowMs) {
        this(maxConnections, maxSubscriptions, maxThroughputPerWindow, maxBacklog, windowMs,
            DEFAULT_IDLE_TTL_MS, DEFAULT_MAX_TRACKED_KEYS);
    }

    public TenantQuotaManager(long maxConnections, long maxSubscriptions,
                              long maxThroughputPerWindow, long maxBacklog, long windowMs,
                              long idleTtlMs, int maxTrackedKeys) {
        this.maxConnections = maxConnections;
        this.maxSubscriptions = maxSubscriptions;
        this.maxThroughputPerWindow = maxThroughputPerWindow;
        this.maxBacklog = maxBacklog;
        this.windowMs = windowMs;
        this.idleTtlMs = idleTtlMs;
        this.maxTrackedKeys = Math.max(1, maxTrackedKeys);
    }

    @Override
    public boolean tryAcquire(String quotaKey, Resource resource, long units) {
        Objects.requireNonNull(quotaKey, "quotaKey");
        if (units <= 0) {
            throw new IllegalArgumentException("units must be positive, got " + units);
        }
        long now = System.currentTimeMillis();
        evictIdleKeys(now);
        Usage u = usage.get(quotaKey);
        boolean fresh = false;
        if (u == null) {
            Usage created = new Usage();
            Usage raced = usage.putIfAbsent(quotaKey, created);
            if (raced == null) {
                u = created;
                fresh = true;
            } else {
                u = raced;
            }
        }
        if (fresh && !enforceKeyCap(quotaKey, now)) {
            // #5700: every tracked key still holds usage; refuse the new key instead of wiping
            // live accounting.
            usage.remove(quotaKey, u);
            return false;
        }
        u.lastTouched = now;
        switch (resource) {
            case CONNECTIONS:
                return u.connections.addAndGet(units) <= maxConnections
                    || rollback(u.connections, units);
            case SUBSCRIPTIONS:
                return u.subscriptions.addAndGet(units) <= maxSubscriptions
                    || rollback(u.subscriptions, units);
            case BACKLOG:
                long backlog = u.backlog.addAndGet(units);
                if (backlog > maxBacklog) {
                    u.backlog.addAndGet(-units);
                    return false;
                }
                return true;
            case THROUGHPUT:
            default:
                // #5459: reset and increment under the same lock, so a late window reset cannot
                // wipe units already charged in the new window.
                synchronized (u) {
                    u.rollWindow(windowMs, now);
                    long used = u.throughput.addAndGet(units);
                    if (used > maxThroughputPerWindow) {
                        u.throughput.addAndGet(-units);
                        return false;
                    }
                    return true;
                }
        }
    }

    private static boolean rollback(AtomicLong counter, long units) {
        counter.addAndGet(-units);
        return false;
    }

    @Override
    public void release(String quotaKey, Resource resource, long units) {
        if (quotaKey == null || units <= 0) {
            // #5459: a non-positive release would inflate the effective limit.
            return;
        }
        Usage u = usage.get(quotaKey);
        if (u == null) {
            return;
        }
        u.lastTouched = System.currentTimeMillis();
        switch (resource) {
            case CONNECTIONS:
                clampRelease(u.connections, units);
                break;
            case SUBSCRIPTIONS:
                clampRelease(u.subscriptions, units);
                break;
            case BACKLOG:
                clampRelease(u.backlog, units);
                break;
            case THROUGHPUT:
            default:
                // window-based; self-expiring, no explicit release
                break;
        }
    }

    /**
     * Subtract at most what the counter currently holds, so a double or oversized release can
     * never drive the gauge negative (#5459). A negative gauge would let the key acquire
     * {@code max + |negative|} units afterwards.
     */
    private static void clampRelease(AtomicLong counter, long units) {
        while (true) {
            long current = counter.get();
            if (current <= 0) {
                return;
            }
            long next = Math.max(0L, current - units);
            if (counter.compareAndSet(current, next)) {
                return;
            }
        }
    }

    /** Drop accounting for keys that hold nothing and have been idle past the TTL (#5459). */
    private void evictIdleKeys(long now) {
        if (idleTtlMs <= 0) {
            return;
        }
        long cutoff = now - idleTtlMs;
        Iterator<Map.Entry<String, Usage>> it = usage.entrySet().iterator();
        while (it.hasNext()) {
            Map.Entry<String, Usage> entry = it.next();
            if (entry.getValue().isIdle(cutoff)) {
                it.remove();
            }
        }
    }

    /**
     * Hard cap: a caller that keeps minting fresh keys must not grow the map without bound.
     * Only keys that hold nothing are evicted (#5700); the key currently being accounted for is
     * never the one evicted. Returns {@code false} when the map is still over the cap because
     * every other key holds usage — the caller must then refuse the new key.
     */
    private boolean enforceKeyCap(String keep, long now) {
        while (usage.size() > maxTrackedKeys) {
            Iterator<Map.Entry<String, Usage>> cap = usage.entrySet().iterator();
            boolean removed = false;
            while (cap.hasNext()) {
                Map.Entry<String, Usage> entry = cap.next();
                if (!entry.getKey().equals(keep) && entry.getValue().holdsNothing(windowMs, now)) {
                    cap.remove();
                    removed = true;
                    break;
                }
            }
            if (!removed) {
                return false;
            }
        }
        return true;
    }

    /** Current usage snapshot (metrics / tests). */
    public long currentUsage(String quotaKey, Resource resource) {
        Usage u = usage.get(quotaKey);
        if (u == null) {
            return 0;
        }
        switch (resource) {
            case CONNECTIONS:
                return u.connections.get();
            case SUBSCRIPTIONS:
                return u.subscriptions.get();
            case BACKLOG:
                return u.backlog.get();
            case THROUGHPUT:
            default:
                return u.throughput.get();
        }
    }

    /** Drop all accounting for a key (tenant removed). */
    public void remove(String quotaKey) {
        usage.remove(quotaKey);
    }

    /** Visible for tests: expose the underlying map size. */
    int trackedKeys() {
        return usage.size();
    }

    /** Visible for tests. */
    Map<String, Usage> usageMap() {
        return usage;
    }
}
