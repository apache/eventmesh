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
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.apache.eventmesh.api.SendCallback;
import org.apache.eventmesh.api.SendResult;
import org.apache.eventmesh.api.storage.MeshStoragePlugin;
import org.apache.eventmesh.common.wire.EventMeshFrame;
import org.apache.eventmesh.runtime.admin.UniAdminService;
import org.apache.eventmesh.runtime.cluster.ClusterMembership;
import org.apache.eventmesh.runtime.cluster.FencingToken;
import org.apache.eventmesh.runtime.cluster.InMemoryMetaStore;
import org.apache.eventmesh.runtime.ingress.UniIngressService;
import org.apache.eventmesh.runtime.offset.InMemoryOffsetStore;
import org.apache.eventmesh.runtime.security.FilterChain;
import org.apache.eventmesh.runtime.security.TokenAuthFilter;
import org.apache.eventmesh.runtime.security.gate.SecurityGate;
import org.apache.eventmesh.runtime.security.gate.StaticIdentityResolver;
import org.apache.eventmesh.runtime.session.BrokerGroupHealth;
import org.apache.eventmesh.runtime.session.Matchmaker;
import org.apache.eventmesh.runtime.session.SessionRegistry;

import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.HttpURLConnection;
import java.net.URI;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.Collections;
import java.util.List;
import java.util.Properties;

import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.Test;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;

/**
 * Issue #5691: {@code /session/recommend} is a GET-only, admin-credential-protected helper for
 * operators / external load balancers that returns the least-loaded live instance's
 * {@code instanceUrl}. It is not part of the SDK streaming-session flow: clients pin to the
 * {@code instanceUrl} returned by {@code POST /session/open}. The query parameters ({@code clientId},
 * {@code limit}) are not part of the contract and must not change the answer.
 */
class UniHttpServerSessionRecommendContractTest {

    private static final String ADMIN_TOKEN = "admin-secret";
    private static final String DATA_PLANE_TOKEN = "good-token";
    private static final ObjectMapper MAPPER = new ObjectMapper();

    private UniHttpServer server;
    private int port;

    @AfterEach
    void tearDown() {
        if (server != null) {
            server.stop();
            server = null;
        }
    }

    private void boot(String advertisedAddr, ClusterMembership membership) throws Exception {
        UniIngressService ingress = new UniIngressService(new InMemStorage(), new InMemoryOffsetStore());
        SessionRegistry registry = new SessionRegistry(new InMemoryMetaStore(), 30_000L);
        Matchmaker matchmaker = new Matchmaker(registry, BrokerGroupHealth.alwaysHealthy(), 1_800_000L);
        var identities = StaticIdentityResolver.parse("tok-alice=tenantA:alice");
        server = new UniHttpServer(ingress, new UniAdminService(ingress))
            .withSecurityGate(new SecurityGate(
                new FilterChain(new TokenAuthFilter(Collections.singleton(DATA_PLANE_TOKEN))), null, null))
            .withIdentityResolver(identities)
            .withMatchmaker(matchmaker)
            .withAdminToken(ADMIN_TOKEN)
            .withAdvertisedAddr(advertisedAddr)
            .withClusterMembership(membership);
        port = server.start(0);
    }

    @Test
    void recommendIsGetOnlyAndAdminOnly() throws Exception {
        boot("self:10105", null);

        Response ok = call("GET", "/session/recommend", "Bearer " + ADMIN_TOKEN);
        assertEquals(200, ok.status);
        assertEquals("http://self:10105", MAPPER.readTree(ok.body).get("instanceUrl").asText());

        assertEquals(405, call("POST", "/session/recommend", "Bearer " + ADMIN_TOKEN).status,
            "POST /session/recommend is not part of the contract (GET only)");
        assertEquals(403, call("GET", "/session/recommend", "Bearer tok-alice").status,
            "a bound participant credential must not read live cluster membership / load");
        assertEquals(401, call("GET", "/session/recommend", null).status,
            "an anonymous caller must be rejected");
    }

    @Test
    void recommendIgnoresClientIdAndLimitParameters() throws Exception {
        boot("self:10105", null);

        String bare = MAPPER.readTree(call("GET", "/session/recommend", "Bearer " + ADMIN_TOKEN).body)
            .get("instanceUrl").asText();
        Response withParams = call("GET", "/session/recommend?clientId=alice&limit=5", "Bearer " + ADMIN_TOKEN);
        assertEquals(200, withParams.status);
        assertEquals(bare, MAPPER.readTree(withParams.body).get("instanceUrl").asText(),
            "clientId / limit are not part of the contract; the answer is the cluster-wide least-loaded instance");
    }

    @Test
    void recommendReturnsTheLeastLoadedLiveInstance() throws Exception {
        InMemoryMetaStore meta = new InMemoryMetaStore();
        // clock = 20_000, ttl = 15_000: ts 19_000 / 19_500 are live, ts 1_000 is stale.
        meta.put("/em/instances/a", "19000|h1:10105|2|500|400|0.10");
        meta.put("/em/instances/b", "19500|h2:10105|20|5000000|4000000|0.90");
        meta.put("/em/instances/c", "1000|h3:10105|1|100|50|0.01");
        ClusterMembership membership = new ClusterMembership(meta, "self", "self:10105", 15_000L,
            () -> 20_000L, new FencingToken());
        boot("self:10105", membership);

        Response res = call("GET", "/session/recommend", "Bearer " + ADMIN_TOKEN);
        assertEquals(200, res.status);
        JsonNode node = MAPPER.readTree(res.body);
        assertEquals("http://h1:10105", node.get("instanceUrl").asText(),
            "must pick the lightest live instance and skip the overloaded and stale ones");
        assertTrue(res.body.contains("instanceUrl"));
    }

    private static final class Response {

        final int status;
        final String body;

        Response(int status, String body) {
            this.status = status;
            this.body = body;
        }
    }

    private Response call(String method, String path, String auth) throws IOException {
        HttpURLConnection conn = (HttpURLConnection) URI.create("http://127.0.0.1:" + port + path)
            .toURL().openConnection();
        conn.setRequestMethod(method);
        conn.setRequestProperty("Connection", "close");
        if (auth != null) {
            conn.setRequestProperty("Authorization", auth);
        }
        if (!"GET".equals(method)) {
            conn.setDoOutput(true);
            conn.setRequestProperty("Content-Type", "application/json");
            try (OutputStream out = conn.getOutputStream()) {
                out.write("{}".getBytes(StandardCharsets.UTF_8));
            }
        }
        int status = conn.getResponseCode();
        String body = "";
        try (InputStream is = status < 400 ? conn.getInputStream() : conn.getErrorStream()) {
            if (is != null) {
                body = new String(is.readAllBytes(), StandardCharsets.UTF_8);
            }
        } catch (IOException ignored) {
            // best effort
        }
        conn.disconnect();
        return new Response(status, body);
    }

    private static final class InMemStorage implements MeshStoragePlugin {

        @Override
        public void init(Properties properties) {
        }

        @Override
        public void send(String topic, EventMeshFrame frame, SendCallback callback) {
            SendResult result = new SendResult();
            result.setMessageId(frame.attributes().get("id"));
            result.setTopic(topic);
            callback.onSuccess(result);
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
