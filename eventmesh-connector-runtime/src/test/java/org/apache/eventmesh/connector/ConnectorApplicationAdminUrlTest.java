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

import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.Test;

class ConnectorApplicationAdminUrlTest {

    @AfterEach
    void clearProperty() {
        System.clearProperty("eventmesh.admin.url");
    }

    @Test
    void explicitAdminUrlWinsAndTrailingSlashIsStripped() {
        System.setProperty("eventmesh.admin.url", "http://admin.example:19000/");
        assertEquals("http://admin.example:19000", ConnectorApplication.resolveAdminUrl("http://runtime:10105"));
    }

    @Test
    void adminUrlDefaultsToRuntimeHostOnAdminPort() {
        System.clearProperty("eventmesh.admin.url");
        assertEquals("http://runtime:10106", ConnectorApplication.resolveAdminUrl("http://runtime:10105"));
        assertEquals("https://mesh.example:10106", ConnectorApplication.resolveAdminUrl("https://mesh.example:10105"));
        assertEquals("http://localhost:10106", ConnectorApplication.resolveAdminUrl("http://localhost:10105"));
    }

    @Test
    void unparseableRuntimeUrlFallsBackToLocalAdminPort() {
        System.clearProperty("eventmesh.admin.url");
        assertEquals("http://localhost:10106", ConnectorApplication.resolveAdminUrl("not a url"));
    }
}
