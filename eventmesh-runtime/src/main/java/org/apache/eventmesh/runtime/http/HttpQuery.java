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

package org.apache.eventmesh.runtime.http;

import java.net.URI;
import java.net.URLDecoder;
import java.nio.charset.StandardCharsets;

/**
 * Query-string parsing shared by the HTTP endpoint families (issue #5711: extracted from
 * {@code UniHttpServer}, where the helpers were {@code private static}).
 */
final class HttpQuery {

    private HttpQuery() {
    }

    /** The decoded value of query parameter {@code name}, or {@code null} when absent. */
    static String param(URI uri, String name) {
        String query = uri.getQuery();
        if (query == null) {
            return null;
        }
        for (String pair : query.split("&")) {
            int eq = pair.indexOf('=');
            if (eq > 0 && pair.substring(0, eq).equals(name)) {
                return URLDecoder.decode(pair.substring(eq + 1), StandardCharsets.UTF_8);
            }
        }
        return null;
    }

    /** The int value of query parameter {@code name}, or {@code dflt} when absent. */
    static int intParam(URI uri, String name, int dflt) {
        String v = param(uri, name);
        return v == null ? dflt : Integer.parseInt(v);
    }

    /** The long value of query parameter {@code name}, or {@code dflt} when absent. */
    static long longParam(URI uri, String name, long dflt) {
        String v = param(uri, name);
        return v == null ? dflt : Long.parseLong(v);
    }
}
