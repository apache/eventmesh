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

package org.apache.eventmesh.runtime.security;

import org.apache.eventmesh.runtime.security.gate.AuditSink;
import org.apache.eventmesh.runtime.security.gate.LoggingAuditSink;
import org.apache.eventmesh.runtime.security.gate.QuotaManager;
import org.apache.eventmesh.runtime.security.gate.SecurityGate;
import org.apache.eventmesh.runtime.security.gate.TenantQuotaManager;

import java.util.ArrayList;
import java.util.LinkedHashSet;
import java.util.List;
import java.util.Locale;
import java.util.Properties;
import java.util.Set;

import lombok.extern.slf4j.Slf4j;

/**
 * Builds the ingress {@link SecurityGate} from configuration (issue #5452).
 *
 * <p>Before this class nothing in production ever constructed a gate: {@code main()} only
 * forwarded one an embedder had injected, so a binary started through {@code main()} served every
 * endpoint with no authentication, no authorization, no quota and no audit — while the surrounding
 * code and docs read as if the runtime were protected.</p>
 *
 * <h2>Configuration</h2>
 * <ul>
 *   <li>{@code eventmesh.security.mode} — {@code warn} (default), {@code required} or
 *       {@code disabled}. {@code warn} logs one prominent warning when no credential source is
 *       configured; {@code required} refuses to start; {@code disabled} stays silent.</li>
 *   <li>{@code eventmesh.security.tokens} — comma-separated accepted credentials. Both
 *       {@code Authorization: <token>} and {@code Authorization: Bearer <token>} are accepted.</li>
 *   <li>{@code eventmesh.security.acl.rules} — {@code ;}-separated
 *       {@code effect:principal:resource:action[:priority]} rules, e.g.
 *       {@code ALLOW:clientA:orders:PUBLISH;DENY:*:internal.*:ANY:100}. An empty rule set means
 *       the ACL filter is not installed (token auth only).</li>
 *   <li>{@code eventmesh.security.quota.enabled} + {@code .connections/.subscriptions/
 *       .throughput/.backlog/.windowMs} — per-quota-key limits via {@link TenantQuotaManager}.</li>
 *   <li>{@code eventmesh.security.audit} — {@code true} installs {@link LoggingAuditSink}.</li>
 * </ul>
 *
 * <p>The default posture is documented, not silent: a single-tenant development instance keeps
 * working, but a multi-tenant deployment must set {@code eventmesh.security.mode=required} (or at
 * minimum configure tokens) — {@code required} turns "no credential source" into a startup
 * failure.</p>
 */
@Slf4j
public final class SecurityProfile {

    /** How the runtime reacts to having no credential source configured. */
    public enum Mode {
        /** Log one prominent warning and serve unauthenticated (default — single-tenant dev). */
        WARN,
        /** Refuse to start when no credential source is configured (multi-tenant). */
        REQUIRED,
        /** Never install a gate and never warn (explicit opt-out). */
        DISABLED
    }

    private final Mode mode;
    private final SecurityGate gate;
    private final String summary;

    private SecurityProfile(Mode mode, SecurityGate gate, String summary) {
        this.mode = mode;
        this.gate = gate;
        this.summary = summary;
    }

    public Mode mode() {
        return mode;
    }

    /** The gate to install on every ingress path, or {@code null} when nothing is configured. */
    public SecurityGate gate() {
        return gate;
    }

    public boolean isConfigured() {
        return gate != null;
    }

    public String summary() {
        return summary;
    }

    /** Build from system properties. */
    public static SecurityProfile fromSystemProperties() {
        return from(System.getProperties());
    }

    /** Build from an explicit property set (tests). */
    public static SecurityProfile from(Properties props) {
        Mode mode = parseMode(props.getProperty("eventmesh.security.mode", "warn"));
        if (mode == Mode.DISABLED) {
            return new SecurityProfile(mode, null, "disabled (eventmesh.security.mode=disabled)");
        }

        Set<String> tokens = parseTokens(props.getProperty("eventmesh.security.tokens", ""));
        List<AclRule> rules = parseRules(props.getProperty("eventmesh.security.acl.rules", ""));

        if (tokens.isEmpty()) {
            // No credential source: the runtime cannot authenticate anyone, so the ACL filter
            // would default-deny everything and the instance would be unusable. Refuse or warn.
            if (mode == Mode.REQUIRED) {
                throw new IllegalStateException("eventmesh.security.mode=required but no credential"
                    + " source is configured — set -Deventmesh.security.tokens=<token[,token]>");
            }
            log.error("==================================================================");
            log.error("EventMesh is starting UNAUTHENTICATED: no eventmesh.security.tokens");
            log.error("configured, so every endpoint accepts any caller and no audit/quota");
            log.error("policy is enforced. Do NOT use this posture for multi-tenant or");
            log.error("internet-facing deployments — set -Deventmesh.security.tokens=... and");
            log.error("-Deventmesh.security.mode=required.");
            log.error("==================================================================");
            return new SecurityProfile(mode, null, "unauthenticated (no tokens configured)");
        }

        List<IngressFilter> filters = new ArrayList<>();
        filters.add(new TokenAuthFilter(tokens));
        if (!rules.isEmpty()) {
            filters.add(new AclFilter(rules));
        }
        FilterChain chain = new FilterChain(filters);

        QuotaManager quota = buildQuota(props);
        AuditSink audit = Boolean.parseBoolean(props.getProperty("eventmesh.security.audit", "false"))
            ? LoggingAuditSink.INSTANCE : AuditSink.disabled();

        String summary = "tokens=" + tokens.size()
            + (rules.isEmpty() ? " acl=off" : " acl=" + rules.size() + " rule(s)")
            + " quota=" + quota.getClass().getSimpleName()
            + " audit=" + audit.getClass().getSimpleName();
        return new SecurityProfile(mode, new SecurityGate(chain, quota, audit), summary);
    }

    private static Mode parseMode(String raw) {
        try {
            return Mode.valueOf(raw.trim().toUpperCase(Locale.ROOT));
        } catch (IllegalArgumentException e) {
            throw new IllegalArgumentException("eventmesh.security.mode must be one of"
                + " warn|required|disabled, got '" + raw + "'", e);
        }
    }

    /**
     * Accept both {@code Authorization: <token>} and {@code Authorization: Bearer <token>}: the
     * HTTP edge hands the raw header value to the filter, so both spellings are registered.
     */
    private static Set<String> parseTokens(String csv) {
        Set<String> out = new LinkedHashSet<>();
        if (csv == null) {
            return out;
        }
        for (String raw : csv.split(",")) {
            String token = raw.trim();
            if (token.isEmpty()) {
                continue;
            }
            out.add(token);
            if (!token.regionMatches(true, 0, "Bearer ", 0, 7)) {
                out.add("Bearer " + token);
            }
        }
        return out;
    }

    private static List<AclRule> parseRules(String spec) {
        List<AclRule> rules = new ArrayList<>();
        if (spec == null || spec.trim().isEmpty()) {
            return rules;
        }
        for (String raw : spec.split(";")) {
            String rule = raw.trim();
            if (rule.isEmpty()) {
                continue;
            }
            String[] parts = rule.split(":");
            if (parts.length < 4) {
                throw new IllegalArgumentException("malformed eventmesh.security.acl.rules entry '"
                    + rule + "' — expected effect:principal:resource:action[:priority]");
            }
            AclRule.Effect effect = AclRule.Effect.valueOf(parts[0].trim().toUpperCase(Locale.ROOT));
            AclRule.Action action = AclRule.Action.valueOf(parts[3].trim().toUpperCase(Locale.ROOT));
            int priority = parts.length > 4 ? Integer.parseInt(parts[4].trim()) : 0;
            rules.add(new AclRule(parts[1].trim(), parts[2].trim(), action, effect, priority));
        }
        return rules;
    }

    private static QuotaManager buildQuota(Properties props) {
        if (!Boolean.parseBoolean(props.getProperty("eventmesh.security.quota.enabled", "false"))) {
            return QuotaManager.unlimited();
        }
        return new TenantQuotaManager(
            Long.parseLong(props.getProperty("eventmesh.security.quota.connections", "1000")),
            Long.parseLong(props.getProperty("eventmesh.security.quota.subscriptions", "1000")),
            Long.parseLong(props.getProperty("eventmesh.security.quota.throughput", "10000")),
            Long.parseLong(props.getProperty("eventmesh.security.quota.backlog", "10000")),
            Long.parseLong(props.getProperty("eventmesh.security.quota.windowMs", "1000")));
    }
}
