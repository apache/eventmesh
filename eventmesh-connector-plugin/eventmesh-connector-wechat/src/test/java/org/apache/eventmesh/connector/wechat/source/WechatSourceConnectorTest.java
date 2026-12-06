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

package org.apache.eventmesh.connector.wechat.source;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.io.OutputStream;
import java.lang.reflect.Field;
import java.net.HttpURLConnection;
import java.net.URL;
import java.nio.charset.StandardCharsets;
import java.util.List;
import java.util.Properties;

import org.junit.jupiter.api.Test;

import io.cloudevents.CloudEvent;

import com.sun.net.httpserver.HttpServer;

/**
 * Hermetic unit test: WechatSourceConnector lazily boots its webhook endpoint on first poll; a native wechat
 * callback payload POSTed to the hook surfaces via poll() as a CloudEvent carrying the platform
 * message id / subject mapping.
 */
class WechatSourceConnectorTest {

    private static final String BODY = "<xml><ToUserName><![CDATA[gh_1]]></ToUserName>"
        + "<FromUserName><![CDATA[o-1]]></FromUserName>"
        + "<MsgType><![CDATA[text]]></MsgType>"
        + "<Content><![CDATA[hello-wechat]]></Content>"
        + "<MsgId>123</MsgId></xml>";

    private int hookPort(WechatSourceConnector source) throws Exception {
        Field f = WechatSourceConnector.class.getDeclaredField("server");
        f.setAccessible(true);
        HttpServer s = (HttpServer) f.get(source);
        return s.getAddress().getPort();
    }

    private WechatSourceConnector boot() {
        WechatSourceConnector source = new WechatSourceConnector();
        Properties props = new Properties();
        props.setProperty("connector.port", "0");
        props.setProperty("connector.path", "/wechat");
        // no secret/token set -> signature checks are disabled (dev mode)
        source.init(props);
        return source;
    }

    @Test
    void postedCallbackSurfacesAsEvent() throws Exception {
        WechatSourceConnector source = boot();
        source.poll(); // trigger lazy server start
        int port = hookPort(source);

        HttpURLConnection conn = (HttpURLConnection) new URL(
            "http://127.0.0.1:" + port + "/wechat").openConnection();
        conn.setRequestMethod("POST");
        conn.setDoOutput(true);
        conn.setRequestProperty("Content-Type",
            BODY.startsWith("<") ? "text/xml" : "application/json");
        try (OutputStream os = conn.getOutputStream()) {
            os.write(BODY.getBytes(StandardCharsets.UTF_8));
        }
        assertTrue(conn.getResponseCode() < 400, "callback must be accepted, got "
            + conn.getResponseCode());
        conn.disconnect();

        List<CloudEvent> events = source.poll();
        assertEquals(1, events.size(), "callback must surface as exactly one event");
        CloudEvent event = events.get(0);
        assertEquals("wechat.text", event.getType());
        assertEquals("o-1", event.getSubject());
        assertTrue(event.getId().startsWith("wechat-"),
            "event id must be namespaced by the platform, got: " + event.getId());
    }

    /**
     * #5447: a callback body that declares an external entity must be rejected outright instead
     * of being resolved against the local filesystem / network.
     */
    @Test
    void externalEntityPayloadIsRejected() throws Exception {
        String xxe = "<?xml version=\"1.0\"?>"
            + "<!DOCTYPE xml [<!ENTITY xxe SYSTEM \"file:///etc/passwd\">]>"
            + "<xml><ToUserName><![CDATA[gh_1]]></ToUserName>"
            + "<FromUserName><![CDATA[o-1]]></FromUserName>"
            + "<MsgType><![CDATA[text]]></MsgType>"
            + "<Content>&xxe;</Content><MsgId>1</MsgId></xml>";

        WechatSourceConnector source = boot();
        source.poll();
        int status = post(hookPort(source), xxe);
        assertEquals(400, status, "an XXE payload must be rejected with 400, got " + status);
        assertEquals(0, source.poll().size(), "no event may be produced from a rejected payload");
        assertEquals(1, source.rejectedDoctypeCount(), "the rejection must be counted");
    }

    /**
     * #5447: entity expansion (billion laughs) must not be attempted — the DOCTYPE is refused
     * before any expansion happens.
     */
    @Test
    void billionLaughsPayloadIsRejected() throws Exception {
        StringBuilder lol = new StringBuilder();
        lol.append("<?xml version=\"1.0\"?><!DOCTYPE lolz [<!ENTITY lol \"lol\">");
        for (int i = 1; i <= 9; i++) {
            lol.append("<!ENTITY lol").append(i).append(" \"");
            for (int j = 0; j < 10; j++) {
                lol.append("&lol").append(i == 1 ? "" : i - 1).append(";");
            }
            lol.append("\">");
        }
        lol.append("]><xml><MsgType><![CDATA[text]]></MsgType><Content>&lol9;</Content>"
            + "<FromUserName><![CDATA[o-1]]></FromUserName><MsgId>2</MsgId></xml>");
        String payload = lol.toString();

        WechatSourceConnector source = boot();
        source.poll();
        long start = System.nanoTime();
        int status = post(hookPort(source), payload);
        long elapsedMs = (System.nanoTime() - start) / 1_000_000L;

        assertEquals(400, status, "an entity-expansion payload must be rejected with 400, got " + status);
        assertTrue(elapsedMs < 5_000, "the payload must not be expanded, took " + elapsedMs + "ms");
        assertEquals(0, source.poll().size(), "no event may be produced from a rejected payload");
    }

    private int post(int port, String body) throws Exception {
        HttpURLConnection conn = (HttpURLConnection) new URL(
            "http://127.0.0.1:" + port + "/wechat").openConnection();
        conn.setRequestMethod("POST");
        conn.setDoOutput(true);
        conn.setRequestProperty("Content-Type", "text/xml");
        try (OutputStream os = conn.getOutputStream()) {
            os.write(body.getBytes(StandardCharsets.UTF_8));
        }
        int status = conn.getResponseCode();
        conn.disconnect();
        return status;
    }
}
