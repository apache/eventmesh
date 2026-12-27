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

import org.apache.eventmesh.runtime.security.gate.QuotaExceededException;
import org.apache.eventmesh.runtime.subscription.DistributionMode;
import org.apache.eventmesh.runtime.transport.http.LegacyHttpBridge;

import java.io.IOException;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.TimeUnit;

import com.sun.net.httpserver.HttpExchange;

/**
 * The legacy {@code /eventmesh/*} compatibility endpoints (old {@code EventMeshHttpClient};
 * issue #5711: extracted from {@code UniHttpServer}). The gate wrapper authenticates every
 * request before these run.
 */
final class LegacyHttpEndpoints {

    /** The server-side primitives the endpoints need from their host. */
    interface Support {

        void writeJson(HttpExchange exchange, int status, Object body) throws IOException;

        String subscribeWithCapacity(GateTarget target, List<String> topics, String clientId,
            DistributionMode mode);
    }

    private final LegacyHttpBridge bridge;
    private final Support support;

    LegacyHttpEndpoints(LegacyHttpBridge bridge, Support support) {
        this.bridge = bridge;
        this.support = support;
    }

    void publish(HttpExchange exchange, GateTarget target) throws IOException {
        if (!"POST".equals(exchange.getRequestMethod())) {
            support.writeJson(exchange, 405, HttpJson.error("method not allowed"));
            return;
        }
        try {
            bridge.publish(target.body()).get(10, TimeUnit.SECONDS);
            support.writeJson(exchange, 200, HttpJson.ack("ok"));
        } catch (Exception e) {
            support.writeJson(exchange, 500, HttpJson.error("legacy publish failed: " + e.getMessage()));
        }
    }

    void subscribe(HttpExchange exchange, GateTarget target) throws IOException {
        if (!"POST".equals(exchange.getRequestMethod())) {
            support.writeJson(exchange, 405, HttpJson.error("method not allowed"));
            return;
        }
        try {
            bridge.subscribe(target.body(), request -> support.subscribeWithCapacity(target,
                request.getTopics(), request.getClientId(), request.getMode()));
            support.writeJson(exchange, 200, HttpJson.ack("ok"));
        } catch (QuotaExceededException exhausted) {
            throw exhausted;
        } catch (IllegalArgumentException e) {
            support.writeJson(exchange, 400, HttpJson.error("legacy subscribe failed: " + e.getMessage()));
        } catch (Exception e) {
            support.writeJson(exchange, 500, HttpJson.error("legacy subscribe failed: " + e.getMessage()));
        }
    }

    void unsubscribe(HttpExchange exchange, GateTarget target) throws IOException {
        if (!"POST".equals(exchange.getRequestMethod())) {
            support.writeJson(exchange, 405, HttpJson.error("method not allowed"));
            return;
        }
        int removed = bridge.unsubscribe(target.body());
        Map<String, Object> out = new HashMap<>();
        out.put("status", "ok");
        out.put("removed", removed);
        support.writeJson(exchange, 200, out);
    }
}
