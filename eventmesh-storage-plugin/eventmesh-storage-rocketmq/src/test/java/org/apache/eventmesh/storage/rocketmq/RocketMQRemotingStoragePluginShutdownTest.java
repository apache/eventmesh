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

package org.apache.eventmesh.storage.rocketmq;

import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertNotSame;
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.apache.eventmesh.storage.rocketmq.storage.RocketMQRemotingStoragePlugin;

import java.lang.reflect.Field;
import java.nio.file.Path;
import java.util.Properties;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

/**
 * Regression test for the shared-SPI-singleton lifecycle: shutdown() must clear the
 * NettyRemotingClient reference. Otherwise isStarted()/isClosed() report stale state and
 * the idempotent init() guard silently reuses a dead client for every later caller in the JVM.
 *
 * <p>No broker is required: NettyRemotingClient.start() only spins up local event loops;
 * it does not connect until the first remoting invocation.</p>
 */
public class RocketMQRemotingStoragePluginShutdownTest {

    @TempDir
    private Path offsetDir;

    @Test
    public void testShutdownClearsClientAndReinitCreatesFreshOne() throws Exception {
        RocketMQRemotingStoragePlugin plugin = new RocketMQRemotingStoragePlugin();
        Properties props = new Properties();
        props.setProperty("namesrvAddr", "127.0.0.1:9876");
        props.setProperty("eventmesh.offset.path", offsetDir.toString());

        try {
            plugin.init(props);
            assertTrue(plugin.isStarted(), "init() must start the remoting client");
            assertFalse(plugin.isClosed(), "init() must leave the plugin open");
            Object firstClient = remotingClientOf(plugin);
            assertNotNull(firstClient, "init() must create a NettyRemotingClient");

            plugin.shutdown();
            assertTrue(plugin.isClosed(), "shutdown() must mark the plugin closed");
            assertFalse(plugin.isStarted(), "shutdown() must mark the plugin stopped");

            plugin.init(props);
            assertTrue(plugin.isStarted(), "re-init after shutdown must start a fresh client");
            Object secondClient = remotingClientOf(plugin);
            assertNotNull(secondClient, "re-init must create a NettyRemotingClient");
            assertNotSame(firstClient, secondClient,
                "init() must not reuse the shut-down client — a dead singleton breaks all later sends");
        } finally {
            plugin.shutdown();
        }
    }

    private static Object remotingClientOf(RocketMQRemotingStoragePlugin plugin) throws Exception {
        Field field = RocketMQRemotingStoragePlugin.class.getDeclaredField("remotingClient");
        field.setAccessible(true);
        return field.get(plugin);
    }
}
