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

package org.apache.eventmesh.architecture.guard;

import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.junit.jupiter.api.Test;

import com.tngtech.archunit.core.domain.JavaClass;
import com.tngtech.archunit.core.domain.JavaClasses;

/**
 * Test class for {@link ArchitectureRules}.
 *
 * <p>Each rule is asserted in FAIL mode: {@code rule.check(classes)}
 * throws {@code AssertionError} listing every violating location, so
 * any architecture violation breaks the build.
 *
 * <p>This module intentionally carries no SLF4J binding, so the
 * earlier WARN mode discarded every violation report (SLF4J falls back
 * to the NOP logger). FAIL mode does not depend on logging at all.
 */
class ArchitectureRulesTest {

    private final JavaClasses classes = ArchitectureRules.loadProductionClasses();

    @Test
    void ruleInternalHidden() {
        ArchitectureRules.ruleInternalHidden.check(classes);
    }

    @Test
    void ruleHttpProtocolHidden() {
        ArchitectureRules.ruleHttpProtocolHidden.check(classes);
    }

    @Test
    void ruleGrpcProtocolHidden() {
        ArchitectureRules.ruleGrpcProtocolHidden.check(classes);
    }

    @Test
    void ruleTcpProtocolHidden() {
        ArchitectureRules.ruleTcpProtocolHidden.check(classes);
    }

    @Test
    void ruleOldUtilsRenamed() {
        ArchitectureRules.ruleOldUtilsRenamed.check(classes);
    }

    @Test
    void ruleRuntimeTcpInternalHidden() {
        ArchitectureRules.ruleRuntimeTcpInternalHidden.check(classes);
    }

    @Test
    void ruleRuntimeEngineIsolatedFromInfra() {
        ArchitectureRules.ruleRuntimeEngineIsolatedFromInfra.check(classes);
    }

    @Test
    void ruleRuntimePushDoesNotImportCodec() {
        ArchitectureRules.ruleRuntimePushDoesNotImportCodec.check(classes);
    }

    @Test
    void ruleRuntimeSubscriptionStateIsolated() {
        ArchitectureRules.ruleRuntimeSubscriptionStateIsolated.check(classes);
    }

    // ---- Runtime package acyclicity (issue #5710) ----

    @Test
    void ruleRuntimePackagesAcyclic_check() {
        ArchitectureRules.ruleRuntimePackagesAcyclic.check(classes);
    }

    @Test
    void ruleRuntimePackagesAcyclic_catches() {
        // Canary: CycleCanaryA (org.apache.eventmesh.runtime.cyclecanarya) and CycleCanaryB
        // (org.apache.eventmesh.runtime.cyclecanaryb) reference each other, closing a two-package
        // cycle. The production import excludes tests, so import the canary packages explicitly.
        JavaClasses canary = new com.tngtech.archunit.core.importer.ClassFileImporter()
                .importPackages("org.apache.eventmesh.runtime.cyclecanarya",
                    "org.apache.eventmesh.runtime.cyclecanaryb");
        AssertionError expected = assertThrows(AssertionError.class,
            () -> ArchitectureRules.ruleRuntimePackagesAcyclic.check(canary));
        assertTrue(expected.getMessage().contains("cyclecanarya"),
            "rule report should name the cyclic slices");
    }

    @Test
    void ruleConnectorPluginsDependOnlyOnSpi() {
        ArchitectureRules.ruleConnectorPluginsDependOnlyOnSpi.check(classes);
    }

    @Test
    void ruleConnectorPluginsDependOnlyOnSpiCatchesViolations() {
        // Canary check: a plugin class that references a runtime-only class must be
        // flagged. We import test classes explicitly (the production loadProductionClasses
        // excludes them) and assert the rule fails with the canary named in the report.
        JavaClasses withTests = new com.tngtech.archunit.core.importer.ClassFileImporter()
                .importPackages("org.apache.eventmesh.connector");
        AssertionError expected = assertThrows(AssertionError.class,
            () -> ArchitectureRules.ruleConnectorPluginsDependOnlyOnSpi.check(withTests));
        assertTrue(expected.getMessage().contains("FakePluginCanary"),
            "rule report should name the violating canary class");
    }
    // ---- Storage plugin boundary (issue #5342 Q7) ----

    @Test
    void ruleStoragePluginsIsolated_check() {
        ArchitectureRules.ruleStoragePluginsIsolated.check(classes);
    }

    @Test
    void ruleStoragePluginsDependOnlyOnApi_check() {
        ArchitectureRules.ruleStoragePluginsDependOnlyOnApi.check(classes);
    }

    // ---- Production HA guardrails (issue #5356) ----

    @Test
    void ruleInMemoryMetaStoreOnlyFromBoot_check() {
        ArchitectureRules.ruleInMemoryMetaStoreOnlyFromBoot.check(classes);
    }

    @Test
    void rulePartitionOwnershipOnlyFromBootAndCluster_check() {
        ArchitectureRules.rulePartitionOwnershipOnlyFromBootAndCluster.check(classes);
    }

    @Test
    void ruleEventMeshFrameImmutable_check() {
        ArchitectureRules.ruleEventMeshFrameImmutable.check(classes);
    }

    @Test
    void ruleQuotaManagerOnlyFromGate_check() {
        ArchitectureRules.ruleQuotaManagerOnlyFromGate.check(classes);
    }

    @Test
    void ruleStoragePluginsIsolated_catches() {
        // Canary: FakeStorageCanary lives in
        // org.apache.eventmesh.storage.fakeplugin.. and reaches into the
        // rocketmq5 plugin's package. The production loadProductionClasses
        // excludes it (DO_NOT_INCLUDE_TESTS); we import the canary package
        // explicitly and assert the rule fails with the canary named in
        // the violation report.
        JavaClasses withCanary = new com.tngtech.archunit.core.importer.ClassFileImporter()
                .importPackages("org.apache.eventmesh.storage.kafka", "org.apache.eventmesh.storage.rocketmq5");
        JavaClass canary = withCanary.stream()
            .filter(javaClass -> javaClass.getName().equals("org.apache.eventmesh.storage.kafka.FakeStorageCanary"))
            .findFirst()
            .orElseThrow();
        assertTrue(canary.getDirectDependenciesFromSelf().stream()
            .anyMatch(dependency -> dependency.getTargetClass().getName()
                .equals("org.apache.eventmesh.storage.rocketmq5.storage.RocketMQ5RemotingStoragePlugin")));
        AssertionError expected = assertThrows(AssertionError.class,
            () -> ArchitectureRules.ruleStoragePluginsIsolated.check(withCanary));
        assertTrue(expected.getMessage().contains("FakeStorageCanary"),
            "rule report should name the violating canary class");
    }
}
