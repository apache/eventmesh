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

package org.apache.eventmesh.spi.loader;

import org.apache.eventmesh.spi.EventMeshExtensionType;
import org.apache.eventmesh.spi.EventMeshSPI;

import java.io.File;
import java.io.IOException;
import java.io.OutputStream;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.Map;
import java.util.jar.JarEntry;
import java.util.jar.JarOutputStream;
import java.util.stream.Stream;

import javax.tools.JavaCompiler;
import javax.tools.ToolProvider;

import org.junit.jupiter.api.Assertions;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

/**
 * Verifies that installed plugins use isolated class loaders without losing shared SPI types.
 */
public class JarExtensionClassLoaderTest {

    private static final String IMPLEMENTATION_NAME = "fixture.DuplicateStorageExtension";

    /**
     * SPI contract shared by the generated plugin implementations and the test class loader.
     */
    @EventMeshSPI(eventMeshExtensionType = EventMeshExtensionType.STORAGE)
    public interface TestExtension {

        String variant();
    }

    @TempDir
    Path tempDir;

    @Test
    void isolatesSameNamedImplementationsInDifferentPluginDirectories() throws Exception {
        Path plugins = tempDir.resolve("plugins");
        createPlugin(plugins.resolve("storage").resolve("plugin-one"), "first", "one");
        createPlugin(plugins.resolve("storage").resolve("plugin-two"), "second", "two");

        JarExtensionClassLoader classLoader = new JarExtensionClassLoader(plugins.toString(), getClass().getClassLoader());
        Map<String, Class<?>> extensions = classLoader.loadExtensionClass(TestExtension.class, "first");

        Class<?> first = extensions.get("first");
        Class<?> second = extensions.get("second");
        Assertions.assertNotNull(first);
        Assertions.assertNotNull(second);
        Assertions.assertNotSame(first, second);
        Assertions.assertNotSame(first.getClassLoader(), second.getClassLoader());
        Assertions.assertTrue(TestExtension.class.isAssignableFrom(first));
        Assertions.assertTrue(TestExtension.class.isAssignableFrom(second));
        Assertions.assertEquals("one", ((TestExtension) first.getDeclaredConstructor().newInstance()).variant());
        Assertions.assertEquals("two", ((TestExtension) second.getDeclaredConstructor().newInstance()).variant());
    }

    @Test
    void preservesTheLegacyFlatPluginDirectory() throws Exception {
        Path plugins = tempDir.resolve("plugins");
        Path flatPlugin = plugins.resolve("storage");
        createPlugin(flatPlugin, "flat", "flat");
        createPlugin(flatPlugin.resolve("nested"), "nested", "nested");

        JarExtensionClassLoader classLoader = new JarExtensionClassLoader(plugins.toString(), getClass().getClassLoader());
        Map<String, Class<?>> extensions = classLoader.loadExtensionClass(TestExtension.class, "flat");

        Assertions.assertTrue(extensions.containsKey("flat"));
        Assertions.assertTrue(extensions.containsKey("nested"));
        Assertions.assertNotSame(extensions.get("flat").getClassLoader(), extensions.get("nested").getClassLoader());
    }

    private void createPlugin(Path pluginDir, String extensionName, String variant) throws Exception {
        Files.createDirectories(pluginDir);
        Path sources = tempDir.resolve("sources-" + variant);
        Path classes = tempDir.resolve("classes-" + variant);
        Files.createDirectories(sources);
        Files.createDirectories(classes);

        Path source = sources.resolve("DuplicateStorageExtension.java");
        Files.writeString(source, String.join("\n",
            "package fixture;",
            "public final class DuplicateStorageExtension implements "
                + JarExtensionClassLoaderTest.TestExtension.class.getCanonicalName() + " {",
            "    @Override",
            "    public String variant() {",
            "        return \"" + variant + "\";",
            "    }",
            "}"), StandardCharsets.UTF_8);

        JavaCompiler compiler = ToolProvider.getSystemJavaCompiler();
        Assertions.assertNotNull(compiler);
        String classpath = System.getProperty("java.class.path")
            + File.pathSeparator
            + TestExtension.class.getProtectionDomain().getCodeSource().getLocation().toURI().getPath()
            + File.pathSeparator
            + EventMeshSPI.class.getProtectionDomain().getCodeSource().getLocation().toURI().getPath();
        int result = compiler.run(null, null, null, "-proc:none", "-classpath", classpath, "-d", classes.toString(),
            source.toString());
        Assertions.assertEquals(0, result);

        Path pluginJar = pluginDir.resolve("plugin-" + variant + ".jar");
        try (OutputStream outputStream = Files.newOutputStream(pluginJar);
             JarOutputStream jarOutputStream = new JarOutputStream(outputStream);
             Stream<Path> classFiles = Files.walk(classes)) {
            for (Path classFile : classFiles.filter(Files::isRegularFile).toList()) {
                addEntry(jarOutputStream, classes.relativize(classFile).toString().replace(File.separatorChar, '/'),
                    Files.readAllBytes(classFile));
            }
            addEntry(jarOutputStream, "META-INF/eventmesh/" + TestExtension.class.getName(),
                (extensionName + "=" + IMPLEMENTATION_NAME + "\n").getBytes(StandardCharsets.UTF_8));
            addEntry(jarOutputStream, "variant-" + variant + ".txt", variant.getBytes(StandardCharsets.UTF_8));
        }
    }

    private void addEntry(JarOutputStream jarOutputStream, String name, byte[] content) throws IOException {
        jarOutputStream.putNextEntry(new JarEntry(name));
        jarOutputStream.write(content);
        jarOutputStream.closeEntry();
    }
}
