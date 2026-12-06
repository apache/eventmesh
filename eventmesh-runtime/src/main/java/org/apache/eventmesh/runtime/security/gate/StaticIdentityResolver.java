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

package org.apache.eventmesh.runtime.security.gate;

import java.nio.charset.StandardCharsets;
import java.security.MessageDigest;
import java.util.LinkedHashMap;
import java.util.Map;
import java.util.Set;

/**
 * Static, configuration-driven {@link IdentityResolver} (issue #5455).
 *
 * <p>Reads a comma-separated identity map from {@code -Deventmesh.security.identities}:</p>
 *
 * <pre>{@code
 * tokenA=tenantA:clientA,tokenB=tenantB,tokenC=tenantC:clientC
 * }</pre>
 *
 * <p>The token may be presented bare or as {@code Bearer <token>}. Lookup is constant-time over
 * the configured tokens, so a wrong token costs the same as a right one.</p>
 */
public final class StaticIdentityResolver implements IdentityResolver {

    /** System property holding the {@code token=tenant[:clientId]} map. */
    public static final String IDENTITIES_PROPERTY = "eventmesh.security.identities";

    private final Map<String, Identity> identities;

    public StaticIdentityResolver(Map<String, Identity> identities) {
        this.identities = new LinkedHashMap<>(identities);
    }

    /** Build from the {@code eventmesh.security.identities} system property; empty when unset. */
    public static StaticIdentityResolver fromSystemProperty() {
        return parse(System.getProperty(IDENTITIES_PROPERTY));
    }

    /**
     * Parse a {@code token=tenant[:clientId],...} spec. Malformed entries are skipped rather than
     * failing boot — an operator typo must not take the whole runtime down, and an unmapped token
     * simply resolves to no identity (the auth filter then rejects it).
     */
    public static StaticIdentityResolver parse(String spec) {
        Map<String, Identity> map = new LinkedHashMap<>();
        if (spec == null || spec.isBlank()) {
            return new StaticIdentityResolver(map);
        }
        for (String entry : spec.split(",")) {
            String trimmed = entry.trim();
            int eq = trimmed.indexOf('=');
            if (eq <= 0 || eq == trimmed.length() - 1) {
                continue;
            }
            String token = trimmed.substring(0, eq).trim();
            String binding = trimmed.substring(eq + 1).trim();
            int colon = binding.indexOf(':');
            String tenant = colon < 0 ? binding : binding.substring(0, colon).trim();
            String clientId = colon < 0 || colon == binding.length() - 1
                ? null : binding.substring(colon + 1).trim();
            if (token.isEmpty() || tenant.isEmpty()) {
                continue;
            }
            map.put(token, Identity.of(tenant, clientId));
        }
        return new StaticIdentityResolver(map);
    }

    /** Number of configured credentials (for boot logging). */
    public int size() {
        return identities.size();
    }

    /** Every tenant this resolver can bind a credential to (for boot logging). */
    public Set<String> tenants() {
        return Set.copyOf(identities.values().stream().map(Identity::tenantId).toList());
    }

    @Override
    public Identity resolve(String credential) {
        String token = stripBearer(credential);
        if (token == null || token.isEmpty()) {
            return null;
        }
        // Constant-time scan: never short-circuit on the first mismatching byte.
        Identity match = null;
        byte[] presented = token.getBytes(StandardCharsets.UTF_8);
        for (Map.Entry<String, Identity> e : identities.entrySet()) {
            if (MessageDigest.isEqual(e.getKey().getBytes(StandardCharsets.UTF_8), presented)) {
                match = e.getValue();
            }
        }
        return match;
    }

    private static String stripBearer(String credential) {
        if (credential == null) {
            return null;
        }
        String trimmed = credential.trim();
        return trimmed.regionMatches(true, 0, "Bearer ", 0, "Bearer ".length())
            ? trimmed.substring("Bearer ".length()).trim() : trimmed;
    }
}
