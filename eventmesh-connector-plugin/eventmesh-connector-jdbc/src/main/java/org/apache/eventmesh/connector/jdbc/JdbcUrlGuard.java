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

package org.apache.eventmesh.connector.jdbc;

import java.net.URLDecoder;
import java.nio.charset.StandardCharsets;
import java.util.Arrays;
import java.util.HashSet;
import java.util.List;
import java.util.Locale;
import java.util.Set;

/**
 * Validates the {@code connector.jdbcUrl} property before it is handed to
 * {@link java.sql.DriverManager#getConnection(String)}.
 *
 * <p>A JDBC URL is not just an address: MySQL Connector/J and MariaDB Connector/J load arbitrary
 * classes named in URL properties (interceptors, socket factories, authentication plugins, ...)
 * and can be told to deserialize data or read local files, which turns a URL into remote code
 * execution / file exfiltration once an attacker controls the value. The connector only ever talks
 * to a MySQL-compatible database, so:</p>
 * <ul>
 *   <li>the URL must use an explicitly allowed driver scheme ({@code jdbc:mysql:} or
 *       {@code jdbc:mariadb:}); every other scheme is rejected instead of being loaded;</li>
 *   <li>connection properties known to instantiate classes or touch local/remote resources are
 *       rejected, regardless of case, position, or percent-encoding of the property name.</li>
 * </ul>
 */
public final class JdbcUrlGuard {

    private static final List<String> ALLOWED_PREFIXES = Arrays.asList("jdbc:mysql:", "jdbc:mariadb:");

    /**
     * Lower-cased property names that turn a connection URL into code execution, deserialization
     * or local-file access. Covers MySQL Connector/J and MariaDB Connector/J.
     */
    private static final Set<String> FORBIDDEN_PROPERTIES = new HashSet<>(Arrays.asList(
        "autodeserialize",
        "detectcustomcollations",
        "statementinterceptors",
        "queryinterceptors",
        "exceptioninterceptors",
        "connectionlifecycleinterceptors",
        "socketfactory",
        "authenticationplugins",
        "propertiestransform",
        "allowloadlocalinfile",
        "allowurlinlocalinfile",
        "allowloadlocalinfileinpath"));

    private JdbcUrlGuard() {
    }

    /**
     * Rejects driver schemes and connection properties that are unsafe for this connector.
     *
     * @param jdbcUrl the configured JDBC URL
     * @throws IllegalArgumentException when the URL is blank, uses a non-allow-listed scheme, or
     *                                  carries a forbidden connection property
     */
    public static void validate(String jdbcUrl) {
        if (jdbcUrl == null || jdbcUrl.trim().isEmpty()) {
            throw new IllegalArgumentException("connector.jdbcUrl must not be blank");
        }
        String url = jdbcUrl.trim();
        String lower = url.toLowerCase(Locale.ROOT);
        boolean allowedScheme = false;
        for (String prefix : ALLOWED_PREFIXES) {
            if (lower.startsWith(prefix)) {
                allowedScheme = true;
                break;
            }
        }
        if (!allowedScheme) {
            throw new IllegalArgumentException(
                "connector.jdbcUrl must use an allow-listed JDBC driver (jdbc:mysql: or jdbc:mariadb:)");
        }
        int queryStart = url.indexOf('?');
        if (queryStart < 0 || queryStart == url.length() - 1) {
            return;
        }
        // Decode the query first so percent-encoded separators ("%26", "%3D") or property names
        // ("%61utoDeserialize") cannot hide a forbidden property from the scan.
        String query = decode(url.substring(queryStart + 1));
        for (String pair : query.split("[&;]")) {
            if (pair.isEmpty()) {
                continue;
            }
            int eq = pair.indexOf('=');
            String name = (eq < 0 ? pair : pair.substring(0, eq)).trim().toLowerCase(Locale.ROOT);
            if (FORBIDDEN_PROPERTIES.contains(name)) {
                throw new IllegalArgumentException(
                    "connector.jdbcUrl contains forbidden connection property '" + name + "'");
            }
        }
    }

    private static String decode(String value) {
        try {
            return URLDecoder.decode(value, StandardCharsets.UTF_8.name());
        } catch (Exception e) {
            // Undecodable property names are not something a legitimate MySQL URL uses; treat as-is.
            return value;
        }
    }
}
