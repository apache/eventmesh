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

import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.apache.eventmesh.runtime.boot.EventMeshApplication;

import java.net.URISyntaxException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.util.List;

import org.junit.jupiter.api.Test;

/**
 * Guards the cluster topology documentation against drifting from the boot path (issue #5709).
 *
 * <p>{@link EventMeshApplication#enableCluster} wires {@link PartitionOwnership} and
 * {@link ClusterCoordinator} (with {@link HttpForwarder}) unconditionally and forces
 * {@code PARTITION_OWNED_PULL}; the opt-in {@link MetaBackedOffsetStore} is constructed when
 * {@code eventmesh.offset.meta=true}. These classes are live, so they must not be marked
 * {@code @Deprecated(forRemoval = true)} and neither their javadoc nor the boot comments may
 * claim that ownership or cross-instance forwarding is not wired / has been removed — a future
 * cleanup driven by the deprecation markers would otherwise delete the live path.</p>
 */
class ClusterTopologyWiringConsistencyTest {

    private static final List<String> LIVE_CLASSES = List.of(
        "cluster/PartitionOwnership.java",
        "cluster/ClusterCoordinator.java",
        "cluster/MetaBackedOffsetStore.java");

    /** Claims that contradict the boot wiring: forwarding and ownership are live. */
    private static final List<String> STALE_CLAIMS = List.of(
        "no cross-instance forwarding",
        "is REMOVED in",
        "not wired in the current",
        "Will be removed once the topology lands");

    @Test
    void wiredOwnershipAndForwardingClassesAreNotDeprecatedForRemoval() {
        for (Class<?> type : List.of(PartitionOwnership.class, ClusterCoordinator.class, MetaBackedOffsetStore.class)) {
            Deprecated deprecated = type.getAnnotation(Deprecated.class);
            assertNull(deprecated, type.getSimpleName()
                + " is wired by EventMeshApplication.configureCluster and must not be marked @Deprecated(forRemoval = true)");
        }
    }

    @Test
    void bootSourceStillWiresTheLivePathAndMakesNoRemovalClaim() throws Exception {
        Path sourceRoot = mainSourceRoot();
        String boot = Files.readString(sourceRoot.resolve("org/apache/eventmesh/runtime/boot/EventMeshApplication.java"));
        assertTrue(boot.contains("withPartitionOwnership("), "configureCluster must still wire PartitionOwnership");
        assertTrue(boot.contains("withCluster(coordinator)"), "configureCluster must still wire ClusterCoordinator");
        assertTrue(boot.contains("PARTITION_OWNED_PULL"), "cluster mode must still select PARTITION_OWNED_PULL");
        assertTrue(boot.contains("new org.apache.eventmesh.runtime.cluster.MetaBackedOffsetStore("),
            "the opt-in meta offset tier must still be constructed");
        for (String stale : STALE_CLAIMS) {
            assertFalse(boot.contains(stale), "EventMeshApplication still claims: " + stale);
        }
    }

    @Test
    void liveClassJavadocDoesNotClaimTheClassIsDormant() throws Exception {
        Path sourceRoot = mainSourceRoot();
        for (String type : LIVE_CLASSES) {
            String source = Files.readString(sourceRoot.resolve("org/apache/eventmesh/runtime/" + type));
            for (String stale : STALE_CLAIMS) {
                assertFalse(source.contains(stale), type + " still claims: " + stale);
            }
            assertFalse(source.contains("@Deprecated"), type + " must not be marked @Deprecated");
        }
    }

    /**
     * Resolve {@code eventmesh-runtime/src/main/java} from the location of the compiled classes
     * ({@code <module>/build/classes/java/main}), so the test does not depend on the process cwd.
     */
    private static Path mainSourceRoot() throws URISyntaxException {
        Path classes = Paths.get(EventMeshApplication.class.getProtectionDomain().getCodeSource().getLocation().toURI());
        Path module = classes.getParent().getParent().getParent().getParent();
        return module.resolve("src/main/java");
    }
}
