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

package org.apache.eventmesh.agent.plugin.httpfetch;

import org.apache.eventmesh.agent.tool.AgentTool;
import org.apache.eventmesh.common.util.UrlGuard;

import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.net.URI;
import java.net.http.HttpClient;
import java.net.http.HttpRequest;
import java.net.http.HttpResponse;
import java.nio.charset.StandardCharsets;
import java.time.Duration;
import java.util.LinkedHashMap;
import java.util.Map;

import com.fasterxml.jackson.databind.ObjectMapper;

/**
 * Reference {@link AgentTool} implementation shipped as the first in-tree agent plugin: fetches a
 * URL and returns the body (truncated) as the tool result for the model. Deployed via the
 * META-INF/eventmesh service file; enable with {@code -Dagent.tools.spi=http-fetch}.
 *
 * <p><b>Security model (issue #5448).</b> This tool performs outbound HTTP requests on the
 * model's behalf, so the URL is attacker-controlled input. Three layers bound it:</p>
 * <ul>
 *   <li>{@link UrlGuard} — deny-by-default URL policy: http/https only, host allow-list, default
 *       ports only, and no host that resolves to a loopback / link-local / private / CGNAT /
 *       metadata address. With no {@code agent.tools.httpfetch.allowHosts} configured, every
 *       request is refused.</li>
 *   <li>redirects are <b>not</b> followed. A 3xx response is reported to the model with its
 *       {@code Location}, so the model has to ask for the next URL explicitly and it goes through
 *       the policy again. This removes the redirect-based bypass instead of trying to re-validate
 *       each hop.</li>
 *   <li>{@link RequestBudget} — global concurrency and per-minute caps, plus a response-size cap
 *       enforced while reading rather than after truncation.</li>
 * </ul>
 */
public class HttpFetchTool implements AgentTool {

    private static final ObjectMapper MAPPER = new ObjectMapper();

    private static final int MAX_BODY_CHARS = 4000;

    /** Hard cap on bytes read from a response, enforced while streaming (default 1 MiB). */
    private static final int MAX_BODY_BYTES = Integer.getInteger("agent.tools.httpfetch.maxBodyBytes", 1024 * 1024);

    private final HttpClient http = HttpClient.newBuilder()
        .connectTimeout(Duration.ofSeconds(10))
        // #5448: never follow redirects — a 3xx would otherwise let a public URL bounce the
        // request to an internal address that the URL policy would have rejected.
        .followRedirects(HttpClient.Redirect.NEVER)
        .build();

    private final UrlGuard guard;
    private final RequestBudget budget;

    /** SPI entry point: policy and budget come from system properties. */
    public HttpFetchTool() {
        this(UrlGuard.fromSystemProperties(), RequestBudget.fromSystemProperties());
    }

    public HttpFetchTool(UrlGuard guard, RequestBudget budget) {
        this.guard = guard;
        this.budget = budget;
    }

    @Override
    public String name() {
        return "http-fetch";
    }

    @Override
    public String description() {
        return "Fetch an HTTP/HTTPS URL from an operator-approved allow-list and return the response body "
            + "(text, truncated). Redirects are not followed; a 3xx response is returned with its Location.";
    }

    @Override
    public String parametersJsonSchema() {
        return MAPPER.valueToTree(Map.of(
            "type", "object",
            "properties", Map.of(
                "url", Map.of("type", "string", "description", "absolute http(s) URL to fetch")),
            "required", java.util.List.of("url"))).toString();
    }

    @Override
    public String invoke(Map<String, Object> args) throws Exception {
        Object raw = args == null ? null : args.get("url");
        if (raw == null) {
            return error("missing required argument 'url'");
        }
        URI uri;
        try {
            uri = URI.create(String.valueOf(raw));
        } catch (IllegalArgumentException e) {
            return error("url is not a valid URI");
        }
        try {
            guard.validate(uri);
        } catch (SecurityException e) {
            // Policy rejections are reported to the model as data, never as a stack trace.
            return error("blocked by http-fetch policy: " + e.getMessage());
        }

        budget.acquire();
        try {
            HttpRequest req = HttpRequest.newBuilder()
                .uri(uri)
                .timeout(Duration.ofSeconds(20))
                .GET()
                .build();
            HttpResponse<InputStream> resp = http.send(req, HttpResponse.BodyHandlers.ofInputStream());
            try (InputStream in = resp.body()) {
                String body = readBounded(in);
                Map<String, Object> out = new LinkedHashMap<>();
                out.put("status", resp.statusCode());
                out.put("body", truncate(body));
                // #5448: redirects are not followed, so hand the target back to the model; it has
                // to request it explicitly, which puts it through the policy again.
                resp.headers().firstValue("Location").ifPresent(location -> out.put("location", location));
                if (resp.statusCode() >= 300 && resp.statusCode() < 400) {
                    out.put("redirectNotFollowed", true);
                }
                return MAPPER.writeValueAsString(out);
            }
        } finally {
            budget.release();
        }
    }

    /** Read at most {@link #MAX_BODY_BYTES} bytes so an oversized response cannot exhaust memory. */
    private static String readBounded(InputStream in) throws IOException {
        byte[] buffer = new byte[8192];
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        int total = 0;
        int read;
        while (total < MAX_BODY_BYTES && (read = in.read(buffer)) != -1) {
            int allowed = Math.min(read, MAX_BODY_BYTES - total);
            out.write(buffer, 0, allowed);
            total += allowed;
        }
        return out.toString(StandardCharsets.UTF_8);
    }

    private static String truncate(String body) {
        if (body == null) {
            return "";
        }
        return body.length() > MAX_BODY_CHARS ? body.substring(0, MAX_BODY_CHARS) + "..." : body;
    }

    private static String error(String message) throws IOException {
        return MAPPER.writeValueAsString(Map.of("error", message));
    }
}
