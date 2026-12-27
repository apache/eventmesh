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

import org.apache.eventmesh.common.stream.StreamChunk;
import org.apache.eventmesh.runtime.ingress.UniIngressService;
import org.apache.eventmesh.runtime.push.ConnectionPushPump;
import org.apache.eventmesh.runtime.push.SseConnection;
import org.apache.eventmesh.runtime.session.SessionRouter;

import java.io.IOException;
import java.io.OutputStream;
import java.nio.charset.StandardCharsets;
import java.util.concurrent.TimeUnit;

import com.fasterxml.jackson.databind.ObjectMapper;
import com.sun.net.httpserver.HttpExchange;

import lombok.extern.slf4j.Slf4j;

/**
 * Server-sent-events pumping shared by the HTTP endpoints (issue #5711): the long-poll/stream
 * pump over buffered push events and the session chunk stream.
 */
@Slf4j
final class HttpSsePump {

    private static final String KEEPALIVE = ": keepalive\n\n";
    private static final long KEEPALIVE_NANOS = TimeUnit.SECONDS.toNanos(10);

    private HttpSsePump() {
    }

    /** Send the SSE response head and return the response body stream. */
    static OutputStream openStream(HttpExchange exchange) throws IOException {
        exchange.getResponseHeaders().add("Content-Type", "text/event-stream");
        exchange.getResponseHeaders().add("Cache-Control", "no-cache");
        exchange.sendResponseHeaders(200, 0);
        return exchange.getResponseBody();
    }

    /**
     * Hold the response open and pump buffered events to the client (§5).
     */
    static void pumpBufferedEvents(HttpExchange exchange, UniIngressService ingress, String clientId)
        throws IOException {
        OutputStream out = openStream(exchange);
        SseConnection conn = new SseConnection(out);
        ConnectionPushPump pump = new ConnectionPushPump(ingress.getPushService(), clientId, conn);
        long lastWrite = System.nanoTime();
        try {
            while (conn.isOpen()) {
                if (pump.pumpOnce(100) > 0) {
                    lastWrite = System.nanoTime();
                } else if (System.nanoTime() - lastWrite >= KEEPALIVE_NANOS) {
                    out.write(KEEPALIVE.getBytes(StandardCharsets.UTF_8));
                    out.flush();
                    lastWrite = System.nanoTime();
                }
                Thread.sleep(20);
            }
        } catch (IOException disconnected) {
            log.debug("SSE stream closed for {}: {}", clientId, disconnected.toString());
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
        } finally {
            conn.close();
            exchange.close();
        }
    }

    /** Write one SSE {@code data:} frame carrying {@code chunk}. */
    static void writeSse(OutputStream out, ObjectMapper mapper, StreamChunk chunk) throws IOException {
        String json = mapper.writeValueAsString(chunk);
        out.write(("data: " + json + "\n\n").getBytes(StandardCharsets.UTF_8));
        out.flush();
    }

    /** The terminal chunk a session stream emits when the turn times out. */
    static StreamChunk timeoutChunk(SessionRouter.StreamSink sink) {
        return StreamChunk.builder()
            .sessionId(sink.sessionId).seq(-1).chunk("").done(true).error("timeout").build();
    }
}
