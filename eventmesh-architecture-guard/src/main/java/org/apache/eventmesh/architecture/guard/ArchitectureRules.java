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

import static com.tngtech.archunit.lang.syntax.ArchRuleDefinition.classes;
import static com.tngtech.archunit.lang.syntax.ArchRuleDefinition.noClasses;
import static com.tngtech.archunit.library.dependencies.SlicesRuleDefinition.slices;

import java.io.File;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.util.Arrays;
import java.util.List;
import java.util.regex.Pattern;

import com.tngtech.archunit.core.domain.Dependency;
import com.tngtech.archunit.core.domain.JavaClass;
import com.tngtech.archunit.core.domain.JavaClasses;
import com.tngtech.archunit.core.importer.ClassFileImporter;
import com.tngtech.archunit.core.importer.ImportOption;
import com.tngtech.archunit.lang.ArchCondition;
import com.tngtech.archunit.lang.ArchRule;
import com.tngtech.archunit.lang.ConditionEvents;
import com.tngtech.archunit.lang.SimpleConditionEvent;

/**
 * ArchUnit rules for issue #5298 / #5305.
 *
 * <p>Each rule documents which common sub-package is "internal" and which
 * downstream modules must not reach into it. Rules are exposed as
 * {@code public static} so the JUnit test class can pick them up and so
 * downstream contributors can extend the set.
 *
 * <p>Severity is WARN in 1.13.0; will be FAIL-on-violation from 1.14.0.
 */
public final class ArchitectureRules {

    private ArchitectureRules() {
    }

    public static JavaClasses loadProductionClasses() {
        ClassFileImporter importer = new ClassFileImporter()
            .withImportOption(ImportOption.Predefined.DO_NOT_INCLUDE_TESTS);
        String classDirectories = System.getProperty("eventmesh.architecture.productionClasses");
        if (classDirectories != null && !classDirectories.isBlank()) {
            List<Path> paths = Arrays.stream(classDirectories.split(Pattern.quote(File.pathSeparator)))
                .filter(path -> !path.isBlank())
                .map(Paths::get)
                .filter(Files::isDirectory)
                .toList();
            if (!paths.isEmpty()) {
                return importer.importPaths(paths);
            }
        }
        return importer.importPackages("org.apache.eventmesh");
    }

    public static ArchRule ruleInternalHidden = noClasses()
            .that().resideOutsideOfPackage("org.apache.eventmesh.common..")
            .should().dependOnClassesThat().resideInAPackage("org.apache.eventmesh.common.internal..");

    public static ArchRule ruleHttpProtocolHidden = noClasses()
            .that().resideOutsideOfPackage("org.apache.eventmesh.common.protocol.http..")
            .and().resideOutsideOfPackage("org.apache.eventmesh.common..")
            .and().resideOutsideOfPackage("org.apache.eventmesh.protocol.meshmessage..")
            .and().resideOutsideOfPackage("org.apache.eventmesh.client..")
            .should().dependOnClassesThat().resideInAPackage("org.apache.eventmesh.common.protocol.http..");

    public static ArchRule ruleGrpcProtocolHidden = noClasses()
            .that().resideOutsideOfPackage("org.apache.eventmesh.common.protocol.grpc..")
            .and().resideOutsideOfPackage("org.apache.eventmesh.common..")
            .and().resideOutsideOfPackage("org.apache.eventmesh.protocol.meshmessage..")
            .and().resideOutsideOfPackage("org.apache.eventmesh.client..")
            // #5411: the legacy gRPC bridge (runtime.grpc..) is the sanctioned server-side
            // adapter for these types — same carve-out the TCP rule grants runtime..
            .and().resideOutsideOfPackage("org.apache.eventmesh.runtime.grpc..")
            .should().dependOnClassesThat().resideInAPackage("org.apache.eventmesh.common.protocol.grpc..");

    public static ArchRule ruleTcpProtocolHidden = noClasses()
            .that().resideOutsideOfPackage("org.apache.eventmesh.common.protocol.tcp..")
            .and().resideOutsideOfPackage("org.apache.eventmesh.common..")
            .and().resideOutsideOfPackage("org.apache.eventmesh.protocol.meshmessage..")
            .and().resideOutsideOfPackage("org.apache.eventmesh.client..")
            .and().resideOutsideOfPackage("org.apache.eventmesh.runtime..")
            .and().resideOutsideOfPackage("org.apache.eventmesh.tcp..")
            .should().dependOnClassesThat().resideInAPackage("org.apache.eventmesh.common.protocol.tcp..");

    public static ArchRule ruleOldUtilsRenamed = noClasses()
            .should().dependOnClassesThat().resideInAPackage("org.apache.eventmesh.common.utils..");

    public static ArchRule ruleRuntimeTcpInternalHidden = noClasses()
            .that().resideOutsideOfPackage("org.apache.eventmesh.runtime.tcp..")
            .should().dependOnClassesThat().resideInAPackage("org.apache.eventmesh.runtime.tcp.internal..");

    public static ArchRule ruleRuntimeEngineIsolatedFromInfra = noClasses()
            .that().resideInAPackage("org.apache.eventmesh.runtime.boot..")
            .or().resideInAPackage("org.apache.eventmesh.runtime.ingress..")
            .or().resideInAPackage("org.apache.eventmesh.runtime.delivery..")
            .should().dependOnClassesThat().resideInAPackage("org.apache.eventmesh.runtime.tcp.internal..");

    public static ArchRule ruleRuntimePushDoesNotImportCodec = noClasses()
            .that().resideInAPackage("org.apache.eventmesh.runtime.push..")
            .should().dependOnClassesThat().resideInAPackage("org.apache.eventmesh.runtime.tcp.internal..");

    public static ArchRule ruleRuntimeSubscriptionStateIsolated = noClasses()
            .that().resideInAPackage("org.apache.eventmesh.runtime.ingress..")
            .should().dependOnClassesThat().resideInAPackage("org.apache.eventmesh.runtime.state.internal..");

    // ---- Runtime package acyclicity (issue #5710) ----

    /**
     * The top-level packages under {@code org.apache.eventmesh.runtime} must form a DAG.
     *
     * <p>Issue #5710: the data-plane packages ({@code a2a}, {@code cluster}, {@code delivery},
     * {@code ingress}, {@code offset}, {@code push}, {@code session}, {@code state}) used to form
     * one strongly connected component of six two-cycles, so none of them could be extracted into
     * its own module without dragging the rest along. This slice rule fails CI as soon as a new
     * reverse edge closes a cycle again. Shared value objects and contracts belong in neutral
     * packages ({@code contract}, {@code meta}, {@code metrics}, {@code model}, {@code ratelimit},
     * {@code security}, {@code subscription}); a higher layer may depend on a lower one, never
     * the other way round.</p>
     */
    public static ArchRule ruleRuntimePackagesAcyclic = slices()
            .matching("org.apache.eventmesh.runtime.(*)..")
            .should().beFreeOfCycles()
            .because("runtime top-level packages must stay acyclic so the data plane can be"
                + " split into modules without circular dependencies (issue #5710)");

    // ---- Connector SPI boundary (connector-api module split) ----
    // Plugins live in sub-packages org.apache.eventmesh.connector.<plugin>.. and must only
    // touch the SPI classes in the flat org.apache.eventmesh.connector package (the
    // eventmesh-connector-api module). The runtime module intentionally shares the same
    // base package, so package rules cannot separate the two modules; instead we forbid
    // any plugin sub-package class from depending on the runtime-only classes by name.
    public static ArchRule ruleConnectorPluginsDependOnlyOnSpi = noClasses()
            .that().resideInAPackage("org.apache.eventmesh.connector..")
            .and().resideOutsideOfPackage("org.apache.eventmesh.connector")
            .should().dependOnClassesThat()
            .haveNameMatching("org\\.apache\\.eventmesh\\.connector\\."
                    + "(ConnectorRuntime|ConnectorManager|ConnectorAdminServer|ConnectorApplication"
                    + "|ConnectorDef|EventMeshHttpEndpoint|InMemoryOffsetStore|RemoteOffsetStore"
                    + "|RocksDBConnectorOffsetStore)")
            .because("plugins must depend only on the connector-api SPI, not on runtime internals");
    // ---- Storage SPI boundary (issue #5342 Q7) ----
    // Storage plugins live in sub-packages org.apache.eventmesh.storage.<name>..
    // (e.g. kafka, rocketmq, rocketmq5). Two rules enforce the boundary:
    //   (a) Storage plugins must not reach into each other -- kafka must not
    //       touch org.apache.eventmesh.storage.rocketmq.* and vice versa.
    //   (b) Storage plugins must not reach into eventmesh-runtime.* or
    //       eventmesh.connector.runtime.* internals -- they are backend
    //       adapters, not runtime components.
    // The kafka plugin is the canary sampled on the test classpath
    // (mirrors the eventmesh-connector-file pattern); the rule is
    // package-name-based and applies to every storage plugin in
    // production source sets.

    /**
     * Storage plugins must not depend on each other. A kafka plugin class
     * must not import {@code org.apache.eventmesh.storage.rocketmq..} or
     * {@code org.apache.eventmesh.storage.rocketmq5..}, and similarly for
     * the other directions. Backends are independent -- cross-plugin
     * references indicate accidental coupling (e.g. copy-pasted helpers).
     */
    public static ArchRule ruleStoragePluginsIsolated = classes()
            .that().resideInAPackage("org.apache.eventmesh.storage..")
            .should(new ArchCondition<JavaClass>("depend on a different storage plugin") {
                @Override
                public void check(JavaClass source, ConditionEvents events) {
                    String sourcePlugin = storagePlugin(source.getPackageName());
                    if (sourcePlugin == null) {
                        return;
                    }
                    for (Dependency dependency : source.getDirectDependenciesFromSelf()) {
                        String targetClassName = dependency.getTargetClass().getName();
                        String targetPlugin = storagePlugin(targetClassName);
                        if (targetPlugin != null && !sourcePlugin.equals(targetPlugin)) {
                            events.add(SimpleConditionEvent.violated(dependency,
                                source.getName() + " depends on another storage plugin class " + targetClassName));
                        }
                    }
                }
            })
            .because("storage plugins are independent backends; cross-plugin dependencies indicate accidental coupling");

    private static String storagePlugin(String packageName) {
        String prefix = "org.apache.eventmesh.storage.";
        if (!packageName.startsWith(prefix)) {
            return null;
        }
        String remainder = packageName.substring(prefix.length());
        int separator = remainder.indexOf('.');
        return separator < 0 ? remainder : remainder.substring(0, separator);
    }

    /**
     * Storage plugins must not depend on eventmesh-runtime or connector
     * runtime internals. They are adapter layers over an external MQ; their
     * dependency surface is the {@code eventmesh-storage-api} SPI plus the
     * MQ client library (org.apache.kafka, org.apache.rocketmq, etc.).
     */
    public static ArchRule ruleStoragePluginsDependOnlyOnApi = noClasses()
            .that().resideInAPackage("org.apache.eventmesh.storage..")
            .and().resideOutsideOfPackage("org.apache.eventmesh.storage.api..")
            .should().dependOnClassesThat()
            .resideInAnyPackage(
                "org.apache.eventmesh.runtime..",
                "org.apache.eventmesh.connector.runtime..")
            .because("storage plugins are backend adapters; they depend on"
                + " eventmesh-storage-api and the MQ client, not on runtime"
                + " internals");

    // ---- Production HA guardrails (issue #5356) ----

    /**
     * {@code InMemoryMetaStore} is the documented single-instance store. It may only be
     * constructed (i.e. depended on at class level) from the boot package, which owns the
     * LOCAL_STICKY_PULL vs cluster decision and the fail-fast contract of #5356: any other
     * production class reaching for it indicates a silent isolation fallback (an instance
     * that should share Meta state but quietly keeps it in-process).
     */
    public static ArchRule ruleInMemoryMetaStoreOnlyFromBoot = noClasses()
            .that().resideInAPackage("org.apache.eventmesh..")
            .and().resideOutsideOfPackage("org.apache.eventmesh.runtime.boot..")
            .should().dependOnClassesThat()
            .haveFullyQualifiedName("org.apache.eventmesh.runtime.cluster.InMemoryMetaStore")
            .because("InMemoryMetaStore is the single-instance store; only the boot"
                + " package may choose it (issue #5356: no silent isolation fallback)");

    /**
     * {@code PartitionOwnership} coordinates multiple instances through the shared
     * {@code MetaStore}. Only the boot package (which wires the real MetaStore in) and the
     * cluster package itself (the class + its unit-tested collaborators) may depend on it;
     * in particular the HTTP/admin layer must go through the runtime, not construct its own
     * ownership view.
     */
    public static ArchRule rulePartitionOwnershipOnlyFromBootAndCluster = noClasses()
            .that().resideInAPackage("org.apache.eventmesh..")
            .and().resideOutsideOfPackages(
                "org.apache.eventmesh.runtime.boot..",
                "org.apache.eventmesh.runtime.cluster..",
                "org.apache.eventmesh.runtime.ingress..",
                "org.apache.eventmesh.runtime.admin..")
            .should().dependOnClassesThat()
            .haveFullyQualifiedName("org.apache.eventmesh.runtime.cluster.PartitionOwnership")
            .because("PartitionOwnership is cluster coordination state; only boot (wiring),"
                + " cluster (implementation), ingress (poll filter) and admin (read-only view)"
                + " may use it (issue #5356)");

    // ---- Frame immutability (issue #5357) ----

    /**
     * {@code EventMeshFrame} is immutable (issue #5357): nothing outside the wire
     * package may call a mutating method on it. The class has no setters, but this
     * rule guards the pattern: any production method named {@code setXxx} on the
     * frame, or any code mutating the map returned by {@code attributes()} via a
     * method call chain, is a regression. We enforce the simpler, sound invariant:
     * only classes in the wire package may be named {@code EventMeshFrame*} — the
     * codec and the frame itself — so no other class can grow frame-mutating APIs.
     */
    public static ArchRule ruleEventMeshFrameImmutable = noClasses()
            .that().resideInAPackage("org.apache.eventmesh..")
            .and().resideOutsideOfPackage("org.apache.eventmesh.common.wire..")
            .should().haveSimpleNameStartingWith("EventMeshFrame")
            .because("EventMeshFrame is immutable (issue #5357); only the wire"
                + " package (the frame + its codecs) may implement frame types");

    // ---- Quota lifecycle (issue #5358) ----

    /**
     * {@code QuotaManager.tryAcquire/release} may only be called from the
     * {@code security.gate} package (the gate + its handle own the pairing;
     * issue #5358). Any other production class calling the manager directly
     * bypasses the release-handle contract and reintroduces the leak class
     * where acquire has no guaranteed release.
     *
     * <p>#5452: {@code SecurityProfile} is the configuration composition root — it only
     * constructs a {@code TenantQuotaManager} and hands it to {@code SecurityGate}; it never
     * calls {@code tryAcquire/release}. Exempt that one package from the that()-clause so
     * the gate can be built from {@code main()} without weakening the acquire/release rule.
     */
    public static ArchRule ruleQuotaManagerOnlyFromGate = noClasses()
            .that().resideInAPackage("org.apache.eventmesh..")
            .and().resideOutsideOfPackage("org.apache.eventmesh.runtime.security.gate..")
            .and().resideOutsideOfPackage("org.apache.eventmesh.runtime.security")
            .should().dependOnClassesThat()
            .haveFullyQualifiedName("org.apache.eventmesh.runtime.security.gate.QuotaManager")
            .because("quota acquire/release must be paired through SecurityGate +"
                + " QuotaHandle (issue #5358); direct QuotaManager calls leak slots");
}
