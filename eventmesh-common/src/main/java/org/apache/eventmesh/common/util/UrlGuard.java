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

package org.apache.eventmesh.common.util;

import java.net.InetAddress;
import java.net.URI;
import java.net.UnknownHostException;
import java.util.Arrays;
import java.util.LinkedHashSet;
import java.util.Locale;
import java.util.Set;
import java.util.stream.Collectors;

/**
 * Deny-by-default outbound URL policy, shared by every runtime path that performs an HTTP request
 * towards a caller-chosen URL (issue #5448 for the http-fetch agent tool, issue #5484 for the
 * legacy gRPC bridge's webhook pushes).
 *
 * <p>Callers hand the guard a URL that is effectively attacker-controlled: without a policy it is
 * a server-side request forgery primitive that can read cloud instance metadata, probe internal
 * services and exfiltrate the responses.</p>
 *
 * <p>The policy is <b>deny by default</b>:</p>
 * <ul>
 *   <li>only {@code http} and {@code https} are accepted;</li>
 *   <li>the host must match an operator-provided allow-list ({@code *.suffix} wildcards);</li>
 *   <li>only default ports are allowed unless the port allow-list says otherwise
 *       (default {@code 80,443});</li>
 *   <li>every address the host resolves to must be a public address — loopback, link-local,
 *       site-local, unique-local, CGNAT, multicast, wildcard and the well-known cloud metadata
 *       endpoints are rejected unless {@code allowPrivate=true} is set explicitly for local
 *       development.</li>
 * </ul>
 *
 * <p>Resolution is checked for <em>all</em> returned addresses so that a name resolving to both a
 * public and an internal address is rejected. Redirects are not followed (callers must disable
 * them) so there is no second hop to re-validate.</p>
 */
public final class UrlGuard {

    /** Cloud metadata endpoints that must never be reachable through a guarded caller. */
    private static final Set<String> METADATA_ADDRESSES = Set.of(
        "169.254.169.254", // AWS / Azure / GCP / OpenStack
        "169.254.170.2",   // AWS ECS task metadata
        "100.100.100.200", // Alibaba Cloud
        "fd00:ec2::254");  // AWS IPv6

    private final Set<String> allowHosts;
    private final boolean allowPrivate;
    private final Set<Integer> allowPorts;
    /** Name of the operator property the host allow-list came from (rejection messages quote it). */
    private final String allowHostsProperty;

    public UrlGuard(Set<String> allowHosts, boolean allowPrivate, Set<Integer> allowPorts) {
        this(allowHosts, allowPrivate, allowPorts, "agent.tools.httpfetch.allowHosts");
    }

    /**
     * @param allowHostsProperty the system-property name to quote in host rejections so operators
     *                           know which knob to turn for this caller
     */
    public UrlGuard(Set<String> allowHosts, boolean allowPrivate, Set<Integer> allowPorts,
        String allowHostsProperty) {
        this.allowHosts = allowHosts == null ? Set.of() : Set.copyOf(allowHosts);
        this.allowPrivate = allowPrivate;
        this.allowPorts = allowPorts == null || allowPorts.isEmpty() ? Set.of(80, 443) : Set.copyOf(allowPorts);
        this.allowHostsProperty = allowHostsProperty == null || allowHostsProperty.isEmpty()
            ? "allowHosts" : allowHostsProperty;
    }

    /**
     * Build the http-fetch tool policy from system properties. With no
     * {@code agent.tools.httpfetch.allowHosts} configured the guard denies every request — the
     * operator has to opt in explicitly.
     *
     * @return the configured policy
     */
    public static UrlGuard fromSystemProperties() {
        return new UrlGuard(
            splitHosts(System.getProperty("agent.tools.httpfetch.allowHosts", "")),
            Boolean.parseBoolean(System.getProperty("agent.tools.httpfetch.allowPrivate", "false")),
            splitPorts(System.getProperty("agent.tools.httpfetch.allowPorts", "80,443")));
    }

    /**
     * Validate a URL against the policy.
     *
     * @param uri the absolute URL the caller asked for
     * @throws SecurityException when the URL is not permitted; the message is safe to return to
     *                           the caller because it contains no resolved addresses
     */
    public void validate(URI uri) {
        if (uri == null || !uri.isAbsolute()) {
            throw new SecurityException("url must be an absolute http(s) URL");
        }
        String scheme = uri.getScheme() == null ? "" : uri.getScheme().toLowerCase(Locale.ROOT);
        if (!"http".equals(scheme) && !"https".equals(scheme)) {
            throw new SecurityException("scheme '" + scheme + "' is not allowed (http/https only)");
        }
        String host = uri.getHost();
        if (host == null || host.isEmpty()) {
            throw new SecurityException("url must contain a host");
        }
        String normalizedHost = host.toLowerCase(Locale.ROOT);
        if (!hostAllowed(normalizedHost)) {
            throw new SecurityException("host '" + normalizedHost + "' is not in " + allowHostsProperty);
        }
        int port = uri.getPort() > 0 ? uri.getPort() : ("https".equals(scheme) ? 443 : 80);
        if (!allowPorts.contains(port)) {
            throw new SecurityException("port " + port + " is not in the allowPorts policy");
        }
        if (!allowPrivate) {
            rejectInternalAddresses(normalizedHost);
        }
    }

    private boolean hostAllowed(String host) {
        for (String pattern : allowHosts) {
            String p = pattern.toLowerCase(Locale.ROOT);
            if (p.equals(host)) {
                return true;
            }
            if (p.startsWith("*.") && host.endsWith(p.substring(1)) && host.length() > p.length() - 1) {
                return true;
            }
        }
        return false;
    }

    private void rejectInternalAddresses(String host) {
        InetAddress[] addresses;
        try {
            addresses = InetAddress.getAllByName(host);
        } catch (UnknownHostException e) {
            throw new SecurityException("host '" + host + "' could not be resolved");
        }
        if (addresses.length == 0) {
            throw new SecurityException("host '" + host + "' could not be resolved");
        }
        for (InetAddress address : addresses) {
            if (isInternal(address)) {
                throw new SecurityException("host '" + host + "' resolves to a non-public address, which is not allowed");
            }
        }
    }

    private static boolean isInternal(InetAddress address) {
        if (address.isLoopbackAddress()
            || address.isLinkLocalAddress()
            || address.isSiteLocalAddress()
            || address.isMulticastAddress()
            || address.isAnyLocalAddress()) {
            return true;
        }
        String text = address.getHostAddress().toLowerCase(Locale.ROOT);
        if (METADATA_ADDRESSES.contains(text)) {
            return true;
        }
        byte[] raw = address.getAddress();
        if (raw.length == 4) {
            int first = raw[0] & 0xff;
            int second = raw[1] & 0xff;
            // 100.64.0.0/10 — carrier-grade NAT, reachable inside many cloud VPCs.
            if (first == 100 && second >= 64 && second <= 127) {
                return true;
            }
            // 192.0.0.0/24 (IETF protocol assignments) and 198.18.0.0/15 (benchmarking).
            if (first == 192 && second == 0) {
                return true;
            }
            if (first == 198 && (second == 18 || second == 19)) {
                return true;
            }
            return false;
        }
        if (raw.length == 16) {
            // fc00::/7 — IPv6 unique local addresses (Java's isSiteLocalAddress only covers fec0::/10).
            return (raw[0] & 0xfe) == 0xfc;
        }
        return false;
    }

    private static Set<String> splitHosts(String value) {
        if (value == null || value.isBlank()) {
            return Set.of();
        }
        return Arrays.stream(value.split(","))
            .map(String::trim)
            .filter(s -> !s.isEmpty())
            .collect(Collectors.toCollection(LinkedHashSet::new));
    }

    private static Set<Integer> splitPorts(String value) {
        if (value == null || value.isBlank()) {
            return Set.of(80, 443);
        }
        Set<Integer> ports = new LinkedHashSet<>();
        for (String part : value.split(",")) {
            String trimmed = part.trim();
            if (trimmed.isEmpty()) {
                continue;
            }
            try {
                ports.add(Integer.parseInt(trimmed));
            } catch (NumberFormatException e) {
                throw new IllegalArgumentException("allowPorts policy contains a non-numeric entry: "
                    + trimmed, e);
            }
        }
        return ports.isEmpty() ? Set.of(80, 443) : ports;
    }
}
