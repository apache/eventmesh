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

import java.util.HashMap;
import java.util.Map;

import com.fasterxml.jackson.databind.JsonNode;

/**
 * The small JSON response shapes and body accessors the HTTP endpoint families share.
 *
 * <p>Extracted from {@code UniHttpServer}, where they were {@code private static} helpers. They
 * are pure functions with no server state, so the endpoint families being split out
 * ({@link AgentEndpoints} first) can share one implementation instead of each carrying a copy —
 * two copies of {@code error(...)} would drift, and a drifted error envelope is a client-visible
 * break.</p>
 */
final class HttpJson {

    private HttpJson() {
    }

    /** {@code {"status": msg}} — the success envelope. */
    static Map<String, Object> ack(String msg) {
        Map<String, Object> m = new HashMap<>();
        m.put("status", msg);
        return m;
    }

    /** {@code {"error": msg}} — the failure envelope. */
    static Map<String, Object> error(String msg) {
        Map<String, Object> m = new HashMap<>();
        m.put("error", msg);
        return m;
    }

    /** A string field of a JSON body, or {@code null} when absent or the body is missing. */
    static String text(JsonNode node, String field) {
        return node != null && node.has(field) ? node.get(field).asText() : null;
    }
}
