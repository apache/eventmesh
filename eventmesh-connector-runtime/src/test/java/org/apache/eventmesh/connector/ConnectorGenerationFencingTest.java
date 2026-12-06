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

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.junit.jupiter.api.Test;

/**
 * Issue #5382 / #5445 acceptance: the connector-assignment fencing decision — a stale worker's
 * delayed /control/start (generation lower than the high-water mark) is rejected; equal while
 * running is an idempotent re-push; greater supersedes; a stop is fenced by the generation it
 * revokes and leaves a tombstone so delayed older starts stay rejected.
 */
class ConnectorGenerationFencingTest {

    @Test
    void staleGenerationStartIsRejected() {
        ConnectorManager manager = new ConnectorManager(null, null);
        manager.recordRunningGeneration("c1", 2L);
        assertFalse(manager.shouldAcceptStart("c1", 1L),
            "a delayed start from the superseded assignment must be rejected");
        assertTrue(manager.shouldAcceptStart("c1", 2L),
            "an equal generation while running is an idempotent re-push");
        assertTrue(manager.shouldAcceptStart("c1", 5L),
            "a newer generation supersedes the running one");
    }

    @Test
    void noRunningGenerationAcceptsAnything() {
        ConnectorManager manager = new ConnectorManager(null, null);
        assertTrue(manager.shouldAcceptStart("fresh", 0L),
            "a connector nobody has ever seen accepts even a legacy gen-0 start");
    }

    @Test
    void stopKeepsATombstoneSoDelayedStartsStayRejected() {
        // #5445 replaces the old "stop clears the fence" behaviour: after the assignment is
        // revoked, a delayed start carrying that same (or an older) generation must not resurrect
        // it — only a newer generation may.
        ConnectorManager manager = new ConnectorManager(null, null);
        manager.recordRunningGeneration("c1", 3L);
        manager.stopConnector("c1", 3L);

        assertEquals(3L, manager.generationHighWaterForTest("c1"), "the high-water mark survives the stop");
        assertEquals(-1L, manager.runningGenerationForTest("c1"), "nothing is running");
        assertFalse(manager.shouldAcceptStart("c1", 3L), "a delayed start for the revoked assignment");
        assertFalse(manager.shouldAcceptStart("c1", 2L), "an older delayed start");
        assertTrue(manager.shouldAcceptStart("c1", 4L), "a newer generation may start it again");
    }

    @Test
    void staleStopDoesNotKillANewerGeneration() {
        // The delayed stop for gen 1 must not kill the connector this worker now runs at gen 2.
        ConnectorManager manager = new ConnectorManager(null, null);
        manager.recordRunningGeneration("c1", 2L);

        assertFalse(manager.shouldAcceptStop("c1", 1L), "a delayed stop for a superseded generation");
        assertTrue(manager.shouldAcceptStop("c1", 2L), "the stop that revokes the running assignment");
        assertTrue(manager.shouldAcceptStop("c1", 3L), "a stop for a newer assignment also revokes");
        assertTrue(manager.shouldAcceptStop("c1", null), "legacy unfenced stop stays accepted");
    }

    @Test
    void staleStopIsRejectedAndLeavesTheConnectorRunning() {
        ConnectorManager manager = new ConnectorManager(null, null);
        manager.recordRunningGeneration("c1", 2L);

        assertEquals(ConnectorManager.ControlResult.STALE, manager.stopConnector("c1", 1L));
        assertEquals(2L, manager.runningGenerationForTest("c1"), "the newer generation keeps running");
    }

    @Test
    void unfencedLegacyStopStillWorks() {
        ConnectorManager manager = new ConnectorManager(null, null);
        manager.recordRunningGeneration("c1", 5L);

        assertEquals(ConnectorManager.ControlResult.NOT_RUNNING, manager.stopConnector("c1"),
            "no runtime was ever built, so there is nothing to stop");
        assertEquals(5L, manager.generationHighWaterForTest("c1"));
    }
}
