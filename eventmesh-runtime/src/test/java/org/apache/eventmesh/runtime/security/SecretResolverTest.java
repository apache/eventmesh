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

package org.apache.eventmesh.runtime.security;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;

import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.HashMap;
import java.util.Map;
import java.util.Properties;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

/** Secret lookup order and file handling for TLS passwords (CWE-214). */
class SecretResolverTest {

    private static final String KEY = "eventmesh.tls.keystore.password";

    private static Properties props(String... kv) {
        Properties p = new Properties();
        for (int i = 0; i < kv.length; i += 2) {
            p.setProperty(kv[i], kv[i + 1]);
        }
        return p;
    }

    private static Map<String, String> env(String... kv) {
        Map<String, String> m = new HashMap<>();
        for (int i = 0; i < kv.length; i += 2) {
            m.put(kv[i], kv[i + 1]);
        }
        return m;
    }

    @Test
    void readsPlainSystemProperty() {
        assertEquals("s3cret", SecretResolver.resolve(KEY, props(KEY, "s3cret"), env()));
    }

    @Test
    void fallsBackToEnvironmentVariable() {
        assertEquals("from-env",
            SecretResolver.resolve(KEY, props(), env("EVENTMESH_TLS_KEYSTORE_PASSWORD", "from-env")));
    }

    @Test
    void propertyWinsOverEnvironment() {
        assertEquals("from-prop", SecretResolver.resolve(KEY, props(KEY, "from-prop"),
            env("EVENTMESH_TLS_KEYSTORE_PASSWORD", "from-env")));
    }

    @Test
    void readsSecretFromFilePropertyAndTrimsTrailingNewlines(@TempDir Path dir) throws Exception {
        Path secret = dir.resolve("keystore.pass");
        Files.write(secret, "file-secret\r\n".getBytes(StandardCharsets.UTF_8));

        assertEquals("file-secret", SecretResolver.resolve(KEY,
            props(KEY + ".file", secret.toString(), KEY, "from-prop"), env()));
    }

    @Test
    void readsSecretFromFileEnvironmentVariable(@TempDir Path dir) throws Exception {
        Path secret = dir.resolve("keystore.pass");
        Files.write(secret, "env-file-secret\n".getBytes(StandardCharsets.UTF_8));

        assertEquals("env-file-secret", SecretResolver.resolve(KEY, props(),
            env("EVENTMESH_TLS_KEYSTORE_PASSWORD_FILE", secret.toString())));
    }

    @Test
    void filePropertyWinsOverFileEnvironment(@TempDir Path dir) throws Exception {
        Path propFile = dir.resolve("prop.pass");
        Files.write(propFile, "prop-file".getBytes(StandardCharsets.UTF_8));
        Path envFile = dir.resolve("env.pass");
        Files.write(envFile, "env-file".getBytes(StandardCharsets.UTF_8));

        assertEquals("prop-file", SecretResolver.resolve(KEY,
            props(KEY + ".file", propFile.toString()),
            env("EVENTMESH_TLS_KEYSTORE_PASSWORD_FILE", envFile.toString())));
    }

    @Test
    void missingSecretFileFailsFast(@TempDir Path dir) {
        String missing = dir.resolve("absent.pass").toString();
        IllegalStateException ex = assertThrows(IllegalStateException.class,
            () -> SecretResolver.resolve(KEY, props(KEY + ".file", missing), env()));
        assertEquals(true, ex.getMessage().contains(missing));
    }

    @Test
    void emptyFileYieldsEmptySecret(@TempDir Path dir) throws Exception {
        Path secret = dir.resolve("empty.pass");
        Files.write(secret, "\n".getBytes(StandardCharsets.UTF_8));

        assertEquals("", SecretResolver.resolve(KEY, props(KEY + ".file", secret.toString()), env()));
    }

    @Test
    void nothingConfiguredYieldsEmptyString() {
        assertEquals("", SecretResolver.resolve(KEY, props(), env()));
    }

    @Test
    void mapsPropertyKeyToEnvironmentName() {
        assertEquals("EVENTMESH_TLS_KEYSTORE_PASSWORD", SecretResolver.envName("eventmesh.tls.keystore.password"));
        assertEquals("EVENTMESH_TLS_TRUSTSTORE_PASSWORD",
            SecretResolver.envName("eventmesh.tls.truststore.password"));
    }
}
