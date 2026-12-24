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

package org.apache.eventmesh.storage.rocketmq5.storage;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertNotEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;

import org.apache.eventmesh.api.storage.StorageCapabilities;
import org.apache.eventmesh.api.storage.StorageCapabilities.DeferredPopAck;
import org.apache.eventmesh.api.storage.StorageCapabilities.ExplicitOffsetCommit;
import org.apache.eventmesh.api.storage.StorageCapabilities.LiteTopic;
import org.apache.eventmesh.api.storage.StorageCapabilities.PartitionAssignment;
import org.apache.eventmesh.api.storage.StorageCapabilities.TopicManagement;
import org.apache.eventmesh.api.storage.tck.MeshStoragePluginTCK;
import org.apache.eventmesh.storage.rocketmq5.storage.RocketMQ5RemotingStoragePlugin.PopBatch;

import org.apache.rocketmq.common.message.MessageAccessor;
import org.apache.rocketmq.common.message.MessageConst;
import org.apache.rocketmq.common.message.MessageExt;
import org.apache.rocketmq.remoting.protocol.header.PopMessageResponseHeader;

import java.util.Set;

import org.junit.jupiter.api.Test;

/**
 * TCK wiring for the RocketMQ 5.x storage plugin. Asserts RocketMQ 5.x declares the
 * capabilities it actually supports: 3 universal + DeferredPopAck + LiteTopic. Notably
 * does NOT declare EndOffsetQuery or AlignPullOffset (broker-managed POP, no client-side
 * pull cursor to rewind).
 */
public class RocketMQ5RemotingStoragePluginTCKTest extends MeshStoragePluginTCK<RocketMQ5RemotingStoragePlugin> {

    @Override
    protected RocketMQ5RemotingStoragePlugin newPlugin() {
        return new RocketMQ5RemotingStoragePlugin();
    }

    @Override
    protected Set<Class<?>> expectedCapabilities() {
        return Set.of(
            TopicManagement.class,
            PartitionAssignment.class,
            ExplicitOffsetCommit.class,
            DeferredPopAck.class,
            LiteTopic.class
        );
    }

    @SuppressWarnings("unused")
    private static final Class<?> OUTER = StorageCapabilities.class;

    @Test
    void firstPopUsesPerQueueCheckpointAndDistinctSparseOffsets() {
        var batch = batch("0 0 20;0 1 7", "0 0 20,24;0 1 8");
        var first = batch.receipt("orders", message("orders", 0, 20));
        var otherQueue = batch.receipt("orders", message("orders", 1, 8));
        var second = batch.receipt("orders", message("orders", 0, 24));
        assertEquals("20 12345 30000 2 0 broker-a 0 20", first.getExtraInfo());
        assertEquals("7 12345 30000 2 0 broker-a 1 8", otherQueue.getExtraInfo());
        assertEquals("20 12345 30000 2 0 broker-a 0 24", second.getExtraInfo());
        assertNotEquals(first.getExtraInfo(), second.getExtraInfo());
        assertEquals(24L, second.getOffset());
        assertEquals("orders", second.getTopic());
        assertEquals("broker-a", second.getBrokerName());
    }

    @Test
    void brokerReceiptRoutesRetryToItsPhysicalQueue() {
        var batch = batch(null, null);
        var retry = message("orders", 1, 24);
        String token = "0 12345 30000 2 1 broker-a 0 3";
        MessageAccessor.putProperty(retry, MessageConst.PROPERTY_POP_CK, token);
        var receipt = batch.receipt("orders", retry);
        assertEquals(token, receipt.getExtraInfo());
        assertEquals("%RETRY%eventmesh-rocketmq5-pop_orders", receipt.getTopic());
        assertEquals(0, receipt.getQueueId());
        assertEquals(3L, receipt.getOffset());
    }

    @Test
    void actualRetryTopicUsesRetryCheckpointInsteadOfOriginalQueue() {
        var batch = batch("0 0 8;2 0 1", "0 0 8;2 0 3");
        String retryTopic = "%RETRY%eventmesh-rocketmq5-pop+orders";
        var retry = batch.receipt("orders", message(retryTopic, 0, 3));
        assertEquals(retryTopic, retry.getTopic());
        assertEquals("1 12345 30000 2 2 broker-a 0 3", retry.getExtraInfo());
    }

    @Test
    void missingOrInconsistentOffsetsDoNotCreateAnAckForAnotherMessage() {
        var batch = batch("0 0 7", "0 0 8,10");
        var missing = message("orders", 0, 9);
        assertThrows(IllegalArgumentException.class, () -> batch.receipt("orders", missing));
        assertThrows(IllegalArgumentException.class, () -> batch(null, null).receipt("orders", missing));
        assertThrows(IllegalArgumentException.class, () -> batch.receipt("orders", message("unrelated", 0, 8)));
        MessageAccessor.putProperty(missing, MessageConst.PROPERTY_POP_CK, "broken");
        assertThrows(IllegalArgumentException.class, () -> batch.receipt("orders", missing));
    }

    private static PopBatch batch(String starts, String offsets) {
        var header = new PopMessageResponseHeader();
        header.setPopTime(12345);
        header.setInvisibleTime(30000);
        header.setReviveQid(2);
        header.setStartOffsetInfo(starts);
        header.setMsgOffsetInfo(offsets);
        return new PopBatch(header, "broker-a");
    }

    private static MessageExt message(String topic, int queue, long offset) {
        var message = new MessageExt();
        message.setTopic(topic);
        message.setQueueId(queue);
        message.setQueueOffset(offset);
        return message;
    }
}
