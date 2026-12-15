//! 统一业务运行时与分发引擎。
//!
//! 性能优化重点：
//! - 全局共享**单一多线程 Tokio Runtime**（按 CPU 核数自适应 `clamp(2, 8)`，低内存/TV 模式 `clamp(2, 4)`），
//!   避免多套独立线程池叠加导致额外线程栈内存消耗与调度上下文切换；
//! - 所有业务动作均通过统一 `dispatch(action, params)` 异步并发执行，C-ABI、JNI 与内嵌 HTTP 共用同一条代码路径。

use crate::accounts::AccountVault;
use crate::config::{
    default_playback_config, CoreInitConfig, CoreOptions, SeriesReviewsMode, SuggestMode,
    UpdateChannelMode,
    CORE_ABI_VERSION, CORE_VERSION,
};
use crate::downloader::DownloadManager;
use crate::models::{AddDownloadRequest, DownloadActionRequest, DownloadSettings, HostCapabilities};
use crate::media_server::{MediaServer, MediaServerConfig};
use crate::upstream::account::Account;
use crate::upstream::auth::{PhoneLogin, PhoneLoginOutcome, QrSession};
use crate::upstream::content::Content;
use crate::upstream::device::{build_http_client_with_proxy, now_secs, DeviceStore, UserJar};
use crate::updater::CoreUpdater;
use once_cell::sync::OnceCell;
use reqwest::Client;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::runtime::Runtime;
use uuid::Uuid;

/// 宿主原生播放器回调类型（由 PC 等宿主可选注入：输入 JSON，返回响应 JSON）。
pub type NativePlayHook = Arc<dyn Fn(Value) -> Result<Value, String> + Send + Sync>;

/// 静态资源查找函数签名：给定请求路径（如 `/pc/app.js`），返回 `Some((mime, bytes))`。
pub type StaticAssetLookup = Arc<dyn Fn(&str) -> Option<(&'static str, Vec<u8>)> + Send + Sync>;

/// 核心全局运行上下文。
pub struct AppCore {
    pub rt: Runtime,
    pub data_dir: PathBuf,
    pub options: std::sync::RwLock<CoreOptions>,
    pub http: Client,
    pub devices: Arc<DeviceStore>,
    isolate_sessions: bool,
    sessions: Mutex<HashMap<String, (Arc<AccountVault>, Instant)>>,
    pub updater: Arc<CoreUpdater>,
    pub vault: Arc<AccountVault>,
    pub content: Arc<Content>,
    pub downloader: Arc<DownloadManager>,
    pub media_server: Option<Arc<MediaServer>>,
    capabilities: Mutex<HostCapabilities>,
    native_play_hook: Mutex<Option<NativePlayHook>>,
    static_lookup: Mutex<Option<StaticAssetLookup>>,
    static_dir: Mutex<Option<PathBuf>>,
    http_bind_addr: Mutex<Option<String>>,
    http_stop_tx: Mutex<Option<tokio::sync::watch::Sender<bool>>>,
    app_version: String,
    app_update_url: std::sync::RwLock<String>,
    /// token -> (所属会话 sid, 扫码会话)。PC/TV 的 sid 为空串。
    qr_sessions: tokio::sync::Mutex<HashMap<String, (String, QrSession)>>,
    /// 登录临时 id -> (所属会话 sid, 手机号登录流程)。
    phone_sessions: tokio::sync::Mutex<HashMap<String, (String, PhoneLogin)>>,
    last_heartbeat_at: Mutex<i64>,
    /// 本会话发送的弹幕 ID 集合（用于在查询列表时准确标记 isMine）。
    my_danmaku_ids: Mutex<HashMap<String, HashSet<String>>>,
    /// 本会话发表的评论 ID 集合（服务端列表不返回「我」标记时用于展示删除入口）。
    my_comment_ids: Mutex<HashMap<String, HashSet<String>>>,
    /// 已发现的创作者/原著索引（支持按 ID 访问 /creator/:id 主页）。
    creators: Mutex<HashMap<String, CreatorMeta>>,
}

#[derive(Debug, Clone)]
struct CreatorMeta {
    name: String,
    kind: String,
    role: String,
    avatar: String,
    encrypted_id: String,
    intro: String,
}

static CORE: OnceCell<Mutex<Option<Arc<AppCore>>>> = OnceCell::new();

fn core_slot() -> &'static Mutex<Option<Arc<AppCore>>> {
    CORE.get_or_init(|| Mutex::new(None))
}

static LAST_PRUNE: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
static SPAWNED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
const MAX_SESSION_DIRS: usize = 2000;

/// 清理长期不活跃的 Web 会话目录，并对目录总数设硬上限，防止无 cookie 洪泛写满磁盘。
fn maybe_prune_sessions(root: &std::path::Path) {
    use std::sync::atomic::Ordering;
    let n = SPAWNED.fetch_add(1, Ordering::Relaxed) + 1;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let due_time = now - LAST_PRUNE.load(Ordering::Relaxed) >= 3600;
    // 每小时例行清理；另外每新建 32 个会话强制检查一次容量。
    if !(due_time || n.is_multiple_of(32)) {
        return;
    }
    if due_time {
        LAST_PRUNE.store(now, Ordering::Relaxed);
    }
    let Ok(rd) = std::fs::read_dir(root.join("sessions")) else {
        return;
    };
    let mut dirs: Vec<(std::path::PathBuf, std::time::SystemTime)> = Vec::new();
    for ent in rd.flatten() {
        let p = ent.path();
        if !p.is_dir() {
            continue;
        }
        let name = ent.file_name();
        let s = name.to_string_lossy();
        if !(s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())) {
            continue;
        }
        let mt = std::fs::metadata(&p)
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        if let Ok(age) = mt.elapsed() {
            if age.as_secs() > 30 * 86400 {
                let _ = std::fs::remove_dir_all(&p);
                continue;
            }
        }
        dirs.push((p, mt));
    }
    if dirs.len() > MAX_SESSION_DIRS {
        dirs.sort_by_key(|(_, t)| *t);
        let extra = dirs.len() - MAX_SESSION_DIRS;
        for (p, _) in dirs.into_iter().take(extra) {
            let _ = std::fs::remove_dir_all(&p);
        }
    }
}

/// 获取当前已初始化的核心实例。
pub fn current_core() -> Result<Arc<AppCore>, String> {
    core_slot()
        .lock()
        .unwrap()
        .clone()
        .ok_or_else(|| "核心尚未初始化".to_string())
}

/// 根据设备核数与运行模式自适应计算 Tokio 工作线程数，兼顾高并发吞吐与低内存占用。
fn optimal_worker_threads(cfg: &CoreInitConfig) -> usize {
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2);
    let is_android = cfg!(target_os = "android") || cfg.low_memory || cfg.host_kind == "android-tv";
    if is_android {
        cpus.clamp(2, 4)
    } else {
        cpus.clamp(2, 8)
    }
}

/// 初始化或复用核心单实例（支持 C-ABI 与 Android JNI）。
pub fn init_core(cfg: CoreInitConfig) -> Result<Arc<AppCore>, String> {
    let data_dir = if cfg.data_dir.trim().is_empty() {
        dirs::data_local_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("Lvguo")
    } else {
        PathBuf::from(cfg.data_dir.trim())
    };
    std::fs::create_dir_all(&data_dir).map_err(|e| format!("创建数据目录失败: {e}"))?;

    {
        let guard = core_slot().lock().unwrap();
        if let Some(existing) = guard.as_ref() {
            return Ok(existing.clone());
        }
    }

    let workers = optimal_worker_threads(&cfg);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(workers)
        .max_blocking_threads(workers.max(2))
        .thread_stack_size(if cfg.low_memory { 4 * 1024 * 1024 } else { 8 * 1024 * 1024 })
        .thread_name("lvguo-core")
        .build()
        .map_err(|e| format!("启动核心异步运行时失败: {e}"))?;

    let mut options = cfg.options.clone();
    let base_from_cfg = cfg.update_base_url.trim().trim_end_matches('/').to_string();
    if options.update_base_url.is_none()
        && (base_from_cfg.starts_with("http://") || base_from_cfg.starts_with("https://"))
    {
        options.update_base_url = Some(base_from_cfg);
    }
    crate::cenc::set_hevc_level_patch_mode(options.hevc_level_patch);
    if let Some(ref dns_mode) = options.fast_dns {
        if !dns_mode.trim().is_empty() {
            crate::fast_dns::set_mode(dns_mode);
        }
    }
    if let Some(ref dns_srvs) = options.fast_dns_servers {
        crate::fast_dns::set_custom_servers(Some(dns_srvs));
    }

    let http = build_http_client_with_proxy(
        options.effective_http_timeout_secs(),
        options.effective_proxy_url(),
    );
    let isolate_sessions = cfg.host_kind == "web";
    // Web 多会话隔离：把旧版根目录里的共享登录态/历史迁走，避免全局账号继续读到别人的数据。
    if isolate_sessions {
        let legacy = data_dir.join("sessions").join("legacy");
        for name in ["session.json", "library.json"] {
            let p = data_dir.join(name);
            if p.exists() {
                let _ = std::fs::create_dir_all(&legacy);
                let _ = std::fs::rename(&p, legacy.join(name));
            }
        }
    }
    let mut playback_config = default_playback_config();
    if let Some(ref ov) = options.device_profile {
        playback_config.device_profile = ov.apply_to(&playback_config.device_profile);
    }
    let devices = Arc::new(DeviceStore::new_with_profile(
        &data_dir,
        http.clone(),
        playback_config.device_profile.clone(),
    ));
    let resolved_base = options.effective_update_base_url();
    let effective_custom_update_url = if !cfg.custom_update_url.trim().is_empty() {
        cfg.custom_update_url.trim().to_string()
    } else if let Some(ref base) = resolved_base {
        format!("{base}/api/v1/core/check")
    } else {
        String::new()
    };
    let effective_app_update_url = if !cfg.app_update_url.trim().is_empty() {
        cfg.app_update_url.trim().to_string()
    } else if let Some(ref base) = resolved_base {
        format!("{base}/api/v1/desktop/check")
    } else {
        String::new()
    };
    let effective_update_mode = match cfg.update_mode {
        Some(m) => Some(m),
        None if !effective_custom_update_url.is_empty() => Some(UpdateChannelMode::Custom),
        None => None,
    };
    let updater_http = crate::upstream::device::build_safe_update_http_client(
        options.effective_http_timeout_secs().max(60),
        options.effective_proxy_url(),
    );
    let updater = CoreUpdater::new(
        &data_dir,
        updater_http,
        effective_update_mode,
        &effective_custom_update_url,
    );
    updater.start_background(rt.handle());

    let vault = AccountVault::new(data_dir.clone(), http.clone(), devices.clone());
    let content = Content::new_with_config_and_options(
        http.clone(),
        devices.clone(),
        playback_config,
        options.clone(),
    );
    let downloader = DownloadManager::new_with_options(
        data_dir.clone(),
        content.clone(),
        rt.handle(),
        cfg.host_kind != "web",
        options.effective_download_timeout_secs(),
        options.download_dir.as_deref(),
        options.download_concurrency,
        options.download_threads_per_task,
    );
    let media_server = if options.effective_media_server_enabled() {
        Some(MediaServer::start_with_config(
            content.clone(),
            http.clone(),
            rt.handle(),
            MediaServerConfig {
                bind_addr: options.effective_media_server_bind().to_string(),
                meta_ttl: std::time::Duration::from_secs(options.effective_media_meta_ttl_secs()),
                max_meta_entries: options.effective_media_meta_max_entries(),
                connect_timeout: std::time::Duration::from_secs(
                    options.effective_media_connect_timeout_secs(),
                ),
                chunk_timeout: std::time::Duration::from_secs(
                    options.effective_media_chunk_timeout_secs(),
                ),
            },
        )?)
    } else {
        None
    };

    let mut caps = HostCapabilities {
        core_version: CORE_VERSION.to_string(),
        target: crate::config::current_target_id().to_string(),
        core_update: true,
        ..Default::default()
    };
    if cfg.host_kind == "pc" {
        caps.desktop = true;
        caps.download = true;
    }

    let core = Arc::new(AppCore {
        rt,
        data_dir,
        options: std::sync::RwLock::new(options),
        http,
        devices,
        isolate_sessions,
        sessions: Mutex::new(HashMap::new()),
        updater,
        vault,
        content,
        downloader,
        media_server,
        capabilities: Mutex::new(caps),
        native_play_hook: Mutex::new(None),
        static_lookup: Mutex::new(None),
        static_dir: Mutex::new(None),
        http_bind_addr: Mutex::new(None),
        http_stop_tx: Mutex::new(None),
        app_version: if cfg.app_version.trim().is_empty() {
            CORE_VERSION.to_string()
        } else {
            cfg.app_version.trim().to_string()
        },
        app_update_url: std::sync::RwLock::new(effective_app_update_url),
        qr_sessions: tokio::sync::Mutex::new(HashMap::new()),
        phone_sessions: tokio::sync::Mutex::new(HashMap::new()),
        last_heartbeat_at: Mutex::new(0),
        my_danmaku_ids: Mutex::new(HashMap::new()),
        my_comment_ids: Mutex::new(HashMap::new()),
        creators: Mutex::new(HashMap::new()),
    });

    // 提前预热设备身份、推荐首页；已登录用户顺便对齐脏进度，消除首屏冷启动卡顿
    {
        let c2 = core.clone();
        core.rt.spawn(async move {
            let _ = c2.devices.get().await;
            let acct = c2.vault.active_account();
            if acct.user.logged_in() {
                acct.flush_dirty_progress().await;
            }
            let _ = c2.content.for_you(&acct, "16", 0, "", "", "").await;
        });
    }

    *core_slot().lock().unwrap() = Some(core.clone());
    Ok(core)
}

/// 关闭并释放核心全局运行实例。
pub fn shutdown_core() {
    let taken = core_slot().lock().unwrap().take();
    if let Some(c) = taken {
        if let Some(tx) = c.http_stop_tx.lock().unwrap().take() {
            let _ = tx.send(true);
        }
        if let Some(ref ms) = c.media_server {
            ms.shutdown();
        }
        c.downloader.shutdown();
        if let Ok(core) = Arc::try_unwrap(c) {
            core.rt.shutdown_timeout(std::time::Duration::from_millis(250));
        }
    }
}

fn cookie_of(user: &UserJar) -> String {
    if user.logged_in() { user.cookie_string() } else { String::new() }
}

impl AppCore {
    pub fn current_options(&self) -> CoreOptions {
        self.options.read().map(|g| g.clone()).unwrap_or_default()
    }

    pub fn media_base_url(&self) -> String {
        self.media_server
            .as_ref()
            .map(|m| m.base_url())
            .unwrap_or_default()
    }

    pub fn media_url(&self, vid: &str, quality: &str) -> String {
        self.media_server
            .as_ref()
            .map(|m| m.media_url(vid, quality))
            .unwrap_or_default()
    }

    fn act_set_options(&self, params: &Value) -> Result<Value, String> {
        let patch = params.get("options").unwrap_or(params);
        let (mut applied_live, requires_restart, next_opts) = {
            let mut g = self
                .options
                .write()
                .map_err(|_| "配置锁异常".to_string())?;
            let (live, restart) = g.apply_patch(patch);
            (live, restart, g.clone())
        };

        crate::cenc::set_hevc_level_patch_mode(next_opts.hevc_level_patch);
        if let Some(ref dns_mode) = next_opts.fast_dns {
            if !dns_mode.trim().is_empty() {
                crate::fast_dns::set_mode(dns_mode);
            }
        }
        if patch.get("fastDnsServers").is_some() {
            crate::fast_dns::set_custom_servers(next_opts.fast_dns_servers.as_deref());
        }
        self.content.update_options(next_opts.clone());
        if let Some(ref ms) = self.media_server {
            ms.update_policy(
                std::time::Duration::from_secs(next_opts.effective_media_meta_ttl_secs()),
                next_opts.effective_media_meta_max_entries(),
                std::time::Duration::from_secs(next_opts.effective_media_chunk_timeout_secs()),
                self.rt.handle(),
            );
        }
        if patch.get("downloadDir").is_some()
            || patch.get("downloadConcurrency").is_some()
            || patch.get("downloadThreadsPerTask").is_some()
        {
            self.downloader.apply_runtime_options(
                next_opts.download_dir.as_deref(),
                next_opts.download_concurrency,
                next_opts.download_threads_per_task,
                self.rt.handle(),
            );
        }

        // 支持在 core.set_options 中一并切换自建更新服务基址 / 单独地址（仅在 updateBaseUrl 校验通过时生效）
        let update_base_applied = applied_live.iter().any(|k| k == "updateBaseUrl");
        if update_base_applied {
            if let Some(base) = next_opts.effective_update_base_url() {
                let core_url = format!("{base}/api/v1/core/check");
                let app_url = format!("{base}/api/v1/desktop/check");
                // 若当前处于 Disabled 离线模式且未显式修改 updateMode，仅同步 custom_url 而不擅自启用联网更新
                if self.updater.current_mode() == UpdateChannelMode::Disabled
                    && patch.get("updateMode").is_none()
                {
                    let _ = self.updater.set_custom_url_keep_mode(&core_url);
                } else {
                    let _ = self.updater.set_channel(UpdateChannelMode::Custom, Some(&core_url));
                }
                if let Ok(mut u) = self.app_update_url.write() {
                    *u = app_url;
                }
            } else {
                if self.updater.current_mode() == UpdateChannelMode::Custom {
                    let _ = self.updater.set_channel(UpdateChannelMode::Default, Some(""));
                } else {
                    let _ = self.updater.set_custom_url_keep_mode("");
                }
                if let Ok(mut u) = self.app_update_url.write() {
                    u.clear();
                }
            }
        }
        if let Some(app_url) = patch.get("appUpdateUrl").and_then(|v| v.as_str()) {
            let t = app_url.trim();
            if t.is_empty() || crate::config::is_safe_public_http_url(t) {
                if let Ok(mut u) = self.app_update_url.write() {
                    *u = t.to_string();
                }
                applied_live.push("appUpdateUrl".into());
            }
        }
        if let Some(mode_str) = patch.get("updateMode").and_then(|v| v.as_str()) {
            let mode = match mode_str.trim().to_ascii_lowercase().as_str() {
                "custom" => UpdateChannelMode::Custom,
                "disabled" => UpdateChannelMode::Disabled,
                _ => UpdateChannelMode::Default,
            };
            let custom_url = patch.get("customUpdateUrl").and_then(|v| v.as_str());
            if self.updater.set_channel(mode, custom_url).is_ok() {
                applied_live.push("updateMode".into());
                if custom_url.is_some() {
                    applied_live.push("customUpdateUrl".into());
                }
            }
        } else if let Some(custom_url) = patch.get("customUpdateUrl").and_then(|v| v.as_str()) {
            let t = custom_url.trim();
            if t.is_empty() {
                let ok = if self.updater.current_mode() == UpdateChannelMode::Custom {
                    self.updater.set_channel(UpdateChannelMode::Default, Some("")).is_ok()
                } else {
                    self.updater.set_custom_url_keep_mode("").is_ok()
                };
                if ok {
                    applied_live.push("customUpdateUrl".into());
                }
            } else if self.updater.current_mode() == UpdateChannelMode::Disabled {
                // 离线模式下仅保存 custom_url，不静默切回 Custom 联网态
                if self.updater.set_custom_url_keep_mode(t).is_ok() {
                    applied_live.push("customUpdateUrl".into());
                }
            } else if self
                .updater
                .set_channel(UpdateChannelMode::Custom, Some(t))
                .is_ok()
            {
                applied_live.push("customUpdateUrl".into());
            }
        }

        Ok(json!({
            "ok": true,
            "options": next_opts,
            "appliedLive": applied_live,
            "requiresRestart": requires_restart,
        }))
    }

    /// 读取宿主运行能力描述。
    pub fn capabilities(&self) -> HostCapabilities {
        let mut caps = self.capabilities.lock().unwrap().clone();
        caps.core_version = CORE_VERSION.to_string();
        caps.target = crate::config::current_target_id().to_string();
        caps
    }

    /// 更新宿主能力标志。
    pub fn set_capabilities(&self, mut next: HostCapabilities) {
        next.core_version = CORE_VERSION.to_string();
        next.target = crate::config::current_target_id().to_string();
        *self.capabilities.lock().unwrap() = next;
    }

    /// 注入宿主静态资源查找表（用于单一可执行文件内置 Web UI）。
    pub fn set_static_lookup(&self, lookup: StaticAssetLookup) {
        *self.static_lookup.lock().unwrap() = Some(lookup);
    }

    /// 设置外置静态目录回退路径。
    pub fn set_static_dir(&self, dir: Option<PathBuf>) {
        *self.static_dir.lock().unwrap() = dir;
    }

    /// 注入原生播放窗口回调。
    pub fn set_native_play_hook(&self, hook: NativePlayHook) {
        *self.native_play_hook.lock().unwrap() = Some(hook);
        self.capabilities.lock().unwrap().native_player = true;
    }

    /// 读取内置或外置静态资源。
    pub fn load_static_asset(&self, req_path: &str) -> Option<(&'static str, Vec<u8>)> {
        if let Some(lookup) = self.static_lookup.lock().unwrap().as_ref().cloned() {
            if let Some(found) = lookup(req_path) {
                return Some(found);
            }
        }
        let dir = self.static_dir.lock().unwrap().clone()?;
        let clean = req_path.trim_start_matches('/');
        if clean.contains("..") {
            return None;
        }
        let candidate = if clean.is_empty() {
            dir.join("pc/index.html")
        } else {
            dir.join(clean)
        };
        if !candidate.is_file() {
            return None;
        }
        let bytes = std::fs::read(&candidate).ok()?;
        let mime = guess_mime(&candidate.to_string_lossy());
        Some((mime, bytes))
    }

    /// 调用宿主注册的原生播放器（若有）。
    pub fn invoke_native_play(&self, payload: Value) -> Result<Value, String> {
        let hook = self
            .native_play_hook
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| "当前宿主未注册原生播放器".to_string())?;
        hook(payload)
    }

    /// 启动（或复用）内嵌异步 HTTP 服务，返回真实监听地址（如 `127.0.0.1:43210`）。
    pub fn start_http(
        self: &Arc<Self>,
        bind_addr: &str,
        static_dir: Option<&str>,
        caps_json: Option<&str>,
    ) -> Result<String, String> {
        if let Some(existing) = self.http_bind_addr.lock().unwrap().clone() {
            return Ok(existing);
        }
        if let Some(sd) = static_dir {
            let trimmed = sd.trim();
            if !trimmed.is_empty() {
                self.set_static_dir(Some(PathBuf::from(trimmed)));
            }
        }
        if let Some(cj) = caps_json {
            let trimmed = cj.trim();
            if !trimmed.is_empty() {
                if let Ok(caps) = serde_json::from_str::<HostCapabilities>(trimmed) {
                    self.set_capabilities(caps);
                }
            }
        }
        let target_addr = if bind_addr.trim().is_empty() {
            "127.0.0.1:0"
        } else {
            bind_addr.trim()
        };
        let (addr, stop_tx) = crate::http_server::start(self.clone(), target_addr)?;
        *self.http_bind_addr.lock().unwrap() = Some(addr.clone());
        *self.http_stop_tx.lock().unwrap() = Some(stop_tx);
        Ok(addr)
    }



    pub fn session_isolation(&self) -> bool {
        self.isolate_sessions
    }

    /// 按会话取多账号容器：Web 每个浏览器 Cookie 独立一套多账号容器；PC/TV 共享本地容器。
    fn session_vault(&self, sid: &str) -> Arc<AccountVault> {
        if !self.isolate_sessions || sid.is_empty() {
            return self.vault.clone();
        }
        let mut map = self.sessions.lock().unwrap();
        if let Some((v, at)) = map.get_mut(sid) {
            *at = Instant::now();
            return v.clone();
        }
        let dir = self.data_dir.join("sessions").join(sid);
        let _ = std::fs::create_dir_all(&dir);
        maybe_prune_sessions(&self.data_dir);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        }
        let v = AccountVault::new(dir, self.http.clone(), self.devices.clone());
        if map.len() >= 128 {
            if let Some(k) = map.iter().min_by_key(|(_, (_, t))| *t).map(|(k, _)| k.clone()) {
                map.remove(&k);
            }
        }
        map.insert(sid.to_string(), (v.clone(), Instant::now()));
        v
    }

    /// 统一异步业务分发入口，供 C-ABI / Android JNI / HTTP 路由器共同调用。
    pub async fn dispatch(self: &Arc<Self>, action: &str, params: Value) -> Result<Value, String> {
        let vault = self.vault.clone();
        self.dispatch_with(&vault, "", action, params).await
    }

    /// 带会话的分发入口（HTTP Web 宿主使用）；sid 为空或未开启隔离时等价于默认容器。
    pub async fn dispatch_session(
        self: &Arc<Self>,
        sid: &str,
        action: &str,
        params: Value,
    ) -> Result<Value, String> {
        let vault = self.session_vault(sid);
        self.dispatch_with(&vault, sid, action, params).await
    }

    async fn dispatch_with(
        self: &Arc<Self>,
        vault: &Arc<AccountVault>,
        sid: &str,
        action: &str,
        params: Value,
    ) -> Result<Value, String> {
        if let Some(result) = crate::diagnostics::dispatch(action, &params) {
            return result;
        }
        let override_acct_id = pstr(&params, "accountId");
        let (slot_id, acct) = if !override_acct_id.is_empty()
            && !action.starts_with("accounts.")
            && action != "logout"
        {
            if let Some(a) = vault.account_by_id(&override_acct_id) {
                (override_acct_id, a)
            } else {
                vault.active_pair()
            }
        } else {
            vault.active_pair()
        };

        match action {
            // ---------------- 基础信息与能力 ----------------
            "core.info" => {
                let mut opts = self.current_options();
                if self.isolate_sessions {
                    opts.proxy_url = None;
                    opts.download_dir = None;
                    opts.media_server_bind = None;
                    opts.update_base_url = None;
                }
                Ok(json!({
                    "version": CORE_VERSION,
                    "abiVersion": CORE_ABI_VERSION,
                    "target": crate::config::current_target_id(),
                    "appVersion": self.app_version,
                    "mediaBaseUrl": self.media_base_url(),
                    "dataDir": if self.isolate_sessions { String::new() } else { self.data_dir.to_string_lossy().into_owned() },
                    "capabilities": self.capabilities(),
                    "options": opts,
                    "supportedOptions": CoreOptions::SUPPORTED_OPTION_NAMES,
                    "multiAccount": true,
                }))
            }
            "core.set_options" | "core.options.set" => self.act_set_options(&params),

            // ---------------- 账号与多账号管理（无强制登录门槛） ----------------
            "me" => self.act_me(vault, &slot_id, &acct).await,
            "accounts.list" => Ok(vault.list_json()),
            "accounts.switch" => self.act_accounts_switch(vault, &params).await,
            "accounts.remove" => self.act_accounts_remove(vault, &params).await,
            "login.qr.start" => self.act_qr_start(sid).await,
            "login.qr.poll" => self.act_qr_poll(vault, sid, &params).await,
            "login.phone.send" => self.act_phone_send(sid, &params).await,
            "login.phone.login" => self.act_phone_login(vault, sid, &params).await,
            "login.phone.verify" => self.act_phone_verify(vault, sid, &params).await,
            "logout" => self.act_logout(vault, &slot_id, &acct).await,

            // ---------------- 内容浏览、解析与弹幕 ----------------
            "home" => self.act_home(&acct, &params).await,
            "foryou" => self.act_for_you(&acct, &params).await,
            "rank" => self.act_rank(&acct, &params).await,
            "category.options" => self.act_category_options(&acct, &params).await,
            "category.list" => self.act_category_list(&acct, &params).await,
            "search" => self.act_search(&acct, &params).await,
            "suggest" => self.act_suggest(&acct, &params).await,
            "detail" => self.act_detail(&acct, &params).await,
            "seasons" => self.act_seasons(&acct, &params).await,
            "book.info" => self.act_book_info(&acct, &params).await,
            "related.works" => self.act_related_works(&acct, &params).await,
            "creator.works" => self.act_creator_works(&acct, &params).await,
            "creator.profile" => self.act_creator_profile(&acct, &params).await,
            "comments" => self.act_comments(sid, &acct, &params).await,
            "comments.send" => self.act_comment_send(sid, &acct, &params).await,
            "comments.like" => self.act_comment_like(&acct, &params).await,
            "comments.delete" => self.act_comment_delete(&acct, &params).await,
            "comments.reply" => self.act_comment_reply(sid, &acct, &params).await,
            "comments.upload" => self.act_comment_upload(&acct, &params).await,
            "comments.replies" => self.act_comment_replies(sid, &acct, &params).await,
            "danmaku" | "danmaku.list" => self.act_danmaku(sid, &acct, &params).await,
            "danmaku.send" => self.act_danmaku_send(sid, &acct, &params).await,
            "danmaku.like" => self.act_danmaku_like(&acct, &params).await,
            "play" => self.act_play(&params).await,
            "share.resolve" => self.act_share_resolve(&params).await,
            "dns.probe" => self.act_dns_probe(&params).await,
            "dns.config" => self.act_dns_config(&params),

            // ---------------- 历史 / 收藏 / 预约 / 进度 ----------------
            "history.list" => self.act_history_list(&acct, &params).await,
            "history.delete" => self.act_history_delete(&acct, &params).await,
            "favorites.list" => self.act_favorites_list(&acct).await,
            "favorite.set" => self.act_favorite_set(&acct, &params).await,
            "reservations.list" => self.act_reservations_list(&acct, &params).await,
            "reservation.set" => self.act_reservation_set(&acct, &params).await,
            "progress.report" => self.act_progress_report(&acct, &params).await,

            // ---------------- 多线程离线下载 ----------------
            "download.list" => self.act_download_list(),
            "download.summary" => self.act_download_summary(),
            "download.add" => self.act_download_add(&params),
            "download.add_batch" => self.act_download_add_batch(&params),
            "download.delete_batch" => self.act_download_delete_batch(&params),
            "download.action" => self.act_download_action(&params),
            "download.settings.get" => Ok(serde_json::to_value(self.downloader.settings()).unwrap()),
            "download.settings.set" => self.act_download_settings_set(&params),
            "download.local" => self.act_download_local(&params),
            "download.open" => self.act_download_open(&params),
            "download.merge" | "downloads.merge" => self.act_download_merge(&params).await,

            // ---------------- 单文件 Core 自更新插槽 ----------------
            "core.update.status" => {
                let mut st = self.updater.status();
                if self.session_isolation() {
                    st.hot_path.clear();
                    st.custom_url.clear();
                    st.effective_url.clear();
                }
                Ok(serde_json::to_value(st).unwrap())
            }
            "core.update.check" => {
                let auto_dl = params["autoDownload"].as_bool().unwrap_or(true);
                let st = self.updater.check_and_download(auto_dl).await?;
                Ok(serde_json::to_value(st).unwrap())
            }
            "core.update.channel" => {
                let mode_str = pstr(&params, "mode");
                let mode = match mode_str.as_str() {
                    "custom" => UpdateChannelMode::Custom,
                    "disabled" => UpdateChannelMode::Disabled,
                    _ => UpdateChannelMode::Default,
                };
                let custom_url = params.get("customUrl").and_then(|v| v.as_str());
                let st = self.updater.set_channel(mode, custom_url)?;
                Ok(serde_json::to_value(st).unwrap())
            }
            "core.update.rollback" => Ok(serde_json::to_value(self.updater.rollback_hot_core()).unwrap()),
            "app.update.check" => {
                let ver_arg = pstr(&params, "appVersion");
                let ver = if ver_arg.is_empty() {
                    self.app_version.as_str()
                } else {
                    ver_arg.as_str()
                };
                let url_arg = pstr(&params, "url");
                let stored_url = self.app_update_url.read().map(|g| g.clone()).unwrap_or_default();
                let url = if url_arg.is_empty() {
                    stored_url.as_str()
                } else {
                    url_arg.as_str()
                };
                let res = self.updater.check_app_update(ver, url).await?;
                Ok(serde_json::to_value(res).unwrap())
            }
            "app.update.download" => {
                let url = pstr(&params, "url");
                let asset_name = pstr(&params, "assetName");
                self.updater.download_app_installer(&url, &asset_name).await
            }

            _ => match Box::pin(self.dispatch_extended(&acct, action, &params)).await {
                Some(res) => res,
                None => Err(format!("未知指令: {action}")),
            },
        }
    }

    /// 独立装箱分发红果扩展能力，避免 `dispatch_with` 异步状态机栈帧过大。
    async fn dispatch_extended(
        &self,
        acct: &Arc<Account>,
        action: &str,
        params: &Value,
    ) -> Option<Result<Value, String>> {
        let res = match action {
            "share.short_url" => self.act_share_short_url(acct, params).await,
            "share.info" => self.act_share_info(acct, params).await,
            "search.hot" => self.act_search_hot(acct, params).await,
            "search.hot_tags" => self.act_search_hot_tags(acct, params).await,
            "search.cue" => self.act_search_cue(acct, params).await,
            "search.rank_list" => self.act_search_rank_list(acct, params).await,
            "search.users" => self.act_search_users(acct, params).await,
            "celebrity.list" => self.act_celebrity_list(acct, params).await,
            "detail.rank" => self.act_detail_rank(acct, params).await,
            "video.recommend_books" => self.act_video_recommend_books(acct, params).await,
            "category.daily_rank" => self.act_category_daily_rank(acct, params).await,
            "book.multi_detail" => self.act_book_multi_detail(acct, params).await,
            "book.extra" => self.act_book_extra(acct, params).await,
            "book.directory" => self.act_book_directory(acct, params).await,
            "user.profile" => self.act_user_profile(acct, params).await,
            "user.basic_info" => self.act_user_basic_info(acct, params).await,
            "user.comments" => self.act_user_comments(acct, params).await,
            "user.relations" => self.act_user_relations(acct, params).await,
            "user.follow" => self.act_user_follow(acct, params).await,
            "user.read_stat" => self.act_user_read_stat(acct, params).await,
            "user.preferences" => self.act_user_preferences(acct, params).await,
            "reviews.send" => self.act_review_send(acct, params).await,
            "reviews.like" => self.act_review_like(acct, params).await,
            "reviews.delete" => self.act_review_delete(acct, params).await,
            "ugc.emoticons" => self.act_ugc_emoticons(acct, params).await,
            "bookshelf.check" => self.act_bookshelf_check(acct, params).await,
            "bookshelf.topping" => self.act_bookshelf_topping(acct).await,
            "msg.unread" => self.act_msg_unread(acct).await,
            "msg.notifications" => self.act_msg_notifications(acct).await,
            "msg.interactions" => self.act_msg_interactions(acct, params).await,
            _ => return None,
        };
        Some(res)
    }

    async fn act_me(
        self: &Arc<Self>,
        vault: &Arc<AccountVault>,
        slot_id: &str,
        acct: &Arc<Account>,
    ) -> Result<Value, String> {
        if !acct.user.logged_in() {
            return Ok(json!({
                "loggedIn": false,
                "accountId": "",
                "accountsCount": vault.list_json()["accounts"].as_array().map(|a| a.len()).unwrap_or(0),
            }));
        }
        let mut profile = acct.profile().await.unwrap_or_default();
        if let Some(meta) = vault.slot_meta(slot_id) {
            if profile.uid.is_empty() {
                profile.uid = meta.uid;
            }
            if profile.name.is_empty() {
                profile.name = meta.name;
            }
            if profile.avatar.is_empty() {
                profile.avatar = meta.avatar;
            }
            if !profile.vip && meta.vip {
                profile.vip = true;
            }
        }
        vault.sync_profile(slot_id, &profile);
        let now = now_secs();
        let need_hb = {
            let mut last = self.last_heartbeat_at.lock().unwrap();
            if now - *last > 6 * 3600 {
                *last = now;
                true
            } else {
                false
            }
        };
        if need_hb {
            let acct = acct.clone();
            self.rt.spawn(async move {
                let _ = acct.heartbeat().await;
            });
        }
        Ok(json!({
            "loggedIn": true,
            "accountId": slot_id,
            "profile": profile,
            "daysLeft": acct.user.days_left(),
        }))
    }

    async fn act_accounts_switch(
        self: &Arc<Self>,
        vault: &Arc<AccountVault>,
        params: &Value,
    ) -> Result<Value, String> {
        let target_id = pstr(params, "accountId");
        let (slot_id, acct) = vault.switch_to(&target_id)?;
        let me = self.act_me(vault, &slot_id, &acct).await.unwrap_or_else(|_| {
            json!({
                "loggedIn": acct.user.logged_in(),
                "accountId": slot_id,
                "daysLeft": acct.user.days_left(),
            })
        });
        Ok(json!({
            "ok": true,
            "activeId": slot_id,
            "me": me,
            "accounts": vault.list_json()["accounts"],
        }))
    }

    async fn act_accounts_remove(
        self: &Arc<Self>,
        vault: &Arc<AccountVault>,
        params: &Value,
    ) -> Result<Value, String> {
        let target_id = pstr(params, "accountId");
        if let Some(acct) = vault.account_by_id(&target_id) {
            if acct.user.logged_in() {
                acct.flush_dirty_progress().await;
            }
        }
        let (active_id, active_acct) = vault.remove_slot(&target_id)?;
        let me = if active_acct.user.logged_in() {
            self.act_me(vault, &active_id, &active_acct)
                .await
                .unwrap_or_else(|_| json!({ "loggedIn": true, "accountId": active_id }))
        } else {
            json!({ "loggedIn": false, "accountId": "" })
        };
        let list = vault.list_json();
        Ok(json!({
            "ok": true,
            "removed": true,
            "activeId": list["activeId"],
            "me": me,
            "accounts": list["accounts"],
        }))
    }

    async fn act_qr_start(&self, owner: &str) -> Result<Value, String> {
        let (sess, res) = QrSession::start().await?;
        let token = sess.token().to_string();
        let data_url = res.qr;
        let mut map = self.qr_sessions.lock().await;
        // 每个会话只保留一个待扫码登录，避免别人的二维码被本会话轮询到
        map.retain(|_, (o, _)| o != owner);
        if map.len() >= 64 {
            if let Some(k) = map.keys().next().cloned() {
                map.remove(&k);
            }
        }
        map.insert(token.clone(), (owner.to_string(), sess));
        Ok(json!({
            "token": token,
            "qr": data_url,
            "expiresAt": res.expires_at,
            "open": res.open,
        }))
    }

    async fn act_qr_poll(
        &self,
        vault: &Arc<AccountVault>,
        owner: &str,
        params: &Value,
    ) -> Result<Value, String> {
        let token = pstr(params, "token");
        let add_account = params["addAccount"].as_bool().unwrap_or(false);
        let mut map = self.qr_sessions.lock().await;
        // 只允许轮询本会话自己发起的二维码；不带 token 时也只找本会话的
        let key = if token.is_empty() {
            map.iter()
                .find(|(_, (o, _))| o == owner)
                .map(|(k, _)| k.clone())
        } else {
            match map.get(&token) {
                Some((o, _)) if o == owner => Some(token),
                _ => None,
            }
        };
        let Some(key) = key else {
            return Ok(json!({ "state": "expired" }));
        };
        let Some((_, sess)) = map.get_mut(&key) else {
            return Ok(json!({ "state": "expired" }));
        };
        let (state, jar) = sess.poll().await?;
        let mut account_id = String::new();
        if state == "confirmed" {
            if let Some(cookies) = jar {
                let (mut sid_new, acct) = vault.commit_login(add_account, cookies, None);
                if let Ok(profile) = acct.profile().await {
                    sid_new = vault.sync_profile(&sid_new, &profile);
                }
                let final_acct = vault.account_by_id(&sid_new).unwrap_or(acct);
                final_acct.flush_dirty_progress().await;
                account_id = sid_new;
            }
            map.retain(|_, (o, _)| o != owner);
        }
        Ok(json!({ "state": state, "accountId": account_id }))
    }

    async fn act_phone_send(&self, owner: &str, params: &Value) -> Result<Value, String> {
        let phone = pstr(params, "phone");
        let existing_id = pstr(params, "sessionId");
        let mut map = self.phone_sessions.lock().await;
        let owned = |m: &HashMap<String, (String, PhoneLogin)>, id: &str| {
            m.get(id).map(|(o, _)| o == owner).unwrap_or(false)
        };
        let sid = if !existing_id.is_empty() && owned(&map, &existing_id) {
            existing_id
        } else {
            let new_id = Uuid::new_v4().simple().to_string();
            let sess = PhoneLogin::new().await?;
            map.retain(|_, (o, _)| o != owner);
            if map.len() >= 32 {
                if let Some(k) = map.keys().next().cloned() {
                    map.remove(&k);
                }
            }
            map.insert(new_id.clone(), (owner.to_string(), sess));
            new_id
        };
        let sess = &mut map.get_mut(&sid).unwrap().1;
        let default_cc = self.current_options().effective_default_country_code();
        let normalized_phone =
            crate::upstream::auth::normalize_phone_with_default(&phone, &default_cc)
                .unwrap_or(phone);
        sess.send_code(&normalized_phone).await?;
        Ok(json!({ "sessionId": sid }))
    }

    async fn act_phone_login(
        &self,
        vault: &Arc<AccountVault>,
        owner: &str,
        params: &Value,
    ) -> Result<Value, String> {
        let sid = pstr(params, "sessionId");
        let code = pstr(params, "code");
        let add_account = params["addAccount"].as_bool().unwrap_or(false);
        let outcome = {
            let mut map = self.phone_sessions.lock().await;
            let sess = match map.get_mut(&sid) {
                Some((o, s)) if o == owner => s,
                _ => return Err("验证会话不存在或已过期，请重新发送验证码".to_string()),
            };
            sess.login(&code).await?
        };
        self.finish_phone_outcome(vault, &sid, add_account, outcome).await
    }

    async fn act_phone_verify(
        &self,
        vault: &Arc<AccountVault>,
        owner: &str,
        params: &Value,
    ) -> Result<Value, String> {
        let sid = pstr(params, "sessionId");
        let add_account = params["addAccount"].as_bool().unwrap_or(false);
        let outcome = {
            let mut map = self.phone_sessions.lock().await;
            let sess = match map.get_mut(&sid) {
                Some((o, s)) if o == owner => s,
                _ => return Err("验证会话不存在或已过期".to_string()),
            };
            sess.verify_mfa().await?
        };
        self.finish_phone_outcome(vault, &sid, add_account, outcome).await
    }

    async fn finish_phone_outcome(
        &self,
        vault: &Arc<AccountVault>,
        sid: &str,
        add_account: bool,
        outcome: PhoneLoginOutcome,
    ) -> Result<Value, String> {
        match outcome {
            PhoneLoginOutcome::Ok { cookies, device } => {
                self.devices.adopt(device).await;
                let (mut slot_id, acct) = vault.commit_login(add_account, cookies, None);
                if let Ok(profile) = acct.profile().await {
                    slot_id = vault.sync_profile(&slot_id, &profile);
                }
                let final_acct = vault.account_by_id(&slot_id).unwrap_or(acct);
                final_acct.flush_dirty_progress().await;
                self.phone_sessions.lock().await.remove(sid);
                Ok(json!({ "status": "ok", "accountId": slot_id }))
            }
            PhoneLoginOutcome::Mfa { number, content } => Ok(json!({
                "status": "mfa",
                "number": number,
                "content": content,
            })),
            PhoneLoginOutcome::Pending => Ok(json!({ "status": "pending" })),
        }
    }

    async fn act_logout(
        &self,
        vault: &Arc<AccountVault>,
        slot_id: &str,
        acct: &Arc<Account>,
    ) -> Result<Value, String> {
        if acct.user.logged_in() {
            acct.flush_dirty_progress().await;
            acct.logout_remote().await;
        }
        acct.user.clear();
        acct.clear_local_library();
        vault.finish_logout_slot(slot_id);
        Ok(json!({ "ok": true, "accounts": vault.list_json()["accounts"] }))
    }

    async fn act_home(&self, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let logged = acct.user.logged_in();
        let filter_ids = pstr(params, "filterIds");
        let (hist_res, channels, fy_res) = tokio::join!(
            async {
                if logged {
                    acct.cloud_history(12).await
                } else {
                    Ok(acct.local_history(12))
                }
            },
            self.content.feed_channels(acct),
            self.content.for_you(acct, "16", 0, "", "", &filter_ids)
        );
        let cont = hist_res.unwrap_or_else(|_| acct.local_history(12));
        let (page, cell, sess) = fy_res?;
        Ok(json!({
            "continue": cont,
            "forYou": page,
            "cell": cell,
            "session": sess,
            "channels": channels,
        }))
    }

    async fn act_for_you(&self, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let ch = pstr(params, "channel");
        let offset = params["offset"].as_i64().unwrap_or(0) as i32;
        let cell = pstr(params, "cell");
        let session = pstr(params, "session");
        let filter_ids = pstr(params, "filterIds");
        let (page, next_cell, next_sess) = self
            .content
            .for_you(acct, &ch, offset, &cell, &session, &filter_ids)
            .await?;
        Ok(json!({
            "page": page,
            "cell": next_cell,
            "session": next_sess,
        }))
    }

    async fn act_rank(&self, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let board = pstr(params, "board");
        let offset = params["offset"].as_i64().unwrap_or(0) as i32;
        let session = pstr(params, "session");
        let page = self
            .content
            .rank(&cookie_of(&acct.user), &board, offset, &session)
            .await?;
        Ok(serde_json::to_value(page).unwrap())
    }

    async fn act_category_options(&self, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let typ = pstr(params, "type");
        let opts = self
            .content
            .category_options(&cookie_of(&acct.user), &typ)
            .await?;
        Ok(serde_json::to_value(opts).unwrap())
    }

    async fn act_category_list(&self, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let typ = pstr(params, "type");
        let board = pstr(params, "board");
        let offset = params["offset"].as_i64().unwrap_or(0) as i32;
        let session = pstr(params, "session");
        let max_rounds = params["maxRounds"].as_u64().map(|n| n as usize);
        let mut selected = HashMap::new();
        if let Some(obj) = params["selected"].as_object() {
            for (k, v) in obj {
                if let Some(s) = v.as_str() {
                    selected.insert(k.clone(), s.to_string());
                }
            }
        }
        let page = self
            .content
            .category_page_with_rounds(
                &cookie_of(&acct.user),
                &typ,
                &board,
                &selected,
                offset,
                &session,
                max_rounds,
            )
            .await?;
        Ok(serde_json::to_value(page).unwrap())
    }

    async fn act_search(&self, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let q = pstr(params, "q");
        let page = params["page"].as_i64().unwrap_or(1) as i32;
        let res = self.content.search(acct, &q, page).await?;
        Ok(serde_json::to_value(res).unwrap())
    }

    async fn act_suggest(&self, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let q = pstr(params, "q");
        let mode = SuggestMode::parse_str(&pstr(params, "mode"));
        let limit = params["limit"].as_u64().map(|n| n as usize);
        let force_refresh = params["forceRefresh"].as_bool().unwrap_or(false);
        let res = self
            .content
            .suggest_rich_with_options(acct, &q, mode, limit, force_refresh)
            .await;
        Ok(json!({ "items": res.items, "series": res.series }))
    }

    async fn act_creator_works(
        &self,
        acct: &Arc<Account>,
        params: &Value,
    ) -> Result<Value, String> {
        let mut id = pstr(params, "id").trim().to_string();
        let mut name = pstr(params, "name").trim().to_string();
        let mut kind = pstr(params, "kind").trim().to_string();
        let mut enc_id = pstr(params, "encryptedId").trim().to_string();
        if !id.is_empty() {
            if let Some(meta) = self.creators.lock().unwrap().get(&id).cloned() {
                if name.is_empty() {
                    name = meta.name;
                }
                if kind.is_empty() {
                    kind = meta.kind;
                }
                if enc_id.is_empty() {
                    enc_id = meta.encrypted_id;
                }
            }
        }
        if name.is_empty() && enc_id.is_empty() {
            return Err("缺少创作者信息".into());
        }
        if kind.is_empty() {
            kind = "actor".to_string();
        }
        if id.is_empty() {
            id = self.register_creator(&kind, &name, "", "", "", &enc_id, "");
        }
        let page = params["page"].as_i64().unwrap_or(1).max(1) as i32;
        let cookie = cookie_of(&acct.user);
        let res = if !enc_id.is_empty() {
            match self
                .content
                .celebrity_works(&cookie, &enc_id, ((page - 1) * 20) as i64, 20)
                .await
            {
                Ok(sr) if !sr.items.is_empty() || page > 1 => sr,
                _ if !name.is_empty() => self.content.search(acct, &name, page).await?,
                Ok(sr) => sr,
                Err(e) => return Err(e),
            }
        } else {
            self.content.search(acct, &name, page).await?
        };
        Ok(json!({
            "id": id,
            "name": name,
            "kind": kind,
            "items": res.items,
            "page": res.page,
            "total": res.total,
            "more": res.more,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    fn register_creator(
        &self,
        kind: &str,
        name: &str,
        raw_id: &str,
        role: &str,
        avatar: &str,
        encrypted_id: &str,
        intro: &str,
    ) -> String {
        let trimmed = name.trim();
        let rid = raw_id.trim();
        let k = if kind.trim().is_empty() { "actor" } else { kind.trim() };
        let id = if !rid.is_empty() {
            rid.to_string()
        } else {
            creator_hash_id(k, trimmed)
        };
        let mut map = self.creators.lock().unwrap();
        let entry = map.entry(id.clone()).or_insert_with(|| CreatorMeta {
            name: trimmed.to_string(),
            kind: k.to_string(),
            role: role.trim().to_string(),
            avatar: avatar.trim().to_string(),
            encrypted_id: encrypted_id.trim().to_string(),
            intro: intro.trim().to_string(),
        });
        if entry.name.is_empty() && !trimmed.is_empty() {
            entry.name = trimmed.to_string();
        }
        if entry.role.is_empty() && !role.trim().is_empty() {
            entry.role = role.trim().to_string();
        }
        if entry.avatar.is_empty() && !avatar.trim().is_empty() {
            entry.avatar = avatar.trim().to_string();
        }
        if entry.encrypted_id.is_empty() && !encrypted_id.trim().is_empty() {
            entry.encrypted_id = encrypted_id.trim().to_string();
        }
        if entry.intro.is_empty() && !intro.trim().is_empty() {
            entry.intro = intro.trim().to_string();
        }
        id
    }

    async fn act_creator_profile(
        &self,
        acct: &Arc<Account>,
        params: &Value,
    ) -> Result<Value, String> {
        let mut id = pstr(params, "id").trim().to_string();
        let mut trimmed = pstr(params, "name").trim().to_string();
        let mut kind = pstr(params, "kind").trim().to_string();
        let mut role = pstr(params, "role").trim().to_string();
        let mut avatar = pstr(params, "avatar").trim().to_string();
        let mut enc_id = pstr(params, "encryptedId").trim().to_string();
        let mut intro = String::new();
        if !id.is_empty() {
            if let Some(meta) = self.creators.lock().unwrap().get(&id).cloned() {
                if trimmed.is_empty() {
                    trimmed = meta.name;
                }
                if kind.is_empty() {
                    kind = meta.kind;
                }
                if role.is_empty() {
                    role = meta.role;
                }
                if avatar.is_empty() {
                    avatar = meta.avatar;
                }
                if enc_id.is_empty() {
                    enc_id = meta.encrypted_id;
                }
                if intro.is_empty() {
                    intro = meta.intro;
                }
            }
        }
        if trimmed.is_empty() && enc_id.is_empty() {
            return Err("未找到该创作者档案，请从剧集详情页重新进入".into());
        }
        if kind.is_empty() {
            kind = "actor".to_string();
        }
        let cookie = cookie_of(&acct.user);

        // If we have upstream encrypted_celebrity_id, query official homepage + works endpoints first.
        let mut official_home: Option<Value> = None;
        let mut official_works = None;
        if !enc_id.is_empty() {
            let (h_res, w_res) = tokio::join!(
                self.content.celebrity_homepage(&cookie, &enc_id),
                self.content.celebrity_works(&cookie, &enc_id, 0, 20)
            );
            if let Ok(hv) = h_res {
                if trimmed.is_empty() {
                    let hn = hv["nickname"].as_str().unwrap_or("").trim();
                    if !hn.is_empty() {
                        trimmed = hn.to_string();
                    }
                }
                if avatar.is_empty() {
                    if let Some(av) = hv["avatar"].as_str() {
                        if !av.trim().is_empty() {
                            avatar = crate::upstream::device::img_url(av.trim());
                        }
                    }
                }
                if role.is_empty() {
                    if let Some(rn) = hv["role_name"].as_str() {
                        if !rn.trim().is_empty() {
                            role = rn.trim().to_string();
                        }
                    }
                }
                if intro.is_empty() {
                    if let Some(bi) = hv["intro"].as_str() {
                        if !bi.trim().is_empty() {
                            intro = bi.trim().to_string();
                        }
                    }
                }
                official_home = Some(hv);
            }
            if let Ok(wr) = w_res {
                if !wr.items.is_empty() {
                    official_works = Some(wr);
                }
            }
        }

        let res = match official_works {
            Some(wr) => wr,
            None => self.content.search(acct, &trimmed, 1).await?,
        };
        id = self.register_creator(&kind, &trimmed, &id, &role, &avatar, &enc_id, &intro);

        // Concurrently load up to 6 work details + cast lists to enrich collaborator team when needed.
        let mut set = tokio::task::JoinSet::new();
        for s in res.items.iter().take(6) {
            let content = Arc::clone(&self.content);
            let ck = cookie.clone();
            let sid = s.id.clone();
            set.spawn(async move {
                let (d_res, c_res) =
                    tokio::join!(content.detail(&ck, &sid), content.celebrity_list(&ck, &sid));
                (d_res.ok(), c_res.ok())
            });
        }
        let mut details = Vec::new();
        let mut work_casts = Vec::new();
        while let Some(joined) = set.join_next().await {
            if let Ok((d_opt, c_opt)) = joined {
                if let Some(d) = d_opt {
                    details.push(d);
                }
                if let Some(c) = c_opt {
                    work_casts.push(c);
                }
            }
        }

        let mut total_plays: i64 = 0;
        let mut detail_plays: HashMap<String, i64> = HashMap::new();
        let mut tags: Vec<String> = Vec::new();
        let mut push_tag = |raw: &str| {
            let t = raw.trim();
            if !t.is_empty() && tags.len() < 6 && !tags.iter().any(|x| x == t) {
                tags.push(t.to_string());
            }
        };

        #[derive(Default)]
        struct CollabAcc {
            name: String,
            kind: String,
            role: String,
            avatar: String,
            id: String,
            encrypted_id: String,
            intro: String,
            count: i32,
        }
        let mut collabs: HashMap<(String, String), CollabAcc> = HashMap::new();
        let mut add_collab =
            |ckind: &str, cname: &str, crole: &str, cavatar: &str, cid: &str, cenc: &str, cintro: &str| {
                let n = cname.trim();
                if n.is_empty() || n == trimmed {
                    return;
                }
                let norm_av = crate::upstream::device::img_url(cavatar.trim());
                let key = (ckind.to_string(), n.to_string());
                let entry = collabs.entry(key).or_insert_with(|| CollabAcc {
                    name: n.to_string(),
                    kind: ckind.to_string(),
                    role: crole.trim().to_string(),
                    avatar: norm_av.clone(),
                    id: cid.trim().to_string(),
                    encrypted_id: cenc.trim().to_string(),
                    intro: cintro.trim().to_string(),
                    count: 0,
                });
                entry.count += 1;
                if entry.role.is_empty() && !crole.trim().is_empty() {
                    entry.role = crole.trim().to_string();
                }
                if entry.avatar.is_empty() && !norm_av.is_empty() {
                    entry.avatar = norm_av;
                }
                if entry.id.is_empty() && !cid.trim().is_empty() {
                    entry.id = cid.trim().to_string();
                }
                if entry.encrypted_id.is_empty() && !cenc.trim().is_empty() {
                    entry.encrypted_id = cenc.trim().to_string();
                }
                if entry.intro.is_empty() && !cintro.trim().is_empty() {
                    entry.intro = cintro.trim().to_string();
                }
            };

        if let Some(hv) = &official_home {
            if let Some(rel) = hv["related_celebrities"].as_array() {
                for rc in rel {
                    let rn = rc["nickname"].as_str().unwrap_or("").trim();
                    if !rn.is_empty() {
                        let rrole = rc["role_name"].as_str().unwrap_or("");
                        let rav = rc["avatar"].as_str().unwrap_or("");
                        let rid = rc["celebrity_id"]
                            .as_str()
                            .map(|s| s.to_string())
                            .or_else(|| rc["celebrity_id"].as_i64().map(|n| n.to_string()))
                            .unwrap_or_default();
                        let renc = rc["encrypted_celebrity_id"].as_str().unwrap_or("");
                        let rintro = rc["intro"].as_str().unwrap_or("");
                        add_collab("actor", rn, rrole, rav, &rid, renc, rintro);
                    }
                }
            }
        }

        for list in &work_casts {
            for c in list {
                add_collab(
                    "actor",
                    &c.name,
                    &c.role,
                    &c.avatar,
                    &c.id,
                    &c.encrypted_id,
                    &c.intro,
                );
            }
        }

        for d in &details {
            detail_plays.insert(d.id.clone(), d.plays);
            push_tag(&d.tag);
            for c in &d.cast {
                if c.name == trimmed {
                    if avatar.is_empty() && !c.avatar.is_empty() {
                        avatar = c.avatar.clone();
                    }
                    if role.is_empty() && !c.role.is_empty() {
                        role = c.role.clone();
                    }
                } else {
                    add_collab("actor", &c.name, &c.role, &c.avatar, &c.id, &c.encrypted_id, &c.intro);
                }
            }
            for actor_name in &d.actors {
                if !d.cast.iter().any(|c| c.name == *actor_name) {
                    add_collab("actor", actor_name, "演员 / 主演", "", "", "", "");
                }
            }
            if !d.author.trim().is_empty() {
                add_collab("author", &d.author, "原著作者", "", &d.author_id, "", "");
            }
            if !d.original_book.trim().is_empty() {
                let book_name = extract_book_name(&d.original_book);
                if book_name != trimmed && d.original_book != trimmed {
                    add_collab("book", book_name, "原著小说", "", &d.book_id, "", "");
                }
            }
        }

        for s in &res.items {
            push_tag(&s.category);
            let p = if s.plays > 0 {
                s.plays
            } else {
                detail_plays.get(&s.id).copied().unwrap_or(0)
            };
            total_plays = total_plays.saturating_add(p.max(0));
        }

        if role.is_empty() {
            role = match kind.as_str() {
                "author" => "原著作者".to_string(),
                "book" => "原著小说".to_string(),
                _ => "主演 / 创作者".to_string(),
            };
        }
        id = self.register_creator(&kind, &trimmed, &id, &role, &avatar, &enc_id, &intro);

        let cover = res
            .items
            .first()
            .map(|s| s.cover.clone())
            .filter(|c| !c.is_empty())
            .or_else(|| details.first().map(|d| d.cover.clone()))
            .unwrap_or_default();

        let mut team: Vec<CollabAcc> = collabs.into_values().collect();
        team.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.name.cmp(&b.name)));
        let collaborators: Vec<Value> = team
            .into_iter()
            .take(16)
            .map(|c| {
                let cid = self.register_creator(
                    &c.kind,
                    &c.name,
                    &c.id,
                    &c.role,
                    &c.avatar,
                    &c.encrypted_id,
                    &c.intro,
                );
                json!({
                    "name": c.name,
                    "kind": c.kind,
                    "role": c.role,
                    "avatar": c.avatar,
                    "id": cid,
                    "encryptedId": c.encrypted_id,
                    "count": c.count,
                })
            })
            .collect();

        Ok(json!({
            "profile": {
                "name": trimmed,
                "kind": kind,
                "id": id,
                "encryptedId": enc_id,
                "role": role,
                "avatar": avatar,
                "intro": intro,
                "cover": cover,
                "worksCount": (res.total as i64).max(res.items.len() as i64),
                "totalPlays": total_plays,
                "tags": tags,
            },
            "collaborators": collaborators,
            "items": res.items,
            "page": res.page,
            "total": res.total,
            "more": res.more,
        }))
    }

    async fn act_detail(&self, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let id = pstr(params, "id");
        let lite = params["lite"].as_bool().unwrap_or(false);
        if params["forceRefresh"].as_bool().unwrap_or(false)
            || params["fresh"].as_bool().unwrap_or(false)
        {
            self.content.forget_detail(&id);
        }
        let cookie = cookie_of(&acct.user);
        let (detail_res, celeb_res) = tokio::join!(
            self.content.detail(&cookie, &id),
            self.content.celebrity_list(&cookie, &id)
        );
        let mut detail = detail_res?;
        if let Ok(extra_cast) = celeb_res {
            for member in extra_cast {
                if !detail.cast.iter().any(|c| c.name == member.name) {
                    if !detail.actors.iter().any(|a| a == &member.name) {
                        detail.actors.push(member.name.clone());
                    }
                    detail.cast.push(member);
                }
            }
        }
        if !detail.author.trim().is_empty() {
            detail.author_id = self.register_creator(
                "author",
                &detail.author,
                &detail.author_id,
                "原著作者",
                "",
                "",
                "",
            );
        }
        let official_book_id = !detail.book_id.is_empty()
            && detail.book_id.bytes().all(|b| b.is_ascii_digit());
        if official_book_id {
            let book_name = extract_book_name(&detail.original_book).to_string();
            detail.book_id = self.register_creator(
                "book",
                &book_name,
                &detail.book_id,
                "原著小说",
                "",
                "",
                "",
            );
        } else {
            // 没有官方书籍 ID 时不生成伪 creator，避免前端把剧名当成原著。
            detail.book_id.clear();
        }
        for c in &mut detail.cast {
            c.id = self.register_creator(
                "actor",
                &c.name,
                &c.id,
                &c.role,
                &c.avatar,
                &c.encrypted_id,
                &c.intro,
            );
        }
        // 详情页加载完成后立即后台预热第 1 集首片与 CENC 索引，实现点击播放秒开
        if let Some(ep0) = detail.episodes.first() {
            if !ep0.vid.is_empty() {
                if let Some(ref ms) = self.media_server {
                    ms.prefetch(ep0.vid.clone(), "1080p".to_string(), self.rt.handle());
                }
            }
        }
        let mut out = json!({ "detail": detail });

        if !lite {
            if acct.user.logged_in() {
                let (favs_res, hist_res) =
                    tokio::join!(acct.favorites(), acct.cloud_history(200));
                if let Ok(favs) = favs_res {
                    if favs.iter().any(|f| f.series_id == id) {
                        out["favorite"] = json!(true);
                    }
                }
                if let Ok(hist) = hist_res {
                    if let Some(p) = hist.into_iter().find(|h| h.series_id == id) {
                        out["progress"] = serde_json::to_value(p).unwrap();
                    }
                }
                if detail.episodes.is_empty() {
                    let (r0, r1) = tokio::join!(
                        acct.reservations(false),
                        acct.reservations(true)
                    );
                    let found = r0
                        .ok()
                        .and_then(|v| v.into_iter().find(|r| r.series_id == id))
                        .or_else(|| {
                            r1.ok()
                                .and_then(|v| v.into_iter().find(|r| r.series_id == id))
                        });
                    if let Some(rv) = found {
                        out["reserved"] = json!(true);
                        out["reservation"] = serde_json::to_value(rv).unwrap();
                    }
                }
            } else if let Some(p) = acct
                .local_history(200)
                .into_iter()
                .find(|h| h.series_id == id)
            {
                out["progress"] = serde_json::to_value(p).unwrap();
            }
        }
        Ok(out)
    }

    async fn act_seasons(&self, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let id = pstr(params, "id");
        let quick = params["quick"].as_bool().unwrap_or(false);
        if params["forceRefresh"].as_bool().unwrap_or(false)
            || params["fresh"].as_bool().unwrap_or(false)
        {
            self.content.forget_detail(&id);
        }
        let list = self.content.seasons(&cookie_of(&acct.user), &id, quick).await?;
        Ok(json!({ "items": list }))
    }

    async fn act_book_info(&self, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let series = {
            let s = pstr(params, "series");
            if s.trim().is_empty() {
                pstr(params, "id")
            } else {
                s
            }
        };
        let info = self
            .content
            .book_info(&cookie_of(&acct.user), &series)
            .await?;
        Ok(serde_json::to_value(info).unwrap())
    }

    async fn act_related_works(&self, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let id = pstr(params, "id");
        let out = self
            .content
            .related_works(&cookie_of(&acct.user), &id)
            .await?;
        Ok(serde_json::to_value(out).unwrap())
    }

    // ---------------- 红果扩展能力 Handlers ----------------

    async fn act_search_hot(&self, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let tab = opt_i64(params, "tab").map(|v| v as i32);
        let limit = opt_usize(params, "limit");
        let fresh = pbool(params, "forceRefresh") || pbool(params, "fresh");
        self.content.search_hot(acct, tab, limit, fresh).await
    }

    async fn act_search_hot_tags(&self, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let tab = opt_i64(params, "tab").map(|v| v as i32);
        let limit = opt_usize(params, "limit");
        let fresh = pbool(params, "forceRefresh") || pbool(params, "fresh");
        self.content.search_hot_tags(acct, tab, limit, fresh).await
    }

    async fn act_search_cue(&self, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let tab = opt_i64(params, "tab").map(|v| v as i32);
        let limit = opt_usize(params, "limit");
        let fresh = pbool(params, "forceRefresh") || pbool(params, "fresh");
        self.content.search_cue(acct, tab, limit, fresh).await
    }

    async fn act_search_rank_list(&self, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let fresh = pbool(params, "forceRefresh") || pbool(params, "fresh");
        self.content.search_rank_list(acct, fresh).await
    }

    async fn act_search_users(&self, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let q = {
            let s = pstr(params, "q");
            if s.trim().is_empty() { pstr(params, "query") } else { s }
        };
        let page = pi64(params, "page", 0).max(0) as usize;
        let count = opt_usize(params, "count");
        self.content.search_users(acct, &q, page, count).await
    }

    async fn act_celebrity_list(&self, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let list_type = {
            let s = pstr(params, "listType");
            if s.trim().is_empty() { pstr(params, "type") } else { s }
        };
        let series_id = {
            let s = pstr(params, "seriesId");
            if s.trim().is_empty() { pstr(params, "id") } else { s }
        };
        let sid_opt = if series_id.trim().is_empty() { None } else { Some(series_id.as_str()) };
        let offset = pi64(params, "offset", 0).max(0) as usize;
        let count = opt_usize(params, "count");
        let fresh = pbool(params, "forceRefresh") || pbool(params, "fresh");
        self.content.celebrity_catalog(acct, &list_type, sid_opt, offset, count, fresh).await
    }

    async fn act_detail_rank(&self, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let id = {
            let s = pstr(params, "bookId");
            if s.trim().is_empty() { pstr(params, "id") } else { s }
        };
        let fresh = pbool(params, "forceRefresh") || pbool(params, "fresh");
        self.content.detail_rank(acct, &id, fresh).await
    }

    async fn act_video_recommend_books(&self, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let id = {
            let s = pstr(params, "seriesId");
            if s.trim().is_empty() { pstr(params, "id") } else { s }
        };
        let fresh = pbool(params, "forceRefresh") || pbool(params, "fresh");
        self.content.video_recommend_books(acct, &id, fresh).await
    }

    async fn act_category_daily_rank(&self, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let cats = {
            let s = pstr(params, "categoryIds");
            if s.trim().is_empty() { pstr(params, "ids") } else { s }
        };
        let fresh = pbool(params, "forceRefresh") || pbool(params, "fresh");
        self.content.category_daily_rank(acct, &cats, fresh).await
    }

    async fn act_book_multi_detail(&self, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let mut ids: Vec<String> = Vec::new();
        if let Some(arr) = params.get("ids").and_then(Value::as_array) {
            for v in arr {
                if let Some(s) = v.as_str() {
                    ids.push(s.to_string());
                } else if let Some(n) = v.as_i64() {
                    ids.push(n.to_string());
                }
            }
        } else {
            let raw = pstr(params, "ids");
            for part in raw.split(',') {
                let t = part.trim();
                if !t.is_empty() {
                    ids.push(t.to_string());
                }
            }
        }
        let fresh = pbool(params, "forceRefresh") || pbool(params, "fresh");
        self.content.book_multi_detail(acct, &ids, fresh).await
    }

    async fn act_book_extra(&self, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let id = {
            let s = pstr(params, "bookId");
            if s.trim().is_empty() { pstr(params, "id") } else { s }
        };
        let fresh = pbool(params, "forceRefresh") || pbool(params, "fresh");
        self.content.book_extra(acct, &id, fresh).await
    }

    async fn act_book_directory(&self, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let id = {
            let s = pstr(params, "bookId");
            if s.trim().is_empty() { pstr(params, "id") } else { s }
        };
        let fresh = pbool(params, "forceRefresh") || pbool(params, "fresh");
        self.content.book_directory(acct, &id, fresh).await
    }

    async fn act_share_short_url(&self, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let target = {
            let s = pstr(params, "target");
            if s.trim().is_empty() { pstr(params, "url") } else { s }
        };
        let sid = {
            let s = pstr(params, "seriesId");
            if s.trim().is_empty() { pstr(params, "id") } else { s }
        };
        self.content
            .share_short_url(
                acct,
                if target.trim().is_empty() { None } else { Some(target.as_str()) },
                if sid.trim().is_empty() { None } else { Some(sid.as_str()) },
            )
            .await
    }

    async fn act_share_info(&self, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let id = {
            let s = pstr(params, "groupId");
            if !s.trim().is_empty() {
                s
            } else {
                let s2 = pstr(params, "seriesId");
                if s2.trim().is_empty() { pstr(params, "id") } else { s2 }
            }
        };
        self.content.share_info(acct, &id).await
    }

    async fn act_user_profile(&self, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let uid = {
            let s = pstr(params, "userId");
            if s.trim().is_empty() { pstr(params, "id") } else { s }
        };
        let fresh = pbool(params, "forceRefresh") || pbool(params, "fresh");
        self.content.user_profile(acct, &uid, fresh).await
    }

    async fn act_user_basic_info(&self, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let uid = {
            let s = pstr(params, "userId");
            if s.trim().is_empty() { pstr(params, "id") } else { s }
        };
        let fresh = pbool(params, "forceRefresh") || pbool(params, "fresh");
        self.content.user_basic_info(acct, &uid, fresh).await
    }

    async fn act_user_comments(&self, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let uid = {
            let s = pstr(params, "userId");
            if s.trim().is_empty() { pstr(params, "id") } else { s }
        };
        let offset = pi64(params, "offset", 0).max(0) as usize;
        let count = opt_usize(params, "count");
        self.content.user_comments(acct, &uid, offset, count).await
    }

    async fn act_user_relations(&self, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let uid = {
            let s = pstr(params, "userId");
            if s.trim().is_empty() { pstr(params, "id") } else { s }
        };
        let rel_type = pi64(params, "relationType", 2) as i32;
        let offset = pi64(params, "offset", 0).max(0) as usize;
        let count = opt_usize(params, "count");
        self.content.user_relations(acct, &uid, rel_type, offset, count).await
    }

    async fn act_user_follow(&self, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let uid = {
            let s = pstr(params, "userId");
            if s.trim().is_empty() { pstr(params, "id") } else { s }
        };
        let follow = opt_bool(params, "follow").unwrap_or(true);
        let rel_type = opt_i64(params, "relativeType").map(|v| v as i32);
        self.content.user_follow(acct, &uid, follow, rel_type).await
    }

    async fn act_user_read_stat(&self, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let bid = {
            let s = pstr(params, "bookId");
            if s.trim().is_empty() { pstr(params, "id") } else { s }
        };
        let bid_opt = if bid.trim().is_empty() { None } else { Some(bid.as_str()) };
        self.content.user_read_stat(acct, bid_opt).await
    }

    async fn act_user_preferences(&self, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let fresh = pbool(params, "forceRefresh") || pbool(params, "fresh");
        self.content.user_preferences(acct, fresh).await
    }

    async fn act_review_send(&self, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let bid = {
            let s = pstr(params, "bookId");
            if !s.trim().is_empty() { s } else { pstr(params, "id") }
        };
        let text = {
            let s = pstr(params, "text");
            if s.trim().is_empty() { pstr(params, "content") } else { s }
        };
        let score = opt_i64(params, "score").map(|v| v as i32);
        self.content.review_send(acct, &bid, &text, score).await
    }

    async fn act_review_like(&self, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let bid = pstr(params, "bookId");
        let cid = {
            let s = pstr(params, "commentId");
            if s.trim().is_empty() { pstr(params, "id") } else { s }
        };
        let like = opt_bool(params, "like")
            .or_else(|| opt_bool(params, "liked"))
            .unwrap_or(true);
        self.content.review_like(acct, &bid, &cid, like).await
    }

    async fn act_review_delete(&self, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let cid = {
            let s = pstr(params, "commentId");
            if s.trim().is_empty() { pstr(params, "id") } else { s }
        };
        self.content.review_delete(acct, &cid).await
    }

    async fn act_ugc_emoticons(&self, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let kw = pstr(params, "keyword");
        let offset = pi64(params, "offset", 0).max(0) as usize;
        let count = opt_usize(params, "count");
        self.content.ugc_emoticons(acct, &kw, offset, count).await
    }

    async fn act_bookshelf_check(&self, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let bid = {
            let s = pstr(params, "bookId");
            if s.trim().is_empty() { pstr(params, "id") } else { s }
        };
        self.content.bookshelf_check(acct, &bid).await
    }

    async fn act_bookshelf_topping(&self, acct: &Arc<Account>) -> Result<Value, String> {
        self.content.bookshelf_topping_get(acct).await
    }

    async fn act_msg_unread(&self, acct: &Arc<Account>) -> Result<Value, String> {
        self.content.msg_unread_count(acct).await
    }

    async fn act_msg_notifications(&self, acct: &Arc<Account>) -> Result<Value, String> {
        self.content.msg_notifications(acct).await
    }

    async fn act_msg_interactions(&self, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let offset = pi64(params, "offset", 0).max(0) as usize;
        let count = opt_usize(params, "count");
        self.content.msg_interactions(acct, offset, count).await
    }

    async fn act_comments(&self, sid: &str, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let id = pstr(params, "id");
        let vid = pstr(params, "vid");
        let mut res = if vid.is_empty() {
            // 整剧剧评：按 seriesReviewsMode / 单次 mode 覆盖走官网公开接口或 App 签名接口。
            let (offset, count) = review_page_params(params);
            let mode_raw = pstr(params, "mode");
            let mode_str = if mode_raw.is_empty() {
                pstr(params, "source")
            } else {
                mode_raw
            };
            let mode = SeriesReviewsMode::parse_str(&mode_str);
            self.content
                .series_reviews_with_mode(&cookie_of(&acct.user), &id, offset, count, mode)
                .await?
        } else {
            let cursor = pstr(params, "cursor");
            self.content
                .comments(&cookie_of(&acct.user), &id, &vid, &cursor)
                .await?
        };
        let mine = self
            .my_comment_ids
            .lock()
            .unwrap()
            .get(sid)
            .cloned()
            .unwrap_or_default();
        if !mine.is_empty() {
            if let Some(items) = res["items"].as_array_mut() {
                for item in items.iter_mut() {
                    if mine.contains(item["id"].as_str().unwrap_or("")) {
                        item["isMine"] = Value::Bool(true);
                    }
                }
            }
        }
        Ok(res)
    }

    async fn act_comment_send(&self, sid: &str, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let images: Vec<Value> = params["images"].as_array().cloned().unwrap_or_default();
        let emoji_scene = params["emojiScene"].as_i64().unwrap_or(0);
        let res = self
            .content
            .comment_add_ext(
                &cookie_of(&acct.user),
                &pstr(params, "id"),
                &pstr(params, "vid"),
                &pstr(params, "text"),
                &images,
                emoji_scene,
                None,
            )
            .await?;
        let id = res["id"].as_str().unwrap_or("").to_string();
        if !id.is_empty() {
            self.my_comment_ids
                .lock()
                .unwrap()
                .entry(sid.to_string())
                .or_default()
                .insert(id);
        }
        Ok(res)
    }

    async fn act_comment_reply(&self, sid: &str, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let images: Vec<Value> = params["images"].as_array().cloned().unwrap_or_default();
        let emoji_scene = params["emojiScene"].as_i64().unwrap_or(0);
        let target = {
            let c = pstr(params, "commentId");
            if c.is_empty() { pstr(params, "id") } else { c }
        };
        let mut res = self.content
            .comment_reply_add(
                &cookie_of(&acct.user),
                &pstr(params, "seriesId"),
                &pstr(params, "vid"),
                &target,
                &pstr(params, "text"),
                &images,
                emoji_scene,
            )
            .await?;
        if res["user"].as_str().unwrap_or("").is_empty() || res["avatar"].as_str().unwrap_or("").is_empty() {
            if let Ok(prof) = acct.profile().await {
                if res["user"].as_str().unwrap_or("").is_empty() && !prof.name.is_empty() {
                    res["user"] = serde_json::json!(prof.name);
                }
                if res["avatar"].as_str().unwrap_or("").is_empty() && !prof.avatar.is_empty() {
                    res["avatar"] = serde_json::json!(prof.avatar);
                }
            }
        }
        let id = res["id"].as_str().unwrap_or("").to_string();
        if !id.is_empty() {
            self.my_comment_ids
                .lock()
                .unwrap()
                .entry(sid.to_string())
                .or_default()
                .insert(id);
        }
        Ok(res)
    }

    async fn act_comment_upload(&self, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let data = pstr(params, "data");
        if data.is_empty() {
            return Err("图片内容为空".into());
        }
        let bytes = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, data.as_bytes())
            .map_err(|_| "图片编码无效".to_string())?;
        let name = {
            let n = pstr(params, "name");
            if n.is_empty() { "comment.jpg".to_string() } else { n }
        };
        let mime = {
            let m = pstr(params, "mime");
            if m.is_empty() { "image/jpeg".to_string() } else { m }
        };
        self.content
            .upload_picture(&cookie_of(&acct.user), bytes, &name, &mime)
            .await
    }

    async fn act_comment_like(&self, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let comment_id = {
            let c = pstr(params, "commentId");
            if c.is_empty() { pstr(params, "id") } else { c }
        };
        let liked = opt_bool(params, "liked")
            .or_else(|| opt_bool(params, "like"))
            .unwrap_or(true);
        self.content
            .comment_like(&cookie_of(&acct.user), &comment_id, liked)
            .await
    }

    async fn act_comment_replies(&self, sid: &str, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let comment_id = {
            let c = pstr(params, "commentId");
            if c.is_empty() { pstr(params, "id") } else { c }
        };
        let vid = pstr(params, "vid");
        let mut res = if vid.is_empty() {
            // 整剧剧评回复：按 seriesReviewsMode / 单次 mode 覆盖走官网公开接口或 App 签名接口。
            let (offset, count) = review_page_params(params);
            let mode_raw = pstr(params, "mode");
            let mode_str = if mode_raw.is_empty() {
                pstr(params, "source")
            } else {
                mode_raw
            };
            let mode = SeriesReviewsMode::parse_str(&mode_str);
            self.content
                .series_review_replies_with_mode(
                    &cookie_of(&acct.user),
                    &pstr(params, "seriesId"),
                    &comment_id,
                    offset,
                    count,
                    &pstr(params, "cursor"),
                    mode,
                )
                .await?
        } else {
            self.content
                .comment_replies(
                    &cookie_of(&acct.user),
                    &pstr(params, "seriesId"),
                    &vid,
                    &comment_id,
                    &pstr(params, "cursor"),
                )
                .await?
        };
        let mine: std::collections::HashSet<String> = self
            .my_comment_ids
            .lock()
            .unwrap()
            .get(sid)
            .cloned()
            .unwrap_or_default();
        if !mine.is_empty() {
            if let Some(items) = res["items"].as_array_mut() {
                for item in items.iter_mut() {
                    if let Some(id) = item["id"].as_str() {
                        if mine.contains(id) {
                            item["isMine"] = serde_json::json!(true);
                        }
                    }
                }
            }
        }
        Ok(res)
    }

    async fn act_comment_delete(&self, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let comment_id = {
            let c = pstr(params, "commentId");
            if c.is_empty() { pstr(params, "id") } else { c }
        };
        let res = self
            .content
            .comment_del(&cookie_of(&acct.user), &comment_id)
            .await?;
        self.my_comment_ids
            .lock()
            .unwrap()
            .values_mut()
            .for_each(|set| { set.remove(&comment_id); });
        Ok(res)
    }

    async fn act_danmaku(
        &self,
        sid: &str,
        acct: &Arc<Account>,
        params: &Value,
    ) -> Result<Value, String> {
        let id = pstr(params, "id");
        let vid = {
            let v = pstr(params, "vid");
            if v.is_empty() { pstr(params, "ep") } else { v }
        };
        let start_ms = params["startMs"]
            .as_i64()
            .or_else(|| params["start_ms"].as_i64())
            .unwrap_or(0);
        let duration_ms = params["durationMs"]
            .as_i64()
            .or_else(|| params["duration_ms"].as_i64())
            .or_else(|| params["duration"].as_i64().map(|s| if s > 0 && s < 100_000 { s * 1000 } else { s }))
            .unwrap_or(0);
        let count = params["count"].as_i64().unwrap_or(90) as i32;
        let cursor = pstr(params, "cursor");
        let fetch_all = match params["all"].as_bool() {
            Some(v) => v,
            None => cursor.trim().is_empty(),
        };
        let cookie = cookie_of(&acct.user);
        let my_uid = if acct.user.logged_in() {
            acct.profile().await.map(|p| p.uid).unwrap_or_default()
        } else {
            String::new()
        };
        let owned_ids = self
            .my_danmaku_ids
            .lock()
            .unwrap()
            .get(sid)
            .cloned()
            .unwrap_or_default();
        let page = if fetch_all {
            self.content
                .danmaku_all(&cookie, &id, &vid, start_ms, duration_ms, &my_uid, &owned_ids)
                .await?
        } else {
            self.content
                .danmaku_page(&cookie, &id, &vid, start_ms, duration_ms, count, &cursor, &my_uid, &owned_ids)
                .await?
        };
        Ok(serde_json::to_value(page).unwrap())
    }

    async fn act_danmaku_send(
        &self,
        sid: &str,
        acct: &Arc<Account>,
        params: &Value,
    ) -> Result<Value, String> {
        let id = pstr(params, "id");
        let vid = {
            let v = pstr(params, "vid");
            if v.is_empty() { pstr(params, "ep") } else { v }
        };
        let text = pstr(params, "text");
        let offset_ms = params["offsetMs"]
            .as_i64()
            .or_else(|| params["offset_ms"].as_i64())
            .or_else(|| params["timeMs"].as_i64())
            .unwrap_or(0);
        let color = pstr(params, "color");
        let mode = pstr(params, "mode");
        let item = self
            .content
            .danmaku_send(&cookie_of(&acct.user), &id, &vid, &text, offset_ms, &color, &mode)
            .await?;
        if !item.id.is_empty() {
            self.my_danmaku_ids
                .lock()
                .unwrap()
                .entry(sid.to_string())
                .or_default()
                .insert(item.id.clone());
        }
        Ok(json!({ "ok": true, "item": item }))
    }

    async fn act_danmaku_like(
        &self,
        acct: &Arc<Account>,
        params: &Value,
    ) -> Result<Value, String> {
        let comment_id = {
            let c = pstr(params, "commentId");
            if c.is_empty() { pstr(params, "id") } else { c }
        };
        let liked = params["liked"].as_bool().unwrap_or(true);
        self.content
            .danmaku_like(&cookie_of(&acct.user), &comment_id, liked)
            .await
    }

    pub async fn fetch_image(&self, url: &str) -> Result<(String, Vec<u8>), String> {
        self.content.fetch_image(url).await
    }

    async fn act_play(&self, params: &Value) -> Result<Value, String> {
        let vid = pstr(params, "vid");
        let quality = pstr(params, "q");
        let fresh = params["fresh"].as_bool().unwrap_or(false);
        if fresh {
            if let Some(ref ms) = self.media_server {
                ms.invalidate_vid(&vid).await;
            }
        }
        let local_file = if self.isolate_sessions {
            None
        } else {
            self.downloader.get_local_path(&vid)
        };
        if !fresh {
            if let Some(ref path) = local_file {
                return Ok(json!({
                    "gears": [],
                    "definition": if quality.is_empty() { "本地" } else { quality.as_str() },
                    "width": 0,
                    "height": 0,
                    "mediaUrl": self.media_url(&vid, &quality),
                    "localFile": path,
                }));
            }
        }
        let gears = self.content.play(&vid, fresh).await?;
        let picked = crate::upstream::content::pick_gear(&gears, &quality, 1080);
        let active_def = picked
            .map(|g| g.definition.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| quality.clone());
        let width = picked.map(|g| g.width).unwrap_or(0);
        let height = picked.map(|g| g.height).unwrap_or(0);
        let media_url = self.media_url(&vid, &active_def);
        if params["prefetch"].as_bool() == Some(true) {
            if let Some(ref ms) = self.media_server {
                ms.prefetch(vid.clone(), active_def.clone(), self.rt.handle());
            }
        }
        Ok(json!({
            "gears": gears,
            "definition": active_def,
            "width": width,
            "height": height,
            "mediaUrl": media_url,
            "localFile": local_file,
        }))
    }

    async fn act_history_list(&self, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let limit = params["limit"].as_u64().unwrap_or(100) as usize;
        let items = if acct.user.logged_in() {
            acct.cloud_history(limit)
                .await
                .map_err(|e| format!("云端观看历史加载失败，请重试：{e}"))?
        } else {
            acct.local_history(limit)
        };
        Ok(json!({ "items": items }))
    }

    async fn act_history_delete(&self, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let series_id = pstr(params, "seriesId");
        acct.forget_local_history(&series_id);
        if acct.user.logged_in() {
            acct.delete_history(&series_id).await?;
        }
        Ok(json!({ "ok": true }))
    }

    async fn act_favorites_list(&self, acct: &Arc<Account>) -> Result<Value, String> {
        if !acct.user.logged_in() {
            return Ok(json!({ "items": [] }));
        }
        let items = acct.favorites().await?;
        Ok(json!({ "items": items }))
    }

    async fn act_favorite_set(&self, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        if !acct.user.logged_in() {
            return Err("请先登录后再收藏".into());
        }
        let series_id = pstr(params, "seriesId");
        let add = params["add"].as_bool().unwrap_or(true);
        acct.set_favorite(&series_id, add).await?;
        Ok(json!({ "ok": true }))
    }

    async fn act_reservations_list(&self, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        if !acct.user.logged_in() {
            return Ok(json!({ "items": [] }));
        }
        let online = params["online"].as_bool().unwrap_or(false);
        let items = acct.reservations(online).await?;
        Ok(json!({ "items": items }))
    }

    async fn act_reservation_set(&self, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        if !acct.user.logged_in() {
            return Err("请先登录后再预约".into());
        }
        let series_id = pstr(params, "seriesId");
        let add = params["add"].as_bool().unwrap_or(true);
        acct.set_reservation(&series_id, add).await?;
        Ok(json!({ "ok": true }))
    }

    async fn act_progress_report(&self, acct: &Arc<Account>, params: &Value) -> Result<Value, String> {
        let series_id = pstr(params, "seriesId");
        let vid = pstr(params, "vid");
        let index = params["index"].as_i64().unwrap_or(0) as i32;
        let pos = params["positionMs"]
            .as_i64()
            .or_else(|| params["pos"].as_i64())
            .unwrap_or(0) as i32;
        let title = pstr(params, "title");
        let cover = pstr(params, "cover");
        let episode_count = params["episodeCount"].as_i64().unwrap_or(0) as i32;
        match acct
            .report_progress(&series_id, &vid, index, pos, &title, &cover, episode_count, true)
            .await
        {
            Ok(()) => Ok(json!({ "ok": true })),
            Err(_) => Ok(json!({ "ok": true, "localOnly": true })),
        }
    }

    fn act_download_list(&self) -> Result<Value, String> {
        Ok(json!({ "items": self.downloader.list_slim() }))
    }

    fn act_download_summary(&self) -> Result<Value, String> {
        Ok(json!({ "active": self.downloader.active_count() }))
    }

    fn act_download_add(&self, params: &Value) -> Result<Value, String> {
        let req: AddDownloadRequest =
            serde_json::from_value(params.clone()).map_err(|e| format!("下载参数无效: {e}"))?;
        let task = self.downloader.add(req, self.rt.handle())?;
        Ok(serde_json::to_value(task).unwrap())
    }

    fn act_download_add_batch(&self, params: &Value) -> Result<Value, String> {
        let raw_items = params.get("items").cloned().unwrap_or_else(|| json!([]));
        let reqs: Vec<AddDownloadRequest> =
            serde_json::from_value(raw_items).map_err(|e| format!("批量下载参数无效: {e}"))?;
        let tasks = self.downloader.add_batch(reqs, self.rt.handle())?;
        Ok(json!({
            "count": tasks.len(),
            "items": tasks,
        }))
    }

    fn act_download_delete_batch(&self, params: &Value) -> Result<Value, String> {
        let raw_ids = params.get("ids").cloned().unwrap_or_else(|| json!([]));
        let ids: Vec<String> =
            serde_json::from_value(raw_ids).map_err(|e| format!("批量删除参数无效: {e}"))?;
        let remove_file = params["removeFile"].as_bool().unwrap_or(false);
        let deleted = self.downloader.delete_batch(&ids, remove_file, self.rt.handle())?;
        Ok(json!({
            "deleted": deleted,
            "items": self.downloader.list_slim(),
        }))
    }

    fn act_download_action(&self, params: &Value) -> Result<Value, String> {
        let req: DownloadActionRequest =
            serde_json::from_value(params.clone()).map_err(|e| format!("操作参数无效: {e}"))?;
        match req.action.as_str() {
            "pause" => self.downloader.pause(&req.id)?,
            "resume" | "retry" => self.downloader.resume(&req.id, self.rt.handle())?,
            "cancel" => self.downloader.cancel(&req.id)?,
            "delete" => self.downloader.delete(&req.id, req.remove_file)?,
            "pause_all" => self.downloader.pause_all()?,
            "resume_all" => self.downloader.resume_all(self.rt.handle())?,
            "clear_completed" => self.downloader.clear_completed()?,
            other => return Err(format!("不支持的下载操作: {other}")),
        }
        Ok(json!({ "items": self.downloader.list_slim() }))
    }

    fn act_download_settings_set(&self, params: &Value) -> Result<Value, String> {
        let next: DownloadSettings =
            serde_json::from_value(params.clone()).map_err(|e| format!("下载设置无效: {e}"))?;
        let saved = self.downloader.update_settings(next, self.rt.handle())?;
        Ok(serde_json::to_value(saved).unwrap())
    }

    fn act_download_local(&self, params: &Value) -> Result<Value, String> {
        let vid = pstr(params, "vid");
        Ok(json!({ "path": self.downloader.get_local_path(&vid) }))
    }

    fn act_download_open(&self, params: &Value) -> Result<Value, String> {
        let id = pstr(params, "id");
        self.downloader.open_location(&id)?;
        Ok(json!({ "ok": true }))
    }

    async fn act_download_merge(&self, params: &Value) -> Result<Value, String> {
        let series_id = {
            let s = pstr(params, "seriesId");
            if s.is_empty() { pstr(params, "id") } else { s }
        };
        let output_name = pstr(params, "outputName");
        let downloader = self.downloader.clone();
        tokio::task::spawn_blocking(move || {
            downloader.merge_series(
                &series_id,
                if output_name.is_empty() { None } else { Some(output_name.as_str()) },
            )
        })
        .await
        .map_err(|e| format!("合并线程执行异常: {e}"))?
    }

    async fn act_share_resolve(&self, params: &Value) -> Result<Value, String> {
        let raw = {
            let q = pstr(params, "q");
            if !q.is_empty() {
                q
            } else {
                let u = pstr(params, "url");
                if !u.is_empty() { u } else { pstr(params, "text") }
            }
        };
        self.content.resolve_share(&raw).await
    }

    async fn act_dns_probe(&self, params: &Value) -> Result<Value, String> {
        let host = {
            let h = pstr(params, "host");
            if h.is_empty() {
                crate::upstream::device::CONTENT_HOST.to_string()
            } else {
                h
            }
        };
        crate::fast_dns::probe_host(&host).await
    }

    fn act_dns_config(&self, params: &Value) -> Result<Value, String> {
        let mode = pstr(params, "mode");
        if !mode.is_empty() {
            crate::fast_dns::set_mode(&mode);
        }
        if params.get("clearCache").and_then(|v| v.as_bool()).unwrap_or(false) {
            crate::fast_dns::clear_cache();
        }
        Ok(json!({
            "mode": crate::fast_dns::get_mode(),
            "active": crate::fast_dns::is_active(),
        }))
    }
}

fn creator_hash_id(kind: &str, name: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in kind.as_bytes() {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash ^= b':' as u64;
    hash = hash.wrapping_mul(0x0100_0000_01b3);
    for &b in name.as_bytes() {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("c{:012x}", hash & 0xffff_ffff_ffff)
}

fn extract_book_name(raw: &str) -> &str {
    if let Some(start) = raw.find('《') {
        let rest = &raw[start + '《'.len_utf8()..];
        if let Some(end) = rest.find('》') {
            let inner = rest[..end].trim();
            if !inner.is_empty() {
                return inner;
            }
        }
    }
    raw.trim()
}

fn pstr(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .to_string()
}

fn pbool(v: &Value, key: &str) -> bool {
    opt_bool(v, key).unwrap_or(false)
}

fn opt_bool(v: &Value, key: &str) -> Option<bool> {
    match v.get(key)? {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => n.as_i64().map(|x| x != 0),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" => Some(true),
            "0" | "false" | "no" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn opt_i64(v: &Value, key: &str) -> Option<i64> {
    v.get(key).and_then(|x| {
        x.as_i64()
            .or_else(|| x.as_u64().and_then(|u| i64::try_from(u).ok()))
            .or_else(|| x.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
    })
}

fn opt_usize(v: &Value, key: &str) -> Option<usize> {
    opt_i64(v, key).and_then(|n| usize::try_from(n).ok())
}

fn pi64(v: &Value, key: &str, default: i64) -> i64 {
    v.get(key)
        .and_then(|x| {
            x.as_i64()
                .or_else(|| x.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
        })
        .unwrap_or(default)
}

/// 官网整剧剧评/回复的分页参数：`offset` 优先（数字或数字字符串），
/// 兼容旧客户端只传 `cursor`；`count` 归一化到 1..=30，默认 20。
fn review_page_params(v: &Value) -> (i32, i32) {
    let explicit_offset = v.get("offset").and_then(|x| {
        x.as_i64()
            .or_else(|| x.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
    });
    let offset = match explicit_offset {
        Some(n) => n.max(0),
        None => pstr(v, "cursor").parse::<i64>().unwrap_or(0).max(0),
    };
    let count = v["count"]
        .as_i64()
        .or_else(|| pstr(v, "count").parse::<i64>().ok())
        .unwrap_or(0);
    let count = if count <= 0 { 20 } else { count.min(30) } as i32;
    (offset.min(i32::MAX as i64) as i32, count)
}

/// 根据文件后缀推断 HTTP MIME 类型。
pub fn guess_mime(path: &str) -> &'static str {
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".html") || lower.ends_with(".htm") {
        "text/html; charset=utf-8"
    } else if lower.ends_with(".css") {
        "text/css; charset=utf-8"
    } else if lower.ends_with(".js") {
        "application/javascript; charset=utf-8"
    } else if lower.ends_with(".json") {
        "application/json; charset=utf-8"
    } else if lower.ends_with(".png") {
        "image/png"
    } else if lower.ends_with(".webp") {
        "image/webp"
    } else if lower.ends_with(".svg") {
        "image/svg+xml"
    } else if lower.ends_with(".ico") {
        "image/x-icon"
    } else if lower.ends_with(".mp4") {
        "video/mp4"
    } else {
        "application/octet-stream"
    }
}

#[cfg(test)]
mod review_page_tests {
    use super::*;

    #[test]
    fn offset_wins_over_cursor() {
        let p = json!({ "offset": 40, "cursor": "20", "count": 10 });
        assert_eq!(review_page_params(&p), (40, 10));
    }

    #[test]
    fn explicit_zero_offset_wins_over_stale_cursor() {
        let p = json!({ "offset": 0, "cursor": "20", "count": 10 });
        assert_eq!(review_page_params(&p), (0, 10));
        let p_str = json!({ "offset": "0", "cursor": "20" });
        assert_eq!(review_page_params(&p_str), (0, 20));
    }

    #[test]
    fn opt_bool_and_opt_int_handle_strings_and_false() {
        assert_eq!(opt_bool(&json!({"follow": false}), "follow"), Some(false));
        assert_eq!(opt_bool(&json!({"follow": "false"}), "follow"), Some(false));
        assert_eq!(opt_bool(&json!({"follow": 0}), "follow"), Some(false));
        assert_eq!(opt_bool(&json!({"follow": "true"}), "follow"), Some(true));
        assert_eq!(opt_bool(&json!({}), "follow"), None);
        assert_eq!(opt_usize(&json!({"limit": "15"}), "limit"), Some(15));
        assert_eq!(opt_i64(&json!({"score": "9"}), "score"), Some(9));
    }

    #[test]
    fn cursor_is_legacy_offset() {
        let p = json!({ "cursor": "20" });
        assert_eq!(review_page_params(&p), (20, 20));
    }

    #[test]
    fn string_numbers_and_clamp_are_normalized() {
        assert_eq!(review_page_params(&json!({ "offset": "30", "count": "0" })), (30, 20));
        assert_eq!(review_page_params(&json!({ "offset": "-5", "count": "99" })), (0, 30));
        assert_eq!(review_page_params(&json!({})), (0, 20));
    }
}
