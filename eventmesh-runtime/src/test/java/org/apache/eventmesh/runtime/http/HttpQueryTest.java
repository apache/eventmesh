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

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertThrows;

import java.net.URI;

import org.junit.jupiter.api.Test;

/**
 * Issue #5711: query-string parsing extracted from {@code UniHttpServer}.
 */
class HttpQueryTest {

    @Test
    void paramDecodesValuesAndIgnoresUnknownNames() {
        URI uri = URI.create("/events/poll?clientId=my%20client&max=10&flag");
        assertEquals("my client", HttpQuery.param(uri, "clientId"));
        assertEquals("10", HttpQuery.param(uri, "max"));
        assertNull(HttpQuery.param(uri, "missing"));
        assertNull(HttpQuery.param(URI.create("/events/poll"), "clientId"));
    }

    @Test
    void numericParamsFallBackToTheDefaultWhenAbsent() {
        URI uri = URI.create("/events/poll?max=25&timeout=2500");
        assertEquals(25, HttpQuery.intParam(uri, "max", 10));
        assertEquals(10, HttpQuery.intParam(uri, "other", 10));
        assertEquals(2500L, HttpQuery.longParam(uri, "timeout", 1000L));
        assertEquals(1000L, HttpQuery.longParam(uri, "other", 1000L));
    }

    @Test
    void invalidNumericValuesFailFast() {
        URI uri = URI.create("/events/poll?max=abc&timeout=xyz");
        assertThrows(NumberFormatException.class, () -> HttpQuery.intParam(uri, "max", 10));
        assertThrows(NumberFormatException.class, () -> HttpQuery.longParam(uri, "timeout", 1000L));
    }
}
