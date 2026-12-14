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

package org.apache.eventmesh.common.util;

import java.util.concurrent.atomic.AtomicLong;
import java.util.function.LongSupplier;

/**
 * Rate-limited log gate for failures that repeat on a hot path.
 *
 * <p>Cluster and scheduling loops retry on a fixed interval, so a dependency that stays down
 * produces one failure per cycle per key. Logging every one at warn floods the log with
 * thousands of identical lines; logging at debug hides a persistent outage entirely. This gate
 * logs the first occurrence immediately, then stays quiet until either the window elapses or
 * the suppressed count reaches a threshold, and reports how many it suppressed.</p>
 *
 * <p>Usage — one instance per distinct failure site (not per key), so unrelated keys share the
 * window:</p>
 *
 * <pre>{@code
 * private static final ThrottledLog META_READ = new ThrottledLog();
 *
 * try {
 *     rec = metaStore.get(key);
 * } catch (Exception e) {
 *     if (META_READ.shouldLog()) {
 *         log.warn("assignment read failed for {} ({} suppressed): {}", key, META_READ.suppressed(), e.toString());
 *     }
 * }
 * }</pre>
 *
 * <p>Thread-safe: the counters are atomic, so concurrent callers cannot lose counts. A
 * concurrent call may log slightly more or fewer times than a serialized one; the gate bounds
 * volume, it does not count exactly.</p>
 */
public final class ThrottledLog {

    /** Default window: long enough that a sustained outage does not dominate the log. */
    public static final long DEFAULT_WINDOW_MS = 30_000L;

    /** Default burst: how many occurrences may pass before the window forces a report. */
    public static final long DEFAULT_MAX_SUPPRESSED = 100L;

    private final long windowMs;
    private final long maxSuppressed;
    private final LongSupplier clock;
    private final AtomicLong lastLogAt = new AtomicLong(Long.MIN_VALUE);
    private final AtomicLong suppressed = new AtomicLong();

    public ThrottledLog() {
        this(DEFAULT_WINDOW_MS, DEFAULT_MAX_SUPPRESSED, System::currentTimeMillis);
    }

    public ThrottledLog(long windowMs, long maxSuppressed) {
        this(windowMs, maxSuppressed, System::currentTimeMillis);
    }

    /**
     * @param windowMs      minimum spacing between reports; {@code <= 0} logs every call
     * @param maxSuppressed report once this many occurrences were suppressed, even inside the window
     * @param clock         time source; injectable for tests
     */
    public ThrottledLog(long windowMs, long maxSuppressed, LongSupplier clock) {
        this.windowMs = windowMs;
        this.maxSuppressed = maxSuppressed;
        this.clock = clock;
    }

    /**
     * @return whether the caller should log now; when true the suppressed counter resets
     */
    public boolean shouldLog() {
        long now = clock.getAsLong();
        long previous = lastLogAt.get();
        boolean windowElapsed = windowMs <= 0 || previous == Long.MIN_VALUE || now - previous >= windowMs;
        boolean burstReached = maxSuppressed > 0 && suppressed.get() >= maxSuppressed;
        if (!windowElapsed && !burstReached) {
            suppressed.incrementAndGet();
            return false;
        }
        if (lastLogAt.compareAndSet(previous, now)) {
            suppressed.set(0);
            return true;
        }
        // Another thread won the race and is logging this window; stay quiet.
        suppressed.incrementAndGet();
        return false;
    }

    /**
     * @return how many occurrences were suppressed since the last report — read BEFORE
     *         {@link #shouldLog()} returns true, because that call resets the counter
     */
    public long suppressed() {
        return suppressed.get();
    }
}
