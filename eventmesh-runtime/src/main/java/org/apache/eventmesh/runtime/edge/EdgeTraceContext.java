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

import java.util.Collections;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.function.Function;

/**
 * W3C trace-context propagation at the transport edge (issue #5711).
 *
 * <p>{@code RequestContext} has carried a {@code traceContext} map since #5304, but every
 * transport built it as {@code Collections.emptyMap()} — an inbound {@code traceparent} /
 * {@code tracestate} / {@code baggage} header never reached the security gate, the audit sink or
 * a policy, so a request could not be correlated across transports (#5711's unifying trace
 * contract). {@link #extract} reads the standard headers from whatever header source the
 * transport has (JDK {@code Headers} for HTTP, Netty {@code HttpHeaders} for WS, gRPC
 * {@code Metadata} for the bridge).</p>
 */
public final class EdgeTraceContext {

    /** The W3C trace-context propagation headers carried across the edge. */
    public static final List<String> PROPAGATION_HEADERS = List.of("traceparent", "tracestate", "baggage");

    private EdgeTraceContext() {
    }

    /**
     * Collect the present propagation headers into an immutable map.
     *
     * @param headerLookup returns the first value of a header name, or {@code null} when absent
     * @return the extracted headers; empty (never null) when the request carried none
     */
    public static Map<String, String> extract(Function<String, String> headerLookup) {
        if (headerLookup == null) {
            return Collections.emptyMap();
        }
        Map<String, String> trace = null;
        for (String name : PROPAGATION_HEADERS) {
            String value = headerLookup.apply(name);
            if (value != null && !value.isEmpty()) {
                if (trace == null) {
                    trace = new LinkedHashMap<>();
                }
                trace.put(name, value);
            }
        }
        return trace == null ? Collections.emptyMap() : Collections.unmodifiableMap(trace);
    }
}
