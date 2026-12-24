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

import org.apache.eventmesh.spi.EventMeshSPI;
import org.apache.eventmesh.spi.ExtensionException;

import java.io.File;
import java.io.IOException;
import java.io.InputStream;
import java.net.URL;
import java.net.URLClassLoader;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.util.ArrayList;
import java.util.Comparator;
import java.util.Enumeration;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.Properties;
import java.util.concurrent.ConcurrentHashMap;
import java.util.stream.Stream;

import com.google.common.base.Joiner;
import com.google.common.collect.Lists;

import lombok.extern.slf4j.Slf4j;

/**
 * Load extension from '${eventMeshPluginDir}', the default loading directory is './plugin'
 */
@Slf4j
public class JarExtensionClassLoader implements ExtensionClassLoader {

    private static final String EVENT_MESH_PLUGIN_DIR = "eventMeshPluginDir";

    private static final String EVENTMESH_EXTENSION_PLUGIN_DIR = System.getProperty(EVENT_MESH_PLUGIN_DIR,
        Joiner.on(File.separator).join(Lists.newArrayList(".", "plugin")));

    private static final JarExtensionClassLoader INSTANCE = new JarExtensionClassLoader();

    private final ConcurrentHashMap<Class<?>, Map<String, Class<?>>> extensionClassCache = new ConcurrentHashMap<>(16);

    private final ConcurrentHashMap<Path, URLClassLoader> pluginClassLoaders = new ConcurrentHashMap<>();

    private final String pluginDir;

    private final ClassLoader parent;

    private JarExtensionClassLoader() {
        this(EVENTMESH_EXTENSION_PLUGIN_DIR, EventMeshUrlClassLoader.getInstance());
    }

    JarExtensionClassLoader(String pluginDir, ClassLoader parent) {
        this.pluginDir = pluginDir;
        this.parent = parent;
    }

    public static JarExtensionClassLoader getInstance() {
        return INSTANCE;
    }

    @Override
    public <T> Map<String, Class<?>> loadExtensionClass(Class<T> extensionType, String extensionInstanceName) {
        return extensionClassCache.computeIfAbsent(extensionType, this::doLoadExtensionClass);
    }

    private <T> Map<String, Class<?>> doLoadExtensionClass(Class<T> extensionType) {
        Map<String, Class<?>> extensionMap = new HashMap<>(16);
        EventMeshSPI eventMeshSpiAnnotation = extensionType.getAnnotation(EventMeshSPI.class);

        Path extensionPluginDir = Paths.get(pluginDir, eventMeshSpiAnnotation.eventMeshExtensionType().getExtensionTypeName())
            .toAbsolutePath()
            .normalize();
        String extensionFileName = EventMeshExtensionConstant.EVENTMESH_EXTENSION_META_DIR + extensionType.getName();
        for (Path pluginSource : findPluginSources(extensionPluginDir)) {
            URLClassLoader pluginClassLoader = pluginClassLoaders.computeIfAbsent(pluginSource,
                source -> createPluginClassLoader(extensionPluginDir, source));
            try {
                Enumeration<URL> extensionUrls = pluginClassLoader.findResources(extensionFileName);
                while (extensionUrls.hasMoreElements()) {
                    URL url = extensionUrls.nextElement();
                    extensionMap.putAll(loadResources(pluginClassLoader, url, extensionType));
                }
            } catch (IOException e) {
                throw new ExtensionException("load extension class error", e);
            }
        }
        return extensionMap;
    }

    private List<Path> findPluginSources(Path extensionPluginDir) {
        if (!Files.exists(extensionPluginDir)) {
            log.warn("plugin dir:{} is not exist", extensionPluginDir);
            return Lists.newArrayList();
        }
        if (Files.isRegularFile(extensionPluginDir)) {
            return Lists.newArrayList(extensionPluginDir);
        }

        List<Path> sources = new ArrayList<>();
        boolean containsRootJar = false;
        try (Stream<Path> children = Files.list(extensionPluginDir)) {
            for (Path child : children.sorted().toList()) {
                if (Files.isDirectory(child)) {
                    sources.add(child);
                } else if (child.getFileName().toString().endsWith(".jar")) {
                    containsRootJar = true;
                }
            }
        } catch (IOException e) {
            throw new ExtensionException("load extension class error", e);
        }
        if (containsRootJar) {
            sources.add(extensionPluginDir);
        }
        return sources;
    }

    private URLClassLoader createPluginClassLoader(Path extensionPluginDir, Path pluginSource) {
        List<URL> pluginUrls = loadJarPaths(pluginSource, !pluginSource.equals(extensionPluginDir));
        if (pluginUrls.isEmpty()) {
            log.warn("plugin dir:{} contains no jar files", pluginSource);
        }
        return new URLClassLoader(pluginUrls.toArray(new URL[0]), parent);
    }

    private List<URL> loadJarPaths(Path pluginSource, boolean recurse) {
        if (Files.isRegularFile(pluginSource)) {
            try {
                return Lists.newArrayList(pluginSource.toUri().toURL());
            } catch (Exception e) {
                throw new ExtensionException(e);
            }
        }

        List<URL> pluginUrls = new ArrayList<>();
        try (Stream<Path> paths = recurse ? Files.walk(pluginSource) : Files.list(pluginSource)) {
            paths.filter(Files::isRegularFile)
                .filter(path -> path.getFileName().toString().endsWith(".jar"))
                .forEach(path -> {
                    try {
                        pluginUrls.add(path.toUri().toURL());
                    } catch (Exception e) {
                        throw new ExtensionException(e);
                    }
                });
        } catch (IOException e) {
            throw new ExtensionException(e);
        }
        pluginUrls.sort(Comparator.comparing(URL::getPath));
        return pluginUrls;
    }

    private <T> Map<String, Class<?>> loadResources(URLClassLoader urlClassLoader, URL url, Class<T> extensionType) throws IOException {
        Map<String, Class<?>> extensionMap = new HashMap<>();
        try (InputStream inputStream = url.openStream()) {
            Properties properties = new Properties();
            properties.load(inputStream);
            properties.forEach((extensionName, extensionClass) -> {
                String extensionNameStr = (String) extensionName;
                String extensionClassStr = (String) extensionClass;
                try {
                    Class<?> targetClass = urlClassLoader.loadClass(extensionClassStr);
                    log.info("load extension class success, extensionType: {}, extensionClass: {}", extensionType, targetClass);
                    if (!extensionType.isAssignableFrom(targetClass)) {
                        throw new ExtensionException(
                            String.format("class: %s is not subClass of %s", targetClass, extensionType));
                    }
                    extensionMap.put(extensionNameStr, targetClass);
                } catch (ClassNotFoundException e) {
                    throw new ExtensionException("load extension class error", e);
                }
            });
        }
        return extensionMap;
    }
}
