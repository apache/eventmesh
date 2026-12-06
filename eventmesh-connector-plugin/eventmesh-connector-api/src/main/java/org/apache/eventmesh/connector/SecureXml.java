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

package org.apache.eventmesh.connector;

import java.io.ByteArrayInputStream;
import java.io.StringReader;

import javax.xml.XMLConstants;
import javax.xml.parsers.DocumentBuilder;
import javax.xml.parsers.DocumentBuilderFactory;
import javax.xml.parsers.ParserConfigurationException;

import org.w3c.dom.Document;
import org.xml.sax.InputSource;
import org.xml.sax.SAXException;

/**
 * Hardened XML parsing for connectors that consume caller-supplied payloads (issue #5447).
 *
 * <p>A default {@link DocumentBuilderFactory} resolves external entities and expands internal
 * entity declarations, which turns any endpoint that parses attacker-controlled XML into an XXE
 * / SSRF / entity-expansion (billion-laughs) vector. Every connector that parses untrusted XML
 * must go through this helper instead of calling {@code DocumentBuilderFactory.newInstance()}
 * directly, so the hardening is inherited rather than re-derived per connector.</p>
 *
 * <p>The factory produced here:</p>
 * <ul>
 *   <li>rejects any {@code DOCTYPE} declaration outright ({@code disallow-doctype-decl});</li>
 *   <li>disables external general and parameter entities and external DTD loading;</li>
 *   <li>disables XInclude and entity-reference expansion;</li>
 *   <li>enables {@link XMLConstants#FEATURE_SECURE_PROCESSING};</li>
 *   <li>clears the {@code ACCESS_EXTERNAL_DTD} / {@code ACCESS_EXTERNAL_SCHEMA} allow-lists;</li>
 *   <li>installs an {@code EntityResolver} that resolves every external reference to an empty
 *       document, as defense in depth for parsers that ignore the features above.</li>
 * </ul>
 */
public final class SecureXml {

    private static final String FEATURE_DISALLOW_DOCTYPE = "http://apache.org/xml/features/disallow-doctype-decl";
    private static final String FEATURE_EXTERNAL_GENERAL_ENTITIES = "http://xml.org/sax/features/external-general-entities";
    private static final String FEATURE_EXTERNAL_PARAMETER_ENTITIES = "http://xml.org/sax/features/external-parameter-entities";
    private static final String FEATURE_LOAD_EXTERNAL_DTD = "http://apache.org/xml/features/nonvalidating/load-external-dtd";

    private SecureXml() {
    }

    /**
     * A {@link DocumentBuilderFactory} with DTDs, external entities and XInclude disabled.
     *
     * @return a hardened factory; callers must not relax it
     */
    public static DocumentBuilderFactory newDocumentBuilderFactory() {
        DocumentBuilderFactory factory = DocumentBuilderFactory.newInstance();
        setFeature(factory, XMLConstants.FEATURE_SECURE_PROCESSING, true);
        setFeature(factory, FEATURE_DISALLOW_DOCTYPE, true);
        setFeature(factory, FEATURE_EXTERNAL_GENERAL_ENTITIES, false);
        setFeature(factory, FEATURE_EXTERNAL_PARAMETER_ENTITIES, false);
        setFeature(factory, FEATURE_LOAD_EXTERNAL_DTD, false);
        factory.setXIncludeAware(false);
        factory.setExpandEntityReferences(false);
        factory.setValidating(false);
        setAttribute(factory, XMLConstants.ACCESS_EXTERNAL_DTD);
        setAttribute(factory, XMLConstants.ACCESS_EXTERNAL_SCHEMA);
        return factory;
    }

    /**
     * Parse untrusted XML bytes into a DOM document with XXE protections applied.
     *
     * @param xml the raw payload
     * @return the parsed document
     * @throws SAXException                 when the payload declares a DOCTYPE, references an
     *                                      external entity, or is otherwise not well-formed
     * @throws ParserConfigurationException when no compliant parser is available
     * @throws java.io.IOException          when the payload cannot be read
     */
    public static Document parse(byte[] xml)
        throws SAXException, ParserConfigurationException, java.io.IOException {
        DocumentBuilder builder = newDocumentBuilderFactory().newDocumentBuilder();
        // Defense in depth: even if a parser implementation ignores the features above, an
        // EntityResolver that returns an empty document keeps every external reference inert.
        builder.setEntityResolver((publicId, systemId) -> new InputSource(new StringReader("")));
        return builder.parse(new ByteArrayInputStream(xml));
    }

    /**
     * True when the parse failure was caused by a disallowed DOCTYPE / entity declaration, so the
     * caller can report it as a rejected payload rather than a generic parse error.
     *
     * @param e the parse failure
     * @return whether the payload was rejected by the XXE hardening
     */
    public static boolean isDoctypeRejected(SAXException e) {
        String message = e.getMessage();
        if (message == null) {
            return false;
        }
        String lower = message.toLowerCase(java.util.Locale.ROOT);
        return lower.contains("doctype") || lower.contains("entity");
    }

    private static void setFeature(DocumentBuilderFactory factory, String feature, boolean value) {
        try {
            factory.setFeature(feature, value);
        } catch (ParserConfigurationException | IllegalArgumentException e) {
            // A parser that does not recognize a hardening feature must not silently downgrade:
            // the remaining features plus the EntityResolver still apply, and a DOCTYPE is still
            // rejected by the secure-processing limits.
            throw new IllegalStateException("XML parser does not support required hardening feature " + feature, e);
        }
    }

    private static void setAttribute(DocumentBuilderFactory factory, String attribute) {
        try {
            factory.setAttribute(attribute, "");
        } catch (IllegalArgumentException e) {
            // ACCESS_EXTERNAL_* is optional on some parsers; the feature set above already blocks
            // external DTD and schema access.
        }
    }
}
