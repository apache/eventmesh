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

import java.util.Collections;
import java.util.Set;

/**
 * Binds a presented credential to an identity (issue #5455).
 *
 * <p>Before this existed, authentication and authorization were decoupled: {@code TokenAuthFilter}
 * only checked that the {@code Authorization} header was a member of a flat token set, while the
 * ACL principal and the quota key were taken from caller-supplied request fields — the
 * {@code emtenantid} CloudEvent extension on publish, the {@code clientId} in the body or query on
 * subscribe / poll. Any caller holding <i>any</i> valid token could therefore claim <i>any</i>
 * tenant: cross-tenant ACL bypass, quota evasion (charging another tenant's bucket) and audit
 * poisoning.</p>
 *
 * <p>The protocol edge resolves the credential through this SPI and builds the
 * {@link RequestContext} from the resolved identity. A tenant or client id supplied by the request
 * is only honored when it matches the resolved identity — a mismatch is rejected, never silently
 * overridden.</p>
 */
public interface IdentityResolver {

    /**
     * The identity a credential belongs to.
     *
     * @param tenantId the tenant namespace the credential is bound to (may be null)
     * @param clientId the client the credential is bound to (may be null)
     * @param roles    RBAC roles granted to the credential; never null
     * @param scopes   OAuth-style scopes granted to the credential; never null
     */
    record Identity(String tenantId, String clientId, Set<String> roles, Set<String> scopes) {

        public Identity {
            roles = roles == null ? Collections.emptySet() : Collections.unmodifiableSet(roles);
            scopes = scopes == null ? Collections.emptySet() : Collections.unmodifiableSet(scopes);
        }

        public static Identity of(String tenantId, String clientId) {
            return new Identity(tenantId, clientId, Collections.emptySet(), Collections.emptySet());
        }
    }

    /**
     * @param credential the raw {@code Authorization} header value (may be {@code "Bearer <token>"}),
     *                   or {@code null} when the caller presented none
     * @return the identity bound to the credential, or {@code null} when it is unknown — the edge
     *         then authorizes nothing on the caller's behalf and the auth filter rejects the request
     */
    Identity resolve(String credential);

    /**
     * A resolver that binds nothing. Deployments that have not configured an identity map keep the
     * legacy behaviour (the gate's auth filter still validates the token; the principal stays
     * request-derived), so enabling identity binding is an explicit, auditable choice.
     */
    static IdentityResolver unbound() {
        return credential -> null;
    }
}
