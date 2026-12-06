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

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.apache.eventmesh.runtime.security.FilterChain;
import org.apache.eventmesh.runtime.security.gate.QuotaManager.Resource;

import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;

import org.junit.jupiter.api.Test;

/**
 * Issue #5459: quota accounting must not grow without bound, must not go negative, must release
 * exactly once under concurrency, and must not lose units across a window rollover.
 */
class TenantQuotaManagerAccountingTest {

    private static TenantQuotaManager manager(long maxBacklog, long windowMs, long idleTtlMs, int maxKeys) {
        return new TenantQuotaManager(100, 100, 100, maxBacklog, windowMs, idleTtlMs, maxKeys);
    }

    @Test
    void releaseCannotDriveAGaugeNegative() {
        TenantQuotaManager quota = manager(5, 60_000, 0, 1000);
        assertTrue(quota.tryAcquire("k", Resource.BACKLOG, 1));

        // A double / oversized release must not push the gauge below zero.
        quota.release("k", Resource.BACKLOG, 100);
        quota.release("k", Resource.BACKLOG, 1);

        assertEquals(0, quota.currentUsage("k", Resource.BACKLOG), "the gauge must clamp at zero");
        // A negative gauge would have allowed maxBacklog + |negative| acquisitions.
        for (int i = 0; i < 5; i++) {
            assertTrue(quota.tryAcquire("k", Resource.BACKLOG, 1), "acquisition " + i + " must fit in the limit");
        }
        assertFalse(quota.tryAcquire("k", Resource.BACKLOG, 1), "the limit must still hold");
    }

    @Test
    void nonPositiveUnitsAreRejected() {
        TenantQuotaManager quota = manager(5, 60_000, 0, 1000);
        assertThrows(IllegalArgumentException.class, () -> quota.tryAcquire("k", Resource.BACKLOG, 0));
        assertThrows(IllegalArgumentException.class, () -> quota.tryAcquire("k", Resource.BACKLOG, -1));
        // A negative release must be ignored rather than inflating the gauge.
        quota.release("k", Resource.BACKLOG, -5);
        assertEquals(0, quota.currentUsage("k", Resource.BACKLOG));
    }

    @Test
    void idleKeysAreEvicted() throws Exception {
        TenantQuotaManager quota = manager(100, 60_000, 20L, 1000);
        for (int i = 0; i < 50; i++) {
            quota.tryAcquire("key-" + i, Resource.THROUGHPUT, 1);
            quota.release("key-" + i, Resource.THROUGHPUT, 1);
        }
        assertEquals(50, quota.trackedKeys(), "fresh keys must be tracked");

        Thread.sleep(40L);
        quota.tryAcquire("fresh", Resource.THROUGHPUT, 1);

        assertTrue(quota.trackedKeys() <= 2,
            "idle keys must be evicted, tracked=" + quota.trackedKeys());
    }

    @Test
    void trackedKeysAreCapped() {
        TenantQuotaManager quota = manager(100, 60_000, 0, 10);
        for (int i = 0; i < 500; i++) {
            quota.tryAcquire("key-" + i, Resource.THROUGHPUT, 1);
        }
        assertTrue(quota.trackedKeys() <= 10,
            "the map must be capped so a caller cannot mint unbounded Usage objects, tracked="
                + quota.trackedKeys());
    }

    @Test
    void activeKeysAreNotEvicted() throws Exception {
        TenantQuotaManager quota = manager(100, 60_000, 20L, 1000);
        quota.tryAcquire("busy", Resource.BACKLOG, 3);
        Thread.sleep(40L);
        quota.tryAcquire("other", Resource.THROUGHPUT, 1);

        assertEquals(3, quota.currentUsage("busy", Resource.BACKLOG),
            "a key that still holds gauge units must not be evicted");
    }

    @Test
    void throughputWindowRolloverDoesNotLoseUnits() throws Exception {
        // 1 unit per 60ms window: a reset must not wipe units charged in the new window.
        TenantQuotaManager quota = new TenantQuotaManager(100, 100, 1, 100, 60L, 0, 1000);
        assertTrue(quota.tryAcquire("k", Resource.THROUGHPUT, 1));
        assertFalse(quota.tryAcquire("k", Resource.THROUGHPUT, 1), "the window limit must hold");

        Thread.sleep(80L);
        assertTrue(quota.tryAcquire("k", Resource.THROUGHPUT, 1), "a new window must admit again");
        assertFalse(quota.tryAcquire("k", Resource.THROUGHPUT, 1),
            "the new window must not inherit the old window's units");
    }

    @Test
    void concurrentCloseReleasesExactlyOnce() throws Exception {
        TenantQuotaManager quota = manager(100, 60_000, 0, 1000);
        SecurityGate gate = new SecurityGate(new FilterChain(), quota, AuditSink.disabled());
        RequestContext ctx = RequestContext.builder(RequestContext.Operation.SUBSCRIBE)
            .tenantId("tenantA").topic("t").source("test").build();

        QuotaHandle handle = gate.acquire(ctx, null);
        assertEquals(1, quota.currentUsage("tenantA", Resource.SUBSCRIPTIONS));

        int threads = 8;
        CountDownLatch start = new CountDownLatch(1);
        CountDownLatch done = new CountDownLatch(threads);
        List<Throwable> failures = new ArrayList<>();
        for (int i = 0; i < threads; i++) {
            Thread t = new Thread(() -> {
                try {
                    start.await();
                    handle.close();
                } catch (Throwable e) {
                    synchronized (failures) {
                        failures.add(e);
                    }
                } finally {
                    done.countDown();
                }
            });
            t.start();
        }
        start.countDown();
        assertTrue(done.await(10, TimeUnit.SECONDS), "all closers must finish");
        assertTrue(failures.isEmpty(), "no closer may fail: " + failures);

        assertEquals(0, quota.currentUsage("tenantA", Resource.SUBSCRIPTIONS),
            "a handle closed from many threads must release exactly once");
    }

    @Test
    void gateReleaseIgnoresNonPositiveUnits() {
        TenantQuotaManager quota = manager(100, 60_000, 0, 1000);
        SecurityGate gate = new SecurityGate(new FilterChain(), quota, AuditSink.disabled());
        RequestContext ctx = RequestContext.builder(RequestContext.Operation.SUBSCRIBE)
            .tenantId("tenantA").topic("t").source("test").build();

        try (QuotaHandle handle = gate.acquire(ctx, null)) {
            assertEquals(1, quota.currentUsage("tenantA", Resource.SUBSCRIPTIONS));
            gate.release(ctx, -5);
            gate.release(ctx, 0);
            assertEquals(1, quota.currentUsage("tenantA", Resource.SUBSCRIPTIONS),
                "a non-positive release must not change the gauge");
        }
        assertEquals(0, quota.currentUsage("tenantA", Resource.SUBSCRIPTIONS));
    }
}
