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
 * #5701: settles the broker POP token a delivery was pulled under (RocketMQ 5.x POP mode). The
 * token must leave the pending state once the delivery leaves the retry loop: acknowledged when
 * the message is preserved for its target (client ACK or a confirmed DLQ copy), released when it
 * could not be preserved (the DLQ copy could not be written, or a cluster forward failed) so the
 * broker can redeliver the message instead of holding the token until its invisible time expires.
 *
 * <p>One settlement is shared by every delivery of a POP batch; each delivery settles it at most
 * once (see {@link ReliableDispatcher}).</p>
 */
public interface BrokerSettlement {

    /** The message is preserved for this delivery's target: acknowledge the token once the batch settles. */
    void acknowledge();

    /** The message could not be preserved for this delivery's target: release the token once the batch settles. */
    void release();
}
