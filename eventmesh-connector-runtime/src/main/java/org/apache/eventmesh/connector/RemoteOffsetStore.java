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

package org.apache.eventmesh.connector;

import java.io.OutputStream;
import java.net.HttpURLConnection;
import java.net.URL;
import java.net.URLEncoder;
import java.nio.charset.StandardCharsets;
import java.util.HashMap;
import java.util.LinkedHashMap;
import java.util.Map;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;

import lombok.extern.slf4j.Slf4j;

/**
 * Remote {@link ConnectorOffsetStore} — persists connector offsets on the EventMesh Runtime side
 * via HTTP ({@code GET/POST <adminUrl>/connector/offset}). {@code adminUrl} is the runtime admin
 * plane (port 10106 by default), not the traffic plane — see {@code ConnectorApplication}. This enables:
 * <ul>
 *   <li>Machine-failure survival: offset lives on the Runtime, not the connector process.</li>
 *   <li>Failover: a new connector process on a different machine fetches the offset and resumes.</li>
 *   <li>Centralized visibility: admin can query all connector offsets from one place.</li>
 * </ul>
 */
@Slf4j
public class RemoteOffsetStore implements ConnectorOffsetStore {

    /** Synthetic connector id used only to probe that the Runtime's offset endpoint answers. */
    private static final String AVAILABILITY_PROBE_ID = "__availability_probe__";

    private final String adminUrl;
    private final String adminToken;
    private final ObjectMapper mapper = new ObjectMapper();

    public RemoteOffsetStore(String adminUrl) {
        this(adminUrl, "");
    }

    public RemoteOffsetStore(String adminUrl, String adminToken) {
        this.adminUrl = adminUrl.endsWith("/")
            ? adminUrl.substring(0, adminUrl.length() - 1)
            : adminUrl;
        this.adminToken = adminToken == null ? "" : adminToken;
    }

    @Override
    public void put(String key, String value) {
        Map<String, Object> body = new LinkedHashMap<>();
        body.put("connectorId", key);
        body.put("offset", value);
        HttpURLConnection conn = null;
        try {
            conn = (HttpURLConnection) new URL(adminUrl + "/connector/offset").openConnection();
            conn.setRequestMethod("POST");
            ConnectorApplication.applyAdminAuthorization(conn, adminToken);
            conn.setDoOutput(true);
            conn.setRequestProperty("Content-Type", "application/json");
            conn.setConnectTimeout(5000);
            conn.setReadTimeout(10000);
            try (OutputStream os = conn.getOutputStream()) {
                os.write(mapper.writeValueAsBytes(body));
            }
            int status = conn.getResponseCode();
            if (status != 200) {
                throw new java.io.IOException("HTTP " + status);
            }
            conn.getInputStream().close();
        } catch (java.io.IOException failure) {
            throw new IllegalStateException("Cannot write remote checkpoint " + key, failure);
        } finally {
            if (conn != null) {
                conn.disconnect();
            }
        }
    }

    @Override
    public String get(String key) {
        HttpURLConnection conn = null;
        try {
            conn = (HttpURLConnection) new URL(
                adminUrl + "/connector/offset?connectorId=" + URLEncoder.encode(key, StandardCharsets.UTF_8))
                .openConnection();
            conn.setRequestMethod("GET");
            ConnectorApplication.applyAdminAuthorization(conn, adminToken);
            conn.setConnectTimeout(5000);
            conn.setReadTimeout(10000);
            int status = conn.getResponseCode();
            if (status != 200) {
                throw new java.io.IOException("HTTP " + status);
            }
            try (var input = conn.getInputStream()) {
                JsonNode response = mapper.readTree(input);
                if (response == null || !response.path("offset").isTextual()) {
                    throw new java.io.IOException("Missing checkpoint field");
                }
                String offset = response.get("offset").textValue();
                return offset.isEmpty() ? null : offset;
            }
        } catch (java.io.IOException failure) {
            throw new IllegalStateException("Cannot read remote checkpoint " + key, failure);
        } finally {
            if (conn != null) {
                conn.disconnect();
            }
        }
    }

    @Override
    public Map<String, String> all() {
        // #5444: list the checkpoints the Runtime actually holds. Returning an empty map made the
        // Connector Runtime's /offsets view report "no offsets" while checkpoints did exist.
        Map<String, String> out = new HashMap<>();
        try {
            HttpURLConnection conn = (HttpURLConnection) new URL(adminUrl + "/connector/offset").openConnection();
            conn.setRequestMethod("GET");
            ConnectorApplication.applyAdminAuthorization(conn, adminToken);
            conn.setConnectTimeout(5000);
            conn.setReadTimeout(10000);
            if (conn.getResponseCode() != 200) {
                log.warn("remote offset listing failed: status {}", conn.getResponseCode());
                return out;
            }
            JsonNode resp = mapper.readTree(conn.getInputStream().readAllBytes());
            JsonNode offsets = resp.get("offsets");
            if (offsets != null && offsets.isObject()) {
                offsets.fields().forEachRemaining(e -> out.put(e.getKey(), e.getValue().asText()));
            }
        } catch (Exception e) {
            log.warn("remote offset listing failed: {}", e.toString());
        }
        return out;
    }

    /**
     * Probe the Runtime's offset endpoint (issue #5444). A false return means "the store cannot be
     * read right now" — the caller must not treat that as "this connector has no checkpoint".
     */
    @Override
    public boolean isAvailable() {
        try {
            HttpURLConnection conn = (HttpURLConnection) new URL(
                adminUrl + "/connector/offset?connectorId=" + AVAILABILITY_PROBE_ID).openConnection();
            conn.setRequestMethod("GET");
            ConnectorApplication.applyAdminAuthorization(conn, adminToken);
            conn.setConnectTimeout(5000);
            conn.setReadTimeout(10000);
            int status = conn.getResponseCode();
            conn.getInputStream().close();
            return status == 200;
        } catch (Exception e) {
            log.warn("remote offset store unavailable: {}", e.toString());
            return false;
        }
    }

    @Override
    public void flush() {
        // Remote store is write-through; nothing to flush.
    }

    @Override
    public void close() {
        // No local resources to release.
    }
}
