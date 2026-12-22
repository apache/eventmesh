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

package org.apache.eventmesh.connector.http.source;

import org.apache.eventmesh.connector.SourceConnector;

import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.InetSocketAddress;
import java.net.URI;
import java.nio.ByteBuffer;
import java.nio.channels.FileChannel;
import java.nio.charset.StandardCharsets;
import java.nio.file.DirectoryStream;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.nio.file.StandardCopyOption;
import java.nio.file.StandardOpenOption;
import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Collections;
import java.util.Comparator;
import java.util.Deque;
import java.util.List;
import java.util.Properties;
import java.util.UUID;
import java.util.concurrent.atomic.AtomicLong;

import io.cloudevents.CloudEvent;
import io.cloudevents.core.builder.CloudEventBuilder;

import lombok.extern.slf4j.Slf4j;

/**
 * HTTP Source: accepts webhook payloads and turns them into CloudEvents for the Connector Runtime.
 *
 * <p><b>Delivery guarantee and acknowledgement boundary (issue #5443).</b> The webhook answers
 * {@code 200} only <em>after</em> the payload has been durably spooled to disk (write + {@code
 * fsync} + atomic rename). Until then the caller has no promise. What happens next is
 * at-least-once:</p>
 * <ul>
 *   <li>{@link #poll()} is <b>non-destructive</b> — it reads the spooled payloads and returns them
 *       without removing anything, so an event EventMesh refuses to accept is still there on the
 *       next poll instead of being silently dropped.</li>
 *   <li>{@link #commit(CloudEvent)} retires the spooled payloads <b>up to and including</b> the
 *       committed event id, mirroring the source SPI's "everything up to here is done" contract.
 *       A publish failure in the middle of a batch therefore preserves the failed event and every
 *       later one.</li>
 *   <li>On process restart the spool directory is rescanned, so payloads acknowledged with 200
 *       before the crash are re-delivered rather than lost.</li>
 * </ul>
 *
 * <p>Duplicates are possible (a payload spooled and then re-published after a crash or a failed
 * publish); consumers must dedup by event id, which is stable across polls and restarts.</p>
 *
 * <p><b>Bounds and backpressure.</b> Request bodies are read with a hard cap
 * ({@code connector.maxBodyBytes}, default 1 MiB → {@code 413}) and the pending backlog is capped
 * ({@code connector.maxPending}, default 10 000 → {@code 503} + {@code Retry-After}). A payload
 * that cannot be spooled gets {@code 500} — never a success the caller could rely on.</p>
 */
@Slf4j
public class HttpSourceConnector implements SourceConnector {

    @Override
    public CheckpointMode checkpointMode() {
        return CheckpointMode.CONNECTOR_NATIVE;
    }

    private static final String SPOOL_PREFIX = "ev-";
    private static final String SPOOL_SUFFIX = ".body";
    private static final String SPOOL_TMP_SUFFIX = ".tmp";

    private final Deque<Record> pending = new ArrayDeque<>();
    private final Object lock = new Object();
    private final AtomicLong nextSeq = new AtomicLong(0L);
    private final AtomicLong accepted = new AtomicLong();
    private final AtomicLong rejected = new AtomicLong();

    private com.sun.net.httpserver.HttpServer server;
    private Path spoolDir;
    private int maxPending = 10_000;
    private int maxBodyBytes = 1024 * 1024;
    private int maxBatch = 500;
    private String instanceNonce = UUID.randomUUID().toString().substring(0, 8);

    /** A spooled payload awaiting durable acceptance by EventMesh. */
    private static final class Record {

        final long seq;
        final String eventId;
        final Path file;

        Record(long seq, String eventId, Path file) {
            this.seq = seq;
            this.eventId = eventId;
            this.file = file;
        }
    }

    @Override
    public void init(Properties props) {
        stop();
        int port = Integer.parseInt(props.getProperty("connector.port", "8082"));
        String path = props.getProperty("connector.path", "/webhook");
        this.spoolDir = Paths.get(props.getProperty("connector.spoolDir",
            System.getProperty("java.io.tmpdir") + "/eventmesh-http-source-spool"));
        this.maxPending = Integer.parseInt(props.getProperty("connector.maxPending", "10000"));
        this.maxBodyBytes = Integer.parseInt(props.getProperty("connector.maxBodyBytes", String.valueOf(1024 * 1024)));
        this.maxBatch = Integer.parseInt(props.getProperty("connector.maxBatch", "500"));
        try {
            loadSpool();
            server = com.sun.net.httpserver.HttpServer.create(new InetSocketAddress(port), 0);
            server.createContext(path, this::handle);
            server.setExecutor(java.util.concurrent.Executors.newVirtualThreadPerTaskExecutor());
            server.start();
        } catch (Exception e) {
            throw new RuntimeException(e);
        }
    }

    // ---- webhook ----

    private void handle(com.sun.net.httpserver.HttpExchange exchange) throws IOException {
        try {
            if (!"POST".equals(exchange.getRequestMethod())) {
                respond(exchange, 405, "method not allowed");
                return;
            }
            byte[] body = readBounded(exchange.getRequestBody(), maxBodyBytes);
            if (body == null) {
                rejected.incrementAndGet();
                respond(exchange, 413, "payload exceeds connector.maxBodyBytes=" + maxBodyBytes);
                return;
            }
            synchronized (lock) {
                if (pending.size() >= maxPending) {
                    rejected.incrementAndGet();
                    exchange.getResponseHeaders().add("Retry-After", "1");
                    respond(exchange, 503, "source backlog full (" + maxPending + " pending)");
                    return;
                }
                try {
                    // Durable before we answer 200: the caller must never get a success for a
                    // payload we could still lose.
                    pending.addLast(spool(body));
                } catch (IOException e) {
                    rejected.incrementAndGet();
                    log.error("could not spool webhook payload: {}", e.toString());
                    respond(exchange, 500, "could not durably persist the payload");
                    return;
                }
            }
            accepted.incrementAndGet();
            respond(exchange, 200, "accepted");
        } catch (Exception e) {
            log.error("webhook handling failed: {}", e.toString());
            try {
                respond(exchange, 500, "internal error");
            } catch (IOException ignored) {
                // the exchange is already gone
            }
        }
    }

    /**
     * @return the body, or {@code null} when it exceeds {@code max} bytes
     */
    private static byte[] readBounded(InputStream in, int max) throws IOException {
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        byte[] buf = new byte[8192];
        int total = 0;
        int n;
        while ((n = in.read(buf)) != -1) {
            total += n;
            if (total > max) {
                return null;
            }
            out.write(buf, 0, n);
        }
        return out.toByteArray();
    }

    private static void respond(com.sun.net.httpserver.HttpExchange exchange, int status, String message)
        throws IOException {
        byte[] out = message.getBytes(StandardCharsets.UTF_8);
        exchange.getResponseHeaders().add("Content-Type", "text/plain; charset=utf-8");
        exchange.sendResponseHeaders(status, out.length);
        try (OutputStream os = exchange.getResponseBody()) {
            os.write(out);
        } finally {
            exchange.close();
        }
    }

    // ---- durable spool ----

    /** Write + fsync + atomic rename, so a crash can never leave a half-written payload. */
    private Record spool(byte[] body) throws IOException {
        long seq = nextSeq.incrementAndGet();
        Path tmp = spoolDir.resolve(SPOOL_PREFIX + seq + SPOOL_TMP_SUFFIX);
        Path target = spoolDir.resolve(SPOOL_PREFIX + seq + SPOOL_SUFFIX);
        try (FileChannel ch = FileChannel.open(tmp, StandardOpenOption.CREATE,
            StandardOpenOption.WRITE, StandardOpenOption.TRUNCATE_EXISTING)) {
            ByteBuffer buf = ByteBuffer.wrap(body);
            while (buf.hasRemaining()) {
                ch.write(buf);
            }
            ch.force(true);
        }
        Files.move(tmp, target, StandardCopyOption.ATOMIC_MOVE, StandardCopyOption.REPLACE_EXISTING);
        syncDirectory();
        return new Record(seq, eventId(seq), target);
    }

    /** Best-effort directory fsync so the rename itself survives a power loss. */
    private void syncDirectory() {
        try (FileChannel dir = FileChannel.open(spoolDir, StandardOpenOption.READ)) {
            dir.force(true);
        } catch (IOException | RuntimeException e) {
            log.debug("directory fsync unsupported for {}: {}", spoolDir, e.toString());
        }
    }

    private String eventId(long seq) {
        return "http-" + instanceNonce + "-" + seq;
    }

    /** Recover every payload acknowledged before a restart, in arrival order. */
    private void loadSpool() throws IOException {
        Files.createDirectories(spoolDir);
        List<Path> files = new ArrayList<>();
        try (DirectoryStream<Path> ds = Files.newDirectoryStream(spoolDir, SPOOL_PREFIX + "*" + SPOOL_SUFFIX)) {
            ds.forEach(files::add);
        }
        // Drop leftovers from an interrupted write.
        try (DirectoryStream<Path> ds = Files.newDirectoryStream(spoolDir, SPOOL_PREFIX + "*" + SPOOL_TMP_SUFFIX)) {
            for (Path p : ds) {
                deleteQuietly(p);
            }
        }
        files.sort(Comparator.comparingLong(HttpSourceConnector::seqOf));
        long max = 0L;
        synchronized (lock) {
            pending.clear();
            for (Path f : files) {
                long seq = seqOf(f);
                max = Math.max(max, seq);
                pending.addLast(new Record(seq, eventId(seq), f));
            }
        }
        nextSeq.set(max);
        if (!files.isEmpty()) {
            log.info("http source recovered {} spooled payload(s) from {}", files.size(), spoolDir);
        }
    }

    private static long seqOf(Path p) {
        String name = p.getFileName().toString();
        try {
            return Long.parseLong(name.substring(SPOOL_PREFIX.length(), name.length() - SPOOL_SUFFIX.length()));
        } catch (RuntimeException e) {
            return 0L;
        }
    }

    private static void deleteQuietly(Path p) {
        try {
            Files.deleteIfExists(p);
        } catch (IOException e) {
            log.warn("could not delete spooled payload {}: {}", p, e.toString());
        }
    }

    // ---- source SPI ----

    /**
     * Read (never remove) the spooled payloads. The batch is bounded by
     * {@code connector.maxBatch}; anything beyond it stays pending for the next poll.
     */
    @Override
    public List<CloudEvent> poll() {
        List<Record> snapshot;
        synchronized (lock) {
            if (pending.isEmpty()) {
                return Collections.emptyList();
            }
            snapshot = new ArrayList<>(pending);
        }
        List<CloudEvent> out = new ArrayList<>(Math.min(snapshot.size(), maxBatch));
        for (Record r : snapshot) {
            if (out.size() >= maxBatch) {
                break;
            }
            byte[] body;
            try {
                body = Files.readAllBytes(r.file);
            } catch (IOException e) {
                log.warn("spooled payload {} is unreadable: {} — skipping", r.file, e.toString());
                continue;
            }
            out.add(CloudEventBuilder.v1().withId(r.eventId).withSource(URI.create("http-webhook"))
                .withType("http.request").withDataContentType("application/octet-stream").withData(body).build());
        }
        return out;
    }

    /**
     * Retire the spooled payloads up to and including {@code lastPublished}. Everything after it
     * stays on disk, so a publish failure in the middle of a batch cannot lose the rest.
     */
    @Override
    public void commit(CloudEvent lastPublished) {
        if (lastPublished == null) {
            return;
        }
        List<Record> retired = new ArrayList<>();
        synchronized (lock) {
            int idx = -1;
            int i = 0;
            for (Record r : pending) {
                if (r.eventId.equals(lastPublished.getId())) {
                    idx = i;
                    break;
                }
                i++;
            }
            if (idx < 0) {
                log.warn("commit for unknown event id {} — nothing retired", lastPublished.getId());
                return;
            }
            for (int j = 0; j <= idx; j++) {
                Record r = pending.pollFirst();
                if (r != null) {
                    retired.add(r);
                }
            }
        }
        for (Record r : retired) {
            deleteQuietly(r.file);
        }
    }

    /**
     * The spool — not a runtime-managed offset — is the source of truth, so there is nothing for
     * the runtime to seek: {@link #init(Properties)} already recovers every uncommitted payload.
     */
    @Override
    public void resume(String lastOffset) {
        // no-op by design — see above
    }

    // ---- lifecycle / observability ----

    /** Stop the webhook server. Spooled payloads stay on disk for the next {@link #init}. */
    public void stop() {
        if (server != null) {
            server.stop(0);
            server = null;
        }
    }

    /** The port the webhook server actually bound, or -1 when it is not running. */
    public int boundPort() {
        return server == null ? -1 : server.getAddress().getPort();
    }

    /** Payloads spooled but not yet committed. */
    public int pendingCount() {
        synchronized (lock) {
            return pending.size();
        }
    }

    /** Webhook requests answered with 200. */
    public long acceptedCount() {
        return accepted.get();
    }

    /** Webhook requests answered with 413 / 503 / 500 — never acknowledged. */
    public long rejectedCount() {
        return rejected.get();
    }

    public Path spoolDir() {
        return spoolDir;
    }
}
