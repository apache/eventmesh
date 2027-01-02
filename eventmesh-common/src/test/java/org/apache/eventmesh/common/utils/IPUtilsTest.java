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

package org.apache.eventmesh.common.utils;

import java.util.Arrays;
import java.util.Collections;
import java.util.List;

import org.junit.jupiter.api.Assertions;
import org.junit.jupiter.api.Test;

import inet.ipaddr.IPAddress;
import inet.ipaddr.IPAddressString;

public class IPUtilsTest {

    private static final List<IPAddress> RESERVED_V4 = Arrays.asList(
        new IPAddressString("127.0.0.0/8").getAddress(),
        new IPAddressString("10.0.0.0/8").getAddress(),
        new IPAddressString("169.254.169.254/32").getAddress());
    private static final List<IPAddress> RESERVED_V6 = Collections.singletonList(
        new IPAddressString("::1/128").getAddress());

    @Test
    public void testLocalhostIP() {
        Assertions.assertNotNull(IPUtils.getLocalAddress());
    }

    @Test
    public void testReservedIpLiteralIsRejected() {
        Assertions.assertFalse(IPUtils.isValidDomainOrIp("127.0.0.1", RESERVED_V4, RESERVED_V6));
        Assertions.assertFalse(IPUtils.isValidDomainOrIp("169.254.169.254", RESERVED_V4, RESERVED_V6));
        Assertions.assertFalse(IPUtils.isValidDomainOrIp("10.1.2.3", RESERVED_V4, RESERVED_V6));
    }

    @Test
    public void testReservedIpInUrlIsRejected() {
        Assertions.assertFalse(IPUtils.isValidDomainOrIp("http://127.0.0.1:8080/callback", RESERVED_V4, RESERVED_V6));
        Assertions.assertFalse(IPUtils.isValidDomainOrIp("https://169.254.169.254/latest/meta-data", RESERVED_V4, RESERVED_V6));
    }

    @Test
    public void testReservedIpv6LiteralIsRejected() {
        Assertions.assertFalse(IPUtils.isValidDomainOrIp("::1", RESERVED_V4, RESERVED_V6));
    }

    @Test
    public void testPublicIpLiteralIsAllowed() {
        Assertions.assertTrue(IPUtils.isValidDomainOrIp("93.184.216.34", RESERVED_V4, RESERVED_V6));
    }
}
