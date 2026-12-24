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

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;

import org.junit.jupiter.api.Test;

/**
 * Checks the actual build graph and negative fixtures for project boundaries.
 */
class ProjectDependencyGraphTest {

    private static final String CONNECTOR_PLUGIN = ":eventmesh-connector-plugin:eventmesh-connector-file";
    private static final String STORAGE_PLUGIN = ":eventmesh-storage-plugin:eventmesh-storage-kafka";
    private static final String AGENT_RUNTIME = ":eventmesh-agent-runtime";
    private static final String COMMON = ":eventmesh-common";

    @Test
    void enforcesTheCompleteProjectGraph() throws IOException {
        List<ProjectDependencyGraph.Module> modules = readGraph();

        assertTrue(modules.size() > 2);
        assertTrue(modules.stream().anyMatch(module -> module.getPath().equals(STORAGE_PLUGIN)));
        assertTrue(modules.stream().anyMatch(module -> module.getPath().equals(CONNECTOR_PLUGIN)));
        assertEquals(List.of(), ProjectDependencyGraph.validate(modules));
    }

    @Test
    void rejectsCrossPluginAndRuntimeDependencies() {
        List<ProjectDependencyGraph.Module> modules = List.of(
            new ProjectDependencyGraph.Module(STORAGE_PLUGIN, "storage", List.of(":eventmesh-storage-plugin:eventmesh-storage-rocketmq5")),
            new ProjectDependencyGraph.Module(CONNECTOR_PLUGIN, "connector", List.of(":eventmesh-runtime")),
            new ProjectDependencyGraph.Module(AGENT_RUNTIME, "", List.of(COMMON, STORAGE_PLUGIN)));

        List<String> violations = ProjectDependencyGraph.validate(modules);

        assertTrue(violations.contains(STORAGE_PLUGIN + " must not depend on "
            + ":eventmesh-storage-plugin:eventmesh-storage-rocketmq5"));
        assertTrue(violations.contains(CONNECTOR_PLUGIN + " must not depend on :eventmesh-runtime"));
        assertTrue(violations.contains(AGENT_RUNTIME + " must not depend on " + STORAGE_PLUGIN));
        assertTrue(ProjectDependencyGraph.validate(List.of(
            new ProjectDependencyGraph.Module(":eventmesh-new-module", "", List.of())))
            .contains(":eventmesh-new-module must declare a plugin type or an architecture allowlist"));
    }

    private List<ProjectDependencyGraph.Module> readGraph() throws IOException {
        String graphPath = System.getProperty("eventmesh.architecture.graph");
        if (graphPath == null || graphPath.isBlank()) {
            return List.of();
        }
        List<ProjectDependencyGraph.Module> modules = new ArrayList<>();
        for (String line : Files.readAllLines(Path.of(graphPath), StandardCharsets.UTF_8)) {
            if (line.isBlank()) {
                continue;
            }
            String[] fields = line.split("\t", -1);
            List<String> dependencies = fields[2].isBlank() ? List.of() : List.of(fields[2].split(","));
            modules.add(new ProjectDependencyGraph.Module(fields[0], fields[1], dependencies));
        }
        return modules;
    }
}
