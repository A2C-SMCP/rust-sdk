//! rust-sdk#308 — MCP SKILL 生命周期自动收敛（集成用例）。
//!
//! 契约：协议 `skill.md` §5/§7/§8.4/§8.5、`events.md` `client:get_skills`、
//! `computer-management/protocol.md` §2.1、`conformance-tests.md` §4.4（协议 develop @be080ac）。
//!
//! 覆盖：
//! - eager 首装（无 `list_changed` 的静态 `resources/list`）；
//! - per-source 惰性首装（eager 失败后 `get_skills` 兜底；超时先返回活跃集合、后台补齐）；
//! - 枚举失败（连接存活）保留既有 refs、不标孤儿；
//! - 成功完成的全量列表 = 移除权威（缺席 unregister，非孤儿；重连不恢复）；
//! - 确认断开 → 文档化窗口后孤儿（文件保留；重连恢复）；
//! - 部分失败 / 物化失败隔离 / generation 无旧代回写 / 仅实际变化才通知。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use rmcp::model::Meta;
use serde_json::{json, Value};
use tempfile::TempDir;

use smcp_computer::computer::{Computer, SilentSession};
use smcp_computer::diagnostics::{DiagnosticCode, DiagnosticTarget};
use smcp_computer::mcp_clients::model::{
    make_resource, BundleId, CallToolResult, ClientState, HealthCheckResult,
    HttpAuthenticationError, MCPClientError, MCPClientProtocol, MCPServerConfig,
    MCPServerConnectionState, McpChangeKind, McpServerNotification, ReadResourceResult, Resource,
    ResourceContents, SkillEnumerationErrorCategory, StdioServerConfig, StdioServerParameters,
    Tool,
};
use smcp_computer::skills::{McpSkillRefreshStatus, McpSkillServerOutcome};

// ---------------------------------------------------------------------------
// 假 MCP client：静态 resources/list（根 + 子资源），不发任何 list_changed
// ---------------------------------------------------------------------------

struct FakeSkillClient {
    resources: Mutex<Vec<Resource>>,
    files: Mutex<HashMap<String, String>>,
    fail_list: AtomicBool,
    cap_fail: AtomicBool,
    delay_ms: AtomicU64,
    list_calls: AtomicUsize,
    /// 单资源读取延迟（uri → ms；用于「部分注册后物化超时」场景）。
    read_delays: Mutex<HashMap<String, u64>>,
    /// 单资源读取失败注入（uri 集合；用于「重物化失败保留旧版本」契约）。
    fail_reads: Mutex<HashSet<String>>,
    /// #318：hold 住 `resources/list`（single-flight / shutdown 取消用例）。
    hold_list: AtomicBool,
    list_started: tokio::sync::Notify,
    release_list: tokio::sync::Notify,
    /// #318：list future 被 drop（任务取消）时置真（由 [`FutureDropFlag`] 写入）。
    list_dropped: Arc<AtomicBool>,
    /// #318：`resources/read`（staging）开始/被 drop 的观测（shutdown-mid-staging 用例）。
    read_started: tokio::sync::Notify,
    read_dropped: Arc<AtomicBool>,
    /// #318：health check 失败且重连返回 `OAuthRequired`（health retire e2e）。
    connect_should_oauth: AtomicBool,
}

/// #318：future 的 drop 观测器——future 在 await 点被取消时置位。
struct FutureDropFlag(Arc<AtomicBool>);

impl Drop for FutureDropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

impl FakeSkillClient {
    fn new() -> Self {
        Self {
            resources: Mutex::new(Vec::new()),
            files: Mutex::new(HashMap::new()),
            fail_list: AtomicBool::new(false),
            cap_fail: AtomicBool::new(false),
            delay_ms: AtomicU64::new(0),
            list_calls: AtomicUsize::new(0),
            read_delays: Mutex::new(HashMap::new()),
            fail_reads: Mutex::new(HashSet::new()),
            hold_list: AtomicBool::new(false),
            list_started: tokio::sync::Notify::new(),
            release_list: tokio::sync::Notify::new(),
            list_dropped: Arc::new(AtomicBool::new(false)),
            read_started: tokio::sync::Notify::new(),
            read_dropped: Arc::new(AtomicBool::new(false)),
            connect_should_oauth: AtomicBool::new(false),
        }
    }

    fn set_hold_list(&self, hold: bool) {
        self.hold_list.store(hold, Ordering::SeqCst);
    }

    async fn wait_list_started(&self) {
        self.list_started.notified().await;
    }

    fn release_list_once(&self) {
        self.release_list.notify_one();
    }

    fn list_dropped(&self) -> bool {
        self.list_dropped.load(Ordering::SeqCst)
    }

    async fn wait_read_started(&self) {
        self.read_started.notified().await;
    }

    fn read_dropped(&self) -> bool {
        self.read_dropped.load(Ordering::SeqCst)
    }

    fn set_connect_should_oauth(&self, should: bool) {
        self.connect_should_oauth.store(should, Ordering::SeqCst);
    }

    fn clear_read_failure(&self, uri: &str) {
        self.fail_reads.lock().unwrap().remove(uri);
    }

    fn set_read_delay(&self, uri: &str, delay_ms: u64) {
        self.read_delays
            .lock()
            .unwrap()
            .insert(uri.to_string(), delay_ms);
    }

    fn set_read_failure(&self, uri: &str) {
        self.fail_reads.lock().unwrap().insert(uri.to_string());
    }

    fn with_skill(bundle_id: &str, skill: &str) -> Self {
        let client = Self::new();
        client.add_skill(bundle_id, skill);
        client
    }

    /// 追加一个优质 SKILL（root + SKILL.md）。
    fn add_skill(&self, bundle_id: &str, skill: &str) {
        let host = format!("skill://{bundle_id}");
        let root_uri = format!("{host}/{skill}");
        let skill_md_uri = format!("{root_uri}/SKILL.md");
        let mut root = make_resource(root_uri, "skill", None, None);
        let mut meta = serde_json::Map::new();
        meta.insert("source".into(), json!("resources"));
        root.meta = Some(Meta(meta));
        let skill_md = make_resource(
            skill_md_uri.clone(),
            "SKILL.md",
            None,
            Some("text/markdown".to_string()),
        );
        self.resources.lock().unwrap().push(root);
        self.resources.lock().unwrap().push(skill_md);
        self.files.lock().unwrap().insert(
            skill_md_uri,
            format!("---\nname: {skill}\ndescription: {skill} skill\n---\nbody"),
        );
    }

    /// #318：追加一个「leaf 非法」的根（URI 以 `/` 结尾）——枚举成功但无可物化根。
    fn add_malformed_root(&self, bundle_id: &str) {
        let mut root = make_resource(format!("skill://{bundle_id}/"), "malformed", None, None);
        let mut meta = serde_json::Map::new();
        meta.insert("source".into(), json!("resources"));
        root.meta = Some(rmcp::model::Meta(meta));
        self.resources.lock().unwrap().push(root);
    }

    /// 追加一个 frontmatter 缺 name 的坏 SKILL（物化失败隔离用）。
    fn add_bad_skill(&self, bundle_id: &str, leaf: &str) {
        let root_uri = format!("skill://{bundle_id}/{leaf}");
        let skill_md_uri = format!("{root_uri}/SKILL.md");
        let mut root = make_resource(root_uri, "skill", None, None);
        let mut meta = serde_json::Map::new();
        meta.insert("source".into(), json!("resources"));
        root.meta = Some(Meta(meta));
        let skill_md = make_resource(skill_md_uri.clone(), "SKILL.md", None, None);
        self.resources.lock().unwrap().push(root);
        self.resources.lock().unwrap().push(skill_md);
        self.files.lock().unwrap().insert(
            skill_md_uri,
            "---\ndescription: missing name\n---\nbody".to_string(),
        );
    }

    /// 清空全部资源（成功全量列表 → 移除权威）。
    fn clear_skills(&self) {
        self.resources.lock().unwrap().clear();
        self.files.lock().unwrap().clear();
    }

    fn set_fail(&self, fail: bool) {
        self.fail_list.store(fail, Ordering::SeqCst);
    }

    fn set_cap_fail(&self, cap_fail: bool) {
        self.cap_fail.store(cap_fail, Ordering::SeqCst);
    }

    fn set_delay_ms(&self, delay_ms: u64) {
        self.delay_ms.store(delay_ms, Ordering::SeqCst);
    }

    fn list_calls(&self) -> usize {
        self.list_calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl MCPClientProtocol for FakeSkillClient {
    fn state(&self) -> ClientState {
        ClientState::Connected
    }

    async fn connect(&self) -> Result<(), MCPClientError> {
        if self.connect_should_oauth.load(Ordering::SeqCst) {
            return Err(MCPClientError::HttpAuthentication(
                HttpAuthenticationError::OAuthRequired,
            ));
        }
        Ok(())
    }

    async fn health_check(&self) -> HealthCheckResult {
        let healthy = !self.connect_should_oauth.load(Ordering::SeqCst);
        HealthCheckResult {
            is_healthy: healthy,
            checked_at: std::time::Instant::now(),
            error: (!healthy).then(|| "injected unhealthy (oauth required)".to_string()),
            response_time_ms: None,
        }
    }

    async fn disconnect(&self) -> Result<(), MCPClientError> {
        Ok(())
    }

    async fn list_tools(&self) -> Result<Vec<Tool>, MCPClientError> {
        Ok(vec![])
    }

    async fn call_tool(
        &self,
        _tool: &str,
        _params: Value,
    ) -> Result<CallToolResult, MCPClientError> {
        Err(MCPClientError::ProtocolError("n/a".into()))
    }

    async fn list_windows(&self) -> Result<Vec<Resource>, MCPClientError> {
        Ok(vec![])
    }

    async fn list_resources_page(
        &self,
        cursor: Option<String>,
    ) -> Result<(Vec<Resource>, Option<String>), MCPClientError> {
        self.list_calls.fetch_add(1, Ordering::SeqCst);
        if self.hold_list.load(Ordering::SeqCst) {
            // #318：hold 期间若 future 被取消（任务 abort / shutdown），DropFlag 置位。
            let _drop_flag = FutureDropFlag(Arc::clone(&self.list_dropped));
            self.list_started.notify_one();
            self.release_list.notified().await;
        }
        if self.cap_fail.load(Ordering::SeqCst) {
            return Err(MCPClientError::CapabilityNotSupported("resources".into()));
        }
        if self.fail_list.load(Ordering::SeqCst) {
            return Err(MCPClientError::ProtocolError(
                "injected list failure".into(),
            ));
        }
        let delay_ms = self.delay_ms.load(Ordering::SeqCst);
        if delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }
        if cursor.is_some() {
            return Ok((vec![], None));
        }
        Ok((self.resources.lock().unwrap().clone(), None))
    }

    async fn get_window_detail(
        &self,
        resource: Resource,
    ) -> Result<ReadResourceResult, MCPClientError> {
        let uri = resource.uri.clone();
        if self.fail_reads.lock().unwrap().contains(&uri) {
            return Err(MCPClientError::ProtocolError(format!(
                "injected read failure for {uri}"
            )));
        }
        // 先取值再 await（不持 std MutexGuard 跨 await，保持 future: Send）。
        let read_delay = self.read_delays.lock().unwrap().get(&uri).copied();
        if let Some(delay_ms) = read_delay {
            // #318：读 future 被取消（shutdown-mid-staging）时可观测。
            let _drop_flag = FutureDropFlag(Arc::clone(&self.read_dropped));
            self.read_started.notify_one();
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }
        let body = self
            .files
            .lock()
            .unwrap()
            .get(&uri)
            .cloned()
            .ok_or_else(|| MCPClientError::ProtocolError(format!("no content for {uri}")))?;
        Ok(ReadResourceResult::new(vec![ResourceContents::text(
            body, uri,
        )]))
    }

    async fn subscribe_window(&self, _resource: Resource) -> Result<(), MCPClientError> {
        Ok(())
    }

    async fn unsubscribe_window(&self, _resource: Resource) -> Result<(), MCPClientError> {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// 脚手架
// ---------------------------------------------------------------------------

fn isolate(c: Computer<SilentSession>, td: &TempDir) -> Computer<SilentSession> {
    c.with_skill_home(td.path().join("skills"))
        .with_blob_cache_root(td.path().join("blob"))
        .with_config_dir(td.path().join("config"))
}

fn stdio(name: &str) -> MCPServerConfig {
    MCPServerConfig::Stdio(StdioServerConfig::new(
        name,
        StdioServerParameters {
            command: "echo".to_string(),
            args: vec!["hi".to_string()],
            env: HashMap::new(),
            cwd: None,
        },
    ))
}

fn computer_with(
    td: &TempDir,
    factory: Arc<dyn Fn(String) -> Arc<dyn MCPClientProtocol> + Send + Sync>,
) -> Computer<SilentSession> {
    let factory =
        Arc::new(move |config: MCPServerConfig, _: Option<_>| factory(config.name().to_string()));
    isolate(
        Computer::new("c", SilentSession::new("s"), None, None, false, false)
            .with_client_factory(factory),
        td,
    )
}

/// #318：可注入物化失败退避基数的 Computer。
fn computer_with_retry_base(
    td: &TempDir,
    factory: Arc<dyn Fn(String) -> Arc<dyn MCPClientProtocol> + Send + Sync>,
    base: Duration,
) -> Computer<SilentSession> {
    computer_with(td, factory).with_mcp_skill_materialization_retry_base(base)
}

/// 等待 `list_calls` 稳定（连接状态 reactor 可能在 eager 之后补一轮 scoped 刷新）。
async fn wait_list_calls_stable(client: &FakeSkillClient) -> usize {
    let mut last = client.list_calls();
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(25)).await;
        let now = client.list_calls();
        if now == last {
            return now;
        }
        last = now;
    }
    last
}

/// #318：递归检查 SKILL home 下是否残留 `.staging-*` / `.bak-*`。
fn has_staging_artifacts(root: &std::path::Path) -> bool {
    let Ok(entries) = std::fs::read_dir(root) else {
        return false;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if let Some(name) = path.file_name().and_then(|name| name.to_str()) {
            if name.contains(".staging-") || name.contains(".bak-") {
                return true;
            }
        }
        if path.is_dir() && has_staging_artifacts(&path) {
            return true;
        }
    }
    false
}

async fn boot_single(
    td: &TempDir,
    client: Arc<FakeSkillClient>,
) -> (Computer<SilentSession>, BundleId) {
    let computer = computer_with(td, Arc::new(move |_| client.clone()));
    computer.boot_up().await.unwrap();
    computer.add_or_update_server(stdio("eshop")).await.unwrap();
    (computer, BundleId::try_from("eshop").unwrap())
}

async fn wait_until<F, Fut>(mut cond: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        if cond().await {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn has_skill(skills: &[smcp::A2CSkillRef], name: &str) -> bool {
    skills.iter().any(|s| s.name == name)
}

async fn wait_hidden(computer: &Computer<SilentSession>, name: &str) -> bool {
    wait_until(|| async { !has_skill(&computer.get_skills().await, name) }).await
}

async fn wait_visible(computer: &Computer<SilentSession>, name: &str) -> bool {
    wait_until(|| async { has_skill(&computer.get_skills().await, name) }).await
}

async fn wait_settled(computer: &Computer<SilentSession>) -> bool {
    wait_until(|| async { !computer.skill_settlement_pending() }).await
}

const SKILL_NAME: &str = "mcp:eshop:greeter";

// ---------------------------------------------------------------------------
// §4.4 eager 首装可见性
// ---------------------------------------------------------------------------

#[tokio::test]
async fn start_discovers_skill_without_list_changed() {
    let td = TempDir::new().unwrap();
    let client = Arc::new(FakeSkillClient::with_skill("eshop", "greeter"));
    let (computer, bundle_id) = boot_single(&td, client).await;

    computer.start_mcp_client(&bundle_id).await.unwrap();

    assert!(
        has_skill(&computer.get_skills().await, SKILL_NAME),
        "start 后必须自动发现 mcp 源技能（无 list_changed）"
    );
    computer.shutdown().await.unwrap();
}

// ---------------------------------------------------------------------------
// §4.4 惰性首装兜底（eager 失败后 get_skills 触发）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn lazy_first_get_skills_after_eager_failure() {
    let td = TempDir::new().unwrap();
    let client = Arc::new(FakeSkillClient::with_skill("eshop", "greeter"));
    client.set_fail(true);
    let (computer, bundle_id) = boot_single(&td, client.clone()).await;

    // eager 首装失败：start 仍成功（枚举失败不阻断连接）。
    computer.start_mcp_client(&bundle_id).await.unwrap();
    assert!(computer.get_skills().await.is_empty());

    // 恢复枚举 + 任一 client:get_skills → per-source 惰性首装。
    client.set_fail(false);
    let skills = computer.get_skills_with_lazy_discovery().await;
    assert!(
        has_skill(&skills, SKILL_NAME),
        "get_skills 必须对『已连接但尚未枚举』的 source 触发惰性首装"
    );
    computer.shutdown().await.unwrap();
}

/// 超时路径：先返回当前活跃集合（首次且无既有 refs 时为空），后台完成后经 update_skills 补齐。
#[tokio::test]
async fn lazy_timeout_returns_active_set_then_background_completes() {
    let td = TempDir::new().unwrap();
    let client = Arc::new(FakeSkillClient::with_skill("eshop", "greeter"));
    client.set_fail(true); // eager 首装快速失败 → source 保持「已连接但尚未枚举」
    let (computer, bundle_id) = boot_single(&td, client.clone()).await;
    computer.start_mcp_client(&bundle_id).await.unwrap();

    // 恢复枚举并注入慢 provider：枚举耗时 > 3s 等待预算，但 < 5s 单 server 超时。
    client.set_fail(false);
    client.set_delay_ms(4000);

    // 惰性路径在预算内返回当前集合（首次可为空），不清空既有 refs。
    let started = std::time::Instant::now();
    let skills = computer.get_skills_with_lazy_discovery().await;
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "惰性首装必须被总等待预算约束"
    );
    assert!(skills.is_empty(), "超时路径先返回当前活跃集合");

    // 后台枚举完成后技能出现。
    assert!(
        wait_until(|| async { has_skill(&computer.get_skills().await, SKILL_NAME) }).await,
        "后台枚举完成后技能必须补齐可见"
    );
    computer.shutdown().await.unwrap();
}

// ---------------------------------------------------------------------------
// §4.4 枚举失败保留缓存（连接存活）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn enumeration_failure_keeps_active_refs() {
    let td = TempDir::new().unwrap();
    let client = Arc::new(FakeSkillClient::with_skill("eshop", "greeter"));
    let (computer, bundle_id) = boot_single(&td, client.clone()).await;
    computer.start_mcp_client(&bundle_id).await.unwrap();
    assert!(has_skill(&computer.get_skills().await, SKILL_NAME));

    // 同一连接上 resources/list 失败（不 disconnect）。
    client.set_fail(true);
    let report = computer.refresh_mcp_skills_for("eshop").await;
    assert_eq!(report.status, McpSkillRefreshStatus::AllServersFailed);
    assert!(
        has_skill(&computer.get_skills().await, SKILL_NAME),
        "枚举失败不得清空/孤儿既有 refs"
    );
    assert!(
        computer.get_skill_ref(SKILL_NAME).await.is_some(),
        "get_skill 仍须可解析既有 ref"
    );
    computer.shutdown().await.unwrap();
}

// ---------------------------------------------------------------------------
// §4.4 移除权威：成功全量列表缺席 → 移除（非孤儿，重连不恢复）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn successful_full_list_omission_removes_not_orphans() {
    let td = TempDir::new().unwrap();
    let client = Arc::new(FakeSkillClient::with_skill("eshop", "greeter"));
    let (computer, bundle_id) = boot_single(&td, client.clone()).await;
    computer.start_mcp_client(&bundle_id).await.unwrap();
    assert!(has_skill(&computer.get_skills().await, SKILL_NAME));

    // 成功全量列表不再声明 greeter，改为 newcomer。
    client.clear_skills();
    client.add_skill("eshop", "newcomer");
    let report = computer.refresh_mcp_skills_for("eshop").await;
    assert!(report.skills_removed.contains(&SKILL_NAME.to_string()));
    assert!(!report.skills_orphaned.contains(&SKILL_NAME.to_string()));
    let skills = computer.get_skills().await;
    assert!(!has_skill(&skills, SKILL_NAME));
    assert!(has_skill(&skills, "mcp:eshop:newcomer"));

    // 被移除者重连不恢复（必须重新出现在成功列表）。
    computer.stop_mcp_client(&bundle_id).await.unwrap();
    assert!(
        wait_hidden(&computer, SKILL_NAME).await,
        "stop 后应进入孤儿窗口"
    );
    computer.start_mcp_client(&bundle_id).await.unwrap();
    let skills = computer.get_skills().await;
    assert!(
        !has_skill(&skills, SKILL_NAME),
        "被移除的技能不得因重连恢复"
    );
    assert!(has_skill(&skills, "mcp:eshop:newcomer"));
    computer.shutdown().await.unwrap();
}

// ---------------------------------------------------------------------------
// §4.4 重连恢复孤儿 + 文件保留
// ---------------------------------------------------------------------------

#[tokio::test]
async fn stop_marks_skill_orphan_and_restart_restores_it() {
    let td = TempDir::new().unwrap();
    let client = Arc::new(FakeSkillClient::with_skill("eshop", "greeter"));
    let (computer, bundle_id) = boot_single(&td, client).await;

    computer.start_mcp_client(&bundle_id).await.unwrap();
    assert!(has_skill(&computer.get_skills().await, SKILL_NAME));

    computer.stop_mcp_client(&bundle_id).await.unwrap();
    assert!(
        wait_hidden(&computer, SKILL_NAME).await,
        "确认断开后技能必须不可见（孤儿）"
    );
    let staged = td.path().join("skills/mcp/eshop/greeter/SKILL.md");
    assert!(staged.is_file(), "孤儿不做物理删除");

    computer.start_mcp_client(&bundle_id).await.unwrap();
    assert!(
        has_skill(&computer.get_skills().await, SKILL_NAME),
        "重连并仍声明 → 恢复孤儿"
    );
    computer.shutdown().await.unwrap();
}

/// restart 也走 eager 首装，并按成功全量列表执行移除权威。
#[tokio::test]
async fn restart_eagerly_rediscovers_and_applies_removal() {
    let td = TempDir::new().unwrap();
    let client = Arc::new(FakeSkillClient::with_skill("eshop", "greeter"));
    let (computer, bundle_id) = boot_single(&td, client.clone()).await;
    computer.start_mcp_client(&bundle_id).await.unwrap();
    assert!(has_skill(&computer.get_skills().await, SKILL_NAME));

    client.clear_skills();
    client.add_skill("eshop", "next");
    computer.restart_mcp_client(&bundle_id).await.unwrap();
    assert!(wait_visible(&computer, "mcp:eshop:next").await);
    assert!(
        !has_skill(&computer.get_skills().await, SKILL_NAME),
        "restart 的成功全量列表不得保留缺席技能"
    );
    computer.shutdown().await.unwrap();
}

/// remove_server（持久删除 + 停摘）→ 孤儿、文件保留。
#[tokio::test]
async fn remove_server_marks_orphan_and_keeps_files() {
    let td = TempDir::new().unwrap();
    let client = Arc::new(FakeSkillClient::with_skill("eshop", "greeter"));
    let (computer, bundle_id) = boot_single(&td, client).await;
    computer.start_mcp_client(&bundle_id).await.unwrap();
    assert!(has_skill(&computer.get_skills().await, SKILL_NAME));

    assert!(computer.remove_server(&bundle_id).await.unwrap());
    assert!(wait_hidden(&computer, SKILL_NAME).await);
    assert!(
        td.path()
            .join("skills/mcp/eshop/greeter/SKILL.md")
            .is_file(),
        "remove 只标孤儿、不删文件"
    );
    computer.shutdown().await.unwrap();
}

/// stop_all：全部确认断开 → 各自孤儿可见性收敛。
#[tokio::test]
async fn stop_all_marks_all_skills_orphan() {
    let td = TempDir::new().unwrap();
    let alpha = Arc::new(FakeSkillClient::with_skill("alpha", "one"));
    let beta = Arc::new(FakeSkillClient::with_skill("beta", "two"));
    let beta_for_factory = beta.clone();
    let computer = computer_with(
        &td,
        Arc::new(move |name: String| {
            if name == "alpha" {
                alpha.clone()
            } else {
                beta_for_factory.clone()
            }
        }),
    );
    computer.boot_up().await.unwrap();
    computer.add_or_update_server(stdio("alpha")).await.unwrap();
    computer.add_or_update_server(stdio("beta")).await.unwrap();
    for id in ["alpha", "beta"] {
        computer
            .start_mcp_client(&BundleId::try_from(id).unwrap())
            .await
            .unwrap();
    }
    assert!(wait_visible(&computer, "mcp:alpha:one").await);
    assert!(wait_visible(&computer, "mcp:beta:two").await);

    computer.stop_all_mcp_clients().await.unwrap();
    assert!(wait_hidden(&computer, "mcp:alpha:one").await);
    assert!(wait_hidden(&computer, "mcp:beta:two").await);
    computer.shutdown().await.unwrap();
}

// ---------------------------------------------------------------------------
// 无 resources capability = 权威空集
// ---------------------------------------------------------------------------

#[tokio::test]
async fn no_resources_capability_is_authoritative_empty() {
    let td = TempDir::new().unwrap();
    let client = Arc::new(FakeSkillClient::with_skill("eshop", "greeter"));
    let (computer, bundle_id) = boot_single(&td, client.clone()).await;
    computer.start_mcp_client(&bundle_id).await.unwrap();
    assert!(has_skill(&computer.get_skills().await, SKILL_NAME));

    client.set_cap_fail(true);
    let report = computer.refresh_mcp_skills_for("eshop").await;
    assert_eq!(report.status, McpSkillRefreshStatus::SuccessEmpty);
    assert!(report.skills_removed.contains(&SKILL_NAME.to_string()));
    assert!(computer.get_skills().await.is_empty());
    computer.shutdown().await.unwrap();
}

// ---------------------------------------------------------------------------
// 部分失败（per-bundle 定位）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn partial_failure_keeps_failed_server_and_reports_per_bundle() {
    let td = TempDir::new().unwrap();
    let alpha = Arc::new(FakeSkillClient::with_skill("alpha", "one"));
    let beta = Arc::new(FakeSkillClient::with_skill("beta", "two"));
    let alpha_for_factory = alpha.clone();
    let beta_for_factory = beta.clone();
    let computer = computer_with(
        &td,
        Arc::new(move |name: String| {
            if name == "alpha" {
                alpha_for_factory.clone()
            } else {
                beta_for_factory.clone()
            }
        }),
    );
    computer.boot_up().await.unwrap();
    computer.add_or_update_server(stdio("alpha")).await.unwrap();
    computer.add_or_update_server(stdio("beta")).await.unwrap();
    let alpha_id = BundleId::try_from("alpha").unwrap();
    let beta_id = BundleId::try_from("beta").unwrap();
    computer.start_mcp_client(&alpha_id).await.unwrap();
    computer.start_mcp_client(&beta_id).await.unwrap();
    assert!(has_skill(&computer.get_skills().await, "mcp:alpha:one"));
    assert!(has_skill(&computer.get_skills().await, "mcp:beta:two"));

    beta.set_fail(true);
    let report = computer.refresh_mcp_skills().await;
    assert_eq!(report.status, McpSkillRefreshStatus::PartialSuccess);
    assert!(
        has_skill(&computer.get_skills().await, "mcp:alpha:one"),
        "成功 source 正常收敛"
    );
    assert!(
        has_skill(&computer.get_skills().await, "mcp:beta:two"),
        "失败 source 保留既有 refs"
    );
    let beta_report = report
        .servers
        .iter()
        .find(|server| server.bundle_id.as_str() == "beta")
        .expect("beta 须出现在报告");
    assert!(matches!(
        beta_report.outcome,
        smcp_computer::skills::McpSkillServerOutcome::Failed { .. }
    ));
    computer.shutdown().await.unwrap();
}

// ---------------------------------------------------------------------------
// 物化失败隔离（单技能失败不波及同源其他技能）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn materialization_failure_is_isolated_and_reported() {
    let td = TempDir::new().unwrap();
    let client = Arc::new(FakeSkillClient::with_skill("eshop", "greeter"));
    client.add_bad_skill("eshop", "broken");
    let (computer, bundle_id) = boot_single(&td, client).await;
    computer.start_mcp_client(&bundle_id).await.unwrap();

    let skills = computer.get_skills().await;
    assert!(has_skill(&skills, SKILL_NAME), "同源好技能照常注册");
    assert!(
        !skills.iter().any(|s| s.name.contains("broken")),
        "物化失败的技能不进入 Registry"
    );
    let report = computer.refresh_mcp_skills_for("eshop").await;
    assert_eq!(report.status, McpSkillRefreshStatus::PartialSuccess);
    assert!(!report.servers[0].materialization_failures.is_empty());
    computer.shutdown().await.unwrap();
}

/// 核心契约：重物化失败必须保留旧安装内容与旧 ref（不得半写/悬空）。
#[tokio::test]
async fn failed_rematerialization_keeps_old_install_and_ref() {
    let td = TempDir::new().unwrap();
    let client = Arc::new(FakeSkillClient::with_skill("eshop", "greeter"));
    let (computer, bundle_id) = boot_single(&td, client.clone()).await;
    computer.start_mcp_client(&bundle_id).await.unwrap();
    let old_ref = computer
        .get_skill_ref(SKILL_NAME)
        .await
        .expect("installed ref");
    let skill_md = std::path::Path::new(&old_ref.path).join("SKILL.md");
    let old_content = std::fs::read_to_string(&skill_md).unwrap();

    // 子资源读取失败 → 该 source 重物化失败；成功全量列表仍为权威，但失败 URI 保留旧版本。
    client.set_read_failure("skill://eshop/greeter/SKILL.md");
    let report = computer.refresh_mcp_skills_for("eshop").await;
    assert_eq!(report.status, McpSkillRefreshStatus::PartialSuccess);
    assert!(!report.servers[0].materialization_failures.is_empty());

    let current_ref = computer
        .get_skill_ref(SKILL_NAME)
        .await
        .expect("失败重物化不得丢弃旧 ref");
    assert_eq!(current_ref.path, old_ref.path);
    assert_eq!(
        std::fs::read_to_string(&skill_md).unwrap(),
        old_content,
        "失败重物化不得改动/删除旧安装内容"
    );
    assert!(has_skill(&computer.get_skills().await, SKILL_NAME));

    // 临时目录不得泄漏。
    let leaked: Vec<String> = std::fs::read_dir(td.path().join("skills/mcp/eshop"))
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".staging-") || name.contains(".bak-"))
        .collect();
    assert!(leaked.is_empty(), "staging temp leaked: {leaked:?}");
    computer.shutdown().await.unwrap();
}

/// 🔴 审查：物化超时可能已注册部分技能——必须以快照差分报告并补发通知。
#[tokio::test]
async fn partial_registration_then_staging_timeout_notifies() {
    let td = TempDir::new().unwrap();
    let client = Arc::new(FakeSkillClient::with_skill("eshop", "greeter"));
    client.add_skill("eshop", "slowpoke");
    client.set_read_delay("skill://eshop/slowpoke/SKILL.md", 4000);
    let client_for_factory = client.clone();
    let computer = isolate(
        Computer::new("c", SilentSession::new("s"), None, None, false, false)
            .with_client_factory(Arc::new(move |_: MCPServerConfig, _: Option<_>| {
                client_for_factory.clone() as Arc<dyn MCPClientProtocol>
            }))
            .with_mcp_skill_staging_timeout(Duration::from_secs(1)),
        &td,
    );
    computer.boot_up().await.unwrap();
    computer.add_or_update_server(stdio("eshop")).await.unwrap();
    let bundle_id = BundleId::try_from("eshop").unwrap();
    computer.start_mcp_client(&bundle_id).await.unwrap();

    // 第一个技能在超时前完成注册；第二个仍卡在 read（超时后被取消）。
    assert!(
        has_skill(&computer.get_skills().await, SKILL_NAME),
        "超时前的已注册技能必须保留"
    );
    assert!(!has_skill(
        &computer.get_skills().await,
        "mcp:eshop:slowpoke"
    ));
    // 部分注册后超时 = 集合已变化 → 必须标脏（MUST server:update_skills）。
    assert!(
        wait_until(|| async { computer.skill_settlement_pending() }).await,
        "部分注册超时后必须补发 SKILL 变化通知"
    );
    // #318：物化阶段超时落物化诊断（不得误报为枚举失败）。
    let snapshot = computer.status().await;
    assert!(
        snapshot.diagnostics.iter().any(|diagnostic| {
            diagnostic.code == DiagnosticCode::McpSkillMaterializationFailed
                && diagnostic.target == DiagnosticTarget::Bundle(bundle_id.clone())
        }),
        "staging 超时必须落 McpSkillMaterializationFailed 诊断"
    );
    assert!(
        snapshot
            .diagnostics
            .iter()
            .all(|diagnostic| diagnostic.code != DiagnosticCode::McpSkillRefreshFailed),
        "staging 超时不得误报枚举失败"
    );
    computer.shutdown().await.unwrap();
}

// ---------------------------------------------------------------------------
// 并发：刷新在途时 stop → 无旧代回写/复活，且有界完成
// ---------------------------------------------------------------------------

#[tokio::test]
async fn stop_during_refresh_discards_stale_generation() {
    let td = TempDir::new().unwrap();
    let client = Arc::new(FakeSkillClient::with_skill("eshop", "greeter"));
    let (computer, bundle_id) = boot_single(&td, client.clone()).await;
    computer.start_mcp_client(&bundle_id).await.unwrap();
    assert!(has_skill(&computer.get_skills().await, SKILL_NAME));

    // 让枚举变慢，先起一轮在途刷新，再 stop（bump generation）。
    client.set_delay_ms(600);
    let refresh_computer = computer.clone();
    let refresh =
        tokio::spawn(async move { refresh_computer.refresh_mcp_skills_for("eshop").await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    computer.stop_mcp_client(&bundle_id).await.unwrap();

    // 在途刷新有界完成；结果须因代际过期被丢弃（Superseded）。
    let report = tokio::time::timeout(Duration::from_secs(8), refresh)
        .await
        .expect("刷新必须有界完成")
        .expect("refresh task 不应 panic");
    assert_eq!(report.status, McpSkillRefreshStatus::Superseded);

    assert!(
        wait_hidden(&computer, SKILL_NAME).await,
        "stop 后旧刷新不得回写/复活技能"
    );
    // 旧代刷新被丢弃时不得删除已安装技能文件（🔴 审查发现：staged 与安装目录可能同一路径）。
    assert!(
        td.path()
            .join("skills/mcp/eshop/greeter/SKILL.md")
            .is_file(),
        "stale 刷新不得删除已安装技能目录"
    );
    computer.shutdown().await.unwrap();
}

/// 传输层确认断开/重连事件（内部 connection channel）→ 孤儿 / 恢复。
#[tokio::test]
async fn connection_state_event_orphans_and_reconnects() {
    let td = TempDir::new().unwrap();
    let client = Arc::new(FakeSkillClient::with_skill("eshop", "greeter"));
    let (computer, bundle_id) = boot_single(&td, client).await;
    computer.start_mcp_client(&bundle_id).await.unwrap();
    assert!(has_skill(&computer.get_skills().await, SKILL_NAME));

    computer
        .handle_connection_state_change(bundle_id.as_str(), false)
        .await;
    assert!(
        wait_hidden(&computer, SKILL_NAME).await,
        "确认断开事件后技能必须不可见"
    );

    computer
        .handle_connection_state_change(bundle_id.as_str(), true)
        .await;
    assert!(
        wait_until(|| async { has_skill(&computer.get_skills().await, SKILL_NAME) }).await,
        "重连事件后必须恢复孤儿技能"
    );
    computer.shutdown().await.unwrap();
}

/// 删除/卸载（确认不可用）同样标孤儿、文件保留。
#[tokio::test]
async fn unmount_marks_skill_orphan_and_keeps_files() {
    let td = TempDir::new().unwrap();
    let client = Arc::new(FakeSkillClient::with_skill("eshop", "greeter"));
    let (computer, bundle_id) = boot_single(&td, client).await;
    computer.start_mcp_client(&bundle_id).await.unwrap();
    assert!(has_skill(&computer.get_skills().await, SKILL_NAME));

    assert!(computer.unmount_server(&bundle_id).await.unwrap());
    assert!(
        wait_hidden(&computer, SKILL_NAME).await,
        "unmount 后技能必须不可见（孤儿）"
    );
    assert!(td
        .path()
        .join("skills/mcp/eshop/greeter/SKILL.md")
        .is_file());
    computer.shutdown().await.unwrap();
}

// ---------------------------------------------------------------------------
// 通知：仅在 registry 实际变化时标脏
// ---------------------------------------------------------------------------

#[tokio::test]
async fn notification_only_on_actual_change() {
    let td = TempDir::new().unwrap();
    let client = Arc::new(FakeSkillClient::with_skill("eshop", "greeter"));
    let (computer, bundle_id) = boot_single(&td, client.clone()).await;
    computer.start_mcp_client(&bundle_id).await.unwrap();
    // 等首轮 300ms 去抖结算（轮询而非定长 sleep，避免并行 CI 抖动）。
    assert!(wait_settled(&computer).await);

    // 内容不变 → 不标脏。
    let report = computer.refresh_mcp_skills_for("eshop").await;
    assert_eq!(report.status, McpSkillRefreshStatus::Success);
    assert!(!report.registry_changed);
    assert!(!computer.skill_settlement_pending());

    // 集合实际变化 → 标脏。
    client.add_skill("eshop", "second");
    let report = computer.refresh_mcp_skills_for("eshop").await;
    assert!(report.registry_changed);
    assert!(computer.skill_settlement_pending());
    computer.shutdown().await.unwrap();
}

// ---------------------------------------------------------------------------
// 并发 get_skills 不重复枚举（single-flight 串行形态）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn concurrent_lazy_get_skills_dedup_enumeration() {
    let td = TempDir::new().unwrap();
    let client = Arc::new(FakeSkillClient::with_skill("eshop", "greeter"));
    client.set_fail(true);
    let (computer, bundle_id) = boot_single(&td, client.clone()).await;
    computer.start_mcp_client(&bundle_id).await.unwrap();
    client.set_fail(false);
    client.set_delay_ms(200);

    let before = client.list_calls();
    let (a, b) = tokio::join!(
        computer.get_skills_with_lazy_discovery(),
        computer.get_skills_with_lazy_discovery()
    );
    assert!(has_skill(&a, SKILL_NAME));
    assert!(has_skill(&b, SKILL_NAME));
    let calls = client.list_calls() - before;
    assert!(
        calls <= 1,
        "并发惰性首装必须合并/串行，不得重复枚举；实际调用 {calls} 次"
    );
    computer.shutdown().await.unwrap();
}

// ---------------------------------------------------------------------------
// #318 — 物化失败负缓存/退避（item 1）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn materialization_failure_backoff_suppresses_lazy_retry() {
    let td = TempDir::new().unwrap();
    let client = Arc::new(FakeSkillClient::with_skill("eshop", "greeter"));
    client.add_bad_skill("eshop", "broken");
    let computer = computer_with_retry_base(
        &td,
        {
            let client = client.clone();
            Arc::new(move |_| client.clone())
        },
        Duration::from_secs(60),
    );
    computer.boot_up().await.unwrap();
    computer.add_or_update_server(stdio("eshop")).await.unwrap();
    let bundle_id = BundleId::try_from("eshop").unwrap();
    computer.start_mcp_client(&bundle_id).await.unwrap();
    // eager 一轮已枚举（有物化失败 → 未标记已枚举、进入 60s 退避）。
    assert!(has_skill(&computer.get_skills().await, SKILL_NAME));
    let before = wait_list_calls_stable(&client).await;

    let _ = computer.get_skills_with_lazy_discovery().await;
    let _ = computer.get_skills_with_lazy_discovery().await;
    assert_eq!(
        client.list_calls(),
        before,
        "退避窗口内的惰性 get_skills 不应重复枚举该 source"
    );
    computer.shutdown().await.unwrap();
}

#[tokio::test]
async fn materialization_failure_recovers_after_short_backoff() {
    let td = TempDir::new().unwrap();
    let client = Arc::new(FakeSkillClient::with_skill("eshop", "greeter"));
    let skill_md = "skill://eshop/greeter/SKILL.md";
    client.set_read_failure(skill_md);
    let computer = computer_with_retry_base(
        &td,
        {
            let client = client.clone();
            Arc::new(move |_| client.clone())
        },
        Duration::from_millis(30),
    );
    computer.boot_up().await.unwrap();
    computer.add_or_update_server(stdio("eshop")).await.unwrap();
    let bundle_id = BundleId::try_from("eshop").unwrap();
    computer.start_mcp_client(&bundle_id).await.unwrap();
    assert!(
        !has_skill(&computer.get_skills().await, SKILL_NAME),
        "物化失败的技能不得进入 Registry"
    );
    let _ = wait_list_calls_stable(&client).await;

    // 修复 provider + 等退避到期 → 下次惰性触发恢复并标记已枚举。
    client.clear_read_failure(skill_md);
    tokio::time::sleep(Duration::from_millis(80)).await;
    let _ = computer.get_skills_with_lazy_discovery().await;
    assert!(
        has_skill(&computer.get_skills().await, SKILL_NAME),
        "退避到期后必须能恢复物化并注册技能"
    );
    let after_recovery = client.list_calls();
    let _ = computer.get_skills_with_lazy_discovery().await;
    assert_eq!(
        client.list_calls(),
        after_recovery,
        "恢复后已标记枚举，惰性触发不应再枚举"
    );
    computer.shutdown().await.unwrap();
}

#[tokio::test]
async fn generation_reset_clears_materialization_backoff() {
    let td = TempDir::new().unwrap();
    let client = Arc::new(FakeSkillClient::with_skill("eshop", "greeter"));
    client.set_read_failure("skill://eshop/greeter/SKILL.md");
    let computer = computer_with_retry_base(
        &td,
        {
            let client = client.clone();
            Arc::new(move |_| client.clone())
        },
        Duration::from_secs(60),
    );
    computer.boot_up().await.unwrap();
    computer.add_or_update_server(stdio("eshop")).await.unwrap();
    let bundle_id = BundleId::try_from("eshop").unwrap();
    computer.start_mcp_client(&bundle_id).await.unwrap();
    let before = wait_list_calls_stable(&client).await;
    let _ = computer.get_skills_with_lazy_discovery().await;
    assert_eq!(client.list_calls(), before, "退避窗口内不得重试");

    // 连接状态变化 = 新代际：退避与已枚举一并清除，下一次惰性触发立即重试。
    computer
        .handle_connection_state_change("eshop", false)
        .await;
    let _ = computer.get_skills_with_lazy_discovery().await;
    assert!(
        client.list_calls() > before,
        "新代际必须清除物化退避并允许立即重试"
    );
    computer.shutdown().await.unwrap();
}

#[tokio::test]
async fn explicit_refresh_bypasses_materialization_backoff() {
    let td = TempDir::new().unwrap();
    let client = Arc::new(FakeSkillClient::with_skill("eshop", "greeter"));
    client.set_read_failure("skill://eshop/greeter/SKILL.md");
    let computer = computer_with_retry_base(
        &td,
        {
            let client = client.clone();
            Arc::new(move |_| client.clone())
        },
        Duration::from_secs(60),
    );
    computer.boot_up().await.unwrap();
    computer.add_or_update_server(stdio("eshop")).await.unwrap();
    let bundle_id = BundleId::try_from("eshop").unwrap();
    computer.start_mcp_client(&bundle_id).await.unwrap();
    let before = wait_list_calls_stable(&client).await;

    let report = computer.refresh_mcp_skills_for("eshop").await;
    assert_eq!(report.status, McpSkillRefreshStatus::PartialSuccess);
    assert_eq!(
        client.list_calls(),
        before + 1,
        "显式刷新必须绕过退避立即执行"
    );
    computer.shutdown().await.unwrap();
}

// ---------------------------------------------------------------------------
// #318 — 未知 bundle 独立状态（item 2）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn unknown_bundle_refresh_reports_unavailable() {
    let td = TempDir::new().unwrap();
    let client = Arc::new(FakeSkillClient::with_skill("eshop", "greeter"));
    let (computer, bundle_id) = boot_single(&td, client).await;
    computer.start_mcp_client(&bundle_id).await.unwrap();
    assert!(wait_visible(&computer, SKILL_NAME).await);

    // #318：播种一条挂在「未知 source」下的 ref——未知 id 刷新必须**不**标孤儿（可证伪）。
    let seeded_path = td.path().join("skills/mcp/no-such-server/ghost");
    std::fs::create_dir_all(&seeded_path).unwrap();
    computer
        .mcp_skill_test_seed_ref(
            "mcp:no-such-server:ghost",
            "mcp:no-such-server",
            "skill://no-such-server/ghost",
            seeded_path.to_str().unwrap(),
        )
        .await;
    assert!(has_skill(
        &computer.get_skills().await,
        "mcp:no-such-server:ghost"
    ));

    let report = computer.refresh_mcp_skills_for("no-such-server").await;
    assert_eq!(report.status, McpSkillRefreshStatus::Unavailable);
    assert_eq!(report.servers.len(), 1);
    assert!(
        matches!(
            report.servers[0].outcome,
            McpSkillServerOutcome::UnknownBundle
        ),
        "未知 id 必须与 Inactive 区分"
    );
    assert!(
        has_skill(&computer.get_skills().await, SKILL_NAME),
        "未知 id 刷新不得误标既有技能为孤儿"
    );
    assert!(
        has_skill(&computer.get_skills().await, "mcp:no-such-server:ghost"),
        "未知 id 刷新不得把挂在该 source 下的 ref 标孤儿"
    );
    computer.shutdown().await.unwrap();
}

#[tokio::test]
async fn known_inactive_bundle_refresh_reports_inactive() {
    let td = TempDir::new().unwrap();
    let client = Arc::new(FakeSkillClient::with_skill("eshop", "greeter"));
    let (computer, bundle_id) = boot_single(&td, client).await;
    computer.start_mcp_client(&bundle_id).await.unwrap();
    assert!(wait_visible(&computer, SKILL_NAME).await);
    computer.stop_mcp_client(&bundle_id).await.unwrap();
    assert!(wait_hidden(&computer, SKILL_NAME).await);

    let report = computer.refresh_mcp_skills_for("eshop").await;
    assert_eq!(report.status, McpSkillRefreshStatus::SuccessEmpty);
    assert!(matches!(
        report.servers[0].outcome,
        McpSkillServerOutcome::Inactive
    ));
    computer.shutdown().await.unwrap();
}

// ---------------------------------------------------------------------------
// #318 — 物化失败进 RuntimeStatus（item 3）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn materialization_failure_records_degraded_diagnostic_and_clears_on_recovery() {
    let td = TempDir::new().unwrap();
    let client = Arc::new(FakeSkillClient::with_skill("eshop", "greeter"));
    client.add_bad_skill("eshop", "bad-one");
    client.add_bad_skill("eshop", "bad-two");
    let computer = computer_with_retry_base(
        &td,
        {
            let client = client.clone();
            Arc::new(move |_| client.clone())
        },
        Duration::from_millis(50),
    );
    computer.boot_up().await.unwrap();
    computer.add_or_update_server(stdio("eshop")).await.unwrap();
    let bundle_id = BundleId::try_from("eshop").unwrap();
    let revision_before = computer.diagnostics_revision();
    computer.start_mcp_client(&bundle_id).await.unwrap();

    let snapshot = computer.status().await;
    assert!(snapshot.diagnostics_revision > revision_before);
    let diagnostic = snapshot
        .diagnostics
        .iter()
        .find(|diagnostic| {
            diagnostic.code == DiagnosticCode::McpSkillMaterializationFailed
                && diagnostic.target == DiagnosticTarget::Bundle(bundle_id.clone())
        })
        .expect("物化失败必须落 Degraded 诊断");
    assert!(
        diagnostic.message.contains("2 resource(s)"),
        "聚合文案应含失败总数: {}",
        diagnostic.message
    );
    assert!(
        diagnostic.message.contains("eshop/bad-one"),
        "diagnostic message（脱敏后不含 scheme）: {}",
        diagnostic.message
    );
    assert!(snapshot.degraded_reason.is_some());

    // 相同失败集重放：全等去重，不 bump 诊断 revision。
    let revision_after_first = computer.diagnostics_revision();
    let report = computer.refresh_mcp_skills_for("eshop").await;
    assert_eq!(report.status, McpSkillRefreshStatus::PartialSuccess);
    assert_eq!(
        computer.diagnostics_revision(),
        revision_after_first,
        "相同失败集重放不应 bump 诊断 revision"
    );

    // 修复 provider → 显式刷新成功 → 诊断清除。
    client.clear_skills();
    client.add_skill("eshop", "greeter");
    let report = computer.refresh_mcp_skills_for("eshop").await;
    assert_eq!(report.status, McpSkillRefreshStatus::Success);
    let snapshot = computer.status().await;
    assert!(
        snapshot
            .diagnostics
            .iter()
            .all(|diagnostic| diagnostic.code != DiagnosticCode::McpSkillMaterializationFailed),
        "恢复后物化诊断必须清除"
    );
    computer.shutdown().await.unwrap();
}

/// #318：eager 预算超时兜底记枚举码前必须清物化码（两码互斥，反方向）。
#[tokio::test]
async fn eager_timeout_fallback_keeps_skill_diagnostics_mutually_exclusive() {
    let td = TempDir::new().unwrap();
    let client = Arc::new(FakeSkillClient::with_skill("eshop", "greeter"));
    client.add_bad_skill("eshop", "broken");
    let (computer, bundle_id) = boot_single(&td, client.clone()).await;
    computer.start_mcp_client(&bundle_id).await.unwrap();
    assert!(
        wait_until(|| async {
            computer
                .status()
                .await
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == DiagnosticCode::McpSkillMaterializationFailed)
        })
        .await,
        "首次 start 应落物化失败诊断"
    );

    // restart 成功按族保留物化码；随后 eager 枚举超预算 → 兜底记枚举码前必须清物化码。
    client.set_delay_ms(5000);
    computer.restart_mcp_client(&bundle_id).await.unwrap();
    let snapshot = computer.status().await;
    let skill_codes: Vec<DiagnosticCode> = snapshot
        .diagnostics
        .iter()
        .filter(|diagnostic| {
            diagnostic.target == DiagnosticTarget::Bundle(bundle_id.clone())
                && matches!(
                    diagnostic.code,
                    DiagnosticCode::McpSkillRefreshFailed
                        | DiagnosticCode::McpSkillMaterializationFailed
                )
        })
        .map(|diagnostic| diagnostic.code)
        .collect();
    assert_eq!(
        skill_codes,
        vec![DiagnosticCode::McpSkillRefreshFailed],
        "技能刷新两码必须互斥：超时兜底后只留枚举码"
    );
    computer.shutdown().await.unwrap();
}

// ---------------------------------------------------------------------------
// #318 — per-source single-flight + shutdown 取消（item 4）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn concurrent_lazy_failures_merge_single_flight() {
    let td = TempDir::new().unwrap();
    let client = Arc::new(FakeSkillClient::with_skill("eshop", "greeter"));
    client.set_fail(true);
    let (computer, bundle_id) = boot_single(&td, client.clone()).await;
    computer.start_mcp_client(&bundle_id).await.unwrap();
    let _ = wait_list_calls_stable(&client).await;
    client.set_hold_list(true);
    let before = client.list_calls();

    let first = computer.clone();
    let second = computer.clone();
    let first_task =
        tokio::spawn(async move { first.get_skills_with_lazy_discovery().await.len() });
    let second_task =
        tokio::spawn(async move { second.get_skills_with_lazy_discovery().await.len() });
    client.wait_list_started().await;
    // 等第二个调用登记为同源等待者（可观测 seam，替代固定 sleep）。
    assert!(
        wait_until(|| async { computer.mcp_skill_inflight_waiter_count() >= 1 }).await,
        "第二个并发 get_skills 应登记为同源等待者"
    );
    assert_eq!(
        computer.mcp_skill_inflight_refresh_count(),
        1,
        "同源并发惰性刷新必须合并为 1 个 in-flight"
    );

    client.set_hold_list(false);
    client.release_list_once();
    let _ = first_task.await.unwrap();
    let _ = second_task.await.unwrap();
    assert_eq!(
        client.list_calls() - before,
        1,
        "两个并发 get_skills 只应枚举一次"
    );
    computer.shutdown().await.unwrap();
}

#[tokio::test]
async fn shutdown_cancels_inflight_lazy_refresh() {
    let td = TempDir::new().unwrap();
    let client = Arc::new(FakeSkillClient::with_skill("eshop", "greeter"));
    client.set_fail(true);
    let (computer, bundle_id) = boot_single(&td, client.clone()).await;
    computer.start_mcp_client(&bundle_id).await.unwrap();
    let _ = wait_list_calls_stable(&client).await;
    client.set_hold_list(true);

    let lazy = {
        let computer = computer.clone();
        tokio::spawn(async move { computer.get_skills_with_lazy_discovery().await.len() })
    };
    client.wait_list_started().await;
    assert!(!client.list_dropped(), "取消前 list 调用不应已被 drop");

    tokio::time::timeout(Duration::from_secs(2), computer.shutdown())
        .await
        .expect("shutdown 不应被慢 list 阻塞")
        .unwrap();
    // 1s 预算：若只依赖 5s 单 server 枚举超时兜底，本断言失败（取消必须由 shutdown 令牌驱动）。
    let dropped_within_budget = tokio::time::timeout(Duration::from_secs(1), async {
        while !client.list_dropped() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .is_ok();
    assert!(
        dropped_within_budget,
        "shutdown 后 1s 内必须取消 in-flight list（future drop）"
    );
    let _ = tokio::time::timeout(Duration::from_secs(2), lazy)
        .await
        .expect("get_skills 应随 shutdown 返回");
    assert!(
        !has_staging_artifacts(&td.path().join("skills")),
        "取消后不得残留 .staging-* / .bak-*"
    );
}

/// #318：取消发生在 **staging 期间**（`resources/read` 持有中）——验证 shutdown 能中断物化，
/// 且 RAII 临时目录被清理、已安装目录不受影响（使清理断言可证伪）。
#[tokio::test]
async fn shutdown_cancels_mid_staging_and_removes_temp_dirs() {
    let td = TempDir::new().unwrap();
    let client = Arc::new(FakeSkillClient::with_skill("eshop", "greeter"));
    let (computer, bundle_id) = boot_single(&td, client.clone()).await;
    computer.start_mcp_client(&bundle_id).await.unwrap();
    assert!(wait_visible(&computer, SKILL_NAME).await);
    let installed = computer
        .get_skills()
        .await
        .iter()
        .find(|skill| skill.name == SKILL_NAME)
        .expect("技能应已注册")
        .path
        .clone();

    // 触发一次重新物化并卡在 resources/read。
    client.set_read_delay("skill://eshop/greeter/SKILL.md", 5000);
    computer
        .handle_mcp_notification(McpServerNotification {
            server: bundle_id.clone(),
            kind: McpChangeKind::ResourceListChanged,
        })
        .await;
    client.wait_read_started().await;
    assert!(
        has_staging_artifacts(&td.path().join("skills")),
        "staging 阶段应存在临时目录（清理断言的可证伪前提）"
    );

    tokio::time::timeout(Duration::from_secs(2), computer.shutdown())
        .await
        .expect("shutdown 不应被慢 read 阻塞")
        .unwrap();
    let dropped = tokio::time::timeout(Duration::from_secs(1), async {
        while !client.read_dropped() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .is_ok();
    assert!(
        dropped,
        "shutdown 后 1s 内必须取消 in-flight resources/read（staging future drop）"
    );
    let cleaned = tokio::time::timeout(Duration::from_secs(1), async {
        while has_staging_artifacts(&td.path().join("skills")) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .is_ok();
    assert!(cleaned, "取消后必须由 RAII 清理 .staging-* / .bak-*");
    assert!(
        std::path::Path::new(&installed).exists(),
        "取消不得触碰已安装目录"
    );
}

/// #318：已枚举 source 在后续刷新中物化失败必须清枚举 → 退避到期后惰性路径可自动重试
/// （否则退避与 `retryable=true` 诊断都成为死状态）。
#[tokio::test]
async fn post_install_materialization_failure_retries_via_lazy() {
    let td = TempDir::new().unwrap();
    let client = Arc::new(FakeSkillClient::with_skill("eshop", "greeter"));
    let computer = computer_with_retry_base(
        &td,
        {
            let client = client.clone();
            Arc::new(move |_| client.clone())
        },
        Duration::from_millis(30),
    );
    computer.boot_up().await.unwrap();
    computer.add_or_update_server(stdio("eshop")).await.unwrap();
    let bundle_id = BundleId::try_from("eshop").unwrap();
    computer.start_mcp_client(&bundle_id).await.unwrap();
    assert!(wait_visible(&computer, SKILL_NAME).await);
    let _ = wait_list_calls_stable(&client).await;

    // 已枚举后 provider 静默坏读：刷新记录物化失败。
    client.set_read_failure("skill://eshop/greeter/SKILL.md");
    computer
        .handle_mcp_notification(McpServerNotification {
            server: bundle_id.clone(),
            kind: McpChangeKind::ResourceListChanged,
        })
        .await;
    assert!(
        wait_until(|| async {
            computer
                .status()
                .await
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == DiagnosticCode::McpSkillMaterializationFailed)
        })
        .await,
        "物化失败必须落 Degraded 诊断"
    );
    let after_failure = client.list_calls();

    // 修复 + 退避到期 → 惰性路径必须重试并恢复已枚举（旧版本在此期间保留）。
    client.clear_read_failure("skill://eshop/greeter/SKILL.md");
    tokio::time::sleep(Duration::from_millis(80)).await;
    let _ = computer.get_skills_with_lazy_discovery().await;
    assert!(
        client.list_calls() > after_failure,
        "已枚举 source 的物化失败必须能被惰性路径重试"
    );
    assert!(has_skill(&computer.get_skills().await, SKILL_NAME));
    let after_recovery = client.list_calls();
    let _ = computer.get_skills_with_lazy_discovery().await;
    assert_eq!(
        client.list_calls(),
        after_recovery,
        "恢复后应重新标记已枚举"
    );
    let snapshot = computer.status().await;
    assert!(
        snapshot
            .diagnostics
            .iter()
            .all(|diagnostic| diagnostic.code != DiagnosticCode::McpSkillMaterializationFailed),
        "恢复后物化诊断必须清除"
    );
    computer.shutdown().await.unwrap();
}

// ---------------------------------------------------------------------------
// #318 — OAuth retire（health OAuthRequired）技能收敛 e2e（item 5）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn health_oauth_required_orphans_skills() {
    let td = TempDir::new().unwrap();
    let client = Arc::new(FakeSkillClient::with_skill("eshop", "greeter"));
    let (computer, bundle_id) = boot_single(&td, client.clone()).await;
    computer.start_mcp_client(&bundle_id).await.unwrap();
    assert!(wait_visible(&computer, SKILL_NAME).await);
    let installed = computer
        .get_skills()
        .await
        .iter()
        .find(|skill| skill.name == SKILL_NAME)
        .expect("技能应已注册")
        .path
        .clone();
    assert!(std::path::Path::new(&installed).exists());

    client.set_connect_should_oauth(true);
    computer.start_health_monitor().await;
    assert!(
        wait_hidden(&computer, SKILL_NAME).await,
        "health OAuthRequired 退役数据面后技能必须从 get_skills 隐藏（孤儿）"
    );
    assert!(
        std::path::Path::new(&installed).exists(),
        "孤儿只隐藏不删文件"
    );
    let statuses = computer.get_server_runtime_statuses().await;
    let runtime = statuses
        .iter()
        .find(|status| status.bundle_id == bundle_id)
        .expect("bundle 运行态应存在");
    assert_eq!(
        runtime.connection,
        MCPServerConnectionState::AuthorizationRequired
    );
    computer.shutdown().await.unwrap();
}

// ---------------------------------------------------------------------------
// #318 返工：退避 attempts 累计 / 混合超时 / 旧代超时 / 非法根
// ---------------------------------------------------------------------------

/// 复审 🔴：连续惰性失败必须累计 attempts（指数退避），不得被 clear 重置为固定 base。
#[tokio::test]
async fn materialization_retry_attempts_accumulate_across_lazy_retries() {
    let td = TempDir::new().unwrap();
    let client = Arc::new(FakeSkillClient::with_skill("eshop", "greeter"));
    client.add_bad_skill("eshop", "broken");
    let computer = computer_with_retry_base(
        &td,
        {
            let client = client.clone();
            Arc::new(move |_| client.clone())
        },
        Duration::from_millis(30),
    );
    computer.boot_up().await.unwrap();
    computer.add_or_update_server(stdio("eshop")).await.unwrap();
    let bundle_id = BundleId::try_from("eshop").unwrap();
    computer.start_mcp_client(&bundle_id).await.unwrap();
    assert!(has_skill(&computer.get_skills().await, SKILL_NAME));
    let _ = wait_list_calls_stable(&client).await;

    let (attempts_first, delay_first, _) = computer
        .mcp_skill_materialization_retry_probe("eshop")
        .expect("首次物化失败应记退避");
    assert_eq!(attempts_first, 1, "首次失败 attempts=1");
    assert_eq!(delay_first, Duration::from_millis(30), "首次退避=base");

    // 退避到期 → 惰性重试再次失败 → attempts 必须递增、退避时长必须翻倍（确定性探针）。
    tokio::time::sleep(Duration::from_millis(50)).await;
    let before = client.list_calls();
    let _ = computer.get_skills_with_lazy_discovery().await;
    assert!(client.list_calls() > before, "退避到期后应重试");
    let (attempts_second, delay_second, _) = computer
        .mcp_skill_materialization_retry_probe("eshop")
        .expect("第二次失败应记退避");
    assert_eq!(
        attempts_second, 2,
        "连续失败 attempts 必须累计（而非被重置回 1）"
    );
    assert_eq!(
        delay_second,
        Duration::from_millis(60),
        "第二次退避必须翻倍（60ms），而非固定 base"
    );
    computer.shutdown().await.unwrap();
}

/// 复审 🟡：健康 source 成功 + 对端 staging 超时 → PartialSuccess（而非 AllServersFailed）。
#[tokio::test]
async fn mixed_timeout_with_healthy_source_reports_partial_success() {
    let td = TempDir::new().unwrap();
    let healthy = Arc::new(FakeSkillClient::new());
    let slow = Arc::new(FakeSkillClient::with_skill("slow", "greeter"));
    slow.set_read_delay("skill://slow/greeter/SKILL.md", 4000);
    let factory: Arc<dyn Fn(String) -> Arc<dyn MCPClientProtocol> + Send + Sync> = {
        let healthy = healthy.clone();
        let slow = slow.clone();
        Arc::new(move |name: String| {
            if name == "slow" {
                slow.clone() as Arc<dyn MCPClientProtocol>
            } else {
                healthy.clone() as Arc<dyn MCPClientProtocol>
            }
        })
    };
    let computer =
        computer_with(&td, factory).with_mcp_skill_staging_timeout(Duration::from_secs(1));
    computer.boot_up().await.unwrap();
    computer
        .add_or_update_server(stdio("healthy"))
        .await
        .unwrap();
    computer.add_or_update_server(stdio("slow")).await.unwrap();
    let healthy_id = BundleId::try_from("healthy").unwrap();
    let slow_id = BundleId::try_from("slow").unwrap();
    computer.start_mcp_client(&healthy_id).await.unwrap();
    computer.start_mcp_client(&slow_id).await.unwrap();

    let report = computer.refresh_mcp_skills().await;
    // 钉住杀旧逻辑的关键前提：本轮 registry 未变化（旧逻辑仅凭 changed 判 AllServersFailed）。
    assert!(
        !report.registry_changed,
        "本用例前提：registry 未变化（旧逻辑仅凭 changed 判 AllServersFailed）"
    );
    assert_eq!(
        report.status,
        McpSkillRefreshStatus::PartialSuccess,
        "健康 source 成功 + 他人超时应为 PartialSuccess"
    );
    let healthy_row = report
        .servers
        .iter()
        .find(|server| server.bundle_id == healthy_id)
        .expect("healthy row");
    assert!(
        matches!(
            healthy_row.outcome,
            McpSkillServerOutcome::Success { .. } | McpSkillServerOutcome::NoResourcesCapability
        ),
        "无资源健康 source 不得被改写为失败: {:?}",
        healthy_row.outcome
    );
    let slow_row = report
        .servers
        .iter()
        .find(|server| server.bundle_id == slow_id)
        .expect("slow row");
    assert!(matches!(
        slow_row.outcome,
        McpSkillServerOutcome::Failed {
            category: SkillEnumerationErrorCategory::MaterializationTimeout,
            ..
        }
    ));
    let snapshot = computer.status().await;
    assert!(
        snapshot.diagnostics.iter().all(|diagnostic| {
            diagnostic.target != DiagnosticTarget::Bundle(healthy_id.clone())
                || diagnostic.code != DiagnosticCode::McpSkillMaterializationFailed
        }),
        "健康 source 不得被记物化诊断"
    );
    computer.shutdown().await.unwrap();
}

/// 复审 🟡：仅有非法 leaf 的健康 source（无可物化根）不因对端超时被降级/退避。
#[tokio::test]
async fn malformed_root_source_not_penalized_by_peer_timeout() {
    let td = TempDir::new().unwrap();
    let malformed = Arc::new(FakeSkillClient::new());
    malformed.add_malformed_root("malformed");
    let slow = Arc::new(FakeSkillClient::with_skill("slow", "greeter"));
    slow.set_read_delay("skill://slow/greeter/SKILL.md", 4000);
    let factory: Arc<dyn Fn(String) -> Arc<dyn MCPClientProtocol> + Send + Sync> = {
        let malformed = malformed.clone();
        let slow = slow.clone();
        Arc::new(move |name: String| {
            if name == "slow" {
                slow.clone() as Arc<dyn MCPClientProtocol>
            } else {
                malformed.clone() as Arc<dyn MCPClientProtocol>
            }
        })
    };
    let computer =
        computer_with(&td, factory).with_mcp_skill_staging_timeout(Duration::from_secs(1));
    computer.boot_up().await.unwrap();
    computer
        .add_or_update_server(stdio("malformed"))
        .await
        .unwrap();
    computer.add_or_update_server(stdio("slow")).await.unwrap();
    let malformed_id = BundleId::try_from("malformed").unwrap();
    let slow_id = BundleId::try_from("slow").unwrap();
    computer.start_mcp_client(&malformed_id).await.unwrap();
    computer.start_mcp_client(&slow_id).await.unwrap();

    let report = computer.refresh_mcp_skills().await;
    let malformed_row = report
        .servers
        .iter()
        .find(|server| server.bundle_id == malformed_id)
        .expect("malformed row");
    assert!(
        matches!(
            malformed_row.outcome,
            McpSkillServerOutcome::Success { .. } | McpSkillServerOutcome::NoResourcesCapability
        ),
        "仅非法 leaf 的健康 source 不得被归因为物化失败: {:?}",
        malformed_row.outcome
    );
    assert!(
        computer
            .mcp_skill_materialization_retry_probe("malformed")
            .is_none(),
        "无可物化根的 source 不得进入物化退避"
    );
    let snapshot = computer.status().await;
    assert!(
        snapshot.diagnostics.iter().all(|diagnostic| {
            diagnostic.target != DiagnosticTarget::Bundle(malformed_id.clone())
                || diagnostic.code != DiagnosticCode::McpSkillMaterializationFailed
        }),
        "无可物化根的 source 不得被记物化诊断"
    );
    assert!(matches!(
        report
            .servers
            .iter()
            .find(|server| server.bundle_id == slow_id)
            .expect("slow row")
            .outcome,
        McpSkillServerOutcome::Failed {
            category: SkillEnumerationErrorCategory::MaterializationTimeout,
            ..
        }
    ));
    computer.shutdown().await.unwrap();
}

/// 复审 🟡：stop 后的旧代 staging 超时必须 Superseded，且不得写技能刷新诊断。
#[tokio::test]
async fn stale_generation_timeout_does_not_write_materialization_diagnostic() {
    let td = TempDir::new().unwrap();
    let client = Arc::new(FakeSkillClient::with_skill("eshop", "greeter"));
    let computer = computer_with(&td, {
        let client = client.clone();
        Arc::new(move |_| client.clone())
    })
    .with_mcp_skill_staging_timeout(Duration::from_secs(1));
    computer.boot_up().await.unwrap();
    computer.add_or_update_server(stdio("eshop")).await.unwrap();
    let bundle_id = BundleId::try_from("eshop").unwrap();
    computer.start_mcp_client(&bundle_id).await.unwrap();
    assert!(wait_visible(&computer, SKILL_NAME).await);

    client.set_read_delay("skill://eshop/greeter/SKILL.md", 4000);
    let refresh = {
        let computer = computer.clone();
        tokio::spawn(async move { computer.refresh_mcp_skills_for("eshop").await })
    };
    client.wait_read_started().await;
    computer.stop_mcp_client(&bundle_id).await.unwrap();
    let report = tokio::time::timeout(Duration::from_secs(3), refresh)
        .await
        .expect("刷新应返回")
        .unwrap();
    assert!(
        matches!(report.servers[0].outcome, McpSkillServerOutcome::Superseded),
        "旧代超时结果必须 Superseded: {:?}",
        report.servers[0].outcome
    );
    let snapshot = computer.status().await;
    assert!(
        snapshot.diagnostics.iter().all(|diagnostic| {
            diagnostic.code != DiagnosticCode::McpSkillMaterializationFailed
                && diagnostic.code != DiagnosticCode::McpSkillRefreshFailed
        }),
        "旧代超时不得写技能刷新诊断"
    );
    computer.shutdown().await.unwrap();
}
