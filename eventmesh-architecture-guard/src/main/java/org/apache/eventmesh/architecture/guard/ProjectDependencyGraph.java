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

import java.util.ArrayList;
import java.util.Collection;
import java.util.Collections;
import java.util.LinkedHashSet;
import java.util.List;
import java.util.Map;
import java.util.Set;

/**
 * Validates direct project dependencies without loading the analyzed modules.
 */
public final class ProjectDependencyGraph {

    private static final String COMMON = ":eventmesh-common";
    private static final String SPI = ":eventmesh-spi";
    private static final String CONNECTOR_API = ":eventmesh-connector-plugin:eventmesh-connector-api";
    private static final String CONNECTOR_RUNTIME = ":eventmesh-connector-runtime";
    private static final String STORAGE_API = ":eventmesh-storage-plugin:eventmesh-storage-api";
    private static final String PROTOCOL_API = ":eventmesh-protocol-plugin:eventmesh-protocol-api";
    private static final String JAVA_SDK = ":eventmesh-sdks:eventmesh-sdk-java";
    private static final String AGENT_RUNTIME = ":eventmesh-agent-runtime";
    private static final String RUNTIME = ":eventmesh-runtime";
    private static final String ARCHITECTURE_GUARD = ":eventmesh-architecture-guard";
    private static final String EXAMPLES = ":eventmesh-examples";

    private static final Map<String, Set<String>> MODULE_ALLOWLISTS = Map.ofEntries(
        Map.entry(ARCHITECTURE_GUARD, Set.of()),
        Map.entry(COMMON, Set.of()),
        Map.entry(SPI, Set.of(COMMON)),
        Map.entry(CONNECTOR_API, Set.of()),
        Map.entry(STORAGE_API, Set.of(SPI, COMMON)),
        Map.entry(PROTOCOL_API, Set.of(SPI, COMMON)),
        Map.entry(JAVA_SDK, Set.of(COMMON)),
        Map.entry(CONNECTOR_RUNTIME, Set.of(CONNECTOR_API)),
        Map.entry(AGENT_RUNTIME, Set.of(JAVA_SDK, CONNECTOR_API, SPI)),
        Map.entry(EXAMPLES, Set.of(COMMON, JAVA_SDK, ":eventmesh-protocol-plugin:eventmesh-protocol-a2a")),
        Map.entry(RUNTIME, Set.of(
            COMMON,
            SPI,
            STORAGE_API,
            PROTOCOL_API,
            ":eventmesh-protocol-plugin:eventmesh-protocol-a2a",
            ":eventmesh-protocol-plugin:eventmesh-protocol-cloudevents",
            ":eventmesh-protocol-plugin:eventmesh-protocol-meshmessage")));

    private static final Map<String, Set<String>> PLUGIN_ALLOWLISTS = Map.of(
        "connector", Set.of(CONNECTOR_API),
        "storage", Set.of(STORAGE_API, COMMON),
        "protocol", Set.of(PROTOCOL_API, COMMON),
        "agentTool", Set.of(AGENT_RUNTIME, COMMON));

    private ProjectDependencyGraph() {
    }

    static List<String> validate(Collection<Module> modules) {
        List<String> violations = new ArrayList<>();
        for (Module module : modules) {
            if (!MODULE_ALLOWLISTS.containsKey(module.getPath()) && module.getPluginType().isEmpty()) {
                violations.add(module.getPath() + " must declare a plugin type or an architecture allowlist");
            }
            validateModuleAllowlist(module, violations);
            validatePluginType(module, violations);
        }
        Collections.sort(violations);
        return violations;
    }

    private static void validateModuleAllowlist(Module module, List<String> violations) {
        Set<String> allowed = MODULE_ALLOWLISTS.get(module.getPath());
        if (allowed != null) {
            addDisallowedDependencies(module, allowed, violations);
        }
    }

    private static void validatePluginType(Module module, List<String> violations) {
        if (module.getPluginType().isEmpty()) {
            return;
        }
        Set<String> allowed = PLUGIN_ALLOWLISTS.get(module.getPluginType());
        if (allowed == null) {
            violations.add("unknown plugin type '" + module.getPluginType() + "' on " + module.getPath());
            return;
        }
        addDisallowedDependencies(module, allowed, violations);
    }

    private static void addDisallowedDependencies(Module module, Set<String> allowed, List<String> violations) {
        for (String dependency : module.getDependencies()) {
            if (!allowed.contains(dependency)) {
                violations.add(module.getPath() + " must not depend on " + dependency);
            }
        }
    }

    /**
     * One module from the build-level dependency graph.
     */
    public static final class Module {

        private final String path;
        private final String pluginType;
        private final Set<String> dependencies;

        public Module(String path, String pluginType, Collection<String> dependencies) {
            this.path = path;
            this.pluginType = pluginType;
            this.dependencies = Collections.unmodifiableSet(new LinkedHashSet<>(dependencies));
        }

        public String getPath() {
            return path;
        }

        public String getPluginType() {
            return pluginType;
        }

        public Set<String> getDependencies() {
            return dependencies;
        }
    }
}
