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

package org.apache.eventmesh.runtime.cluster;

import org.apache.eventmesh.runtime.meta.MetaStore;
import org.apache.eventmesh.runtime.ratelimit.RateLimit;
import org.apache.eventmesh.runtime.ratelimit.RateLimitSnapshotSink;

import java.util.HashMap;
import java.util.Map;

import com.fasterxml.jackson.databind.DeserializationFeature;
import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;

import lombok.extern.slf4j.Slf4j;

/**
 * Dynamic configuration hot-reload (§13.6.3). Watches Meta for rule changes and pushes them into
 * the runtime without a restart:
 * <ul>
 *   <li>{@code /em/ratelimit/rules} → {@link RateLimitSnapshotSink#replaceMetaRateLimits} (per-topic
 *       rate-limit rules, §13.6.1).</li>
 * </ul>
 *
 * <p>On start it registers the watch before reading the current value, so it cannot miss concurrent
 * changes. Rule format: {@code [{"topic":"orders","capacity":100,"rate":10.0}, ...]}. When Meta is
 * unavailable the watch simply stops firing; the last-applied rules stay in force (§13.2.9
 * degraded mode).</p>
 *
 * <p>ACL rule hot-reload ({@code /em/acl/rules} → {@code AclFilter.setRules}) is wired once the
 * security filter chain is boot-strapped (G14 Filter boot wiring) — the {@link MetaStore} watch
 * itself is generic.</p>
 */
@Slf4j
public class DynamicConfigWatcher implements AutoCloseable {

    private MetaStore.Registration registration;

    @Override
    public void close() {
        if (registration != null) {
            registration.close();
        }
    }

    private static final String RATELIMIT_KEY = "/em/ratelimit/rules";

    private final MetaStore meta;
    private final RateLimitSnapshotSink rateLimitSink;
    private final ObjectMapper mapper = new ObjectMapper().enable(DeserializationFeature.FAIL_ON_TRAILING_TOKENS);

    public DynamicConfigWatcher(MetaStore meta, RateLimitSnapshotSink rateLimitSink) {
        this.meta = meta;
        this.rateLimitSink = rateLimitSink;
    }

    /** Read the current rules once, then watch for changes. */
    public void start() {
        registration = meta.subscribe(RATELIMIT_KEY, (key, value, deleted) -> {
            if (RATELIMIT_KEY.equals(key)) {
                onUpdate(value, deleted);
            }
        });
        String initial = meta.get(RATELIMIT_KEY);
        synchronized (this) {
            if (!receivedUpdate && initial != null) {
                applyRateLimitRules(initial);
            }
        }
        log.info("dynamic config watcher started (rate-limit rules from Meta {})", RATELIMIT_KEY);
    }

    private boolean receivedUpdate;

    private synchronized void onUpdate(String value, boolean deleted) {
        receivedUpdate = true;
        if (deleted) {
            rateLimitSink.replaceMetaRateLimits(Map.of());
        } else if (value != null) {
            applyRateLimitRules(value);
        }
    }

    private void applyRateLimitRules(String json) {
        try {
            JsonNode node = mapper.readTree(json);
            if (!node.isArray()) {
                log.warn("rate-limit rules payload is not an array: {}", json);
                return;
            }
            Map<String, RateLimit> snapshot = new HashMap<>();
            for (JsonNode rule : node) {
                JsonNode topic = rule.path("topic");
                JsonNode capacity = rule.path("capacity");
                JsonNode rate = rule.path("rate");
                if (!topic.isTextual() || topic.textValue().isBlank() || !capacity.isIntegralNumber()
                    || !capacity.canConvertToLong() || capacity.longValue() < 0 || !rate.isNumber()
                    || !Double.isFinite(rate.doubleValue()) || rate.doubleValue() < 0 || snapshot.containsKey(topic.textValue())) {
                    throw new IllegalArgumentException("Invalid or duplicate rate-limit rule");
                }
                snapshot.put(topic.textValue(), new RateLimit(capacity.longValue(), rate.doubleValue()));
            }
            rateLimitSink.replaceMetaRateLimits(snapshot);
            log.info("applied {} rate-limit rule(s) from Meta", snapshot.size());
        } catch (Exception e) {
            log.warn("failed to apply rate-limit rules from Meta: {}", e.toString());
        }
    }
}
