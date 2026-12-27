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

package org.apache.eventmesh.runtime.controlplane;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.lang.reflect.Method;
import java.util.HashSet;
import java.util.List;
import java.util.Set;

import org.junit.jupiter.api.Test;

/**
 * Machine-checks the per-operation consistency declarations and the version value object
 * introduced by issue #5708.
 */
class ControlPlaneContractDeclarationTest {

    private static final List<Class<?>> DOMAINS = List.of(
        MembershipLeaseStore.class,
        AssignmentStore.class,
        SubscriptionRegistry.class,
        TaskLedger.class,
        CheckpointStore.class,
        DeadLetterLedger.class,
        AgentRegistry.class,
        ConfigWatch.class);

    @Test
    void everyFacadeOperationDeclaresItsConsistencyLevel() {
        Set<ConsistencyLevel> used = new HashSet<>();
        for (Class<?> domain : DOMAINS) {
            for (Method method : domain.getDeclaredMethods()) {
                if (method.isSynthetic()) {
                    continue;
                }
                Consistency consistency = method.getAnnotation(Consistency.class);
                String operation = domain.getSimpleName() + "." + method.getName();
                assertNotNull(consistency, operation + " must declare @Consistency");
                ConsistencyLevel expected = expectedLevel(method);
                assertEquals(expected, consistency.value(), operation);
                used.add(consistency.value());
            }
        }
        assertTrue(used.contains(ConsistencyLevel.STRONG_CAS));
        assertTrue(used.contains(ConsistencyLevel.LINEARIZABLE_READ));
        assertTrue(used.contains(ConsistencyLevel.EVENTUAL_READ));
        assertTrue(used.contains(ConsistencyLevel.EVENTUAL_WATCH));
        assertTrue(used.contains(ConsistencyLevel.BEST_EFFORT_CACHE));
        assertTrue(used.contains(ConsistencyLevel.LAST_WRITER_WINS));
    }

    @Test
    void accessorsAndLifecycleHooksAreNotStorageOperations() {
        for (Method method : ControlPlaneStore.class.getDeclaredMethods()) {
            if (method.getName().equals("metaBacked")) {
                continue;
            }
            assertFalse(method.isAnnotationPresent(Consistency.class),
                "domain accessor/lifecycle must not claim a storage consistency level: " + method.getName());
        }
        Method close = ConfigWatch.Registration.class.getDeclaredMethods()[0];
        assertFalse(close.isAnnotationPresent(Consistency.class));
    }

    @Test
    void epochParsesFormatsAndOrdersEpochBeforeGeneration() {
        ControlPlaneEpoch epoch = ControlPlaneEpoch.parse("12:34");
        assertEquals(new ControlPlaneEpoch(12L, 34L), epoch);
        assertEquals("12:34", epoch.toString());
        assertEquals(new ControlPlaneEpoch(12L, 35L), epoch.nextGeneration());
        assertTrue(new ControlPlaneEpoch(13L, 0L).isNewerThan(new ControlPlaneEpoch(12L, Long.MAX_VALUE)));
        assertTrue(new ControlPlaneEpoch(12L, 35L).isNewerThan(epoch));
        assertFalse(epoch.isNewerThan(epoch));
        assertEquals(0, epoch.compareTo(new ControlPlaneEpoch(12L, 34L)));
        assertEquals(ControlPlaneEpoch.ZERO, ControlPlaneEpoch.of(0L));
    }

    @Test
    void epochRejectsNegativeMalformedOverflowAndNullValues() {
        assertThrows(IllegalArgumentException.class, () -> new ControlPlaneEpoch(-1L, 0L));
        assertThrows(IllegalArgumentException.class, () -> new ControlPlaneEpoch(0L, -1L));
        for (String malformed : List.of("", "1", ":1", "1:", "a:1", "1:b", "1:2:3", "-1:0", "0:-1")) {
            assertThrows(IllegalArgumentException.class, () -> ControlPlaneEpoch.parse(malformed),
                "malformed epoch should be rejected: " + malformed);
        }
        assertThrows(IllegalArgumentException.class, () -> ControlPlaneEpoch.parse(null));
        assertThrows(ArithmeticException.class,
            () -> new ControlPlaneEpoch(1L, Long.MAX_VALUE).nextGeneration());
        assertThrows(NullPointerException.class, () -> ControlPlaneRecord.of("value", null));
    }

    private static ConsistencyLevel expectedLevel(Method method) {
        String signature = method.getName() + "/" + method.getParameterCount();
        return switch (signature) {
            case "renew/3", "leave/1", "put/5", "remove/2", "put/2", "register/5", "unregister/1" ->
                ConsistencyLevel.LAST_WRITER_WINS;
            case "lease/1", "assignment/2", "subscription/2", "instanceOf/2", "task/1", "checkpoint/1",
                 "isDeadLettered/1", "deadLetter/1", "agent/1", "value/1" -> ConsistencyLevel.LINEARIZABLE_READ;
            case "leases/0", "liveLeases/2", "assignments/1", "subscriptions/1", "subscriptions/0",
                 "instanceOf/1", "tasksForAgent/2", "tasksForClient/2", "checkpoints/0", "deadLetters/0",
                 "agents/0" -> ConsistencyLevel.EVENTUAL_READ;
            case "compareAndSet/4", "release/3", "create/5", "transition/4", "compareAndSet/3", "record/3",
                 "update/5" -> ConsistencyLevel.STRONG_CAS;
            case "watch/2" -> ConsistencyLevel.EVENTUAL_WATCH;
            case "cachedValue/1" -> ConsistencyLevel.BEST_EFFORT_CACHE;
            default -> throw new AssertionError("Unclassified facade operation: " + signature);
        };
    }
}
