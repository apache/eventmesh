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

package org.apache.eventmesh.runtime.edge;

/**
 * Outcome of a subscriber ACK against the reliability layer (issue #5711).
 *
 * <p>HTTP, WebSocket control frames and the gRPC stream all acknowledge a delivery id; only the
 * transport's rendering differs. This enum is the shared result of
 * {@link AckStateMachine#acknowledge}: each outcome carries the HTTP status the HTTP edge
 * answers with and whether the delivery was completed.</p>
 */
public enum AckOutcome {

    /** The delivery was completed; its offset advanced. */
    ACKED(200, true),
    /** The delivery belongs to another client; the ACK was refused. */
    FOREIGN_CLIENT(403, false),
    /** No delivery with that id is known here. */
    UNKNOWN(404, false),
    /** This instance was fenced off the partition; the broker redelivers to the new owner. */
    FENCED(409, false),
    /** The delivery is still tracked and the checkpoint failed; the client must retry. */
    PENDING(503, false);

    private final int httpStatus;
    private final boolean accepted;

    AckOutcome(int httpStatus, boolean accepted) {
        this.httpStatus = httpStatus;
        this.accepted = accepted;
    }

    /** The HTTP status this outcome maps to. */
    public int httpStatus() {
        return httpStatus;
    }

    /** True when the delivery was acknowledged (only {@link #ACKED}). */
    public boolean accepted() {
        return accepted;
    }
}
