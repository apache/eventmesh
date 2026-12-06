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

package org.apache.eventmesh.runtime.it;

import static org.junit.jupiter.api.Assertions.assertEquals;

import org.apache.eventmesh.api.SendCallback;
import org.apache.eventmesh.api.SendResult;
import org.apache.eventmesh.api.storage.MeshStoragePlugin;
import org.apache.eventmesh.common.wire.EventMeshFrame;
import org.apache.eventmesh.runtime.admin.UniAdminService;
import org.apache.eventmesh.runtime.boot.UniRuntime;
import org.apache.eventmesh.runtime.http.UniHttpServer;
import org.apache.eventmesh.runtime.offset.InMemoryOffsetStore;
import org.apache.eventmesh.runtime.security.SecurityProfile;

import java.io.IOException;
import java.io.InputStream;
import java.net.HttpURLConnection;
import java.net.URI;
import java.util.ArrayList;
import java.util.List;
import java.util.Properties;
import java.util.Queue;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.ConcurrentLinkedQueue;

import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.Test;

import io.cloudevents.CloudEvent;
import io.cloudevents.core.builder.CloudEventBuilder;
import io.cloudevents.core.provider.EventFormatProvider;
import io.cloudevents.jackson.JsonFormat;

/**
 * main()-equivalent wiring (issue #5452): the runtime installs the {@link SecurityProfile} gate on
 * the traffic plane, so an unauthenticated publish and an unauthenticated poll are rejected.
 */
class SecurityProfileWiringIntegrationTest {

    private UniRuntime runtime;
    private UniHttpServer server;

    @AfterEach
    void tearDown() {
        if (server != null) {
            server.stop();
        }
        if (runtime != null) {
            runtime.shutdown();
        }
    }

    @Test
    void unauthenticatedPublishAndPollAreRejected() throws Exception {
        Properties props = new Properties();
        props.setProperty("eventmesh.security.mode", "required");
        props.setProperty("eventmesh.security.tokens", "s3cret");
        SecurityProfile profile = SecurityProfile.from(props);

        runtime = new UniRuntime(new InMemStorage(), new InMemoryOffsetStore(), 50L, 200L, 100, 500L);
        runtime.start();
        server = new UniHttpServer(runtime.ingress(), new UniAdminService(runtime.ingress()))
            .withSecurityGate(profile.gate());
        int port = server.start(0);

        byte[] body = EventFormatProvider.getInstance().resolveFormat(JsonFormat.CONTENT_TYPE)
            .serialize(CloudEventBuilder.v1().withId("e-1").withSource(URI.create("s")).withType("t").build());

        assertEquals(401, publish(port, body, null), "unauthenticated publish must be rejected");
        assertEquals(401, publish(port, body, "wrong-token"), "wrong credential must be rejected");
        assertEquals(202, publish(port, body, "Bearer s3cret"), "authenticated publish is accepted");

        assertEquals(401, poll(port, "victim", null), "unauthenticated poll must be rejected");
        assertEquals(200, poll(port, "victim", "Bearer s3cret"), "authenticated poll is served");
    }

    private static int publish(int port, byte[] body, String auth) throws Exception {
        HttpURLConnection conn = (HttpURLConnection) URI.create(
            "http://127.0.0.1:" + port + "/events/publish?topic=orders").toURL().openConnection();
        conn.setRequestMethod("POST");
        conn.setDoOutput(true);
        conn.setRequestProperty("Content-Type", "application/cloudevents+json");
        if (auth != null) {
            conn.setRequestProperty("Authorization", auth);
        }
        conn.getOutputStream().write(body);
        int status = conn.getResponseCode();
        drain(conn, status);
        return status;
    }

    private static int poll(int port, String clientId, String auth) throws Exception {
        HttpURLConnection conn = (HttpURLConnection) URI.create(
            "http://127.0.0.1:" + port + "/events/poll?clientId=" + clientId).toURL().openConnection();
        conn.setRequestMethod("GET");
        if (auth != null) {
            conn.setRequestProperty("Authorization", auth);
        }
        int status = conn.getResponseCode();
        drain(conn, status);
        return status;
    }

    private static void drain(HttpURLConnection conn, int status) {
        try {
            InputStream is = status < 400 ? conn.getInputStream() : conn.getErrorStream();
            if (is != null) {
                is.close();
            }
        } catch (IOException ignored) {
            // best-effort
        }
    }

    private static final class InMemStorage implements MeshStoragePlugin {

        private final ConcurrentHashMap<String, Queue<CloudEvent>> queue = new ConcurrentHashMap<>();

        @Override
        public void init(Properties p) {
        }

        @Override
        public void send(String topic, EventMeshFrame frame, SendCallback cb) {
            CloudEvent event = frame.toCloudEvent();
            queue.computeIfAbsent(topic, k -> new ConcurrentLinkedQueue<>()).offer(event);
            SendResult r = new SendResult();
            r.setMessageId(event.getId());
            cb.onSuccess(r);
        }

        @Override
        public List<EventMeshFrame> poll(String topic, int partition, long startOffset, int maxEvents, long timeoutMs) {
            return new ArrayList<>();
        }

        @Override
        public void assignPartitions(String topic, List<Integer> partitions) {
        }

        @Override
        public void commitOffset(String topic, int partition, long offset) {
        }

        @Override
        public boolean isStarted() {
            return true;
        }

        @Override
        public boolean isClosed() {
            return false;
        }

        @Override
        public void start() {
        }

        @Override
        public void shutdown() {
        }
    }
}
