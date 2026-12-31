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

//! HTTP Webhook 回调配置与校验工具。

#[cfg(feature = "http-server")]
pub use crate::NotificationHandler;

#[cfg(feature = "http-server")]
const DEFAULT_MAX_BODY_BYTES: usize = 2 * 1024 * 1024;

#[cfg(feature = "http-server")]
const DEFAULT_WEBHOOK_PATH: &str = "/eventmesh/callback";

/// 由 SDK 托管的 HTTP Webhook 消费者网络配置。
#[cfg(feature = "http-server")]
#[derive(Debug, Clone)]
#[must_use]
pub struct WebhookOptions {
    bind_addr: std::net::SocketAddr,
    advertise_url: Option<String>,
    local_path: Option<String>,
    pub(crate) max_body_bytes: usize,
}

#[cfg(feature = "http-server")]
impl WebhookOptions {
    /// 在 `bind_addr` 上启动监听，并默认根据实际绑定的地址推导出回调 URL。
    pub fn new(bind_addr: std::net::SocketAddr) -> Self {
        Self {
            bind_addr,
            advertise_url: None,
            local_path: None,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
        }
    }

    /// 覆盖向 EventMesh 注册的回调 URL。
    ///
    /// 当本地绑定在 `0.0.0.0`，或者 EventMesh 运行在容器/其他主机上时，通常必须显式指定此项。
    /// 请传入 EventMesh 可达的绝对 HTTP(S) URL，端口可选且必须在 `1..=65535` 范围内。
    /// 服务端会按字面路径匹配回调地址，非 ASCII 字符请先做百分号编码并避免重复斜杠
    /// （Runtime 1.12 在投递前可能会改写这两类路径）。如果请求经过代理后到达本地的路径与
    /// 对外通告路径不同，可配合 [`Self::with_local_path`] 单独指定本地监听路径。
    pub fn with_advertise_url(mut self, url: impl Into<String>) -> Self {
        self.advertise_url = Some(url.into());
        self
    }

    /// 指定本地监听的字面路径（例如 `/internal/orders`）。
    /// 未设置对外通告 URL 时，SDK 会用该路径拼上实际绑定地址去注册；
    /// 两者都未设置时，默认路径为 `/eventmesh/callback`。
    pub fn with_local_path(mut self, path: impl Into<String>) -> Self {
        self.local_path = Some(path.into());
        self
    }

    /// 限制完整表单编码回调请求体的最大字节数（默认 2 MiB）。
    /// 评估该上限时需把元数据字段和百分号编码带来的膨胀算进去；
    /// 超限请求会在进入业务回调之前直接返回 HTTP 413。
    pub fn with_max_body_bytes(mut self, bytes: usize) -> Self {
        self.max_body_bytes = bytes;
        self
    }

    pub(crate) const fn bind_addr(&self) -> std::net::SocketAddr {
        self.bind_addr
    }

    pub(crate) fn url(&self, addr: std::net::SocketAddr) -> String {
        self.advertise_url.clone().unwrap_or_else(|| {
            let path = self.local_path.as_deref().unwrap_or(DEFAULT_WEBHOOK_PATH);
            format!("http://{addr}{path}")
        })
    }

    pub(crate) fn route(&self) -> crate::Result<String> {
        let path = match (&self.local_path, &self.advertise_url) {
            (Some(path), _) => path.clone(),
            (None, Some(url)) => url
                .parse::<http::Uri>()
                .map_err(|_| crate::Error::Config("invalid advertised webhook URL".into()))?
                .path()
                .to_owned(),
            (None, None) => DEFAULT_WEBHOOK_PATH.to_owned(),
        };
        // 回调只允许注册单个字面路由，绝不能把通配符/参数模式或非法路径传给 axum，
        // 否则 axum 在构建路由表时可能会直接 panic。
        if !path.starts_with('/')
            || path.contains(['?', '#', '{', '}'])
            || path.parse::<http::uri::PathAndQuery>().is_err()
            || path
                .split('/')
                .any(|segment| segment.starts_with([':', '*']))
        {
            return Err(crate::Error::Config(
                "webhook requires a literal absolute path".into(),
            ));
        }
        Ok(path)
    }

    // 托管服务在绑定端口前就能先确定并校验本地路由；
    // 拿到实际绑定端口后，公共注册逻辑还会再校验最终生成的回调 URL。
    pub(crate) fn managed_route(&self) -> crate::Result<String> {
        if self.advertise_url.is_none() && self.bind_addr.ip().is_unspecified() {
            return Err(crate::Error::Config(
                "an advertise URL is required when the webhook binds to an unspecified address"
                    .into(),
            ));
        }
        self.route()
    }
}

/// HTTP 和 gRPC 两种 Webhook 注册通道最终都走同一个异步 HTTP 回调投递，
/// 因此在注册任何 Topic 之前，先统一校验整批订阅项。
#[cfg(any(feature = "grpc", feature = "http-client"))]
pub(crate) fn validate_webhook_subscriptions(items: &[crate::Subscription]) -> crate::Result<()> {
    if items.is_empty() {
        return Err(crate::Error::InvalidArgument(
            "subscription items must not be empty".into(),
        ));
    }
    for item in items {
        item.validate()?;
        if item.delivery_type == crate::DeliveryType::Sync {
            return Err(crate::Error::Unsupported(
                "webhooks cannot deliver request/reply responses; use a gRPC stream or TCP".into(),
            ));
        }
    }
    Ok(())
}

#[cfg(any(feature = "grpc", feature = "http-client"))]
pub(crate) fn validate_webhook_url(url: &str) -> crate::Result<()> {
    let uri = url
        .parse::<http::Uri>()
        .map_err(|error| crate::Error::InvalidArgument(format!("invalid webhook URL: {error}")))?;
    let (Some("http" | "https"), Some(authority)) = (uri.scheme_str(), uri.authority()) else {
        return Err(crate::Error::InvalidArgument(
            "webhook URL must be an absolute http:// or https:// URL".into(),
        ));
    };
    let host = authority.host();
    if host.is_empty() {
        return Err(crate::Error::InvalidArgument(
            "webhook URL must contain a host".into(),
        ));
    }
    let unspecified = match host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        Some(literal) => literal
            .parse::<std::net::Ipv6Addr>()
            .map_err(|_| crate::Error::InvalidArgument("invalid webhook IPv6 address".into()))?
            .is_unspecified(),
        None => host == "0.0.0.0",
    };
    if unspecified {
        return Err(crate::Error::InvalidArgument(
            "webhook URL must use an address reachable by EventMesh".into(),
        ));
    }
    // Authority::port_u16() 对“省略端口”和“端口格式错误”都会返回 None，
    // 所以这里直接检查 host（含 IPv6 方括号）之后的后缀。
    let host_port = authority.as_str().rsplit('@').next().unwrap_or_default();
    if host_port != host {
        let port = host_port
            .strip_prefix(host)
            .and_then(|suffix| suffix.strip_prefix(':'))
            .filter(|port| port.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|port| port.parse::<u16>().ok());
        if !matches!(port, Some(1..)) {
            return Err(crate::Error::InvalidArgument(
                "webhook URL port must be a number in 1..=65535".into(),
            ));
        }
    }
    Ok(())
}

/// 内置的 axum Webhook 回调服务器。
#[cfg(feature = "http-server")]
pub use crate::transport::http::WebhookServer;

#[cfg(all(test, any(feature = "grpc", feature = "http-client")))]
mod tests;
