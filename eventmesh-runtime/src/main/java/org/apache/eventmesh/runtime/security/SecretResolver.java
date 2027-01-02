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

import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.util.Map;
import java.util.Properties;

/**
 * Resolves secrets such as the TLS keystore/truststore passwords from a file or the environment so
 * that they do not have to be passed as {@code -D} command-line arguments.
 *
 * <p>Command-line arguments are readable by every local user through {@code ps} or
 * {@code /proc/<pid>/cmdline} (CWE-214); a mounted secret file or an environment variable is not
 * exposed that way (on Linux {@code /proc/<pid>/environ} is restricted to the owning user).</p>
 *
 * <p>Lookup order for a key such as {@code eventmesh.tls.keystore.password}:</p>
 * <ol>
 *   <li>{@code <key>.file} system property, then the environment variable
 *       {@code <UPPER_SNAKE(key)>_FILE}: the path of a file whose content is the secret. Trailing
 *       {@code CR}/{@code LF} characters are stripped so a secret mounted by Kubernetes or written
 *       with {@code echo} works unchanged. A configured but unreadable file is a configuration
 *       error and fails startup instead of silently falling back to an empty secret.</li>
 *   <li>The {@code <key>} system property.</li>
 *   <li>The environment variable {@code <UPPER_SNAKE(key)>}.</li>
 * </ol>
 */
public final class SecretResolver {

    private static final String FILE_SUFFIX = ".file";

    private SecretResolver() {
    }

    /** Resolves a secret from the process system properties and environment. */
    public static String resolve(String key) {
        return resolve(key, System.getProperties(), System.getenv());
    }

    static String resolve(String key, Properties systemProperties, Map<String, String> environment) {
        String file = systemProperties.getProperty(key + FILE_SUFFIX, "");
        if (file.isEmpty()) {
            file = environment.getOrDefault(envName(key) + "_FILE", "");
        }
        if (!file.isEmpty()) {
            return readSecretFile(key, file);
        }
        String value = systemProperties.getProperty(key, "");
        if (!value.isEmpty()) {
            return value;
        }
        return environment.getOrDefault(envName(key), "");
    }

    /** {@code eventmesh.tls.keystore.password} becomes {@code EVENTMESH_TLS_KEYSTORE_PASSWORD}. */
    static String envName(String key) {
        StringBuilder out = new StringBuilder(key.length() + 8);
        for (int i = 0; i < key.length(); i++) {
            char c = key.charAt(i);
            out.append(Character.isLetterOrDigit(c) ? Character.toUpperCase(c) : '_');
        }
        return out.toString();
    }

    private static String readSecretFile(String key, String file) {
        Path path = Paths.get(file);
        final String content;
        try {
            content = new String(Files.readAllBytes(path), StandardCharsets.UTF_8);
        } catch (IOException e) {
            throw new IllegalStateException("cannot read secret file configured for " + key + ": " + file, e);
        }
        int end = content.length();
        while (end > 0 && (content.charAt(end - 1) == '\n' || content.charAt(end - 1) == '\r')) {
            end--;
        }
        return content.substring(0, end);
    }
}
