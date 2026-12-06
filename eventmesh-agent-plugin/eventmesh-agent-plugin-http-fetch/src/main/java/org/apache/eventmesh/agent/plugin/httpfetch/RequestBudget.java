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

package org.apache.eventmesh.agent.plugin.httpfetch;

import java.util.concurrent.Semaphore;
import java.util.concurrent.atomic.AtomicLong;

/**
 * Global request budget for {@link HttpFetchTool} (issue #5448).
 *
 * <p>Even with a URL allow-list, a model can loop on the tool and turn the agent host into a
 * request amplifier. The budget caps both the number of in-flight requests and the number of
 * requests per rolling one-minute window.</p>
 */
public final class RequestBudget {

    private static final long WINDOW_MS = 60_000L;

    private final Semaphore concurrent;
    private final long maxPerWindow;
    private final AtomicLong windowStart = new AtomicLong(System.currentTimeMillis());
    private final AtomicLong used = new AtomicLong();

    public RequestBudget(int maxConcurrent, long maxPerWindow) {
        this.concurrent = new Semaphore(Math.max(1, maxConcurrent));
        this.maxPerWindow = Math.max(1, maxPerWindow);
    }

    /**
     * Build the budget from system properties:
     * {@code agent.tools.httpfetch.maxConcurrent} (default 4) and
     * {@code agent.tools.httpfetch.maxRequestsPerMinute} (default 60).
     *
     * @return the configured budget
     */
    public static RequestBudget fromSystemProperties() {
        return new RequestBudget(
            Integer.getInteger("agent.tools.httpfetch.maxConcurrent", 4),
            Long.getLong("agent.tools.httpfetch.maxRequestsPerMinute", 60L));
    }

    /**
     * Take one request slot, or fail without consuming anything.
     *
     * @throws SecurityException when the concurrency cap or the per-minute cap is exhausted
     */
    public void acquire() {
        if (!concurrent.tryAcquire()) {
            throw new SecurityException("http-fetch is at its concurrency limit; retry later");
        }
        try {
            long now = System.currentTimeMillis();
            long start = windowStart.get();
            if (now - start >= WINDOW_MS && windowStart.compareAndSet(start, now)) {
                used.set(0);
            }
            if (used.incrementAndGet() > maxPerWindow) {
                used.decrementAndGet();
                throw new SecurityException("http-fetch exhausted its per-minute request budget");
            }
        } catch (RuntimeException e) {
            concurrent.release();
            throw e;
        }
    }

    /** Return the concurrency slot taken by {@link #acquire()}. */
    public void release() {
        concurrent.release();
    }
}
