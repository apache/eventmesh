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

package org.apache.eventmesh.runtime.http;

import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;

import com.sun.net.httpserver.HttpExchange;

/**
 * Bounded request-body reading for the HTTP edge (#5458).
 *
 * <p>Extracted from {@code UniHttpServer}, where it was a set of static helpers plus a nested
 * exception. It has no dependency on the server's state, so it lives on its own; the server
 * keeps a one-line delegate.</p>
 *
 * <p>The limit is enforced <b>while reading</b>. The previous code inspected {@code Content-Length}
 * and then called {@code readAllBytes()}, which made the limit advisory: chunked encoding carries
 * no {@code Content-Length} and skipped the check entirely, a malformed header was swallowed, and
 * a lying header was never compared against the bytes actually read — an unbounded {@code byte[]}
 * either way.</p>
 */
final class BoundedBodyReader {

    /** §13.8.2 max message size — payloads larger than this are rejected with 413. */
    static final long MAX_MESSAGE_SIZE = 1024 * 1024;

    /**
     * #5458: total body budget for {@code POST /events/publish-batch} (a batch is several events,
     * so it gets a larger envelope than a single publish — but still bounded).
     */
    static final long MAX_BATCH_BODY_SIZE = 4 * MAX_MESSAGE_SIZE;

    private BoundedBodyReader() {
    }

    /** #5458: the body allowance of a path — batch publish gets a larger envelope. */
    static long maxBodyBytes(String path) {
        return path.startsWith("/events/publish-batch") ? MAX_BATCH_BODY_SIZE : MAX_MESSAGE_SIZE;
    }

    /**
     * #5458: read the request body with a hard cap enforced <b>while reading</b>.
     *
     * @throws RequestBodyException 400 for a malformed / contradicted {@code Content-Length},
     *         413 once {@code limit} bytes have been consumed
     */
    static byte[] readBounded(HttpExchange exchange, long limit) throws IOException {
        String header = exchange.getRequestHeaders().getFirst("Content-Length");
        long declared = -1;
        if (header != null) {
            try {
                declared = Long.parseLong(header.trim());
            } catch (NumberFormatException e) {
                throw new RequestBodyException(400, "malformed Content-Length header");
            }
            if (declared < 0) {
                throw new RequestBodyException(400, "negative Content-Length header");
            }
            if (declared > limit) {
                throw new RequestBodyException(413, "payload too large (max " + limit + " bytes)");
            }
        }
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        byte[] buf = new byte[8192];
        long total = 0;
        try (InputStream in = exchange.getRequestBody()) {
            int n;
            while ((n = in.read(buf)) != -1) {
                total += n;
                if (total > limit) {
                    throw new RequestBodyException(413, "payload too large (max " + limit + " bytes)");
                }
                out.write(buf, 0, n);
            }
        }
        if (declared >= 0 && total > declared) {
            throw new RequestBodyException(400, "body is larger than the declared Content-Length");
        }
        return out.toByteArray();
    }

    /** #5458: a body-level rejection carrying the HTTP status to answer with. */
    static final class RequestBodyException extends IOException {

        private static final long serialVersionUID = 1L;

        private final int status;

        RequestBodyException(int status, String reason) {
            super(reason);
            this.status = status;
        }

        int status() {
            return status;
        }
    }
}
