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

package org.apache.eventmesh.runtime.delivery;

/**
 * Acknowledgement callback a {@link PushChannel} receives with each delivery. The channel MUST
 * call exactly one of {@link #ack()} or {@link #nack(Throwable)} when the subscriber has responded
 * (or, on timeout, the {@link ReliableDispatcher} redelivers without either being called).
 */
public interface AckCallback {

    /**
     * Subscriber confirmed receipt; the dispatcher advances the offset and retires the delivery.
     */
    void ack();

    default boolean tryAck() {
        ack();
        return true;
    }

    /**
     * Subscriber rejected the delivery; the dispatcher schedules a retry.
     */
    void nack(Throwable reason);
}
