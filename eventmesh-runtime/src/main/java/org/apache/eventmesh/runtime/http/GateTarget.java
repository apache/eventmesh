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

import org.apache.eventmesh.common.wire.EventMeshFrame;
import org.apache.eventmesh.runtime.security.gate.IdentityResolver;
import org.apache.eventmesh.runtime.security.gate.RequestContext;

import java.util.List;

import com.fasterxml.jackson.databind.JsonNode;

/**
 * Everything the HTTP gate needs to know about a request, resolved once before the handler runs —
 * plus the already-read body / parsed JSON / built frames, so the handler reuses exactly the same
 * bytes instead of reading the stream a second time (issue #5711: extracted from
 * {@code UniHttpServer}).
 *
 * <p>#5453: this is deliberately NOT cached in {@code HttpExchange} attributes — the JDK stores
 * those per <i>context</i>, not per request, so a second request on the same path would see the
 * first request's body.</p>
 */
final class GateTarget {

    RequestContext subscriptionContext;
    final String topic;
    final String clientId;
    final byte[] body;
    final JsonNode json;
    final EventMeshFrame frame;
    final List<EventMeshFrame> frames;
    /** #5455: the identity the credential resolved to; set by the gate before the handler runs. */
    IdentityResolver.Identity identity;
    /** #5480: true when authenticated with the control-plane admin credential. */
    boolean isAdmin;

    GateTarget(String topic, String clientId, byte[] body, JsonNode json,
        EventMeshFrame frame, List<EventMeshFrame> frames) {
        this.topic = topic;
        this.clientId = clientId;
        this.body = body;
        this.json = json;
        this.frame = frame;
        this.frames = frames;
    }

    static GateTarget of(String topic, String clientId) {
        return new GateTarget(topic, clientId, null, null, null, null);
    }

    /** The request body, or {@code null} when the resolver did not read one. */
    byte[] body() {
        return body;
    }

    /** The request body parsed as JSON, or {@code null} when the resolver did not parse one. */
    JsonNode json() {
        return json;
    }

    /** #5455: the client the credential is bound to, or {@code null} when unbound / not resolved. */
    String identityClientId() {
        return identity == null ? null : identity.clientId();
    }
}
