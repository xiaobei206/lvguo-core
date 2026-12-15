//! 轻量级流式 CENC 解密与 Range 代理服务（边下边解边播）。
//!
//! 性能优化与低内存设计：
//! 1. **绝不整片缓存**：仅拉取 MP4 的 `moov` 索引盒与前 256 KiB 数据头（< 4 MiB 总缓存），
//!    构建只读 `CencIndex` 后立即响应前端/原生播放器；
//! 2. **零等待 Range 直通流式解密**：后续视频切片按客户端 `Range` 实时向上游按块拉流，
//!    每收到一块网络数据即用 AES-CTR 按偏移原地解密并立刻写出到播放器，支持瞬时首帧与零卡顿拖动；
//! 3. **并发请求合并**：同一剧集清晰度的并发首帧/预热共享同一 `watch` 信号，避免重复建索引。

use crate::cenc::CencIndex;
use crate::upstream::content::{pick_gear, Content, Gear};
use reqwest::Client;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{watch, Mutex};
use url::{form_urlencoded, Url};

#[derive(Clone, Default)]
struct HostHealth {
    ewma_ttfb_ms: Option<u64>,
    consecutive_fails: u32,
    cooldown_until: Option<Instant>,
}

type CdnHealthMap = HashMap<String, HostHealth>;

fn cdn_health_map() -> &'static StdMutex<CdnHealthMap> {
    static MAP: OnceLock<StdMutex<CdnHealthMap>> = OnceLock::new();
    MAP.get_or_init(|| StdMutex::new(HashMap::new()))
}

fn host_of_url(raw: &str) -> String {
    Url::parse(raw)
        .ok()
        .and_then(|u| u.host_str().map(|s| s.to_ascii_lowercase()))
        .unwrap_or_default()
}

fn sort_urls_by_health(urls: &[String]) -> Vec<String> {
    if urls.len() <= 1 {
        return urls.to_vec();
    }
    let now = Instant::now();
    let snap = cdn_health_map().lock().unwrap().clone();
    sort_urls_with_snapshot(urls, &snap, now)
}

fn sort_urls_with_snapshot(
    urls: &[String],
    snap: &HashMap<String, HostHealth>,
    now: Instant,
) -> Vec<String> {
    let mut ranked: Vec<(usize, &String, u8, u64)> = urls
        .iter()
        .enumerate()
        .map(|(idx, u)| {
            let host = host_of_url(u);
            if let Some(h) = snap.get(&host) {
                let in_cooldown = h.cooldown_until.map(|t| t > now).unwrap_or(false);
                let tier = if in_cooldown { 1 } else { 0 };
                let score = h.ewma_ttfb_ms.unwrap_or(u64::MAX / 2);
                (idx, u, tier, score)
            } else {
                (idx, u, 0, u64::MAX / 2)
            }
        })
        .collect();
    ranked.sort_by_key(|(idx, _, tier, score)| (*tier, *score, *idx));
    ranked.into_iter().map(|(_, u, _, _)| u.clone()).collect()
}

fn record_cdn_ok(url: &str, ttfb_ms: u64) {
    let host = host_of_url(url);
    if host.is_empty() {
        return;
    }
    let mut guard = cdn_health_map().lock().unwrap();
    let entry = guard.entry(host).or_default();
    entry.consecutive_fails = 0;
    entry.cooldown_until = None;
    entry.ewma_ttfb_ms = Some(match entry.ewma_ttfb_ms {
        Some(prev) => (prev * 3 + ttfb_ms.max(1)) / 4,
        None => ttfb_ms.max(1),
    });
}

fn record_cdn_fail(url: &str) {
    let host = host_of_url(url);
    if host.is_empty() {
        return;
    }
    let mut guard = cdn_health_map().lock().unwrap();
    let entry = guard.entry(host).or_default();
    entry.consecutive_fails = entry.consecutive_fails.saturating_add(1);
    let secs = if entry.consecutive_fails >= 3 { 180 } else { 60 };
    entry.cooldown_until = Some(Instant::now() + Duration::from_secs(secs));
}

/// 流式元数据缓存上限（仅保存轻量索引与 256 KiB 首片，不缓存整部视频）。
const MAX_META_ENTRIES: usize = 16;
const META_TTL: Duration = Duration::from_secs(90);
const HEAD_PREFETCH_BYTES: usize = 256 * 1024;
const MAX_MOOV_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone)]
pub struct StreamMeta {
    urls: Vec<String>,
    total_size: usize,
    index: Option<Arc<CencIndex>>,
    head_bytes: Vec<u8>,
    moov_slice: Option<(usize, Vec<u8>)>,
    resolved_at: Instant,
}

/// 本地流式媒体服务配置。
#[derive(Debug, Clone)]
pub struct MediaServerConfig {
    pub bind_addr: String,
    pub meta_ttl: Duration,
    pub max_meta_entries: usize,
    pub connect_timeout: Duration,
    pub chunk_timeout: Duration,
}

impl Default for MediaServerConfig {
    fn default() -> Self {
        Self {
            bind_addr: "127.0.0.1:0".to_string(),
            meta_ttl: META_TTL,
            max_meta_entries: MAX_META_ENTRIES,
            connect_timeout: Duration::from_secs(10),
            chunk_timeout: Duration::from_secs(25),
        }
    }
}

struct MetaCache {
    entries: HashMap<String, Arc<StreamMeta>>,
    order: VecDeque<String>,
    inflight: HashMap<String, watch::Sender<bool>>,
    ttl: Duration,
    max_entries: usize,
    chunk_timeout: Duration,
}

impl MetaCache {
    #[allow(dead_code)]
    fn new(ttl: Duration) -> Self {
        Self::new_with_limits(ttl, MAX_META_ENTRIES, Duration::from_secs(25))
    }

    fn new_with_limits(ttl: Duration, max_entries: usize, chunk_timeout: Duration) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            inflight: HashMap::new(),
            ttl,
            max_entries: max_entries.clamp(4, 128),
            chunk_timeout,
        }
    }

    fn update_policy(&mut self, ttl: Duration, max_entries: usize, chunk_timeout: Duration) {
        self.ttl = ttl;
        self.max_entries = max_entries.clamp(4, 128);
        self.chunk_timeout = chunk_timeout;
        while self.entries.len() > self.max_entries {
            if let Some(evict_key) = self.order.pop_front() {
                self.entries.remove(&evict_key);
            } else {
                break;
            }
        }
    }

    fn get(&mut self, key: &str) -> Option<Arc<StreamMeta>> {
        if let Some(item) = self.entries.get(key) {
            if item.resolved_at.elapsed() >= self.ttl {
                self.entries.remove(key);
                self.order.retain(|k| k != key);
                return None;
            }
            let meta = item.clone();
            self.order.retain(|k| k != key);
            self.order.push_back(key.to_string());
            return Some(meta);
        }
        None
    }

    fn put(&mut self, key: String, meta: Arc<StreamMeta>) {
        if self.entries.remove(&key).is_some() {
            self.order.retain(|k| k != &key);
        }
        while self.entries.len() >= self.max_entries {
            if let Some(evict_key) = self.order.pop_front() {
                self.entries.remove(&evict_key);
            } else {
                break;
            }
        }
        self.entries.insert(key.clone(), meta);
        self.order.push_back(key);
    }

    fn invalidate(&mut self, key: &str) {
        self.entries.remove(key);
        self.order.retain(|k| k != key);
    }

    fn invalidate_vid(&mut self, vid: &str) {
        let prefix = format!("{vid}|");
        self.entries.retain(|k, _| !k.starts_with(&prefix));
        self.order.retain(|k| !k.starts_with(&prefix));
    }
}

pub struct MediaServer {
    base_url: String,
    stop_tx: watch::Sender<bool>,
    revive_tx: watch::Sender<u64>,
    content: Arc<Content>,
    http: Client,
    stream_http: Client,
    cache: Arc<Mutex<MetaCache>>,
}

#[allow(dead_code)]
pub(crate) fn build_stream_client() -> Client {
    build_stream_client_with_timeout(Duration::from_secs(10))
}

pub(crate) fn build_stream_client_with_timeout(connect_timeout: Duration) -> Client {
    Client::builder()
        .dns_resolver(crate::fast_dns::resolver())
        .connect_timeout(connect_timeout)
        .tcp_keepalive(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .pool_max_idle_per_host(32)
        .build()
        .expect("stream reqwest client")
}

impl MediaServer {
    pub fn start(
        content: Arc<Content>,
        http: Client,
        rt: &tokio::runtime::Handle,
    ) -> Result<Arc<Self>, String> {
        Self::start_with_config(content, http, rt, MediaServerConfig::default())
    }

    pub fn start_with_ttl(
        content: Arc<Content>,
        http: Client,
        rt: &tokio::runtime::Handle,
        meta_ttl: Duration,
    ) -> Result<Arc<Self>, String> {
        Self::start_with_config(
            content,
            http,
            rt,
            MediaServerConfig {
                meta_ttl,
                ..Default::default()
            },
        )
    }

    pub fn start_with_config(
        content: Arc<Content>,
        http: Client,
        rt: &tokio::runtime::Handle,
        cfg: MediaServerConfig,
    ) -> Result<Arc<Self>, String> {
        let bind_addr = if cfg.bind_addr.trim().is_empty() {
            "127.0.0.1:0"
        } else {
            cfg.bind_addr.trim()
        };
        let std_listener = std::net::TcpListener::bind(bind_addr)
            .map_err(|e| format!("本地媒体服务绑定失败({bind_addr}): {e}"))?;
        std_listener
            .set_nonblocking(true)
            .map_err(|e| format!("本地媒体服务设置非阻塞失败: {e}"))?;
        let addr = std_listener
            .local_addr()
            .map_err(|e| format!("获取本地媒体端口失败: {e}"))?;

        let listener = rt
            .block_on(async move { TcpListener::from_std(std_listener) })
            .map_err(|e| format!("创建异步监听失败: {e}"))?;

        let (stop_tx, mut stop_rx) = watch::channel(false);
        let (revive_tx, mut revive_rx) = watch::channel(0u64);
        let cache = Arc::new(Mutex::new(MetaCache::new_with_limits(
            cfg.meta_ttl,
            cfg.max_meta_entries,
            cfg.chunk_timeout,
        )));
        let stream_http = build_stream_client_with_timeout(cfg.connect_timeout);

        let loop_content = content.clone();
        let loop_http = http.clone();
        let loop_stream_http = stream_http.clone();
        let loop_cache = cache.clone();
        let loop_stop_rx = stop_rx.clone();
        rt.spawn(async move {
            let mut listener = Some(listener);
            let mut fails: u32 = 0;
            loop {
                tokio::select! {
                    _ = revive_rx.changed() => {
                        let healthy = tokio::time::timeout(
                            Duration::from_millis(150),
                            TcpStream::connect(addr),
                        )
                        .await
                        .map(|r| r.is_ok())
                        .unwrap_or(false);
                        if !healthy || listener.is_none() {
                            rebind_listener(&mut listener, addr).await;
                        }
                        fails = 0;
                    }
                    _ = stop_rx.changed() => {
                        if *stop_rx.borrow() {
                            break;
                        }
                    }
                    accepted = async {
                        match listener.as_ref() {
                            Some(l) => l.accept().await,
                            None => std::future::pending().await,
                        }
                    } => {
                        match accepted {
                            Ok((stream, _)) => {
                                fails = 0;
                                let _ = stream.set_nodelay(true);
                                let content_c = loop_content.clone();
                                let http_c = loop_http.clone();
                                let stream_http_c = loop_stream_http.clone();
                                let cache_c = loop_cache.clone();
                                let stop_rx_c = loop_stop_rx.clone();
                                tokio::spawn(async move {
                                    let _ = handle_conn(stream, content_c, http_c, stream_http_c, cache_c, stop_rx_c).await;
                                });
                            }
                            Err(_) => {
                                fails += 1;
                                if fails >= 3 {
                                    rebind_listener(&mut listener, addr).await;
                                    fails = 0;
                                } else {
                                    tokio::time::sleep(std::time::Duration::from_millis(15)).await;
                                }
                            }
                        }
                    }
                }
            }
        });

        Ok(Arc::new(Self {
            base_url: format!("http://{addr}"),
            stop_tx,
            revive_tx,
            content,
            http,
            stream_http,
            cache,
        }))
    }

    /// 后台预热指定剧集的 256 KiB 首片与 CENC 索引，实现点击播放秒开。
    pub fn prefetch(&self, vid: String, quality: String, rt: &tokio::runtime::Handle) {
        if vid.trim().is_empty() {
            return;
        }
        let content = self.content.clone();
        let http = self.http.clone();
        let cache = self.cache.clone();
        rt.spawn(async move {
            let _ = get_or_resolve_meta(&vid, &quality, &content, &http, &cache).await;
        });
    }

    pub fn base_url(&self) -> String {
        self.base_url.clone()
    }

    pub fn update_policy(
        &self,
        ttl: Duration,
        max_entries: usize,
        chunk_timeout: Duration,
        rt: &tokio::runtime::Handle,
    ) {
        if let Ok(mut g) = self.cache.try_lock() {
            g.update_policy(ttl, max_entries, chunk_timeout);
        } else {
            let cache = self.cache.clone();
            rt.spawn(async move {
                cache.lock().await.update_policy(ttl, max_entries, chunk_timeout);
            });
        }
    }

    pub fn media_url(&self, vid: &str, quality: &str) -> String {
        if quality.trim().is_empty() {
            format!("{}/media/{vid}.mp4", self.base_url)
        } else {
            let encoded: String = form_urlencoded::Serializer::new(String::new())
                .append_pair("q", quality.trim())
                .finish();
            format!("{}/media/{vid}.mp4?{encoded}", self.base_url)
        }
    }

    pub fn shutdown(&self) {
        let _ = self.stop_tx.send(true);
    }

    /// 让本地媒体服务在原端口重新监听（解决移动端后台挂起后监听 socket 被系统回收问题）。
    pub fn revive(&self) {
        let next = self.revive_tx.borrow().wrapping_add(1);
        let _ = self.revive_tx.send(next);
    }

    /// 使指定视频的所有缓存元数据失效（强制下次重新获取播放地址）。
    pub async fn invalidate_vid(&self, vid: &str) {
        self.cache.lock().await.invalidate_vid(vid);
    }

    /// 按 HTTP Range 边下边解边播写出流数据（供主 HTTP 服务与 Android 媒体桥接共同复用）。
    pub async fn stream_range<W: AsyncWrite + Unpin>(
        &self,
        vid: &str,
        quality: &str,
        range_hdr: Option<&str>,
        is_head: bool,
        writer: &mut W,
    ) -> Result<(), String> {
        stream_media_range(
            vid,
            quality,
            range_hdr,
            is_head,
            &self.content,
            &self.http,
            &self.stream_http,
            &self.cache,
            self.stop_tx.subscribe(),
            writer,
        )
        .await
    }
}

async fn rebind_listener(slot: &mut Option<TcpListener>, addr: std::net::SocketAddr) {
    // 显式丢弃已失效的原监听句柄，否则同一端口无法重新 bind。
    *slot = None;
    for _ in 0..3 {
        if let Ok(std_l) = std::net::TcpListener::bind(addr) {
            if std_l.set_nonblocking(true).is_ok() {
                if let Ok(new_l) = TcpListener::from_std(std_l) {
                    *slot = Some(new_l);
                    return;
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn handle_conn(
    stream: TcpStream,
    content: Arc<Content>,
    http: Client,
    stream_http: Client,
    cache: Arc<Mutex<MetaCache>>,
    stop_rx: watch::Receiver<bool>,
) -> Result<(), String> {
    let (reader, mut writer) = stream.into_split();
    let mut buf_reader = BufReader::new(reader);

    let mut request_line = String::new();
    let n = buf_reader
        .read_line(&mut request_line)
        .await
        .map_err(|e| e.to_string())?;
    if n == 0 {
        return Ok(());
    }

    let mut range_header: Option<String> = None;
    loop {
        let mut line = String::new();
        let bytes = buf_reader
            .read_line(&mut line)
            .await
            .map_err(|e| e.to_string())?;
        if bytes == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("range") {
                range_header = Some(v.trim().to_string());
            }
        }
    }

    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() < 2 {
        write_simple_resp(&mut writer, 400, "Bad Request").await;
        return Ok(());
    }
    let method = parts[0];
    let target = parts[1];
    if method != "GET" && method != "HEAD" {
        write_simple_resp(&mut writer, 405, "Method Not Allowed").await;
        return Ok(());
    }

    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let Some(vid) = parse_media_vid(path) else {
        write_simple_resp(&mut writer, 404, "Not Found").await;
        return Ok(());
    };

    let mut q_pref = String::new();
    for (k, v) in form_urlencoded::parse(query.as_bytes()) {
        if k == "q" {
            q_pref = v.into_owned();
        }
    }

    crate::diagnostics::record("media_proxy", "media.http.request", "info",
        "本地媒体代理收到播放器请求", serde_json::json!({
            "videoId":vid,"method":method,"path":path,"quality":q_pref,
            "rangeHeader":range_header,"targetLength":target.len(),"queryKeyNames":form_urlencoded::parse(query.as_bytes()).map(|(k,_)|k.into_owned()).collect::<Vec<_>>()
        }));
    if let Err(err) = stream_media_range(
        &vid,
        &q_pref,
        range_header.as_deref(),
        method == "HEAD",
        &content,
        &http,
        &stream_http,
        &cache,
        stop_rx,
        &mut writer,
    )
    .await
    {
        crate::diagnostics::record("media_proxy", "media.http.error", "error",
            "本地媒体代理处理请求失败", serde_json::json!({"videoId":vid,"method":method,"path":path,"rangeHeader":range_header,"error":err}));
        write_simple_resp(&mut writer, 502, &err).await;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn stream_media_range<W: AsyncWrite + Unpin>(
    vid: &str,
    quality: &str,
    range_hdr: Option<&str>,
    is_head: bool,
    content: &Arc<Content>,
    http: &Client,
    stream_http: &Client,
    cache: &Arc<Mutex<MetaCache>>,
    mut stop_rx: watch::Receiver<bool>,
    writer: &mut W,
) -> Result<(), String> {
    let request_started = Instant::now();
    if *stop_rx.borrow() {
        crate::diagnostics::record("media_proxy", "media.range.cancelled", "debug",
            "媒体请求在开始前收到停止信号", serde_json::json!({"videoId":vid,"quality":quality,"isHead":is_head}));
        return Ok(());
    }
    let cache_key = format!("{vid}|{}", if quality.is_empty() { "auto" } else { quality });
    crate::diagnostics::record("media_proxy", "media.range.begin", "info",
        "开始处理本地媒体 Range 请求", serde_json::json!({"videoId":vid,"quality":quality,"rangeHeader":range_hdr,"isHead":is_head}));
    let mut meta = match get_or_resolve_meta(vid, quality, content, http, cache).await {
        Ok(v) => v,
        Err(e) => {
            crate::diagnostics::record("media_proxy", "media.range.meta_error", "error",
                "本地媒体代理无法取得媒体元数据", serde_json::json!({"videoId":vid,"quality":quality,"rangeHeader":range_hdr,"error":e,"elapsedMs":request_started.elapsed().as_millis()}));
            return Err(e);
        }
    };
    let total = meta.total_size;
    if total == 0 {
        crate::diagnostics::record("media_proxy", "media.range.zero_length", "error",
            "媒体元数据中的文件长度为 0", serde_json::json!({"videoId":vid,"quality":quality}));
        return Err("媒体长度为 0".into());
    }

    let (start, end, partial) = match range_hdr {
        Some(rng) => match parse_byte_range(rng, total) {
            Some((s, e)) => (s, e, true),
            None => {
                crate::diagnostics::record("media_proxy", "media.range.invalid", "error",
                    "播放器请求的 Range 超出媒体长度或格式非法", serde_json::json!({"videoId":vid,"rangeHeader":rng,"totalSize":total}));
                let hdr = format!(
                    "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total}\r\nConnection: close\r\n\r\n"
                );
                let _ = writer.write_all(hdr.as_bytes()).await;
                let _ = writer.flush().await;
                return Ok(());
            }
        },
        None => (0, total - 1, false),
    };

    let content_len = end - start + 1;
    let compute_upstream_start = |m: &StreamMeta| -> usize {
        let mut s = start;
        if s < m.head_bytes.len() {
            let head_end = end.min(m.head_bytes.len() - 1);
            s = head_end + 1;
        }
        if s <= end {
            if let Some((m_off, ref m_bytes)) = m.moov_slice {
                if s >= m_off && end < m_off + m_bytes.len() {
                    s = end + 1;
                }
            }
        }
        s
    };

    let upstream_start = compute_upstream_start(&meta);
    let has_mem_prefix = !is_head && upstream_start > start;
    crate::diagnostics::record("media_proxy", "media.range.plan", "info",
        "已计算 Range 响应的内存前缀与上游范围", serde_json::json!({
            "videoId":vid,"requestedRange":{"start":start,"end":end,"partial":partial,"length":content_len},
            "totalSize":total,"headBufferBytes":meta.head_bytes.len(),
            "moovSlice":meta.moov_slice.as_ref().map(|(off,b)|serde_json::json!({"offset":off,"length":b.len()})),
            "cencIndexPresent":meta.index.is_some(),"upstreamStart":upstream_start,
            "hasMemoryPrefix":has_mem_prefix,"isHead":is_head
        }));
    let mut upstream_resp: Option<reqwest::Response> = None;
    if !is_head && !has_mem_prefix && upstream_start <= end {
        match open_range_stream(&meta.urls, upstream_start, end, stream_http).await {
            Ok(resp) => {
                upstream_resp = Some(resp);
            }
            Err((_need_refresh, first_err)) => {
                cache.lock().await.invalidate(&cache_key);
                content.forget_play(vid);
                let fresh_meta =
                    get_or_resolve_meta(vid, quality, content, http, cache).await?;
                if fresh_meta.total_size != total {
                    return Err(first_err);
                }
                meta = fresh_meta;
                let retry_start = compute_upstream_start(&meta);
                if retry_start <= end {
                    upstream_resp = Some(
                        open_range_stream(&meta.urls, retry_start, end, stream_http)
                            .await
                            .map_err(|(_, msg)| msg)?,
                    );
                }
            }
        }
    }

    let hdr = if partial {
        format!(
            "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nContent-Type: video/mp4\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {content_len}\r\nConnection: close\r\n\r\n"
        )
    } else {
        format!(
            "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nContent-Type: video/mp4\r\nContent-Length: {content_len}\r\nConnection: close\r\n\r\n"
        )
    };
    writer
        .write_all(hdr.as_bytes())
        .await
        .map_err(|e| {
            crate::diagnostics::record("media_proxy", "media.range.response_header", "error",
                "向播放器写入本地媒体响应头失败", serde_json::json!({"videoId":vid,"error":e.to_string()}));
            e.to_string()
        })?;
    crate::diagnostics::record("media_proxy", "media.range.response_header", "info",
        "已向播放器发送媒体响应头", serde_json::json!({
            "videoId":vid,"status":if partial {206} else {200},"contentType":"video/mp4",
            "range":{"start":start,"end":end,"total":total},"contentLength":content_len,
            "isHead":is_head
        }));
    if is_head {
        let _ = writer.flush().await;
        crate::diagnostics::record("media_proxy", "media.range.head_complete", "info",
            "HEAD 请求处理完成", serde_json::json!({"videoId":vid,"elapsedMs":request_started.elapsed().as_millis()}));
        return Ok(());
    }

    // 1) 优先直接写出内存中已预解的头部切片（首帧零网络延迟）
    let mut cur = start;
    let mut delivered_bytes = 0usize;
    let mut upstream_chunk_count = 0usize;
    let mut upstream_bytes = 0usize;
    let mut transform_bytes = 0usize;
    if cur < meta.head_bytes.len() {
        let head_end = end.min(meta.head_bytes.len() - 1);
        let bytes = head_end - cur + 1;
        if let Err(e) = writer.write_all(&meta.head_bytes[cur..=head_end]).await {
            crate::diagnostics::record("media_proxy", "media.range.write_memory_head", "warn",
                "写出内存首片时客户端已断开或本地写入失败", serde_json::json!({"videoId":vid,"offset":cur,"length":bytes,"error":e.to_string()}));
            return Ok(());
        }
        delivered_bytes += bytes;
        cur = head_end + 1;
    }

    // 1.5) 若尾部 moov 索引已在内存中且覆盖请求范围，直接内存直出避免二次 CDN 往返
    if cur <= end {
        if let Some((m_off, ref m_bytes)) = meta.moov_slice {
            if cur >= m_off && end < m_off + m_bytes.len() {
                let bytes = end - cur + 1;
                if let Err(e) = writer.write_all(&m_bytes[cur - m_off..=end - m_off]).await {
                    crate::diagnostics::record("media_proxy", "media.range.write_moov", "warn",
                        "写出内存 moov 片段失败", serde_json::json!({"videoId":vid,"offset":cur,"length":bytes,"error":e.to_string()}));
                    return Ok(());
                }
                delivered_bytes += bytes;
                cur = end + 1;
            }
        }
    }
    if has_mem_prefix {
        let _ = writer.flush().await;
    }

    // 若刚刚先吐出了内存预解首片，此时再并发连接上游续拉后续字节，实现首帧零等待
    if has_mem_prefix && cur <= end {
        match open_range_stream(&meta.urls, cur, end, stream_http).await {
            Ok(resp) => {
                upstream_resp = Some(resp);
            }
            Err(_) => {
                cache.lock().await.invalidate(&cache_key);
                content.forget_play(vid);
                if let Ok(fresh_meta) =
                    get_or_resolve_meta(vid, quality, content, http, cache).await
                {
                    if fresh_meta.total_size == total {
                        meta = fresh_meta;
                        if let Ok(resp) =
                            open_range_stream(&meta.urls, cur, end, stream_http).await
                        {
                            upstream_resp = Some(resp);
                        }
                    }
                }
            }
        }
    }

    // 2) 剩余字节直接按上游 Range 分块拉流，边收边 AES-CTR 原地解密并吐给客户端；
    //    单块设置 25s 空闲超时，断流时自动从当前偏移断点续拉，避免长片源被客户端总超时硬截断。
    if cur <= end {
        let chunk_timeout = cache.lock().await.chunk_timeout;
        let mut current_resp = upstream_resp;
        let mut resume_retries: u8 = 0;
        let expected_end = end;
        let mut pending: Vec<u8> = Vec::new();
        while cur + pending.len() <= expected_end {
            let Some(mut resp) = current_resp.take() else {
                break;
            };
            let mut need_resume = false;
            loop {
                if *stop_rx.borrow() {
                    return Ok(());
                }
                let chunk_res = tokio::select! {
                    biased;
                    _ = stop_rx.changed() => {
                        if *stop_rx.borrow() {
                            return Ok(());
                        }
                        continue;
                    }
                    r = tokio::time::timeout(chunk_timeout, resp.chunk()) => r,
                };
                match chunk_res {
                    Ok(Ok(Some(chunk))) => {
                        upstream_chunk_count += 1;
                        upstream_bytes = upstream_bytes.saturating_add(chunk.len());
                        if cur + pending.len() > expected_end {
                            break;
                        }
                        let max_take = (expected_end - (cur + pending.len()) + 1).min(chunk.len());
                        if max_take == 0 {
                            break;
                        }
                        let mut buf = if pending.is_empty() {
                            chunk[..max_take].to_vec()
                        } else {
                            let mut merged = std::mem::take(&mut pending);
                            merged.extend_from_slice(&chunk[..max_take]);
                            merged
                        };
                        let more_coming = cur + buf.len() <= expected_end;
                        if more_coming {
                            if let Some(ref idx) = meta.index {
                                let split = idx.hevc_trailing_split(cur as i64, buf.len());
                                if split == buf.len() && buf.len() < 256 {
                                    pending = buf;
                                    continue;
                                }
                                if split > 0 && split < buf.len() {
                                    let keep = buf.len() - split;
                                    pending = buf.split_off(keep);
                                }
                            }
                        }
                        if let Some(ref idx) = meta.index {
                            let transform_len = buf.len();
                            if let Err(e) = idx.transform(&mut buf, cur as i64) {
                                crate::diagnostics::record("cenc", "cenc.range.transform", "error",
                                    "后续 Range 数据块 CENC 转换失败", serde_json::json!({"videoId":vid,"offset":cur,"length":transform_len,"error":e}));
                                return Ok(());
                            }
                            transform_bytes = transform_bytes.saturating_add(transform_len);
                        }
                        if let Err(e) = writer.write_all(&buf).await {
                            crate::diagnostics::record("media_proxy", "media.range.write_upstream", "warn",
                                "向播放器写出上游数据块失败", serde_json::json!({"videoId":vid,"offset":cur,"length":buf.len(),"error":e.to_string()}));
                            return Ok(());
                        }
                        delivered_bytes += buf.len();
                        cur += buf.len();
                        if cur + pending.len() > expected_end {
                            break;
                        }
                    }
                    Ok(Ok(None)) => {
                        if cur + pending.len() <= expected_end {
                            need_resume = true;
                        }
                        break;
                    }
                    Ok(Err(_)) | Err(_) => {
                        need_resume = true;
                        break;
                    }
                }
            }
            if !need_resume || cur + pending.len() > expected_end || resume_retries >= 2 {
                break;
            }
            resume_retries += 1;
            let resume_from = cur + pending.len();
            match open_range_stream(&meta.urls, resume_from, expected_end, stream_http).await {
                Ok(next_resp) => {
                    current_resp = Some(next_resp);
                }
                Err((true, _)) => {
                    cache.lock().await.invalidate(&cache_key);
                    content.forget_play(vid);
                    if let Ok(fresh_meta) =
                        get_or_resolve_meta(vid, quality, content, http, cache).await
                    {
                        if fresh_meta.total_size == total {
                            meta = fresh_meta;
                            if let Ok(next_resp) =
                                open_range_stream(&meta.urls, resume_from, expected_end, stream_http)
                                    .await
                            {
                                current_resp = Some(next_resp);
                            }
                        }
                    }
                }
                Err((false, _)) => break,
            }
        }
        if !pending.is_empty() {
            if let Some(ref idx) = meta.index {
                let pending_len = pending.len();
                if let Err(e) = idx.transform(&mut pending, cur as i64) {
                    crate::diagnostics::record("cenc", "cenc.range.pending_transform", "error",
                        "尾部待处理数据块 CENC 转换失败", serde_json::json!({"videoId":vid,"offset":cur,"length":pending_len,"error":e}));
                    return Ok(());
                }
                transform_bytes = transform_bytes.saturating_add(pending_len);
            }
            let pending_len = pending.len();
            if let Err(e) = writer.write_all(&pending).await {
                crate::diagnostics::record("media_proxy", "media.range.write_pending", "warn",
                    "向播放器写出尾部数据块失败", serde_json::json!({"videoId":vid,"offset":cur,"length":pending_len,"error":e.to_string()}));
                return Ok(());
            }
            delivered_bytes += pending_len;
        }
    }

    let _ = writer.flush().await;
    crate::diagnostics::record("media_proxy", "media.range.complete", "info",
        "本地媒体 Range 请求处理完成", serde_json::json!({
            "videoId":vid,"quality":quality,"rangeHeader":range_hdr,
            "responseRange":{"start":start,"end":end,"total":total,"expectedBytes":content_len},
            "deliveredBytes":delivered_bytes,"upstreamChunks":upstream_chunk_count,
            "upstreamBytes":upstream_bytes,"cencTransformBytes":transform_bytes,
            "cencIndexPresent":meta.index.is_some(),"hasMemoryPrefix":has_mem_prefix,
            "elapsedMs":request_started.elapsed().as_millis()
        }));
    Ok(())
}

async fn open_range_stream(
    urls: &[String],
    start: usize,
    end: usize,
    http: &Client,
) -> Result<reqwest::Response, (bool, String)> {
    let mut need_refresh = false;
    let mut last_err = String::from("上游请求失败");
    let range_val = format!("bytes={start}-{end}");
    let ordered = sort_urls_by_health(urls);
    for url in &ordered {
        let t0 = Instant::now();
        match tokio::time::timeout(
            Duration::from_secs(15),
            http.get(url).header("Range", &range_val).send(),
        )
        .await
        {
            Ok(Ok(resp)) => {
                let code = resp.status().as_u16();
                let headers = resp.headers();
                let content_length = headers.get(reqwest::header::CONTENT_LENGTH).and_then(|v|v.to_str().ok()).map(str::to_string);
                let content_range = headers.get(reqwest::header::CONTENT_RANGE).and_then(|v|v.to_str().ok()).map(str::to_string);
                let content_type = headers.get(reqwest::header::CONTENT_TYPE).and_then(|v|v.to_str().ok()).map(str::to_string);
                let accept_ranges = headers.get(reqwest::header::ACCEPT_RANGES).and_then(|v|v.to_str().ok()).map(str::to_string);
                let elapsed_ms = t0.elapsed().as_millis();
                crate::diagnostics::record("request", "media.upstream.range.response", if resp.status().is_success() {"info"} else {"warn"},
                    "上游媒体 Range 响应已接收", serde_json::json!({
                        "url":diagnostic_url_summary(url),"requestedRange":range_val,"httpStatus":code,
                        "contentLength":content_length,"contentRange":content_range,"contentType":content_type,
                        "acceptRanges":accept_ranges,"elapsedMs":elapsed_ms
                    }));
                if matches!(code, 401 | 403 | 410) {
                    need_refresh = true;
                    last_err = format!("上游返回 HTTP {code}");
                    crate::diagnostics::record("request", "media.upstream.range.refresh_required", "warn",
                        "上游要求刷新播放模型或 URL", serde_json::json!({"url":diagnostic_url_summary(url),"httpStatus":code,"requestedRange":range_val,"elapsedMs":elapsed_ms}));
                    continue;
                }
                if !resp.status().is_success() {
                    if code >= 500 { record_cdn_fail(url); }
                    last_err = format!("上游返回 HTTP {code}");
                    continue;
                }
                record_cdn_ok(url, elapsed_ms as u64);
                return Ok(resp);
            }
            Ok(Err(e)) => {
                record_cdn_fail(url);
                last_err = format!("请求媒体流失败: {e}");
                crate::diagnostics::record("request", "media.upstream.range.error", "warn",
                    "上游媒体 Range 请求失败", serde_json::json!({"url":diagnostic_url_summary(url),"requestedRange":range_val,"error":crate::upstream::content::diagnostic_error_text(&e.to_string()),"elapsedMs":t0.elapsed().as_millis()}));
            }
            Err(_) => {
                record_cdn_fail(url);
                last_err = "请求媒体流响应超时".to_string();
                crate::diagnostics::record("request", "media.upstream.range.timeout", "warn",
                    "上游媒体 Range 请求超时", serde_json::json!({"url":diagnostic_url_summary(url),"requestedRange":range_val,"timeoutMs":15000,"elapsedMs":t0.elapsed().as_millis()}));
            }
        }
    }
    Err((need_refresh, last_err))
}

fn parse_media_vid(path: &str) -> Option<String> {
    let rest = path.strip_prefix("/media/")?;
    let vid = rest.strip_suffix(".mp4").unwrap_or(rest);
    if vid.is_empty() || !vid.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(vid.to_string())
}

pub fn parse_byte_range(header: &str, total: usize) -> Option<(usize, usize)> {
    let spec = header.trim().strip_prefix("bytes=")?;
    let first = spec.split(',').next()?.trim();
    let (s_str, e_str) = first.split_once('-')?;
    if s_str.is_empty() {
        let suffix: usize = e_str.trim().parse().ok()?;
        if suffix == 0 || total == 0 {
            return None;
        }
        let start = total.saturating_sub(suffix);
        return Some((start, total - 1));
    }
    let start: usize = s_str.trim().parse().ok()?;
    if start >= total {
        return None;
    }
    let end = if e_str.trim().is_empty() {
        total - 1
    } else {
        e_str.trim().parse::<usize>().ok()?.min(total - 1)
    };
    if start > end {
        return None;
    }
    Some((start, end))
}

async fn write_simple_resp(writer: &mut tokio::net::tcp::OwnedWriteHalf, status: u16, msg: &str) {
    let reason = match status {
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Bad Gateway",
    };
    let body = msg.as_bytes();
    let hdr = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = writer.write_all(hdr.as_bytes()).await;
    let _ = writer.write_all(body).await;
    let _ = writer.flush().await;
}

async fn get_or_resolve_meta(
    vid: &str,
    quality: &str,
    content: &Arc<Content>,
    http: &Client,
    cache: &Arc<Mutex<MetaCache>>,
) -> Result<Arc<StreamMeta>, String> {
    let meta_started = Instant::now();
    let cache_key = format!("{vid}|{}", if quality.is_empty() { "auto" } else { quality });
    loop {
        let wait_rx = {
            let mut guard = cache.lock().await;
            if let Some(hit) = guard.get(&cache_key) {
                crate::diagnostics::record("cache", "media.meta_cache.hit", "debug",
                    "媒体流元数据命中缓存", serde_json::json!({"videoId":vid,"quality":quality,"totalSize":hit.total_size,"headBytes":hit.head_bytes.len(),"cencIndexPresent":hit.index.is_some(),"moovSlicePresent":hit.moov_slice.is_some()}));
                return Ok(hit);
            }
            if let Some(tx) = guard.inflight.get(&cache_key) {
                crate::diagnostics::record("cache", "media.meta_cache.wait", "debug",
                    "相同媒体元数据正在并发解析，当前请求等待共享结果", serde_json::json!({"videoId":vid,"quality":quality}));
                Some(tx.subscribe())
            } else {
                let (tx, _rx) = watch::channel(false);
                guard.inflight.insert(cache_key.clone(), tx);
                crate::diagnostics::record("cache", "media.meta_cache.miss", "debug",
                    "媒体流元数据缓存未命中，开始新解析", serde_json::json!({"videoId":vid,"quality":quality}));
                None
            }
        };
        if let Some(mut rx) = wait_rx {
            if !*rx.borrow_and_update() { let _ = rx.changed().await; }
            continue;
        }
        break;
    }

    let res = resolve_stream_meta(vid, quality, content, http).await;
    let mut guard = cache.lock().await;
    let tx = guard.inflight.remove(&cache_key);
    let out = match res {
        Ok(meta) => {
            crate::diagnostics::record("cache", "media.meta_cache.resolve_success", "debug",
                "媒体流元数据解析成功并进入缓存", serde_json::json!({"videoId":vid,"quality":quality,"totalSize":meta.total_size,"headBytes":meta.head_bytes.len(),"cencIndexPresent":meta.index.is_some(),"moovSlicePresent":meta.moov_slice.is_some(),"elapsedMs":meta_started.elapsed().as_millis()}));
            let arc = Arc::new(meta);
            guard.put(cache_key, arc.clone());
            Ok(arc)
        }
        Err(e) => {
            crate::diagnostics::record("cache", "media.meta_cache.resolve_error", "error",
                "媒体流元数据解析失败，未写入缓存", serde_json::json!({"videoId":vid,"quality":quality,"error":e,"elapsedMs":meta_started.elapsed().as_millis()}));
            Err(e)
        }
    };
    drop(guard);
    if let Some(tx) = tx {
        let _ = tx.send(true);
    }
    out
}

async fn fetch_range_bytes(
    urls: &[String],
    start: usize,
    end: usize,
    http: &Client,
) -> Result<(Vec<u8>, Option<usize>), (bool, String)> {
    let mut resp = open_range_stream(urls, start, end, http).await?;
    let total_size = resp
        .headers()
        .get("content-range")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.rsplit('/').next())
        .and_then(|s| s.trim().parse::<usize>().ok())
        .or_else(|| {
            if resp.status().as_u16() == 200 {
                resp.content_length().map(|n| n as usize)
            } else {
                None
            }
        });

    let mut out = Vec::with_capacity((end - start + 1).min(MAX_MOOV_BYTES));
    let mut limit = end - start + 1;
    while limit > 0 {
        match resp.chunk().await {
            Ok(Some(c)) => {
                let take = c.len().min(limit);
                out.extend_from_slice(&c[..take]);
                limit -= take;
                if c.len() > take {
                    break;
                }
            }
            Ok(None) => break,
            Err(e) => return Err((false, format!("读取媒体范围数据失败: {e}"))),
        }
    }
    Ok((out, total_size))
}

fn parse_top_box_header(buf: &[u8]) -> Option<(usize, [u8; 4], usize)> {
    if buf.len() < 8 {
        return None;
    }
    let size32 = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    let typ = [buf[4], buf[5], buf[6], buf[7]];
    if size32 == 1 {
        if buf.len() < 16 {
            return None;
        }
        let s64 = u64::from_be_bytes([
            buf[8], buf[9], buf[10], buf[11], buf[12], buf[13], buf[14], buf[15],
        ]) as usize;
        Some((s64, typ, 16))
    } else {
        Some((size32, typ, 8))
    }
}

async fn resolve_stream_meta(
    vid: &str,
    quality: &str,
    content: &Content,
    http: &Client,
) -> Result<StreamMeta, String> {
    crate::diagnostics::record("media_proxy", "media.resolve.begin", "info",
        "开始解析媒体流元数据", serde_json::json!({"videoId":vid,"qualityRequested":quality,"headPrefetchBytes":HEAD_PREFETCH_BYTES,"maxAttempts":2}));
    let mut fresh = false;
    for attempt in 0..2 {
        crate::diagnostics::record("media_proxy", "media.resolve.play_model", "debug",
            "调用播放模型线路", serde_json::json!({"videoId":vid,"attempt":attempt+1,"forceFresh":fresh}));
        let gears = match content.play(vid, fresh).await {
            Ok(v) => v,
            Err(e) => {
                crate::diagnostics::record("media_proxy", "media.resolve.play_model", "error",
                    "获取播放模型失败", serde_json::json!({"videoId":vid,"attempt":attempt+1,"error":e}));
                return Err(e);
            }
        };
        crate::diagnostics::record("media_proxy", "media.resolve.play_model", "info",
            "已取得播放清晰度候选", serde_json::json!({
                "videoId":vid,"attempt":attempt+1,"candidateCount":gears.len(),
                "candidates":gears.iter().map(|g| serde_json::json!({
                    "definition":g.definition,"codec":g.codec,"width":g.width,"height":g.height,
                    "size":g.size,"encrypted":g.encrypted,"hasSpadeA":!g.spade_a.is_empty(),
                    "spadeALength":g.spade_a.len(),"spadeASha256":crate::diagnostics::fingerprint_text(&g.spade_a),
                    "mainUrl":diagnostic_url_summary(&g.main_url),"backupUrl":diagnostic_url_summary(&g.backup_url),
                    "backupUrlCount":g.backup_urls.len()
                })).collect::<Vec<_>>()
            }));
        let gear = match pick_gear(&gears, quality, 1080).cloned() {
            Some(v) => v,
            None => {
                crate::diagnostics::record("media_proxy", "media.resolve.quality_select", "error",
                    "没有可用的清晰度候选", serde_json::json!({"videoId":vid,"qualityRequested":quality,"candidateCount":gears.len()}));
                return Err("暂无可用播放清晰度".to_string());
            }
        };
        crate::diagnostics::record("media_proxy", "media.resolve.quality_select", "info",
            "清晰度候选已选中", serde_json::json!({"videoId":vid,"requested":quality,"selected":gear.definition,"codec":gear.codec,"width":gear.width,"height":gear.height,"size":gear.size,"encrypted":gear.encrypted,"spadeALength":gear.spade_a.len()}));
        let urls = collect_gear_urls(&gear);
        if urls.is_empty() {
            crate::diagnostics::record("media_proxy", "media.resolve.url_select", "error",
                "所选清晰度没有播放 URL", serde_json::json!({"videoId":vid,"definition":gear.definition,"mainUrlPresent":!gear.main_url.is_empty(),"backupUrlPresent":!gear.backup_url.is_empty(),"backupUrlCount":gear.backup_urls.len()}));
            return Err("播放地址为空".into());
        }
        crate::diagnostics::record("media_proxy", "media.resolve.url_select", "info",
            "准备按候选顺序获取 MP4 首片", serde_json::json!({"videoId":vid,"urlCount":urls.len(),"urls":urls.iter().map(|u|diagnostic_url_summary(u)).collect::<Vec<_>>(),"rangeStart":0,"rangeEnd":HEAD_PREFETCH_BYTES-1}));

        let started = Instant::now();
        let (mut head_bytes, maybe_total) =
            match fetch_range_bytes(&urls, 0, HEAD_PREFETCH_BYTES - 1, http).await {
                Ok(v) => v,
                Err((true, reason)) if attempt == 0 => {
                    crate::diagnostics::record("media_proxy", "media.resolve.head_range", "warn",
                        "首片获取失败，准备强制刷新模型后重试", serde_json::json!({"videoId":vid,"attempt":attempt+1,"error":reason,"elapsedMs":started.elapsed().as_millis()}));
                    fresh = true;
                    continue;
                }
                Err((_, e)) => {
                    crate::diagnostics::record("media_proxy", "media.resolve.head_range", "error",
                        "首片 Range 请求失败", serde_json::json!({"videoId":vid,"attempt":attempt+1,"error":e,"elapsedMs":started.elapsed().as_millis()}));
                    return Err(e);
                }
            };
        crate::diagnostics::record("media_proxy", "media.resolve.head_range", "info",
            "首片 Range 请求成功", serde_json::json!({"videoId":vid,"attempt":attempt+1,"bytesReceived":head_bytes.len(),"reportedTotalBytes":maybe_total,"elapsedMs":started.elapsed().as_millis(),"headSha256":crate::diagnostics::fingerprint_bytes(&head_bytes)}));
        let total_size = maybe_total.unwrap_or(if gear.size > 0 {
            gear.size as usize
        } else {
            head_bytes.len()
        });
        if total_size == 0 || head_bytes.is_empty() {
            crate::diagnostics::record("media_proxy", "media.resolve.head_validate", "error",
                "首片或媒体长度为空", serde_json::json!({"videoId":vid,"totalSize":total_size,"headBytes":head_bytes.len()}));
            return Err("媒体数据为空".into());
        }

        crate::diagnostics::record("media_proxy", "media.resolve.head_validate", "info",
            "媒体首片长度检查通过", serde_json::json!({"videoId":vid,"totalSize":total_size,"headBytes":head_bytes.len(),"gearSize":gear.size,"encrypted":gear.encrypted,"spadeAPresent":!gear.spade_a.is_empty()}));

        if !gear.encrypted || gear.spade_a.is_empty() {
            crate::diagnostics::record("media_proxy", "media.resolve.unencrypted", "info",
                "当前播放源未被标记为加密，跳过 CENC 索引", serde_json::json!({"videoId":vid,"encryptedFlag":gear.encrypted,"spadeAPresent":!gear.spade_a.is_empty()}));
            return Ok(StreamMeta {
                urls,
                total_size,
                index: None,
                head_bytes,
                moov_slice: None,
                resolved_at: Instant::now(),
            });
        }

        // 查找加密 MP4 中的 moov 盒子并构建轻量 CENC 解密索引（不下载整部 mdat）
        let mut at = 0usize;
        let mut moov_pair: Option<(usize, Vec<u8>)> = None;
        for _ in 0..64 {
            if at + 8 > total_size {
                break;
            }
            let hdr_slice: Vec<u8> = if at + 16 <= head_bytes.len() {
                head_bytes[at..at + 16].to_vec()
            } else {
                let end = (at + 15).min(total_size - 1);
                fetch_range_bytes(&urls, at, end, http)
                    .await
                    .map_err(|(_, e)| e)?
                    .0
            };
            let Some((raw_size, typ, hdr_len)) = parse_top_box_header(&hdr_slice) else {
                crate::diagnostics::record("cenc", "cenc.mp4.box_header", "error",
                    "无法解析顶层 MP4 box 头", serde_json::json!({"videoId":vid,"offset":at,"headerBytes":hdr_slice.len(),"headerSha256":crate::diagnostics::fingerprint_bytes(&hdr_slice)}));
                break;
            };
            crate::diagnostics::record("cenc", "cenc.mp4.box_header", "debug",
                "识别到 MP4 顶层 box", serde_json::json!({"videoId":vid,"offset":at,"rawSize":raw_size,"boxType":String::from_utf8_lossy(&typ).to_string(),"headerLength":hdr_len}));
            let box_size = if raw_size == 0 {
                total_size - at
            } else {
                raw_size
            };
            if box_size < hdr_len || at + box_size > total_size {
                crate::diagnostics::record("cenc", "cenc.mp4.box_validate", "error",
                    "MP4 box 长度超出媒体范围", serde_json::json!({"videoId":vid,"offset":at,"boxSize":box_size,"headerLength":hdr_len,"totalSize":total_size}));
                return Err("视频索引结构损坏".into());
            }
            if &typ == b"moov" {
                crate::diagnostics::record("cenc", "cenc.mp4.moov_found", "info",
                    "已定位 moov 索引盒", serde_json::json!({"videoId":vid,"offset":at,"boxSize":box_size,"headerLength":hdr_len,"headBufferContainsWholeMoov":at+box_size<=head_bytes.len()}));
                if box_size > MAX_MOOV_BYTES {
                    crate::diagnostics::record("cenc", "cenc.mp4.moov_validate", "error",
                        "moov 超过核心允许的最大长度", serde_json::json!({"videoId":vid,"offset":at,"boxSize":box_size,"maxBytes":MAX_MOOV_BYTES}));
                    return Err("视频索引过大".into());
                }
                let moov_bytes = if at + box_size <= head_bytes.len() {
                    head_bytes[at..at + box_size].to_vec()
                } else {
                    fetch_range_bytes(&urls, at, at + box_size - 1, http)
                        .await
                        .map_err(|(_, e)| e)?
                        .0
                };
                moov_pair = Some((at, moov_bytes));
                break;
            }
            at += box_size;
        }

        let (moov_off, moov_bytes) = match moov_pair {
            Some(v) => v,
            None => {
                crate::diagnostics::record("cenc", "cenc.mp4.moov_find", "error",
                    "遍历 MP4 顶层 box 后没有找到 moov", serde_json::json!({"videoId":vid,"totalSize":total_size,"headBytes":head_bytes.len(),"scanLimit":64}));
                return Err("未找到加密视频索引 (moov)".to_string());
            }
        };
        crate::diagnostics::record("cenc", "cenc.mp4.moov_bytes", "info",
            "已取得完整 moov 字节", serde_json::json!({"videoId":vid,"offset":moov_off,"length":moov_bytes.len(),"sha256":crate::diagnostics::fingerprint_bytes(&moov_bytes),"headBytes":head_bytes.len(),"totalSize":total_size}));
        let (key, key_report) = crate::cenc::spade::spade_to_key_detailed(&gear.spade_a);
        let key = match key {
            Some(v) => v,
            None => {
                crate::diagnostics::record("protected_media", "cenc.key_material.reject", "error",
                    "spade_a 无法被当前核心解析，未进入 CENC 索引构建", serde_json::json!({"videoId":vid,"definition":gear.definition,"keyReport":key_report}));
                return Err("解析媒体密钥失败".to_string());
            }
        };
        let need_moov_slice = moov_off + moov_bytes.len() > head_bytes.len();
        let moov_len_before = moov_bytes.len();
        let (idx, mut moov_bytes) = match tokio::task::spawn_blocking(move || {
            let idx = CencIndex::new(&moov_bytes, moov_off as i64, &key)?;
            Ok::<_, String>((idx, moov_bytes))
        }).await {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => {
                crate::diagnostics::record("cenc", "cenc.index.build", "error",
                    "CENC 索引构建失败", serde_json::json!({"videoId":vid,"moovOffset":moov_off,"moovLength":moov_len_before,"error":e}));
                return Err(e);
            }
            Err(e) => {
                let msg = format!("索引构建线程异常: {e}");
                crate::diagnostics::record("cenc", "cenc.index.build", "error",
                    "CENC 索引构建线程异常", serde_json::json!({"videoId":vid,"error":msg}));
                return Err(msg);
            }
        };
        crate::diagnostics::record("cenc", "cenc.index.build", "info",
            "CENC 索引构建成功", serde_json::json!({"videoId":vid,"moovOffset":moov_off,"moovLength":moov_bytes.len(),"needSeparateMoovSlice":need_moov_slice}));
        let idx = Arc::new(idx);
        if let Err(e) = idx.transform(&mut head_bytes, 0) {
            crate::diagnostics::record("cenc", "cenc.first_chunk.transform", "error",
                "首片 CENC 转换失败", serde_json::json!({"videoId":vid,"headBytes":head_bytes.len(),"error":e}));
            return Err(e);
        }
        crate::diagnostics::record("cenc", "cenc.first_chunk.transform", "info",
            "首片 CENC 转换成功", serde_json::json!({"videoId":vid,"headBytes":head_bytes.len(),"headSha256AfterTransform":crate::diagnostics::fingerprint_bytes(&head_bytes)}));
        let moov_slice = if need_moov_slice {
            if let Err(e) = idx.transform(&mut moov_bytes, moov_off as i64) {
                crate::diagnostics::record("cenc", "cenc.moov.transform", "error",
                    "独立 moov 片段转换失败", serde_json::json!({"videoId":vid,"moovOffset":moov_off,"moovLength":moov_bytes.len(),"error":e}));
                return Err(e);
            }
            crate::diagnostics::record("cenc", "cenc.moov.transform", "info",
                "独立 moov 片段转换成功", serde_json::json!({"videoId":vid,"moovOffset":moov_off,"moovLength":moov_bytes.len(),"moovSha256AfterTransform":crate::diagnostics::fingerprint_bytes(&moov_bytes)}));
            Some((moov_off, moov_bytes))
        } else {
            None
        };
        crate::diagnostics::record("media_proxy", "media.resolve.success", "info",
            "加密媒体索引和首片已准备完成", serde_json::json!({"videoId":vid,"definition":gear.definition,"codec":gear.codec,"width":gear.width,"height":gear.height,"totalSize":total_size,"headBytes":head_bytes.len(),"indexBuilt":true,"moovSlicePrepared":need_moov_slice}));

        return Ok(StreamMeta {
            urls,
            total_size,
            index: Some(idx),
            head_bytes,
            moov_slice,
            resolved_at: Instant::now(),
        });
    }
    Err("解析媒体流失败".into())
}

fn diagnostic_url_summary(raw: &str) -> serde_json::Value {
    use serde_json::json;
    match Url::parse(raw) {
        Ok(u) => json!({
            "valid": true,
            "scheme": u.scheme(),
            "host": u.host_str().unwrap_or(""),
            "port": u.port(),
            "path": u.path(),
            "queryPresent": u.query().is_some(),
            "queryLength": u.query().map(str::len).unwrap_or(0),
            "queryKeys": u.query_pairs().map(|(k, _)| k.into_owned()).collect::<Vec<_>>()
        }),
        Err(e) => json!({
            "valid": false,
            "inputLength": raw.len(),
            "inputSha256": crate::diagnostics::fingerprint_text(raw),
            "parseError": e.to_string()
        })
    }
}

fn collect_gear_urls(g: &Gear) -> Vec<String> {
    let mut out = Vec::new();
    if !g.main_url.trim().is_empty() {
        out.push(g.main_url.clone());
    }
    if !g.backup_url.trim().is_empty() && !out.contains(&g.backup_url) {
        out.push(g.backup_url.clone());
    }
    for u in &g.backup_urls {
        if !u.trim().is_empty() && !out.contains(u) {
            out.push(u.clone());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_media_vid_and_range() {
        assert_eq!(parse_media_vid("/media/123456.mp4"), Some("123456".into()));
        assert_eq!(parse_media_vid("/media/bad.mp4"), None);
        assert_eq!(parse_media_vid("/other/123.mp4"), None);

        assert_eq!(parse_byte_range("bytes=0-99", 1000), Some((0, 99)));
        assert_eq!(parse_byte_range("bytes=500-", 1000), Some((500, 999)));
        assert_eq!(parse_byte_range("bytes=-200", 1000), Some((800, 999)));
        assert_eq!(parse_byte_range("bytes=1000-1005", 1000), None);
    }

    #[test]
    fn test_meta_cache_put_and_hit() {
        let mut cache = MetaCache::new(META_TTL);
        let meta = Arc::new(StreamMeta {
            urls: vec!["http://example.com/v.mp4".into()],
            total_size: 4096,
            index: None,
            head_bytes: vec![1, 2, 3, 4],
            moov_slice: None,
            resolved_at: Instant::now(),
        });
        cache.put("v1|1080p".into(), meta);
        assert_eq!(cache.get("v1|1080p").unwrap().head_bytes, &[1, 2, 3, 4]);
        assert!(cache.get("missing").is_none());
    }

    #[test]
    fn test_build_stream_client_constructs() {
        let _client = build_stream_client();
    }

    #[test]
    fn cdn_health_demotes_failed_host_and_prefers_faster_ttfb() {
        let now = Instant::now();
        let mut snap = HashMap::new();
        snap.insert(
            "cdn-bad.example.com".to_string(),
            HostHealth {
                ewma_ttfb_ms: Some(20),
                consecutive_fails: 1,
                cooldown_until: Some(now + Duration::from_secs(60)),
            },
        );
        snap.insert(
            "cdn-slow.example.com".to_string(),
            HostHealth {
                ewma_ttfb_ms: Some(260),
                consecutive_fails: 0,
                cooldown_until: None,
            },
        );
        snap.insert(
            "cdn-fast.example.com".to_string(),
            HostHealth {
                ewma_ttfb_ms: Some(45),
                consecutive_fails: 0,
                cooldown_until: None,
            },
        );
        let urls = vec![
            "https://cdn-bad.example.com/1.mp4".to_string(),
            "https://cdn-slow.example.com/1.mp4".to_string(),
            "https://cdn-fast.example.com/1.mp4".to_string(),
        ];
        let ordered = sort_urls_with_snapshot(&urls, &snap, now);
        assert_eq!(
            ordered,
            vec![
                "https://cdn-fast.example.com/1.mp4",
                "https://cdn-slow.example.com/1.mp4",
                "https://cdn-bad.example.com/1.mp4",
            ]
        );
    }
}
