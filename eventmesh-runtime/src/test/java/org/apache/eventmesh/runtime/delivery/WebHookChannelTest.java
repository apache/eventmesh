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

package org.apache.eventmesh.runtime.delivery;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertNotEquals;
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.apache.eventmesh.common.wire.EventMeshFrame;
import org.apache.eventmesh.runtime.contract.AckCallback;

import java.net.URI;
import java.util.Map;
import java.util.concurrent.atomic.AtomicInteger;

import org.junit.jupiter.api.Test;

import io.cloudevents.CloudEvent;
import io.cloudevents.core.builder.CloudEventBuilder;

class WebHookChannelTest {

    private static final String SECRET = "s3cret";

    @Test
    void successfulPostAcksAndCarriesSignature() {
        RecordingCallback cb = new RecordingCallback();
        CapturingHttp http = new CapturingHttp(200);
        WebHookChannel hook = new WebHookChannel("https://svc/hook", SECRET, http, WebHookChannelTest::idBody,
            () -> 1_000L);

        hook.deliver("d-1", EventMeshFrame.fromCloudEvent(event("e-1")), cb);

        assertEquals(1, cb.acks.get());
        assertEquals(0, cb.nacks.get());
        assertEquals("https://svc/hook", http.lastUrl);
        assertEquals("d-1", http.lastHeaders.get(WebHookChannel.HEADER_DELIVERY_ID));
        assertEquals("1000", http.lastHeaders.get(WebHookChannel.HEADER_TIMESTAMP));
        // #5484: the signature must cover the timestamp too — a tampered ts breaks it, so
        // replayed deliveries are detectable by receivers enforcing a tolerance window.
        assertEquals(hook.sign(http.lastBody, 1_000L),
            http.lastHeaders.get(WebHookChannel.HEADER_SIGNATURE));
    }

    @Test
    void timestampIsStampePerDeliveryNotFrozenAtConstruction() {
        // #5484 regression: the old channel captured currentTimeMillis() once and repeated it on
        // every delivery, freezing X-Em-Timestamp for the channel's lifetime.
        RecordingCallback cb = new RecordingCallback();
        CapturingHttp http = new CapturingHttp(200);
        long[] tick = {1_000L};
        WebHookChannel hook = new WebHookChannel("https://svc/hook", SECRET, http,
            WebHookChannelTest::idBody, () -> {
            long now = tick[0];
            tick[0] += 1_000L;
            return now;
        });

        hook.deliver("d-1", EventMeshFrame.fromCloudEvent(event("e-1")), cb);
        hook.deliver("d-2", EventMeshFrame.fromCloudEvent(event("e-2")), cb);

        assertEquals("1000", http.firstHeaders.get(WebHookChannel.HEADER_TIMESTAMP));
        assertEquals("2000", http.lastHeaders.get(WebHookChannel.HEADER_TIMESTAMP),
            "each delivery must carry a fresh timestamp");
        assertEquals(hook.sign(http.lastBody, 2_000L),
            http.lastHeaders.get(WebHookChannel.HEADER_SIGNATURE));
    }

    @Test
    void tamperedTimestampBreaksTheSignature() {
        // The receiver-side replay detection: sign(body, ts) only matches the posted headers when
        // the timestamp traveled untampered (it is covered by the MAC).
        RecordingCallback cb = new RecordingCallback();
        CapturingHttp http = new CapturingHttp(200);
        WebHookChannel hook = new WebHookChannel("https://svc/hook", SECRET, http,
            WebHookChannelTest::idBody, () -> 1_000L);

        hook.deliver("d-1", EventMeshFrame.fromCloudEvent(event("e-1")), cb);

        long tamperedTs = 1_000L - 60_000L; // back-dated one minute
        assertNotEquals(hook.sign(http.lastBody, tamperedTs),
            http.lastHeaders.get(WebHookChannel.HEADER_SIGNATURE),
            "a shifted timestamp must not produce the posted signature");
    }

    @Test
    void non2xxNacksSoDispatcherRetries() {
        RecordingCallback cb = new RecordingCallback();
        WebHookChannel hook = new WebHookChannel("https://svc/hook", SECRET, new CapturingHttp(503),
            WebHookChannelTest::idBody, () -> 1_000L);

        hook.deliver("d-1", EventMeshFrame.fromCloudEvent(event("e-1")), cb);

        assertEquals(0, cb.acks.get());
        assertEquals(1, cb.nacks.get(), "non-2xx must nack so ReliableDispatcher retries");
    }

    @Test
    void httpExceptionNacks() {
        RecordingCallback cb = new RecordingCallback();
        WebHookChannel hook = new WebHookChannel("https://svc/hook", SECRET,
            (url, body, headers) -> {
                throw new RuntimeException("connection refused");
            }, WebHookChannelTest::idBody, () -> 1_000L);

        hook.deliver("d-1", EventMeshFrame.fromCloudEvent(event("e-1")), cb);

        assertTrue(cb.nacks.get() == 1 && cb.acks.get() == 0);
    }

    private static byte[] idBody(CloudEvent event) {
        return event.getId().getBytes(java.nio.charset.StandardCharsets.UTF_8);
    }

    private static CloudEvent event(String id) {
        return CloudEventBuilder.v1().withId(id).withSource(URI.create("src")).withType("t").build();
    }

    private static final class CapturingHttp implements HttpCaller {

        final int status;
        String lastUrl;
        byte[] lastBody;
        Map<String, String> lastHeaders;
        Map<String, String> firstHeaders;

        CapturingHttp(int status) {
            this.status = status;
        }

        @Override
        public int post(String url, byte[] body, Map<String, String> headers) {
            if (firstHeaders == null) {
                firstHeaders = headers;
            }
            lastUrl = url;
            lastBody = body;
            lastHeaders = headers;
            return status;
        }
    }

    private static final class RecordingCallback implements AckCallback {

        final AtomicInteger acks = new AtomicInteger();
        final AtomicInteger nacks = new AtomicInteger();

        @Override
        public void ack() {
            acks.incrementAndGet();
        }

        @Override
        public void nack(Throwable reason) {
            nacks.incrementAndGet();
        }
    }
}
