// Licensed to the Apache Software Foundation (ASF) under one
// or more contributor license agreements.  See the NOTICE file
// distributed with this work for additional information
// regarding copyright ownership.  The ASF licenses this file
// to you under the Apache License, Version 2.0 (the
// "License"); you may not use this file except in compliance
// with the License.  You may obtain a copy of the License at
//
//   http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing,
// software distributed under the License is distributed on an
// "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY
// KIND, either express or implied.  See the License for the
// specific language governing permissions and limitations
// under the License.

//! 用于消息发布和订阅注册的 HTTP 连接管理与节点选择。

use std::sync::Arc;
use std::time::Duration;

use reqwest::Client;

use super::codec::uri;
use crate::common::loadbalance::LoadBalanceSelector;
use crate::config::HttpConfig;
use crate::error::{Error, Result};

/// 默认连接池大小（与 Java SDK 保持一致）。
const DEFAULT_POOL_SIZE: usize = 30;
/// 默认空闲连接回收时间（单位：秒）。
const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 10;

/// 标识一次失败的控制面请求是否可能已经改变了 Runtime 端的状态。
/// 该区分仅在内部保留，对外仍返回原始的公开错误类型。
pub(super) enum RequestFailure {
    Unchanged(Error),
    Unconfirmed(Error),
}

impl RequestFailure {
    pub(super) fn into_error(self) -> Error {
        match self {
            Self::Unchanged(error) | Self::Unconfirmed(error) => error,
        }
    }
}

/// 面向单个或多个 EventMesh Runtime 节点的负载均衡 HTTP 客户端。
///
/// 克隆出的实例共享配置、节点选择器以及可选的发布连接池；而每次订阅、退订和心跳请求
/// 都会向当前注册绑定的目标节点建立一条独立的新连接。
#[derive(Clone)]
pub struct HttpClient {
    inner: Arc<Inner>,
}

struct Inner {
    publish: Client,
    control: Client,
    config: HttpConfig,
    selector: LoadBalanceSelector,
    endpoints: Box<[reqwest::Url]>,
}

impl HttpClient {
    /// 构建供所有角色共享的 HTTP 客户端与负载均衡选择器。
    ///
    /// 请直接配置最终的 Runtime 节点地址。遇到 HTTP 重定向时会返回 [`Error::Http`]，
    /// 以防止 POST 请求被重放到其他节点。关于同步存储回调场景下的连接复用行为，请参见
    /// [`HttpConfig::with_publish_connection_reuse`]。
    pub fn new(config: HttpConfig) -> Result<Self> {
        config.validate()?;
        let scheme = if config.tls_enabled() {
            "https"
        } else {
            "http"
        };
        let mut endpoints = Vec::with_capacity(config.endpoints().endpoints().len());
        for endpoint in config.endpoints().endpoints() {
            let url = reqwest::Url::parse(&format!("{scheme}://{}", endpoint.authority()))
                .map_err(|_| Error::Config("invalid HTTP endpoint".into()))?;
            // URL 解析器会自动展开 127.1 或八进制 IPv4 段这类数值别名。
            // 为避免在携带凭据发请求前产生歧义，这里直接拒绝此类非标准主机名写法。
            // IPv6 地址在 Endpoint 阶段已按字面量解析，允许以压缩形式表示。
            if !endpoint.host().contains(':')
                && !url
                    .host_str()
                    .is_some_and(|host| host.eq_ignore_ascii_case(endpoint.host()))
            {
                return Err(Error::Config("ambiguous HTTP endpoint host".into()));
            }
            endpoints.push(url);
        }
        let selector = LoadBalanceSelector::new(config.endpoints().clone(), config.load_balance());
        // Runtime 1.12 可能对同一次控制面 POST 返回两次响应。这类连接绝不能放回连接池复用，
        // 哪怕后续发的是同类型命令也不行。
        let control = Self::build_client(&config, 0)?;
        let publish = if config.publish_connection_reuse() {
            Self::build_client(&config, DEFAULT_POOL_SIZE)?
        } else {
            control.clone()
        };

        Ok(Self {
            inner: Arc::new(Inner {
                publish,
                control,
                config,
                selector,
                endpoints: endpoints.into_boxed_slice(),
            }),
        })
    }

    fn build_client(config: &HttpConfig, max_idle_per_host: usize) -> Result<Client> {
        let mut builder = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .pool_max_idle_per_host(max_idle_per_host)
            .pool_idle_timeout(Some(Duration::from_secs(DEFAULT_IDLE_TIMEOUT_SECS)))
            .tcp_nodelay(true);

        // EventMesh 节点属于 SDK 显式指定的直连地址。默认沿用 Java SDK 的直连策略，
        // 同时允许应用按需开启 reqwest 对 HTTP_PROXY/HTTPS_PROXY/NO_PROXY 的自动代理支持。
        if !config.proxy_from_env() {
            builder = builder.no_proxy();
        }

        if config.tls_enabled() {
            builder = builder.https_only(true);
        }

        builder
            .build()
            .map_err(|e| Error::Config(format!("reqwest client build error: {e}")))
    }

    pub(super) fn select_endpoint(&self) -> &reqwest::Url {
        &self.inner.endpoints[self.inner.selector.select()]
    }

    pub(super) async fn post_publish(
        &self,
        body: &[(String, String)],
        headers: &[(&str, String)],
    ) -> Result<String> {
        self.post_form(
            &self.inner.publish,
            self.select_endpoint(),
            uri::ROOT,
            body,
            headers,
        )
        .await
        .map_err(RequestFailure::into_error)
    }

    pub(super) async fn post_control(
        &self,
        endpoint: &reqwest::Url,
        path: &str,
        body: &[(String, String)],
        headers: &[(&str, String)],
    ) -> std::result::Result<String, RequestFailure> {
        self.post_form(&self.inner.control, endpoint, path, body, headers)
            .await
    }

    async fn post_form(
        &self,
        client: &Client,
        endpoint: &reqwest::Url,
        path: &str,
        body: &[(String, String)],
        headers: &[(&str, String)],
    ) -> std::result::Result<String, RequestFailure> {
        let timeout = self.config().request_timeout();
        let mut url = endpoint.clone();
        url.set_path(path);
        tracing::debug!("HTTP POST {} (timeout={:?})", url, timeout);

        let mut req = client.post(url).form(body).timeout(timeout);
        for (k, v) in headers {
            req = req.header(*k, v);
        }

        let resp = req.send().await.map_err(|e| {
            let unsent = e.is_builder() || e.is_connect();
            let error = if e.is_timeout() {
                Error::Timeout(timeout)
            } else {
                Error::HttpTransport(Box::new(e))
            };
            if unsent {
                RequestFailure::Unchanged(error)
            } else {
                RequestFailure::Unconfirmed(error)
            }
        })?;

        let success = resp.status().is_success();
        let status = resp.status().as_u16();
        // 部分服务端实现可能省略 code 回显头；但如果回显值与预期命令不一致，
        // 即使响应体宣称成功或拒绝，结果也只能视为未确认。
        let echoed = resp.headers().get_all("code");
        if let Some((_, expected)) = headers.iter().find(|(key, _)| *key == "code") {
            if success && echoed.iter().any(|code| code != expected.as_str()) {
                return Err(RequestFailure::Unconfirmed(Error::Protocol {
                    transport: "http",
                    message: format!("response code header does not match command {expected}"),
                }));
            }
        }
        let text = resp.text().await.map_err(|e| {
            // 一旦明确收到服务端拒绝状态码，哪怕读取诊断响应体时超时，
            // 心跳重试策略也应以该 HTTP 状态码为准。
            RequestFailure::Unconfirmed(if success && e.is_timeout() {
                Error::Timeout(timeout)
            } else {
                Error::Http {
                    status,
                    message: format!("failed to read response body: {e}"),
                    source: Some(Box::new(e)),
                }
            })
        })?;

        if !success {
            return Err(RequestFailure::Unconfirmed(Error::Http {
                status,
                message: text,
                source: None,
            }));
        }

        Ok(text)
    }

    /// 供所有角色共享的已校验公开配置。
    pub(crate) fn config(&self) -> &HttpConfig {
        &self.inner.config
    }
}

#[cfg(all(test, feature = "http-server"))]
mod tests;
