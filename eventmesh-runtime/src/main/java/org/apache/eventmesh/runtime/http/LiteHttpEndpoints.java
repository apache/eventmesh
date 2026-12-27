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

import org.apache.eventmesh.common.protocol.ByteTransport;
import org.apache.eventmesh.common.wire.EventMeshFrame;
import org.apache.eventmesh.protocol.api.FrameAdaptors;
import org.apache.eventmesh.runtime.ingress.UniIngressService;

import java.io.IOException;
import java.util.Base64;
import java.util.List;
import java.util.concurrent.TimeUnit;

import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ArrayNode;
import com.sun.net.httpserver.HttpExchange;

/**
 * Lite-topic HTTP endpoints (RIP-83, 5.x-only; issue #5711: extracted from
 * {@code UniHttpServer}). The gate wrapper still authenticates every request before these run.
 */
final class LiteHttpEndpoints {

    /** The server-side primitives the endpoints need from their host. */
    interface Support {

        void writeJson(HttpExchange exchange, int status, Object body) throws IOException;
    }

    private final UniIngressService ingress;
    private final ObjectMapper mapper;
    private final Support support;

    LiteHttpEndpoints(UniIngressService ingress, ObjectMapper mapper, Support support) {
        this.ingress = ingress;
        this.mapper = mapper;
        this.support = support;
    }

    /**
     * {@code POST /events/lite/create?topic=<parent>&lite=<lite>} — ensure parent is lite-capable
     * and declare the lite sub-topic.
     */
    void create(HttpExchange exchange, GateTarget target) throws IOException {
        if (!"POST".equals(exchange.getRequestMethod())) {
            support.writeJson(exchange, 405, HttpJson.error("method not allowed"));
            return;
        }
        if (!ingress.isLiteCapable()) {
            support.writeJson(exchange, 501, HttpJson.error("storage does not support lite topic (needs rocketmq5)"));
            return;
        }
        String parent = HttpQuery.param(exchange.getRequestURI(), "topic");
        String lite = HttpQuery.param(exchange.getRequestURI(), "lite");
        if (parent == null || lite == null) {
            support.writeJson(exchange, 400, HttpJson.error("missing query param 'topic' and/or 'lite'"));
            return;
        }
        try {
            target.body(); // drain any body
            int qc = HttpQuery.intParam(exchange.getRequestURI(), "queueCount", 4);
            if (qc == 4) {
                ingress.createLiteTopic(parent, lite);
            } else {
                ingress.createLiteTopic(parent, lite, qc);
            }
            support.writeJson(exchange, 200, HttpJson.ack("created"));
        } catch (Exception e) {
            support.writeJson(exchange, 500, HttpJson.error("create lite topic failed: " + e.getMessage()));
        }
    }

    /** {@code POST /events/lite/publish?topic=<parent>&lite=<lite>} body=structured CloudEvent → 202. */
    void publish(HttpExchange exchange, GateTarget target) throws IOException {
        if (!"POST".equals(exchange.getRequestMethod())) {
            support.writeJson(exchange, 405, HttpJson.error("method not allowed"));
            return;
        }
        if (!ingress.isLiteCapable()) {
            support.writeJson(exchange, 501, HttpJson.error("storage does not support lite topic (needs rocketmq5)"));
            return;
        }
        String parent = HttpQuery.param(exchange.getRequestURI(), "topic");
        String lite = HttpQuery.param(exchange.getRequestURI(), "lite");
        if (parent == null || lite == null) {
            support.writeJson(exchange, 400, HttpJson.error("missing query param 'topic' and/or 'lite'"));
            return;
        }
        try {
            // Ingress: structured CloudEvents JSON body → internal EventMeshFrame. (#5299)
            EventMeshFrame event = target.frame;
            if (event == null) {
                event = FrameAdaptors.get("cloudevents").toFrame(new ByteTransport(target.body()));
            }
            ingress.publishLiteFrame(parent, lite, event).get(10, TimeUnit.SECONDS);
            support.writeJson(exchange, 202, HttpJson.ack("accepted"));
        } catch (Exception e) {
            support.writeJson(exchange, 500, HttpJson.error("lite publish failed: " + e.getMessage()));
        }
    }

    /** {@code GET /events/lite/poll?topic=<parent>&lite=<lite>&max=&timeoutMs=} → CloudEvent JSON array. */
    void poll(HttpExchange exchange, GateTarget target) throws IOException {
        if (!"GET".equals(exchange.getRequestMethod())) {
            support.writeJson(exchange, 405, HttpJson.error("method not allowed"));
            return;
        }
        if (!ingress.isLiteCapable()) {
            support.writeJson(exchange, 501, HttpJson.error("storage does not support lite topic (needs rocketmq5)"));
            return;
        }
        String parent = HttpQuery.param(exchange.getRequestURI(), "topic");
        String lite = HttpQuery.param(exchange.getRequestURI(), "lite");
        if (parent == null || lite == null) {
            support.writeJson(exchange, 400, HttpJson.error("missing query param 'topic' and/or 'lite'"));
            return;
        }
        try {
            int max = HttpQuery.intParam(exchange.getRequestURI(), "max", 100);
            long timeoutMs = HttpQuery.longParam(exchange.getRequestURI(), "timeoutMs", 1000L);
            // Egress: drain EventMeshFrames from the LMQ, serialize each as CloudEvents JSON
            // via the egress adapter. (#5299)
            List<EventMeshFrame> events = ingress.pollLiteFrames(parent, lite, max, timeoutMs);
            ArrayNode arr = mapper.createArrayNode();
            for (EventMeshFrame e : events) {
                arr.add(mapper.readTree(FrameAdaptors.toCloudEventsJson(e)));
            }
            support.writeJson(exchange, 200, arr);
        } catch (NumberFormatException e) {
            support.writeJson(exchange, 400, HttpJson.error("invalid max/timeoutMs parameter"));
        } catch (Exception e) {
            support.writeJson(exchange, 500, HttpJson.error("lite poll failed: " + e.getMessage()));
        }
    }

    /**
     * {@code POST /events/lite/publish-bytes?topic=<parent>&lite=<lite>} — publish a raw byte
     * payload (a {@link EventMeshFrame}) to a lite topic, bypassing CloudEvents serialization.
     * The request body IS the frame bytes; the internal runtime↔agent streaming wire uses this
     * endpoint (§1.3). 202 on success.
     */
    void publishBytes(HttpExchange exchange, GateTarget target) throws IOException {
        if (!"POST".equals(exchange.getRequestMethod())) {
            support.writeJson(exchange, 405, HttpJson.error("method not allowed"));
            return;
        }
        if (!ingress.isLiteCapable()) {
            support.writeJson(exchange, 501, HttpJson.error("storage does not support lite topic (needs rocketmq5)"));
            return;
        }
        String parent = HttpQuery.param(exchange.getRequestURI(), "topic");
        String lite = HttpQuery.param(exchange.getRequestURI(), "lite");
        if (parent == null || lite == null) {
            support.writeJson(exchange, 400, HttpJson.error("missing query param 'topic' and/or 'lite'"));
            return;
        }
        try {
            byte[] payload = target.body();
            if (payload == null || payload.length == 0) {
                support.writeJson(exchange, 400, HttpJson.error("empty body"));
                return;
            }
            ingress.publishLiteBytes(parent, lite, payload).get(10, TimeUnit.SECONDS);
            support.writeJson(exchange, 202, HttpJson.ack("accepted"));
        } catch (Exception e) {
            support.writeJson(exchange, 500, HttpJson.error("lite publish-bytes failed: " + e.getMessage()));
        }
    }

    /**
     * {@code GET /events/lite/poll-bytes?topic=<parent>&lite=<lite>&max=&timeoutMs=} → JSON array
     * of base64-encoded raw payloads from the LMQ. The byte counterpart of {@link #poll}; used by
     * the agent over the internal streaming wire.
     */
    void pollBytes(HttpExchange exchange, GateTarget target) throws IOException {
        if (!"GET".equals(exchange.getRequestMethod())) {
            support.writeJson(exchange, 405, HttpJson.error("method not allowed"));
            return;
        }
        if (!ingress.isLiteCapable()) {
            support.writeJson(exchange, 501, HttpJson.error("storage does not support lite topic (needs rocketmq5)"));
            return;
        }
        String parent = HttpQuery.param(exchange.getRequestURI(), "topic");
        String lite = HttpQuery.param(exchange.getRequestURI(), "lite");
        if (parent == null || lite == null) {
            support.writeJson(exchange, 400, HttpJson.error("missing query param 'topic' and/or 'lite'"));
            return;
        }
        try {
            int max = HttpQuery.intParam(exchange.getRequestURI(), "max", 100);
            long timeoutMs = HttpQuery.longParam(exchange.getRequestURI(), "timeoutMs", 1000L);
            List<byte[]> payloads = ingress.pollLiteBytes(parent, lite, max, timeoutMs);
            ArrayNode arr = mapper.createArrayNode();
            Base64.Encoder b64 = Base64.getEncoder();
            for (byte[] p : payloads) {
                arr.add(b64.encodeToString(p));
            }
            support.writeJson(exchange, 200, arr);
        } catch (NumberFormatException e) {
            support.writeJson(exchange, 400, HttpJson.error("invalid max/timeoutMs parameter"));
        } catch (Exception e) {
            support.writeJson(exchange, 500, HttpJson.error("lite poll-bytes failed: " + e.getMessage()));
        }
    }
}
