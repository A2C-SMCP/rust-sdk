/*!
* 文件名: auth
* 作者: JQQ
* 创建日期: 2025/12/15
* 最后修改日期: 2025/12/15
* 版权: 2023 JQQ. All rights reserved.
* 依赖: None
* 描述: SMCP Agent认证提供者 / SMCP Agent authentication provider
*/

use std::collections::HashMap;

/// 默认鉴权字段名（Socket.IO CONNECT `auth` dict 内的键）/ Default auth field name within the
/// Socket.IO CONNECT `auth` dict.
///
/// #86：连接面鉴权走 Socket.IO `auth` dict（不再用 HTTP header）。A2C-SMCP auth-agnostic，
/// 默认 `token`（对齐 server 默认），可通过 [`DefaultAuthProvider::with_auth_field_name`] 覆盖。
/// #86: connection auth lives in the Socket.IO `auth` dict (no HTTP header); defaults to `token`.
pub const DEFAULT_AUTH_FIELD_NAME: &str = "token";

/// Agent配置信息
#[derive(Debug, Clone)]
pub struct AgentConfig {
    pub agent: String,
    pub office_id: String,
}

/// 认证提供者trait
pub trait AuthProvider: Send + Sync {
    /// 获取Agent配置
    fn get_agent_config(&self) -> &AgentConfig;

    /// 获取API密钥（可选）/ API key (optional).
    fn get_api_key(&self) -> Option<String> {
        None
    }

    /// auth dict 内密钥字段名；默认 [`DEFAULT_AUTH_FIELD_NAME`] (`token`)。
    /// Key field name within the auth dict; defaults to [`DEFAULT_AUTH_FIELD_NAME`].
    fn get_auth_field_name(&self) -> &str {
        DEFAULT_AUTH_FIELD_NAME
    }

    /// 连接时的 Socket.IO `auth` dict（#86 连接面鉴权唯一信道）。
    /// 默认把 [`Self::get_api_key`] 包成 `{ get_auth_field_name(): api_key }`。
    /// Connection-time Socket.IO `auth` dict (sole connection-auth channel since #86).
    ///
    /// # 自动重连契约 / Reconnect contract
    ///
    /// 由 `AsyncSmcpAgent` 使用时，本方法在首次连接前调用一次，并在**每次自动重连尝试前**由
    /// transport reader task **同步**重新调用：实现必须线程安全，且快速、非阻塞、不 panic（阻塞会
    /// 拖住重连驱动；panic 虽被兜底为 fail-closed，但属于缺陷）。**禁止**在回调内调用同一
    /// Agent/Client 的连接或事件方法，**禁止**无界阻塞等待本连接的响应——reader task 会自死锁。
    ///
    /// 返回 `None` 表示当前无认证：首次连接不发送 auth；自动重连时若此前下发过 auth，则以空
    /// auth dict (`{}`) 发送，fail-closed 地清除旧凭据（底层 `ReconnectSettings` 无法表达
    /// 「无 auth」）；从未下发过 auth 时继续保持不发送。
    ///
    /// **自动重连回调内**的 panic 由 transport 兜底为 fail-closed settings；panic payload 会经
    /// 全局 panic hook 输出，provider **不得**在 panic 消息中携带 secret。首次连接路径不在兜底
    /// 范围：provider panic 仍会向 `connect()` 传播。
    ///
    /// When used by `AsyncSmcpAgent`, this is called once before the first connect and then
    /// **synchronously before every automatic reconnect attempt** from the transport reader
    /// task. Implementations must be thread-safe, fast, non-blocking and non-panicking; do not
    /// call back into the same Agent/Client or block waiting for a response on this connection
    /// (the reader task would self-deadlock). `None` means no auth: the first connect sends no
    /// auth; on reconnect an empty auth dict (`{}`) is sent only if auth was previously sent, to
    /// fail closed instead of replaying stale credentials. Panics raised **inside the automatic
    /// reconnect callback** are caught by the transport, but the payload still goes through the
    /// global panic hook: never include secrets in panic messages. The initial connect path is
    /// not guarded — provider panics there propagate to `connect()`.
    fn get_connection_auth(&self) -> Option<serde_json::Value> {
        self.get_api_key().map(|key| {
            let mut map = serde_json::Map::new();
            map.insert(
                self.get_auth_field_name().to_string(),
                serde_json::Value::String(key),
            );
            serde_json::Value::Object(map)
        })
    }

    /// 连接时的路由 HTTP headers（**非鉴权**；默认空，自定义 provider 可加 `X-TF-*` 等路由头）。
    /// Connection-time routing HTTP headers (NOT auth; empty by default).
    ///
    /// # 自动重连契约 / Reconnect contract
    ///
    /// 与 [`Self::get_connection_auth`] 相同：首次连接前一次、每次自动重连尝试前同步重新求值；
    /// 必须线程安全、快速、非阻塞、不 panic，禁止回调同一 Agent/Client 或等待本连接响应。
    /// 返回集合是重连开场 headers 的**完整权威**：非空时整体替换，空集合时**清空**旧 headers
    /// （#312）。非法 header 名/值会被脱敏记录并跳过，不会 panic。
    ///
    /// headers 求值期 panic 与 auth 走**同一兜底**：本次重连不发送任何 opening headers，下一次
    /// 尝试重新求值；panic payload 同样经全局 panic hook 输出，不得携带 secret。
    ///
    /// Same invocation contract as [`Self::get_connection_auth`] (thread-safe, fast,
    /// non-blocking, non-panicking, no re-entrant calls). The returned map is the complete
    /// authority for reconnect opening headers: non-empty replaces them wholesale, empty clears
    /// the previous set (#312). A panic while evaluating headers is caught by the same guard:
    /// this reconnect sends no opening headers at all and the next attempt re-evaluates; the
    /// payload still goes through the global panic hook — never include secrets.
    fn get_connection_headers(&self) -> HashMap<String, String> {
        HashMap::new()
    }
}

/// 默认认证提供者实现
#[derive(Debug, Clone)]
pub struct DefaultAuthProvider {
    config: AgentConfig,
    api_key: Option<String>,
    auth_field_name: Option<String>,
}

impl DefaultAuthProvider {
    pub fn new(agent: String, office_id: String) -> Self {
        Self {
            config: AgentConfig { agent, office_id },
            api_key: None,
            auth_field_name: None,
        }
    }

    pub fn with_api_key(mut self, api_key: String) -> Self {
        self.api_key = Some(api_key);
        self
    }

    /// 自定义 auth dict 内密钥字段名；未设置时默认 [`DEFAULT_AUTH_FIELD_NAME`] (`token`)。
    /// Customize the auth-dict key field name; defaults to [`DEFAULT_AUTH_FIELD_NAME`].
    pub fn with_auth_field_name(mut self, name: impl Into<String>) -> Self {
        self.auth_field_name = Some(name.into());
        self
    }
}

impl AuthProvider for DefaultAuthProvider {
    fn get_agent_config(&self) -> &AgentConfig {
        &self.config
    }

    fn get_api_key(&self) -> Option<String> {
        self.api_key.clone()
    }

    fn get_auth_field_name(&self) -> &str {
        self.auth_field_name
            .as_deref()
            .unwrap_or(DEFAULT_AUTH_FIELD_NAME)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_auth_provider() {
        let auth = DefaultAuthProvider::new("test-agent".to_string(), "test-office".to_string());

        let config = auth.get_agent_config();
        assert_eq!(config.agent, "test-agent");
        assert_eq!(config.office_id, "test-office");

        // 测试带API key的版本 / Test with API key
        let auth_with_key = auth.with_api_key("test-key".to_string());
        assert_eq!(auth_with_key.get_api_key().unwrap(), "test-key");

        // #86：api_key 进 Socket.IO auth dict（默认字段 `token`），**不**进 HTTP header。
        // #86: the api_key goes into the Socket.IO auth dict (default field `token`), NOT a header.
        let auth_dict = auth_with_key.get_connection_auth().unwrap();
        assert_eq!(auth_dict, serde_json::json!({ "token": "test-key" }));
        assert!(
            auth_with_key.get_connection_headers().is_empty(),
            "Default connection headers must be routing-only (no auth header)"
        );
    }

    #[test]
    fn test_auth_provider_custom_field_name() {
        // 自定义 auth dict 密钥字段名必须真实生效。
        // Custom auth-dict field name must take effect.
        let auth = DefaultAuthProvider::new("test-agent".to_string(), "test-office".to_string())
            .with_api_key("legacy-secret".to_string())
            .with_auth_field_name("x-legacy-key");

        assert_eq!(auth.get_auth_field_name(), "x-legacy-key");

        let auth_dict = auth.get_connection_auth().unwrap();
        assert_eq!(
            auth_dict,
            serde_json::json!({ "x-legacy-key": "legacy-secret" })
        );
        assert!(auth.get_connection_headers().is_empty());
    }
}
