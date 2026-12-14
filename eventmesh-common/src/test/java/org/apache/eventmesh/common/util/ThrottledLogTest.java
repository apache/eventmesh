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

import org.junit.jupiter.api.Test;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertTrue;

class ThrottledLogTest {

    @Test
    void firstOccurrenceAlwaysLogs() {
        ThrottledLog gate = new ThrottledLog(30_000L, 100L, () -> 1_000L);
        assertTrue(gate.shouldLog());
        assertEquals(0L, gate.suppressed());
    }

    @Test
    void suppressesInsideTheWindowAndReportsAfterIt() {
        AtomicLong now = new AtomicLong(1_000L);
        ThrottledLog gate = new ThrottledLog(30_000L, 100L, now::get);

        assertTrue(gate.shouldLog(), "first call logs");
        for (int i = 0; i < 10; i++) {
            assertFalse(gate.shouldLog(), "inside the window: suppressed");
        }
        assertEquals(10L, gate.suppressed());

        now.set(1_000L + 30_000L);
        assertTrue(gate.shouldLog(), "window elapsed: logs again");
        assertEquals(0L, gate.suppressed(), "counter resets when it logs");
    }

    @Test
    void burstThresholdForcesAReportInsideTheWindow() {
        AtomicLong now = new AtomicLong(1_000L);
        ThrottledLog gate = new ThrottledLog(60_000L, 3L, now::get);

        assertTrue(gate.shouldLog());
        assertFalse(gate.shouldLog());
        assertFalse(gate.shouldLog());
        assertFalse(gate.shouldLog());
        assertEquals(3L, gate.suppressed());

        // The burst threshold is reached without the window elapsing.
        assertTrue(gate.shouldLog(), "maxSuppressed reached: reports without waiting for the window");
    }

    @Test
    void nonPositiveWindowLogsEveryCall() {
        ThrottledLog gate = new ThrottledLog(0L, 100L, () -> 1_000L);
        assertTrue(gate.shouldLog());
        assertTrue(gate.shouldLog());
        assertTrue(gate.shouldLog());
    }

    @Test
    void concurrentCallersStayBounded() throws Exception {
        AtomicLong now = new AtomicLong(1_000L);
        ThrottledLog gate = new ThrottledLog(60_000L, 1_000_000L, now::get);
        AtomicLong logged = new AtomicLong();

        Thread[] threads = new Thread[8];
        for (int t = 0; t < threads.length; t++) {
            threads[t] = new Thread(() -> {
                for (int i = 0; i < 500; i++) {
                    if (gate.shouldLog()) {
                        logged.incrementAndGet();
                    }
                }
            });
            threads[t].start();
        }
        for (Thread thread : threads) {
            thread.join(10_000);
        }

        // 4000 calls inside one frozen window: only the very first may pass.
        assertEquals(1L, logged.get(), "the gate must not log more than once per window");
    }
}
