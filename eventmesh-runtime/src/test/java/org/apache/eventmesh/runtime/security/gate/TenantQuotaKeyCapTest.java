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
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.apache.eventmesh.runtime.security.gate.QuotaManager.Resource;

import org.junit.jupiter.api.Test;

/**
 * #5700: the {@code maxTrackedKeys} cap must only evict keys that hold nothing. Dropping a key
 * that still holds gauge units resets its usage and lets the tenant acquire over its limit again.
 */
class TenantQuotaKeyCapTest {

    @Test
    void keyCapDoesNotEvictLiveUsage() {
        TenantQuotaManager quota = new TenantQuotaManager(1, 10, 100, 10, 60_000, 600_000, 1);
        assertTrue(quota.tryAcquire("tenantA", Resource.CONNECTIONS, 1));

        assertFalse(quota.tryAcquire("tenantB", Resource.CONNECTIONS, 1),
            "a new key must be refused when the cap is full of keys that still hold usage");
        assertEquals(1, quota.currentUsage("tenantA", Resource.CONNECTIONS), "live usage must not be dropped");
        assertEquals(0, quota.currentUsage("tenantB", Resource.CONNECTIONS));
        assertEquals(1, quota.trackedKeys(), "a refused key must not occupy a slot");
    }

    @Test
    void keyCapStillEvictsKeysThatHoldNothing() {
        TenantQuotaManager quota = new TenantQuotaManager(1, 10, 100, 10, 60_000, 600_000, 1);
        assertTrue(quota.tryAcquire("idle", Resource.CONNECTIONS, 1));
        quota.release("idle", Resource.CONNECTIONS, 1);

        assertTrue(quota.tryAcquire("tenantB", Resource.CONNECTIONS, 1),
            "a key that holds nothing may be evicted to admit a new key");
        assertEquals(0, quota.currentUsage("idle", Resource.CONNECTIONS));
        assertEquals(1, quota.currentUsage("tenantB", Resource.CONNECTIONS));
    }

    @Test
    void throughputChargedKeyIsInUseUntilItsWindowRolls() throws Exception {
        TenantQuotaManager quota = new TenantQuotaManager(10, 10, 5, 10, 30L, 600_000, 1);
        assertTrue(quota.tryAcquire("rate-limited", Resource.THROUGHPUT, 5));
        assertFalse(quota.tryAcquire("tenantB", Resource.THROUGHPUT, 1),
            "a key with throughput charged in the current window is still in use");
        assertFalse(quota.tryAcquire("rate-limited", Resource.THROUGHPUT, 1), "the window limit must still hold");

        Thread.sleep(60L);
        assertTrue(quota.tryAcquire("tenantB", Resource.THROUGHPUT, 1),
            "once the throughput window has rolled the key holds nothing and may be evicted");
    }

    @Test
    void existingKeyKeepsAcquiringWhenTheCapIsFull() {
        TenantQuotaManager quota = new TenantQuotaManager(2, 10, 100, 10, 60_000, 600_000, 1);
        assertTrue(quota.tryAcquire("tenantA", Resource.CONNECTIONS, 1));
        assertTrue(quota.tryAcquire("tenantA", Resource.CONNECTIONS, 1),
            "an already tracked key must not be refused because the cap is reached");
        assertEquals(2, quota.currentUsage("tenantA", Resource.CONNECTIONS));
        assertFalse(quota.tryAcquire("tenantA", Resource.CONNECTIONS, 1), "the limit must still hold");
    }
}
