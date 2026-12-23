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

/** A physical broker position, distinct from EventMesh's logical delivery offsets. */
public record PhysicalCursor(int partition, long offset) {

    public static Optional<PhysicalCursor> fromAttributes(Map<String, String> attributes) {
        String partition = attributes.get("emmqpartition");
        String offset = attributes.get("emmqoffset");
        if (partition == null || offset == null) {
            return Optional.empty();
        }
        try {
            int partitionNumber = Integer.parseInt(partition);
            long position = Long.parseLong(offset);
            if (partitionNumber >= 0 && position >= 0 && Integer.toString(partitionNumber).equals(partition)
                    && Long.toString(position).equals(offset)) {
                return Optional.of(new PhysicalCursor(partitionNumber, position));
            }
        } catch (NumberFormatException malformed) {
            return Optional.empty();
        }
        return Optional.empty();
    }

    public PhysicalCursor {
        if (partition < 0 || offset < 0) {
            throw new IllegalArgumentException("physical cursor partition and offset must be non-negative");
        }
    }
}
