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

package org.apache.eventmesh.runtime.admin.handler.v2;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.junit.jupiter.api.Test;

import com.alibaba.fastjson2.JSON;

/** {@code /v2/configuration} must not echo secrets back to the caller. */
class ConfigurationHandlerSensitiveFilterTest {

    public static class SampleConfig {

        public String getEventMeshMetaStoragePluginPassword() {
            return "meta-secret";
        }

        public String getEventMeshRegistryPluginPassword() {
            return "registry-secret";
        }

        public String getEventMeshServerSSLPass() {
            return "ssl-secret";
        }

        public String getEventMeshName() {
            return "demo";
        }

        public String getEventMeshSecurityPublickey() {
            return "public-key";
        }

        public String getEmptyPassword() {
            return "";
        }
    }

    @Test
    void masksSecretsButKeepsOrdinaryFields() {
        String json = JSON.toJSONString(new SampleConfig(), new ConfigurationHandler.SensitiveValueFilter());

        assertFalse(json.contains("meta-secret"), json);
        assertFalse(json.contains("registry-secret"), json);
        assertFalse(json.contains("ssl-secret"), json);
        assertTrue(json.contains("\"eventMeshMetaStoragePluginPassword\":\"******\""), json);
        assertTrue(json.contains("\"eventMeshRegistryPluginPassword\":\"******\""), json);
        assertTrue(json.contains("\"eventMeshServerSSLPass\":\"******\""), json);
        assertTrue(json.contains("\"eventMeshName\":\"demo\""), json);
        // public keys are not secrets and stay visible
        assertTrue(json.contains("\"eventMeshSecurityPublickey\":\"public-key\""), json);
        // an unset password stays empty rather than becoming a fake mask
        assertTrue(json.contains("\"emptyPassword\":\"\""), json);
    }

    @Test
    void sensitiveNameDetection() {
        assertTrue(ConfigurationHandler.SensitiveValueFilter.isSensitive("eventMeshMetaStoragePluginPassword"));
        assertTrue(ConfigurationHandler.SensitiveValueFilter.isSensitive("eventMeshRegistryPluginPassword"));
        assertTrue(ConfigurationHandler.SensitiveValueFilter.isSensitive("eventMeshServerSSLPass"));
        assertTrue(ConfigurationHandler.SensitiveValueFilter.isSensitive("appSecret"));
        assertTrue(ConfigurationHandler.SensitiveValueFilter.isSensitive("privateKey"));
        assertFalse(ConfigurationHandler.SensitiveValueFilter.isSensitive("eventMeshServerSSLCer"));
        assertFalse(ConfigurationHandler.SensitiveValueFilter.isSensitive("eventMeshSecurityValidateTypeToken"));
        assertFalse(ConfigurationHandler.SensitiveValueFilter.isSensitive("eventMeshName"));
        assertEquals("******", ConfigurationHandler.SensitiveValueFilter.MASK);
    }
}
