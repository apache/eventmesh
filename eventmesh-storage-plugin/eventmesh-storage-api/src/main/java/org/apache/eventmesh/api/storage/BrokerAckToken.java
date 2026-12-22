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

package org.apache.eventmesh.api.storage;

import java.util.Map;
import java.util.Optional;

/** An opaque, backend-specific token used only to ACK a broker delivery. */
public record BrokerAckToken(String value) {

    public static Optional<BrokerAckToken> fromAttributes(Map<String, String> attributes) {
        String token = attributes.get("empopck");
        return token == null || token.isBlank() ? Optional.empty() : Optional.of(new BrokerAckToken(token));
    }

    public BrokerAckToken {
        if (value == null || value.isBlank()) {
            throw new IllegalArgumentException("broker ACK token must not be blank");
        }
    }
}
