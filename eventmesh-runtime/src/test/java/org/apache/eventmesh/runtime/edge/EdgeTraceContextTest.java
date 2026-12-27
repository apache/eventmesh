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

package org.apache.eventmesh.runtime.edge;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.util.ArrayList;
import java.util.HashMap;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;

import org.junit.jupiter.api.Test;

/**
 * Issue #5711: inbound W3C trace-context headers reach the security gate / audit sink through
 * {@code RequestContext#getTraceContext()}.
 */
class EdgeTraceContextTest {

    @Test
    void extractsThePresentPropagationHeadersInOrder() {
        Map<String, String> headers = new HashMap<>();
        headers.put("traceparent", "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01");
        headers.put("tracestate", "congo=t61rcWkgMzE");
        headers.put("baggage", "userId=alice");
        headers.put("X-Other", "ignored");

        Map<String, String> trace = EdgeTraceContext.extract(headers::get);
        assertEquals(3, trace.size());
        assertEquals("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01", trace.get("traceparent"));
        assertEquals("congo=t61rcWkgMzE", trace.get("tracestate"));
        assertEquals("userId=alice", trace.get("baggage"));
        assertEquals(EdgeTraceContext.PROPAGATION_HEADERS.size(), trace.size());
    }

    @Test
    void missingOrEmptyHeadersProduceAnEmptyMap() {
        assertTrue(EdgeTraceContext.extract(name -> null).isEmpty());
        assertTrue(EdgeTraceContext.extract(name -> "").isEmpty());
        assertTrue(EdgeTraceContext.extract(null).isEmpty());
    }

    @Test
    void onlyThePropagationHeadersAreRead() {
        Map<String, String> seen = new LinkedHashMap<>();
        EdgeTraceContext.extract(name -> {
            seen.put(name, name);
            return null;
        });
        assertEquals(List.of("traceparent", "tracestate", "baggage"),
            new ArrayList<>(seen.keySet()));
    }

    @Test
    void extractedContextIsImmutable() {
        Map<String, String> trace = EdgeTraceContext.extract(name ->
            "traceparent".equals(name) ? "00-abc-def-01" : null);
        assertThrows(UnsupportedOperationException.class, () -> trace.put("baggage", "x"));
    }
}
