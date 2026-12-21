use super::*;
use crate::agent_dist::{Arch, AGENT_VERSION};
use crate::skills::{runtime_error, RemoteCatalogSkill, RemoteSourceCatalog};
use crate::store::OFFICIAL_REGISTRY_ID;
use anyhow::{bail, Context, Result};
use semver::Version;
use serde::Serialize;
use tokio::sync::{Mutex, RwLock};

const CURRENT: &str = env!("CARGO_PKG_VERSION");
const INDEX: &str = "https://lanx-x.github.io/xa-buddy/version.json";

pub(crate) fn newer(current: &str, target: &str) -> bool {
    matches!((Version::parse(current),Version::parse(target)),(Ok(a),Ok(b)) if b.pre.is_empty() && b.cmp_precedence(&a).is_gt())
}

#[derive(Clone, Serialize, Deserialize)]
struct Release {
    version: String,
    published_at: String,
    release_url: String,
    summary: Vec<String>,
}
#[derive(Clone, Serialize, Deserialize, Default)]
struct Cache {
    platform: String,
    latest: Option<Release>,
    sources: Vec<RemoteSourceCatalog>,
    last_checked: Option<String>,
    error: Option<String>,
    release_error: Option<String>,
}
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Settings {
    auto_check: bool,
}
impl Default for Settings {
    fn default() -> Self {
        Self { auto_check: true }
    }
}

pub struct Updates {
    cache: RwLock<Cache>,
    settings: RwLock<Settings>,
    checking: Mutex<()>,
    jobs: Mutex<Vec<Job>>,
}
impl Updates {
    pub fn new(store: &PersistentStore, dir: &std::path::Path) -> Self {
        Self {
            cache: RwLock::new(
                store
                    .load_json_or_default(&dir.join("updates_cache.json"))
                    .unwrap_or_default(),
            ),
            settings: RwLock::new(
                store
                    .load_json_or_default(&dir.join("update_settings.json"))
                    .unwrap_or_default(),
            ),
            checking: Mutex::new(()),
            jobs: Mutex::default(),
        }
    }
}
pub async fn scheduler(mut state: AppState) {
    let mut delay = 30;
    loop {
        tokio::select! {
            _=state.shutdown_rx.changed()=>break,
            _=tokio::time::sleep(Duration::from_secs(delay))=>{
                if state.updates.settings.read().await.auto_check {refresh(&state,true).await;}
                delay=86400;
            }
        }
    }
}

async fn release() -> Result<Release> {
    let r = reqwest::Client::new()
        .get(INDEX)
        .timeout(Duration::from_secs(10))
        .send()
        .await?
        .error_for_status()?
        .json::<Release>()
        .await?;
    if !Version::parse(&r.version)?.pre.is_empty()
        || !r
            .release_url
            .starts_with("https://github.com/lanx-x/xa-buddy/releases/")
    {
        bail!("无效的发布信息")
    }
    Ok(r)
}

async fn refresh(state: &AppState, full: bool) {
    let _lock = state.updates.checking.lock().await;
    let (server, sources) = tokio::join!(
        async {
            if full {
                Some(release().await)
            } else {
                None
            }
        },
        state.skills.fetch_remote_catalog()
    );
    let mut c = state.updates.cache.write().await;
    let mut errors = vec![];
    if let Some(r) = server {
        c.release_error = None;
        match r {
            Ok(latest) => c.latest = Some(latest),
            Err(e) => c.release_error = Some(format!("服务端版本检查失败 {e}")),
        }
    }
    errors.extend(c.release_error.clone());
    match sources.and_then(|v| {
        v.into_iter()
            .find(|s| s.id == OFFICIAL_REGISTRY_ID && s.enabled)
            .context("缺少技能集市")
    }) {
        Ok(s) if s.ok => {
            c.sources = vec![s];
            c.platform = state.skills.host_platform_key();
        }
        Ok(s) => errors.push(format!("技能集市检查失败 {}", s.error.unwrap_or_default())),
        Err(e) => errors.push(e.to_string()),
    }
    if full && errors.is_empty() {
        c.last_checked = Some(chrono::Utc::now().to_rfc3339());
    }
    c.error = (!errors.is_empty()).then(|| errors.join("，"));
    if let Err(e) = state
        .store
        .save_json_atomic(&state.config.data_dir.join("updates_cache.json"), &*c)
    {
        c.error = Some(e.to_string());
    }
    if let Some(e) = &c.error {
        warn!(event_name="update.check",error=%e,"更新检查未全部完成");
    }
    drop(c);
    let status = overview(state).await;
    let count = status.skills.len() + status.agents.len() + usize::from(status.server_update);
    info!(event_name = "update.check", count, "已检查更新");
    if count == 0 {
        let _ = state.sse_tx.send(SseEvent::UpdateChecked);
    } else {
        let _ = state.sse_tx.send(SseEvent::UpdateAvailable {
            kind: "all".into(),
            id: String::new(),
            version: String::new(),
            message: format!("发现 {count} 项更新"),
        });
    }
}

fn blocked(s: &RemoteCatalogSkill) -> Option<String> {
    if !s.compatible || s.download_url.is_none() {
        return Some("当前平台没有安装包".into());
    }
    if !s
        .sha256
        .as_ref()
        .is_some_and(|v| v.len() == 64 && v.bytes().all(|c| c.is_ascii_hexdigit()))
    {
        return Some("缺少有效的安装包校验值".into());
    }
    if let Some(min) = &s.min_server_version {
        if !matches!(Version::parse(min),Ok(v) if !v.cmp_precedence(&Version::parse(CURRENT).unwrap()).is_gt())
        {
            return Some(format!("需要服务端 {min} 或更高版本"));
        }
    }
    if !Version::parse(&s.version).is_ok_and(|v| v.pre.is_empty()) {
        return Some("没有可用的正式版本".into());
    }
    s.runtime_error.clone()
}
pub(super) async fn catalog(state: &AppState) -> Vec<RemoteSourceCatalog> {
    let mut c = state.updates.cache.read().await.clone();
    if c.platform != state.skills.host_platform_key() {
        return vec![];
    }
    let sources = state.skills.list_sources().unwrap_or_default();
    c.sources.retain(|s| {
        sources.iter().any(|src| {
            src.enabled && src.id == OFFICIAL_REGISTRY_ID && src.url == s.url && src.id == s.id
        })
    });
    let installed = state.skills.list_skills().await;
    for s in c.sources.iter_mut().flat_map(|s| &mut s.skills) {
        let local = installed.iter().find(|i| i.id == s.id);
        s.installed = local.is_some();
        s.installed_version = local.map(|i| i.version.clone());
        s.has_update =
            local.is_some_and(|i| i.source == "registry" && newer(&i.version, &s.version));
        s.runtime_error = runtime_error(s.runtime.as_deref());
        s.blocked_reason = blocked(s);
    }
    c.sources
}
pub(super) async fn catalog_for_ui(
    state: &AppState,
    force: bool,
) -> Result<Vec<RemoteSourceCatalog>> {
    if force || catalog(state).await.is_empty() {
        refresh(state, false).await;
    }
    let list = catalog(state).await;
    if list.is_empty() {
        bail!(
            "{}",
            state
                .updates
                .cache
                .read()
                .await
                .error
                .clone()
                .unwrap_or_default()
        )
    }
    Ok(list)
}

#[derive(Serialize)]
struct Agent {
    id: String,
    current: String,
    version: String,
    arch: String,
}
fn agent_outdated(current: &str, target: &str, local_dev: bool) -> bool {
    if newer(current, target) {
        return true;
    }
    if !local_dev || current == target {
        return false;
    }
    matches!(
        (Version::parse(current), Version::parse(target)),
        (Ok(current), Ok(target))
            if target.pre.is_empty() && target.cmp_precedence(&current).is_eq()
    )
}

async fn agents(state: &AppState) -> Vec<Agent> {
    let mut agents = Vec::new();
    for d in state.devices.list_devices() {
        if d.mode != BackendKind::Agent || !d.online {
            continue;
        }
        let Some(backend) = state.devices.get_agent(&d.device_id) else {
            continue;
        };
        let Some(info) = backend.device_info() else {
            continue;
        };
        let Some(arch) = Arch::parse(&info.agent_arch) else {
            continue;
        };
        if !backend.is_online() {
            continue;
        }
        let local_version = state.agent_dist.local_version(arch).await;
        let target = local_version
            .clone()
            .unwrap_or_else(|| AGENT_VERSION.to_string());
        if !agent_outdated(&info.agent_version, &target, local_version.is_some()) {
            continue;
        }
        agents.push(Agent {
            id: d.device_id,
            current: info.agent_version,
            version: target,
            arch: arch.name().into(),
        });
    }
    agents
}
#[derive(Serialize)]
struct Overview {
    auto_check: bool,
    last_checked: Option<String>,
    error: Option<String>,
    current: &'static str,
    native_asset: Option<String>,
    latest: Option<Release>,
    server_update: bool,
    skills: Vec<RemoteCatalogSkill>,
    agents: Vec<Agent>,
    jobs: Vec<Job>,
}

async fn overview(state: &AppState) -> Overview {
    let skills = catalog(state)
        .await
        .into_iter()
        .flat_map(|s| s.skills)
        .filter(|s| s.has_update)
        .collect();
    let c = state.updates.cache.read().await.clone();
    Overview {
        auto_check: state.updates.settings.read().await.auto_check,
        last_checked: c.last_checked,
        error: c.error,
        current: CURRENT,
        native_asset: if !std::path::Path::new("/.dockerenv").exists()
            && matches!(std::env::consts::OS, "macos" | "linux")
            && matches!(std::env::consts::ARCH, "aarch64" | "x86_64")
        {
            Some(format!(
                "xa-server-{}-{}",
                std::env::consts::OS,
                std::env::consts::ARCH
            ))
        } else {
            None
        },
        server_update: c
            .latest
            .as_ref()
            .is_some_and(|r| newer(CURRENT, &r.version)),
        latest: c.latest,
        skills,
        agents: agents(state).await,
        jobs: state.updates.jobs.lock().await.clone(),
    }
}

pub(super) async fn get_status(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(r) = check_admin_auth(&state.config, &headers) {
        return r;
    }
    Json(overview(&state).await).into_response()
}
pub(super) async fn check(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(r) = check_admin_auth(&state.config, &headers) {
        return r;
    }
    refresh(&state, true).await;
    Json(overview(&state).await).into_response()
}
pub(super) async fn configure(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(settings): Json<Settings>,
) -> Response {
    if let Err(r) = check_admin_auth(&state.config, &headers) {
        return r;
    }
    let mut guard = state.updates.settings.write().await;
    if let Err(e) = state.store.save_json_atomic(
        &state.config.data_dir.join("update_settings.json"),
        &settings,
    ) {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }
    *guard = settings;
    drop(guard);
    Json(overview(&state).await).into_response()
}

#[derive(Clone, Serialize)]
struct Job {
    kind: &'static str,
    id: String,
    version: String,
    status: &'static str,
    message: String,
}
impl Job {
    fn queued(kind: &'static str, id: &str, version: &str) -> Self {
        Self {
            kind,
            id: id.into(),
            version: version.into(),
            status: "pending",
            message: "等待更新".into(),
        }
    }
    async fn report(&self, state: &AppState, status: &'static str, msg: String) {
        let mut jobs = state.updates.jobs.lock().await;
        if let Some(j) = jobs
            .iter_mut()
            .find(|j| j.kind == self.kind && j.id == self.id)
        {
            j.status = status;
            j.message = msg.clone();
        }
        macro_rules! event {
            ($e:ident) => {
                SseEvent::$e {
                    kind: self.kind.to_owned(),
                    id: self.id.clone(),
                    version: self.version.clone(),
                    message: msg.clone(),
                }
            };
        }
        let ev = match status {
            "completed" => event!(UpdateCompleted),
            "failed" => event!(UpdateFailed),
            _ => event!(UpdateProgress),
        };
        info!(event_name=ev.event_name(),kind=self.kind,id=%self.id,version=%self.version,status,message=%msg,"更新任务");
        let _ = state.sse_tx.send(ev);
    }
    async fn finish(&self, state: &AppState, result: Result<()>) {
        match result {
            Ok(()) => self.report(state, "completed", "更新成功".into()).await,
            Err(e) => self.report(state, "failed", format!("{e:#}")).await,
        }
    }
}
async fn reserve(state: &AppState, tasks: &[Job]) -> bool {
    let mut jobs = state.updates.jobs.lock().await;
    if jobs
        .iter()
        .any(|j| j.status == "pending" && tasks.iter().any(|t| t.kind == j.kind && t.id == j.id))
    {
        return false;
    }
    jobs.retain(|j| !tasks.iter().any(|t| t.kind == j.kind && t.id == j.id));
    jobs.extend_from_slice(tasks);
    true
}
async fn wait_for_reconnect(
    mut rx: broadcast::Receiver<xa_backend::BackendEvent>,
    target: &Agent,
) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(90), async {
        loop {
            match rx.recv().await {
                Ok(xa_backend::BackendEvent::Connected {
                    source: BackendKind::Agent,
                    device_id,
                    info,
                    ..
                }) if device_id == target.id => {
                    if info.agent_version != target.version
                        || Arch::parse(&info.agent_arch).map(Arch::name)
                            != Some(target.arch.as_str())
                    {
                        bail!(
                            "重连后版本为 {}，预期 {}",
                            info.agent_version,
                            target.version
                        )
                    }
                    return Ok(());
                }
                Err(broadcast::error::RecvError::Closed) => bail!("连接已关闭"),
                _ => {}
            }
        }
    })
    .await
    .context("未等到助手重连，请检查音箱网络或重新部署助手")?
}

pub(super) async fn agent(state: AppState, id: String, base: String) -> Response {
    let Some(mut target) = agents(&state).await.into_iter().find(|a| a.id == id) else {
        return json_error(StatusCode::CONFLICT, "没有适用于此在线音箱的新版助手");
    };
    let job = Job::queued("agent", &id, &target.version);
    if !reserve(&state, std::slice::from_ref(&job)).await {
        return json_error(StatusCode::CONFLICT, "正在更新");
    }
    tokio::spawn(async move {
        job.report(&state, "pending", "正在准备并校验助手安装包".into())
            .await;
        let result = async {
            let arch = Arch::parse(&target.arch).context("不支持的音箱架构")?;
            let binary = state.agent_dist.get(arch).await?;
            target.version = binary.version;
            let sha256 = binary.sha256;
            drop(binary.bytes);
            if !agents(&state)
                .await
                .iter()
                .any(|a| a.id == id && a.arch == target.arch && a.current == target.current)
            {
                bail!("音箱连接或助手版本已变化，请刷新后重试")
            }
            job.report(&state, "pending", "正在发送新版助手".into())
                .await;
            let backend = state.devices.get_agent(&id).context("音箱已离线")?;
            let rx = state.backend_event_tx.subscribe();
            let url = format!("{base}/api/v1/agent/binary?arch={}", target.arch);
            backend
                .self_update(url, Some(sha256), Some(target.version.clone()))
                .await?;
            job.report(&state, "pending", "等待助手重新连接".into())
                .await;
            wait_for_reconnect(rx, &target).await
        }
        .await;
        job.finish(&state, result).await;
    });
    StatusCode::ACCEPTED.into_response()
}

#[derive(Deserialize)]
pub(super) struct Target {
    version: String,
}
pub(super) async fn one(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(target): Json<Target>,
) -> Response {
    if let Err(r) = check_admin_auth(&state.config, &headers) {
        return r;
    }
    start(state, Some((id, target.version))).await
}
pub(super) async fn batch(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(r) = check_admin_auth(&state.config, &headers) {
        return r;
    }
    start(state, None).await
}
async fn start(state: AppState, one: Option<(String, String)>) -> Response {
    let items: Vec<_> = catalog(&state)
        .await
        .into_iter()
        .flat_map(|s| s.skills)
        .filter(|s| {
            s.has_update
                && s.blocked_reason.is_none()
                && one
                    .as_ref()
                    .is_none_or(|(id, v)| s.id == *id && s.version == *v)
        })
        .collect();
    if items.is_empty() {
        return json_error(StatusCode::CONFLICT, "没有符合条件的更新，请重新检查");
    }
    let jobs: Vec<_> = items
        .iter()
        .map(|s| Job::queued("skill", &s.id, &s.version))
        .collect();
    if !reserve(&state, &jobs).await {
        return json_error(StatusCode::CONFLICT, "正在更新");
    }
    tokio::spawn(async move {
        for (item, j) in items.into_iter().zip(jobs) {
            j.report(&state, "pending", "正在下载、校验并安装".into())
                .await;
            let result = state.skills.install_catalog(&item, true).await.map(|_| ());
            j.finish(&state, result).await;
        }
    });
    StatusCode::ACCEPTED.into_response()
}

#[test]
fn stable_upgrades_only() {
    for (a, b, yes) in [
        ("1.0.9", "1.0.10", true),
        ("2.0.0", "1.9.9", false),
        ("1.0.0+a", "1.0.0+b", false),
        ("1.0.0", "2.0.0-beta.1", false),
        ("bad", "1.1.0", false),
        ("1.0.0-rc.1", "1.0.0", true),
    ] {
        assert_eq!(newer(a, b), yes);
    }
}

#[test]
fn local_dev_updates_when_build_stamp_changes() {
    assert!(!agent_outdated("0.1.16+same", "0.1.16+same", true));
    assert!(agent_outdated("0.1.16+old", "0.1.16+new", true));
    assert!(agent_outdated("0.1.16", "0.1.16+new", true));
    assert!(!agent_outdated("0.1.16+old", "0.1.16+new", false));
    assert!(!agent_outdated("0.1.17+old", "0.1.16+new", true));
    assert!(agent_outdated("0.1.16+old", "0.1.17", false));
    assert!(!agent_outdated("0.1.17+old", "0.1.17", false));
}

#[tokio::test]
async fn require_new_hello_from_the_target_speaker() {
    let (tx, rx) = broadcast::channel(8);
    let target = Agent {
        id: "speaker".into(),
        version: "1.0.1+abc".into(),
        arch: "aarch64".into(),
        current: "1.0.0".into(),
    };
    let send = |id: &str, version: &str| {
        let info=serde_json::from_value(serde_json::json!({"device_id":id,"model":"test","hostname":"test","agent_arch":"aarch64","agent_version":version})).unwrap();
        tx.send(xa_backend::BackendEvent::Connected {
            source: BackendKind::Agent,
            device_id: id.into(),
            info,
            connection_generation: xa_backend::ConnectionId(1),
        })
        .unwrap();
    };
    send("other", &target.version);
    send("speaker", "1.0.1+wrong");
    assert!(wait_for_reconnect(rx, &target).await.is_err());
    let rx = tx.subscribe();
    send("speaker", &target.version);
    wait_for_reconnect(rx, &target).await.unwrap();
}
