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

import java.io.IOException;
import java.util.ArrayList;
import java.util.List;

import com.fasterxml.jackson.core.JsonProcessingException;
import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.sun.net.httpserver.HttpExchange;

/**
 * The target resolvers of the HTTP edge (issue #5711): each reads the request body exactly once
 * and derives the routing identity ({@code topic} / {@code clientId}) plus the parsed JSON or
 * CloudEvent frame the gate checks.
 */
final class HttpTargetResolvers {

    /** #5458: maximum number of elements in one {@code publish-batch} request. */
    static final int MAX_BATCH_ELEMENTS = 1000;

    private final ObjectMapper mapper;

    HttpTargetResolvers(ObjectMapper mapper) {
        this.mapper = mapper;
    }

    /** Identity from the query string ({@code topic} / {@code clientId}). */
    GateTarget queryTarget(HttpExchange exchange) {
        return GateTarget.of(HttpQuery.param(exchange.getRequestURI(), "topic"),
            HttpQuery.param(exchange.getRequestURI(), "clientId"));
    }

    /** Identity from the JSON body ({@code topic} / {@code clientId}). */
    GateTarget jsonBodyTarget(HttpExchange exchange) throws IOException {
        byte[] body = readAll(exchange);
        JsonNode json;
        try {
            json = body.length == 0 ? mapper.createObjectNode() : mapper.readTree(body);
        } catch (JsonProcessingException e) {
            // #5453: a malformed body must still be gated (authentication first) and then answered
            // with the handler's own 400, never with an unhandled 500 from the wrapper.
            json = mapper.createObjectNode();
        }
        return new GateTarget(HttpJson.text(json, "topic"), HttpJson.text(json, "clientId"), body, json, null, null);
    }

    /** No body identity (session paths carry their session id in the path; #5454 adds the admin policy). */
    GateTarget pathTarget(HttpExchange exchange) {
        return GateTarget.of(null, null);
    }

    /** Opaque body (legacy bridge, lite publish-bytes): the gate still authenticates the caller. */
    GateTarget rawBodyTarget(HttpExchange exchange) throws IOException {
        return new GateTarget(HttpQuery.param(exchange.getRequestURI(), "topic"), null, readAll(exchange),
            null, null, null);
    }

    /**
     * Single-event CloudEvents body: build the frame so signature / ACL filters see the real
     * payload. A malformed body yields a null frame — the gate still authenticates, and the
     * handler answers with its own 400 (including the A2A class-confusion hint).
     */
    GateTarget publishFrameTarget(HttpExchange exchange) throws IOException {
        String topic = HttpQuery.param(exchange.getRequestURI(), "topic");
        byte[] body = readAll(exchange);
        EventMeshFrame frame = null;
        try {
            frame = FrameAdaptors.get("cloudevents").toFrame(new ByteTransport(body));
        } catch (RuntimeException | org.apache.eventmesh.protocol.api.exception.ProtocolHandleException ignored) {
            // malformed body — the handler reports it
        }
        return new GateTarget(topic, null, body, null, frame, null);
    }

    /** Batch CloudEvents array: every element is gated exactly like a single publish. */
    GateTarget publishBatchTarget(HttpExchange exchange) throws IOException {
        String topic = HttpQuery.param(exchange.getRequestURI(), "topic");
        byte[] body = readAll(exchange);
        List<EventMeshFrame> frames = null;
        try {
            JsonNode node = mapper.readTree(body);
            if (node.isArray()) {
                // #5458: a batch is bounded on three axes — total body (readBounded), element
                // count, and the size of each individual element.
                if (node.size() > MAX_BATCH_ELEMENTS) {
                    throw new BoundedBodyReader.RequestBodyException(413,
                        "too many events in one batch (max " + MAX_BATCH_ELEMENTS + ")");
                }
                frames = new ArrayList<>(node.size());
                for (JsonNode el : node) {
                    byte[] encoded = mapper.writeValueAsBytes(el);
                    if (encoded.length > BoundedBodyReader.MAX_MESSAGE_SIZE) {
                        throw new BoundedBodyReader.RequestBodyException(413,
                            "event too large (max " + BoundedBodyReader.MAX_MESSAGE_SIZE + " bytes)");
                    }
                    frames.add(FrameAdaptors.get("cloudevents").toFrame(new ByteTransport(encoded)));
                }
            }
        } catch (BoundedBodyReader.RequestBodyException e) {
            throw e;
        } catch (RuntimeException | org.apache.eventmesh.protocol.api.exception.ProtocolHandleException
            | JsonProcessingException ignored) {
            // malformed body — the handler reports it
        }
        return new GateTarget(topic, null, body, null, null, frames);
    }

    private byte[] readAll(HttpExchange exchange) throws IOException {
        return BoundedBodyReader.readBounded(exchange,
            BoundedBodyReader.maxBodyBytes(exchange.getRequestURI().getPath()));
    }
}
