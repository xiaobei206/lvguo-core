use crate::config::{
    default_device_profile, default_playback_config, CoreOptions, DeviceProfile, PlaybackConfig,
    SeriesReviewsMode, SuggestMode,
};
use crate::sign::passport::protocol_random;
use crate::sign::v5::PlaybackSigner;
use crate::sign::{encode_params, set_param, Params};
use crate::upstream::account::{check_ok, Account};
use crate::upstream::device::{
    build_http_client, do_request, first_str, img_url, is_digits, jnum, jstr, now_ms, nz,
    passport_tt_decrypt, passport_tt_encrypt, Device, DeviceStore, APP_HOST, CONTENT_HOST,
    CONTENT_HOST2,
};
use futures_util::future::join_all;
use rand::Rng;
use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, KeyIvInit};
use aes::Aes128;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use base64::Engine;
use flate2::write::GzEncoder;
use flate2::Compression;
use regex::Regex;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha512};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use uuid::Uuid;

type Aes128CbcDec = cbc::Decryptor<Aes128>;

pub const DEFAULT_CELL: &str = "7470092475068071998";
pub const BOARD_HOT: &str = "ranklist_hot_play_sc";
pub const BOARD_RECOMMEND: &str = "ranklist_hot_sc";
const FEED_CELL_ID: &str = "7294257141911650341";
const FEED_PLAN_ID: &str = "7294257258253254693";
const PATH_CELL_CHANGE: &str = "/reading/bookapi/bookmall/cell/change/v1/";
const PATH_BOOKMALL: &str = "/reading/bookapi/bookmall/tab/v1/";
const WEB_SEARCH_BASE: &str = "https://hongguoduanju.com";
/// 官网 PC 端整剧剧评公开接口：免登录、免签名，返回公开昵称/头像/评分。
const WEB_REVIEWS_PATH: &str = "/api/pc/comments";
const WEB_REVIEW_REPLIES_PATH: &str = "/api/pc/comment-replies";
const WEB_REVIEWS_PAGE_SIZE: i32 = 20;
/// 设备注册按机房分多个域名；某个机房拒发新设备时（返回 device_id=0）自动切换下一个。
const MINI_REEL_SINGLE_DEVICE_BASES: [&str; 3] = [
    "https://log5-applog-lq.fqnovel.com",
    "https://log5-applog-lf.fqnovel.com",
    "https://log5-applog-hl.fqnovel.com",
];

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Series {
    pub id: String,
    pub title: String,
    pub cover: String,
    pub episodes: i32,
    pub plays: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub intro: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub category: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub first_vid: String,
    #[serde(default, skip_serializing_if = "is_zero_i32")]
    pub rank: i32,
}

fn is_zero_i32(v: &i32) -> bool {
    *v == 0
}

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Episode {
    pub index: i32,
    pub title: String,
    pub vid: String,
    pub duration: i32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cover: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CastMember {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub role: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub avatar: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub encrypted_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub intro: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Detail {
    pub id: String,
    pub title: String,
    pub cover: String,
    pub intro: String,
    pub count: i32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub rating: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub heat: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tag: String,
    pub plays: i64,
    pub actors: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub author: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub author_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub original_book: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub book_id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cast: Vec<CastMember>,
    pub episodes: Vec<Episode>,
    #[serde(default)]
    pub multi_season: bool,
    #[serde(default)]
    pub season_index: i32,
    #[serde(default, skip_serializing_if = "String::is_empty", rename = "relatedAlbumId")]
    pub album_id: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Page {
    pub items: Vec<Series>,
    pub next: i32,
    pub more: bool,
    pub session: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FeedChannel {
    pub id: String,
    pub label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatOption {
    pub id: String,
    pub label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatGroup {
    pub name: String,
    pub items: Vec<CatOption>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatBoard {
    pub id: String,
    pub label: String,
    pub groups: Vec<CatGroup>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CategoryOptions {
    pub types: Vec<CatOption>,
    pub boards: Vec<CatBoard>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DanmakuItem {
    pub id: String,
    pub text: String,
    pub offset_ms: i64,
    #[serde(default)]
    pub likes: i64,
    #[serde(default)]
    pub plus_ones: i64,
    #[serde(default)]
    pub liked: bool,
    #[serde(default)]
    pub is_mine: bool,
    #[serde(default = "default_danmaku_color")]
    pub color: String,
    #[serde(default = "default_danmaku_mode")]
    pub mode: String,
    #[serde(default)]
    pub created_at: i64,
}

fn default_danmaku_color() -> String {
    "#FFFFFF".to_string()
}

fn default_danmaku_mode() -> String {
    "scroll".to_string()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DanmakuPage {
    pub items: Vec<DanmakuItem>,
    pub start_ms: i64,
    pub end_ms: i64,
    pub total: i64,
    pub has_more: bool,
    pub cursor: String,
    pub next_ms: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Season {
    pub id: String,
    pub title: String,
    pub cover: String,
    pub number: i32,
    pub episodes: i32,
    #[serde(default)]
    pub current: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BookInfo {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub short_name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub author: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cover: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub intro: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub read_count: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub word_count: i64,
    #[serde(default, skip_serializing_if = "is_zero_i32")]
    pub chapter_count: i32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub score: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub creation_status: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub status_text: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IpSeries {
    pub id: String,
    /// 官方系列/专辑 ID（详情 related_album_id）；单季作品为空。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub album_id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cover: String,
    #[serde(default, skip_serializing_if = "is_zero_i32")]
    pub episodes: i32,
    #[serde(default, skip_serializing_if = "is_zero_i32")]
    pub season_index: i32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub season_label: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tag: String,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub plays: i64,
    #[serde(default)]
    pub current: bool,
    #[serde(default)]
    pub upcoming: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub first_vid: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelatedWorks {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub requested_id: String,
    #[serde(default)]
    pub series: Vec<IpSeries>,
    #[serde(default)]
    pub total: i32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchResult {
    pub items: Vec<Series>,
    pub total: i32,
    pub more: bool,
    pub page: i32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SuggestResult {
    pub items: Vec<String>,
    pub series: Vec<Series>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Gear {
    pub definition: String,
    pub codec: String,
    pub width: i32,
    pub height: i32,
    pub size: i64,
    #[serde(skip)]
    pub main_url: String,
    #[serde(skip)]
    pub backup_url: String,
    #[serde(skip)]
    pub backup_urls: Vec<String>,
    #[serde(skip)]
    pub encrypted: bool,
    #[serde(skip)]
    pub spade_a: String,
}

impl Gear {
    pub fn short_side(&self) -> i32 {
        if self.width == 0 {
            self.height
        } else if self.height == 0 {
            self.width
        } else {
            self.width.min(self.height)
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct MiniReelDevice {
    device_id: String,
    install_id: String,
    cdid: String,
    #[allow(dead_code)]
    openudid: String,
    egdi: String,
    #[serde(default)]
    profile_version: String,
}

struct CacheItem {
    at: Instant,
    ttl: Duration,
    val: CacheVal,
}

#[derive(Clone)]
pub(super) enum CacheVal {
    Page(Page),
    Channels(Vec<FeedChannel>),
    Detail(Box<Detail>),
    Seasons(Vec<Season>),
    Gears(Vec<Gear>),
    Cast(Vec<CastMember>),
    Json(Value),
}

pub struct Content {
    pub http: Client,
    pub devices: Arc<DeviceStore>,
    cfg: PlaybackConfig,
    options: std::sync::RwLock<CoreOptions>,
    cache: Mutex<HashMap<String, CacheItem>>,
    selector: Mutex<Option<Value>>,
    playback_identity: tokio::sync::Mutex<Option<(MiniReelDevice, Instant)>>,
    last_route: Mutex<Option<(String, Instant)>>,
    suggest_cache: Mutex<HashMap<String, (Instant, SuggestResult)>>,
    web_suggest_cb: Mutex<(u32, Option<Instant>)>,
    danmaku_cache: Mutex<HashMap<String, (Instant, DanmakuPage)>>,
    danmaku_pool: tokio::sync::Mutex<Option<Vec<Device>>>,
}

impl Content {
    /// 创建内容通道实例；播放与接口路由直接采用 Core 内置基线配置，零外置配置依赖。
    pub fn new(http: Client, devices: Arc<DeviceStore>) -> Arc<Self> {
        Self::new_with_config_and_options(http, devices, default_playback_config(), CoreOptions::default())
    }

    pub fn new_with_config(http: Client, devices: Arc<DeviceStore>, cfg: PlaybackConfig) -> Arc<Self> {
        Self::new_with_config_and_options(http, devices, cfg, CoreOptions::default())
    }

    pub fn new_with_config_and_options(
        http: Client,
        devices: Arc<DeviceStore>,
        cfg: PlaybackConfig,
        options: CoreOptions,
    ) -> Arc<Self> {
        Arc::new(Self {
            http,
            devices,
            cfg,
            options: std::sync::RwLock::new(options),
            cache: Mutex::new(HashMap::new()),
            selector: Mutex::new(None),
            playback_identity: tokio::sync::Mutex::new(None),
            last_route: Mutex::new(None),
            suggest_cache: Mutex::new(HashMap::new()),
            web_suggest_cb: Mutex::new((0, None)),
            danmaku_cache: Mutex::new(HashMap::new()),
            danmaku_pool: tokio::sync::Mutex::new(None),
        })
    }

    pub fn forget_detail(&self, id: &str) {
        let mut g = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let album_id = match g.remove(&format!("detail:{id}")) {
            Some(CacheItem {
                val: CacheVal::Detail(d),
                ..
            }) if !d.album_id.is_empty() => Some(d.album_id),
            _ => None,
        };
        g.remove(&format!("seasons:{id}"));
        g.remove(&format!("seasons_quick:{id}"));
        if let Some(aid) = album_id {
            g.remove(&format!("seasons:{aid}"));
            g.remove(&format!("seasons_quick:{aid}"));
        }
    }

    pub(super) fn invalidate_cache_keys(&self, keys: &[String]) {
        if keys.is_empty() {
            return;
        }
        let mut g = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        for k in keys {
            g.remove(k);
        }
    }

    pub(super) fn invalidate_cache_prefixes(&self, prefixes: &[&str]) {
        if prefixes.is_empty() {
            return;
        }
        let mut g = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        g.retain(|k, _| !prefixes.iter().any(|p| k.starts_with(p)));
    }

    pub fn invalidate_danmaku(&self, ep_vid: Option<&str>) {
        self.invalidate_danmaku_cache(ep_vid);
    }

    pub fn forget_suggest(&self) {
        self.suggest_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    pub(super) fn get_cached(&self, key: &str) -> Option<CacheVal> {
        let mut g = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(it) = g.get(key) {
            if it.at.elapsed() <= it.ttl {
                return Some(it.val.clone());
            }
        }
        g.remove(key);
        None
    }

    pub(super) fn opts(&self) -> CoreOptions {
        self.options.read().map(|g| g.clone()).unwrap_or_default()
    }

    pub fn update_options(&self, next: CoreOptions) {
        let prev = match self.options.write() {
            Ok(mut g) => std::mem::replace(&mut *g, next.clone()),
            Err(_) => return,
        };
        let evict_reviews = prev.effective_series_reviews_base_url()
            != next.effective_series_reviews_base_url()
            || prev.effective_series_reviews_cache_ttl_secs()
                != next.effective_series_reviews_cache_ttl_secs();
        let evict_related = prev.effective_related_works_cache_ttl_secs()
            != next.effective_related_works_cache_ttl_secs();
        let evict_detail =
            prev.effective_detail_cache_ttl_secs() != next.effective_detail_cache_ttl_secs();
        let evict_feed =
            prev.effective_feed_cache_ttl_secs() != next.effective_feed_cache_ttl_secs();
        let evict_channels =
            prev.effective_channels_cache_ttl_secs() != next.effective_channels_cache_ttl_secs();
        let evict_discovery =
            prev.effective_discovery_cache_ttl_secs() != next.effective_discovery_cache_ttl_secs();
        let evict_celebrity =
            prev.effective_celebrity_cache_ttl_secs() != next.effective_celebrity_cache_ttl_secs();
        let evict_book_dir = prev.effective_book_directory_cache_ttl_secs()
            != next.effective_book_directory_cache_ttl_secs();
        if evict_reviews
            || evict_related
            || evict_detail
            || evict_feed
            || evict_channels
            || evict_discovery
            || evict_celebrity
            || evict_book_dir
        {
            let mut g = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            g.retain(|k, _| {
                if evict_reviews
                    && (k.starts_with("series_reviews:")
                        || k.starts_with("series_reviews_app:")
                        || k.starts_with("series_review_replies:")
                        || k.starts_with("series_reviews_web_empty:")
                        || k.starts_with("series_review_replies_web_empty:"))
                {
                    return false;
                }
                if evict_related
                    && (k.starts_with("related_works:") || k.starts_with("book_info:"))
                {
                    return false;
                }
                if evict_detail
                    && (k.starts_with("detail:")
                        || k.starts_with("celeb_list:")
                        || k.starts_with("celeb_home:")
                        || k.starts_with("celeb_works:")
                        || k.starts_with("seasons:")
                        || k.starts_with("seasons_quick:"))
                {
                    return false;
                }
                if evict_feed && k.starts_with("rank:") {
                    return false;
                }
                if evict_channels && k.starts_with("feedch:") {
                    return false;
                }
                if evict_discovery
                    && (k.starts_with("ext:search_")
                        || k.starts_with("ext:cat_daily_rank:")
                        || k.starts_with("ext:user_preferences:"))
                {
                    return false;
                }
                if evict_celebrity
                    && (k.starts_with("ext:celebrity_list:")
                        || k.starts_with("ext:user_profile:")
                        || k.starts_with("ext:user_basic_info:"))
                {
                    return false;
                }
                if evict_book_dir
                    && (k.starts_with("ext:book_dir:")
                        || k.starts_with("ext:book_multi_detail:")
                        || k.starts_with("ext:book_extra:")
                        || k.starts_with("ext:detail_rank:")
                        || k.starts_with("ext:video_rec_books:"))
                {
                    return false;
                }
                true
            });
        }
        if prev.effective_suggest_cache_ttl_secs() != next.effective_suggest_cache_ttl_secs()
            || prev.suggest_mode != next.suggest_mode
        {
            self.suggest_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
        }
        if prev.effective_danmaku_cache_ttl_secs() != next.effective_danmaku_cache_ttl_secs() {
            self.danmaku_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
        }
    }

    pub(super) fn put_cached(&self, key: String, val: CacheVal, ttl: Duration) {
        if ttl.is_zero() {
            return;
        }
        let mut g = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if g.len() > 1500 {
            g.retain(|_, v| v.at.elapsed() <= v.ttl);
            if g.len() > 1500 {
                g.clear();
            }
        }
        g.insert(
            key,
            CacheItem {
                at: Instant::now(),
                ttl,
                val,
            },
        );
    }

    pub fn forget_play(&self, vid: &str) {
        let suffix = format!("|{vid}");
        let mut g = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        g.retain(|k, _| !(k.starts_with("play|") && k.ends_with(&suffix)));
    }

    async fn call_raw(&self, cookie: &str, path: &str, body: Option<&Value>, extra: &[(String, String)]) -> Result<Value, String> {
        let mut last = None;
        let mut last_err = None;
        for attempt in 0..2 {
            let host = if attempt == 0 { CONTENT_HOST } else { CONTENT_HOST2 };
            let dev = self.devices.get().await?;
            let profile = &self.cfg.device_profile;
            let mut q = vec![
                ("aid".into(), "8662".into()), ("app_id".into(), "8662".into()),
                ("device_platform".into(), "android".into()), ("platform".into(), "android".into()),
                ("channel".into(), profile.channel.clone()),
                ("version_code".into(), profile.version_code.clone()), ("update_version_code".into(), profile.version_code.clone()),
                ("manifest_version_code".into(), profile.version_code.clone()), ("version_name".into(), profile.version_name.clone()),
                ("device_type".into(), profile.device_type.clone()), ("device_brand".into(), profile.device_brand.clone()),
                ("resolution".into(), profile.resolution.clone()), ("dpi".into(), profile.dpi.clone()),
                ("rom_version".into(), profile.rom_version.clone()),
                ("cdid".into(), dev.cdid), ("openudid".into(), dev.openudid),
                ("clientudid".into(), dev.clientudid), ("device_id".into(), dev.id), ("iid".into(), dev.iid),
                ("os".into(), "android".into()), ("os_version".into(), profile.os_version.clone()),
                ("os_api".into(), profile.os_api.clone()), ("language".into(), "zh".into()),
                ("ac".into(), "wifi".into()), ("ssmix".into(), "a".into()),
            ];
            for (k, v) in extra {
                set_param(&mut q, k, v);
            }
            let now = now_ms().to_string();
            set_param(&mut q, "_rticket", &now);
            let u = format!("https://{host}{path}?{}", encode_params(&q));
            let data = body.map(|b| serde_json::to_vec(b).unwrap_or_default());
            let method = if data.is_some() { "POST" } else { "GET" };
            let mut h = vec![
                ("User-Agent".into(), profile.ua.clone()),
                ("X-Xs-From-Web".into(), "0".into()),
                ("x-ss-req-ticket".into(), now),
                ("sdk-version".into(), "2".into()),
            ];
            if !cookie.is_empty() {
                h.push(("Cookie".into(), cookie.to_string()));
            }
            let stub_bytes = data.as_deref().unwrap_or(b"");
            h.push(("X-SS-STUB".into(), hex::encode_upper(crate::sign::md5_bytes(stub_bytes))));
            if data.is_some() {
                h.push(("Content-Type".into(), "application/json; charset=utf-8".into()));
            }
            match do_request(&self.http, method, &u, &h, data.as_deref()).await {
                Ok(r) => {
                    if let Ok(m) = r.json() {
                        if r.status < 500 && jnum(&m["code"]) as i64 != 101116 {
                            return Ok(m);
                        }
                        last = Some(m);
                    }
                }
                Err(e) => last_err = Some(e),
            }
        }
        if let Some(m) = last {
            Ok(m)
        } else {
            Err(last_err.unwrap_or_else(|| "网络请求未完成".into()))
        }
    }

    async fn call_dynamic_api(
        &self,
        cookie: &str,
        name: &str,
        extra_query: &[(String, String)],
        extra_body: Option<&Value>,
    ) -> Result<Value, String> {
        self.call_dynamic_api_ext(cookie, name, None, &[], extra_query, extra_body)
            .await
    }

    async fn call_dynamic_api_ext(
        &self,
        cookie: &str,
        name: &str,
        path_override: Option<&str>,
        extra_headers: &[(&str, &str)],
        extra_query: &[(String, String)],
        extra_body: Option<&Value>,
    ) -> Result<Value, String> {
        let dev = self.devices.get().await?;
        self.call_dynamic_api_with_device(
            &dev,
            cookie,
            name,
            path_override,
            extra_headers,
            extra_query,
            extra_body,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn call_dynamic_api_with_device(
        &self,
        dev: &Device,
        cookie: &str,
        name: &str,
        path_override: Option<&str>,
        extra_headers: &[(&str, &str)],
        extra_query: &[(String, String)],
        extra_body: Option<&Value>,
    ) -> Result<Value, String> {
        let cfg = self
            .cfg
            .apis
            .get(name)
            .ok_or_else(|| format!("未配置接口策略: {name}"))?;
        let mut method = cfg.method.trim().to_ascii_uppercase();
        if method.is_empty() {
            method = if extra_body.is_some() || cfg.body.is_some() {
                "POST".into()
            } else {
                "GET".into()
            };
        }
        let sign_mode = cfg.sign.trim().to_ascii_lowercase();
        let mut merged_q = extra_query.to_vec();
        for (k, v) in &cfg.query {
            set_param(&mut merged_q, k, v);
        }
        let merged_body = merge_json(cfg.body.as_ref(), extra_body);
        if sign_mode == "none" {
            return self
                .call_raw(cookie, &cfg.path, merged_body.as_ref(), &merged_q)
                .await;
        }

        let profile = &self.cfg.device_profile;
        let signer = PlaybackSigner::new(&dev.id, &profile.version_name)?;
        let raw = if method == "POST" {
            merged_body
                .as_ref()
                .map(|b| serde_json::to_vec(b).map_err(|e| e.to_string()))
                .transpose()?
        } else {
            None
        };

        let mut hosts = vec![cfg.host.clone()];
        if !cfg.backup_host.is_empty() && cfg.backup_host != cfg.host {
            hosts.push(cfg.backup_host.clone());
        }
        let mut last = None;
        let mut last_status = 0u16;
        let mut last_err = None;
        for host in hosts {
            let mut p = vec![
                ("device_platform".into(), "android".into()), ("os".into(), "android".into()),
                ("ssmix".into(), "a".into()), ("_rticket".into(), "0".into()),
                ("cdid".into(), dev.cdid.clone()), ("channel".into(), profile.channel.clone()),
                ("aid".into(), "8662".into()), ("app_name".into(), "novelread".into()),
                ("version_code".into(), profile.version_code.clone()), ("version_name".into(), profile.version_name.clone()),
                ("manifest_version_code".into(), profile.version_code.clone()), ("update_version_code".into(), profile.version_code.clone()),
                ("resolution".into(), profile.resolution.clone()), ("dpi".into(), profile.dpi.clone()),
                ("device_type".into(), profile.device_type.clone()), ("device_brand".into(), profile.device_brand.clone()),
                ("language".into(), "zh".into()), ("os_api".into(), profile.os_api.clone()), ("os_version".into(), profile.os_version.clone()),
                ("ac".into(), "wifi".into()), ("host_abi".into(), "arm64-v8a".into()),
                ("dragon_device_type".into(), "phone".into()), ("pv_player".into(), profile.version_code.clone()),
                ("compliance_status".into(), "0".into()), ("need_personal_recommend".into(), "1".into()),
                ("player_so_load".into(), "1".into()), ("is_android_pad_screen".into(), "0".into()),
                ("rom_version".into(), profile.rom_version.clone()),
                ("iid".into(), dev.iid.clone()), ("device_id".into(), dev.id.clone()),
            ];
            if !dev.egdi.is_empty() {
                set_param(&mut p, "klink_egdi", &dev.egdi);
            }
            for (k, v) in &merged_q {
                set_param(&mut p, k, v);
            }
            let req_path = path_override.unwrap_or(cfg.path.as_str());
            let endpoint = format!("https://{host}{req_path}");
            let signed = signer.sign_mobile_v5(&endpoint, &p, raw.as_deref(), now_ms(), None)?;
            let mut h = vec![
                ("User-Agent".into(), profile.ua.clone()),
                ("Accept".into(), "application/json".into()),
            ];
            for (k, v) in extra_headers {
                h.push(((*k).into(), (*v).into()));
            }
            for (k, v) in signed.headers {
                if raw.is_none()
                    && (k.eq_ignore_ascii_case("Content-Type") || k.eq_ignore_ascii_case("x-ss-stub"))
                {
                    continue;
                }
                h.push((k, v));
            }
            if !cookie.is_empty() {
                h.push(("Cookie".into(), cookie.to_string()));
            }
            match do_request(&self.http, &method, &signed.url, &h, raw.as_deref()).await {
                Ok(r) => {
                    last_status = r.status;
                    match r.json() {
                        Ok(m) => {
                            if r.status < 500 && jnum(&m["code"]) as i64 != 101116 {
                                return Ok(m);
                            }
                            last = Some(m);
                        }
                        Err(e) => {
                            last_err = Some(e);
                        },
                    }
                }
                Err(e) => {
                    last_err = Some(e);
                },
            }
        }
        if let Some(m) = last {
            return Ok(m);
        }
        if last_status == 200 {
            return Err("片源服务暂时拒绝了请求，请稍后再试".into());
        }
        Err(last_err.unwrap_or_else(|| "网络请求未完成".into()))
    }

    async fn page(
        &self,
        cookie: &str,
        typ: &str,
        board: &str,
        filter: &str,
        offset: i32,
        session: &str,
    ) -> Result<Page, String> {
        let sess = if session.is_empty() {
            Uuid::new_v4().to_string()
        } else {
            session.to_string()
        };
        let q = vec![
            ("cell_id".into(), DEFAULT_CELL.into()),
            ("tab_type".into(), "26".into()),
            ("client_req_type".into(), "2".into()),
            ("client_template".into(), "2".into()),
            ("screen_width_px".into(), "1350".into()),
            ("selected_items".into(), typ.into()),
            ("sub_selected_items".into(), board.into()),
            ("panel_selected_items".into(), filter.into()),
            ("offset".into(), offset.to_string()),
            ("session_uuid".into(), sess.clone()),
            ("session_id".into(), sess.clone()),
        ];
        let m = self.call_dynamic_api(cookie, "rank", &q, None).await?;
        let cell = &m["data"]["cell_view"];
        if jnum(&m["code"]) as i64 != 0 || !cell.is_object() {
            let msg = jstr(&m["message"]);
            return Err(if msg.is_empty() { "榜单加载失败".into() } else { msg });
        }
        let mut next = jnum(&cell["next_offset"]) as i32;
        if next == 0 {
            next = offset;
        }
        let more = cell["has_more"].as_bool() == Some(true) && next > offset;
        let out_sess = nz(jstr(&cell["session_id"]), sess);
        let mut items = Vec::new();
        let mut seen = HashSet::new();
        collect_series(&cell["cell_data"], &mut items, &mut seen);
        for (i, it) in items.iter_mut().enumerate() {
            it.rank = offset + (i as i32) + 1;
        }
        if cell["cell_selector"].is_object() {
            *self.selector.lock().unwrap() = Some(cell["cell_selector"].clone());
        }
        Ok(Page {
            items,
            next,
            more,
            session: out_sess,
        })
    }

    pub async fn rank(&self, cookie: &str, board: &str, offset: i32, session: &str) -> Result<Page, String> {
        let board = if board.is_empty() { BOARD_HOT } else { board };
        let cache_key = if offset == 0 {
            Some(format!("rank:{board}:0"))
        } else if offset > 0 && offset <= 30 && !session.is_empty() {
            Some(format!("rank:{board}:{offset}:{session}"))
        } else {
            None
        };
        if let Some(k) = &cache_key {
            if let Some(CacheVal::Page(p)) = self.get_cached(k) {
                return Ok(p);
            }
        }
        let p = self.page(cookie, "all", board, "", offset, session).await?;
        if !p.items.is_empty() {
            if let Some(k) = cache_key {
                self.put_cached(
                    k,
                    CacheVal::Page(p.clone()),
                    Duration::from_secs(self.opts().effective_feed_cache_ttl_secs()),
                );
            }
        }
        Ok(p)
    }

    pub async fn feed_channels(&self, acct: &Account) -> Vec<FeedChannel> {
        let key = format!("feedch:{}", if acct.user.logged_in() { "u" } else { "anon" });
        if let Some(CacheVal::Channels(v)) = self.get_cached(&key) {
            return v;
        }
        let mut out = vec![FeedChannel {
            id: "16".into(),
            label: "推荐".into(),
        }];
        let q = vec![
            ("bottom_tab_type".into(), "7".into()),
            ("landing_bottom_tab_type".into(), "7".into()),
            ("need_personal_recommend".into(), "1".into()),
            ("device_level".into(), "3".into()),
            ("screen_width_px".into(), "1078".into()),
            ("is_horizontal_screen".into(), "false".into()),
            ("tab_type".into(), "16".into()),
            ("offset".into(), "0".into()),
            ("session_id".into(), String::new()),
            ("client_req_type".into(), "1".into()),
        ];
        let Ok(m) = acct.signed(APP_HOST, PATH_BOOKMALL, &q, None).await else {
            return out;
        };
        let mut have = HashSet::new();
        if let Some(arr) = m["data"]["tab_item"].as_array() {
            for tv in arr {
                have.insert(jstr(&tv["tab_type"]));
            }
        }
        for (id, label) in [("36", "漫剧"), ("39", "真人剧")] {
            if have.contains(id) {
                out.push(FeedChannel {
                    id: id.into(),
                    label: label.into(),
                });
            }
        }
        self.put_cached(
            key,
            CacheVal::Channels(out.clone()),
            Duration::from_secs(self.opts().effective_channels_cache_ttl_secs()),
        );
        out
    }

    pub async fn for_you(
        &self,
        acct: &Account,
        channel: &str,
        offset: i32,
        cursor: &str,
        session: &str,
        filter_ids: &str,
    ) -> Result<(Page, String, String), String> {
        let ch = if matches!(channel, "16" | "36" | "39") {
            channel
        } else {
            "16"
        };
        let off = offset.max(0);
        let clean_filter_ids = sanitize_filter_ids(filter_ids, 60);
        let (mut cell, mut plan) = (FEED_CELL_ID.to_string(), FEED_PLAN_ID.to_string());
        if ch != "16" {
            cell.clear();
            plan.clear();
            if let Some((a, b)) = cursor.split_once('.') {
                if is_digits(a) && is_digits(b) {
                    cell = a.to_string();
                    plan = b.to_string();
                }
            }
        }

        if cell.is_empty() {
            let q = vec![
                ("bottom_tab_type".into(), "7".into()),
                ("landing_bottom_tab_type".into(), "7".into()),
                ("need_personal_recommend".into(), "1".into()),
                ("device_level".into(), "3".into()),
                ("screen_width_px".into(), "1078".into()),
                ("is_horizontal_screen".into(), "false".into()),
                ("disable_digg_stat".into(), "false".into()),
                ("auth_aweme".into(), "true".into()),
                ("auth_backward".into(), "true".into()),
                ("has_video_cache".into(), "false".into()),
                ("last_tab_type".into(), "0".into()),
                ("last_tab_index".into(), "0".into()),
                ("tab_index".into(), "0".into()),
                ("req_rank_category_id".into(), "0".into()),
                ("video_type_preferences_str".into(), "[]".into()),
                ("tab_type".into(), ch.into()),
                ("offset".into(), "0".into()),
                ("session_id".into(), String::new()),
                ("client_req_type".into(), "1".into()),
            ];
            let m = acct.signed(APP_HOST, PATH_BOOKMALL, &q, None).await?;
            if let Some(tabs) = m["data"]["tab_item"].as_array() {
                for t in tabs {
                    if jstr(&t["tab_type"]) != ch {
                        continue;
                    }
                    let sess = jstr(&t["session_id"]);
                    let mut items = Vec::new();
                    let mut seen = HashSet::new();
                    collect_series(&t["cell_data"], &mut items, &mut seen);
                    items.retain(|s| !s.cover.is_empty() && s.episodes > 0);
                    if let Some(cells) = t["cell_data"].as_array() {
                        for cl in cells {
                            let id = nz(jstr(&cl["cell_id_str"]), jstr(&cl["cell_id"]));
                            if id != "0" && is_digits(&id) {
                                cell = id;
                                break;
                            }
                        }
                    }
                    plan = jstr(&t["bookstore_id"]);
                    if cell.is_empty() || !is_digits(&plan) {
                        return Ok((
                            Page {
                                items,
                                next: 0,
                                more: false,
                                session: sess.clone(),
                            },
                            String::new(),
                            sess,
                        ));
                    }
                    return Ok((
                        Page {
                            items,
                            next: 0,
                            more: true,
                            session: sess.clone(),
                        },
                        format!("{cell}.{plan}"),
                        sess,
                    ));
                }
            }
            return Err("推荐加载失败".into());
        }

        let req_type = feed_client_req_type(off, session);
        let recent_impr_gid = feed_recent_impr_gid(&clean_filter_ids);
        let q = vec![
            ("bottom_tab_type".into(), "7".into()),
            ("client_req_type".into(), req_type.into()),
            ("client_template".into(), "7".into()),
            ("change_type".into(), "0".into()),
            ("category_id".into(), "0".into()),
            ("cell_sub_id".into(), "0".into()),
            ("limit".into(), "0".into()),
            ("need_personal_recommend".into(), "1".into()),
            ("video_type_preferences_str".into(), "[]".into()),
            ("cell_id".into(), cell.clone()),
            ("plan_id".into(), plan.clone()),
            ("tab_type".into(), ch.into()),
            ("offset".into(), off.to_string()),
            ("session_id".into(), session.into()),
            ("filter_ids".into(), clean_filter_ids.clone()),
            ("force_filter_ids".into(), clean_filter_ids.clone()),
            ("recent_impr_gid".into(), recent_impr_gid.into()),
        ];
        let m = acct.signed(APP_HOST, PATH_CELL_CHANGE, &q, None).await?;
        let d = &m["data"];
        let cv = &d["cell_view"];
        if jnum(&m["code"]) as i64 != 0 || !cv.is_object() {
            return Err("推荐加载失败".into());
        }
        let out_sess = nz(jstr(&d["session_id"]), session.to_string());
        let mut items = Vec::new();
        let mut seen = HashSet::new();
        collect_series(&cv["cell_data"], &mut items, &mut seen);
        items.retain(|s| !s.cover.is_empty() && s.episodes > 0);
        let next = jnum(&d["next_offset"]) as i32;
        let more = d["has_more"].as_bool() == Some(true)
            && next > off
            && (!items.is_empty() || !clean_filter_ids.is_empty());
        Ok((
            Page {
                items,
                next,
                more,
                session: out_sess.clone(),
            },
            format!("{cell}.{plan}"),
            out_sess,
        ))
    }

    pub async fn category_options(&self, cookie: &str, typ: &str) -> Result<CategoryOptions, String> {
        let typ = if typ.is_empty() { "all" } else { typ };
        let need_fetch = {
            let g = self.selector.lock().unwrap();
            g.as_ref().map(|s| !s["outer_row"].is_object()).unwrap_or(true)
        };
        if need_fetch {
            let _ = self.page(cookie, "all", BOARD_RECOMMEND, "", 0, "").await?;
        }
        let sel = self
            .selector
            .lock()
            .unwrap()
            .clone()
            .unwrap_or(Value::Null);
        let mut out = CategoryOptions {
            types: Vec::new(),
            boards: Vec::new(),
        };
        if let Some(items) = sel["outer_row"]["items"].as_array() {
            for item in items {
                let id = jstr(&item["selector_item_id"]);
                if !matches!(id.as_str(), "all" | "human" | "comic_series_rank" | "ai_playlet") {
                    continue;
                }
                out.types.push(CatOption {
                    id: id.clone(),
                    label: jstr(&item["show_name"]),
                });
                if id != typ {
                    continue;
                }
                if let Some(bs) = item["sub_cell_selector"]["outer_row"]["items"].as_array() {
                    for bo in bs {
                        let mut board = CatBoard {
                            id: jstr(&bo["selector_item_id"]),
                            label: jstr(&bo["show_name"]),
                            groups: Vec::new(),
                        };
                        if let Some(rows) = bo["panel_selector"]["inner_rows"].as_array() {
                            for go in rows {
                                let mut grp = CatGroup {
                                    name: jstr(&go["row_name"]),
                                    items: Vec::new(),
                                };
                                if let Some(opts) = go["items"].as_array() {
                                    for op in opts {
                                        let oid = jstr(&op["selector_item_id"]);
                                        if !oid.is_empty() {
                                            grp.items.push(CatOption {
                                                id: oid,
                                                label: jstr(&op["show_name"]),
                                            });
                                        }
                                    }
                                }
                                board.groups.push(grp);
                            }
                        }
                        out.boards.push(board);
                    }
                }
            }
        }
        Ok(out)
    }

    pub async fn category_page(
        &self,
        cookie: &str,
        typ: &str,
        board: &str,
        selected: &HashMap<String, String>,
        offset: i32,
        session: &str,
    ) -> Result<Page, String> {
        self.category_page_with_rounds(cookie, typ, board, selected, offset, session, None)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn category_page_with_rounds(
        &self,
        cookie: &str,
        typ: &str,
        board: &str,
        selected: &HashMap<String, String>,
        offset: i32,
        session: &str,
        max_rounds: Option<usize>,
    ) -> Result<Page, String> {
        let rounds = max_rounds
            .unwrap_or_else(|| self.opts().effective_category_max_rounds())
            .clamp(1, 8);
        let typ = if typ.is_empty() { "all" } else { typ };
        let opts = self.category_options(cookie, typ).await?;
        let cur = opts
            .boards
            .iter()
            .find(|b| b.id == board)
            .or_else(|| opts.boards.first())
            .ok_or_else(|| "分类暂不可用".to_string())?;
        let board_id = cur.id.clone();

        let mut conds: Vec<(String, String)> = Vec::new();
        for g in &cur.groups {
            if let Some(want) = selected.get(&g.name) {
                for it in &g.items {
                    if !want.is_empty() && &it.id == want {
                        conds.push((it.id.clone(), it.label.clone()));
                    }
                }
            }
        }
        let mut anchor = String::new();
        for (id, _) in &conds {
            anchor = id.clone();
        }
        for (id, _) in &conds {
            if id.starts_with("gender_") {
                anchor = id.clone();
            }
        }

        let mut out = Page {
            items: Vec::new(),
            next: offset,
            more: false,
            session: session.to_string(),
        };
        let mut seen = HashSet::new();
        for _ in 0..rounds {
            let part = match self
                .page(cookie, typ, &board_id, &anchor, out.next, &out.session)
                .await
            {
                Ok(p) => p,
                Err(e) => {
                    if !out.items.is_empty() {
                        break;
                    }
                    return Err(e);
                }
            };
            out.next = part.next;
            out.session = part.session;
            out.more = part.more;
            for s in part.items {
                let okm = conds.iter().all(|(id, label)| {
                    id.starts_with("gender_") || matches_category(&s.category, label)
                });
                if okm && seen.insert(s.id.clone()) {
                    out.items.push(s);
                }
            }
            if !out.more || out.items.len() >= 12 {
                break;
            }
        }
        Ok(out)
    }

    pub async fn detail(&self, cookie: &str, id: &str) -> Result<Detail, String> {
        if !is_digits(id) {
            return Err("剧集编号无效".into());
        }
        let cache_key = format!("detail:{id}");
        if let Some(CacheVal::Detail(d)) = self.get_cached(&cache_key) {
            return Ok(*d);
        }
        let body = serde_json::json!({ "series_id": id });
        let m = self
            .call_dynamic_api(cookie, "detail", &[], Some(&body))
            .await?;
        if jnum(&m["code"]) as i64 != 0 {
            return Err(nz(jstr(&m["message"]), "详情不可用".into()));
        }
        let data = &m["data"];
        let vd = if data["video_data"].is_object() {
            &data["video_data"]
        } else if data[id]["video_data"].is_object() {
            &data[id]["video_data"]
        } else if data["video_detail_data"][id]["video_data"].is_object() {
            &data["video_detail_data"][id]["video_data"]
        } else {
            return Err("详情节点为空".into());
        };

        let title = jstr(&vd["series_title"]);
        let mut intro = jstr(&vd["series_intro"]);
        if intro.is_empty() {
            intro = jstr(&m["data"]["album_data"]["intro"]);
        }
        let mut rating = String::new();
        if let Some(arr) = vd["secondary_infos"].as_array() {
            for s in arr {
                if jnum(&s["data_type"]) as i32 == 4 {
                    rating = jstr(&s["content"]);
                    break;
                }
            }
        }
        let mut heat = String::new();
        if let Some(arr) = vd["series_sub_title_list"].as_array() {
            for s in arr {
                let t = jstr(s);
                if let Some(rest) = t.strip_prefix("红果热度值") {
                    heat = rest.to_string();
                }
            }
        }
        let mut actors = Vec::new();
        let mut cast = Vec::new();
        let mut seen_cast = HashSet::new();
        {
            let mut push_member = |member: CastMember| {
                if actors.len() >= 12 {
                    return;
                }
                let key = if !member.id.is_empty() {
                    member.id.clone()
                } else {
                    member.name.clone()
                };
                if seen_cast.insert(key) {
                    actors.push(member.name.clone());
                    cast.push(member);
                }
            };
            for arr_val in [&vd["celebrities"], &vd["main_creator_users"], &data["main_creator_users"]] {
                if let Some(arr) = arr_val.as_array() {
                    for ce in arr {
                        if let Some(member) = parse_celebrity_obj(ce, "") {
                            push_member(member);
                        }
                    }
                }
            }
        }
        if cast.is_empty() {
            let actor_str = jstr(&vd["actor"]);
            if !actor_str.trim().is_empty() {
                for tok in actor_str.split([',', '，', '、', '/', ';', '；']) {
                    let name = tok.trim();
                    if !name.is_empty() && actors.len() < 12 && seen_cast.insert(name.to_string()) {
                        actors.push(name.to_string());
                        cast.push(CastMember {
                            name: name.to_string(),
                            role: "主演".to_string(),
                            ..Default::default()
                        });
                    }
                }
            }
        }
        let author = [
            jstr(&vd["record_info"]["original_book_record_info"]["author_name"]),
            jstr(&vd["author_nickname"]),
            jstr(&vd["author"]),
            jstr(&vd["author_name"]),
            jstr(&vd["record_info"]["original_book_record_info"]["author"]),
            jstr(&vd["record_info"]["author_name"]),
            jstr(&vd["record_info"]["author"]),
            jstr(&data["video_relate_book"]["book_info"]["author_name"]),
            jstr(&data["video_relate_book"]["book_info"]["author"]),
            jstr(&data["video_relate_book"]["author"]),
            jstr(&vd["video_relate_book"]["author"]),
        ]
        .into_iter()
        .find(|s| !s.is_empty())
        .unwrap_or_default();
        let author_id = [
            jstr(&vd["record_info"]["original_book_record_info"]["author_id"]),
            jstr(&vd["author_id"]),
            jstr(&data["video_relate_book"]["book_info"]["author_id"]),
            jstr(&data["video_relate_book"]["author_id"]),
        ]
        .into_iter()
        .find(|s| !s.is_empty())
        .unwrap_or_default();
        let original_book = [
            jstr(&vd["record_info"]["original_book_record_info"]["record_info"]),
            jstr(&vd["record_info"]["original_book_record_info"]["book_name"]),
            jstr(&data["video_relate_book"]["book_info"]["book_name"]),
            jstr(&data["video_relate_book"]["book_name"]),
            jstr(&vd["video_relate_book"]["book_name"]),
        ]
        .into_iter()
        .find(|s| !s.is_empty())
        .unwrap_or_default();
        let book_id = [
            jstr(&vd["related_novel_book_id"]),
            jstr(&data["video_relate_book"]["book_info"]["book_id"]),
            jstr(&vd["record_info"]["original_book_record_info"]["book_id"]),
            jstr(&data["video_relate_book"]["book_id"]),
            jstr(&vd["video_relate_book"]["book_id"]),
        ]
        .into_iter()
        .find(|s| !s.is_empty())
        .unwrap_or_default();
        // 官方书籍 ID 是纯数字；非数字值通常是上游生成的伪原著占位。
        let book_id = if is_digits(&book_id) {
            book_id
        } else {
            String::new()
        };
        let mut episodes = Vec::new();
        if let Some(arr) = vd["video_list"].as_array() {
            for (i, eo) in arr.iter().enumerate() {
                let vid = jstr(&eo["vid"]);
                if vid.is_empty() {
                    continue;
                }
                let mut idx = jnum(&eo["vid_index"]) as i32;
                if idx == 0 {
                    idx = (i + 1) as i32;
                }
                let ep_title = nz(jstr(&eo["title"]), format!("第{idx}集"));
                let ep_cov = img_url(&nz(jstr(&eo["episode_cover"]), jstr(&eo["cover"])));
                episodes.push(Episode {
                    index: idx,
                    title: ep_title,
                    vid,
                    duration: jnum(&eo["duration"]) as i32,
                    cover: ep_cov,
                });
            }
        }
        let album_id = jstr(&vd["related_album_id"]);
        let d = Detail {
            id: id.to_string(),
            title: title.clone(),
            cover: img_url(&jstr(&vd["series_cover"])),
            intro,
            count: jnum(&vd["episode_cnt"]) as i32,
            rating,
            heat,
            tag: jstr(&vd["video_tag_info"]["text"]),
            plays: jnum(&vd["series_play_cnt"]) as i64,
            actors,
            author,
            author_id,
            original_book,
            book_id,
            cast,
            episodes,
            multi_season: !album_id.is_empty(),
            season_index: season_number_from_vd(vd, &title),
            album_id,
        };
        self.put_cached(
            cache_key,
            CacheVal::Detail(Box::new(d.clone())),
            Duration::from_secs(self.opts().effective_detail_cache_ttl_secs()),
        );
        Ok(d)
    }

    pub async fn celebrity_list(&self, cookie: &str, series_id: &str) -> Result<Vec<CastMember>, String> {
        if !is_digits(series_id) {
            return Ok(Vec::new());
        }
        let cache_key = format!("celeb_list:{series_id}");
        if let Some(CacheVal::Cast(list)) = self.get_cached(&cache_key) {
            return Ok(list);
        }
        let q = vec![
            ("series_id".to_string(), series_id.to_string()),
            ("list_type".to_string(), "3".to_string()),
            ("offset".to_string(), "0".to_string()),
            ("count".to_string(), "30".to_string()),
        ];
        let m = self.call_dynamic_api(cookie, "celebrity_list", &q, None).await?;
        if jnum(&m["code"]) as i64 != 0 {
            return Err(nz(jstr(&m["message"]), "主创列表不可用".into()));
        }
        let data = &m["data"];
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut push_item = |ce: &Value, default_role: &str| {
            if let Some(member) = parse_celebrity_obj(ce, default_role) {
                let key = if !member.encrypted_id.is_empty() {
                    member.encrypted_id.clone()
                } else if !member.id.is_empty() {
                    member.id.clone()
                } else {
                    member.name.clone()
                };
                if seen.insert(key) {
                    out.push(member);
                }
            }
        };
        let mut push_arr = |arr: &Value, default_role: &str| {
            if let Some(items) = arr.as_array() {
                for ce in items {
                    if let Some(infos) = ce["ugc_user_infos"].as_array() {
                        let grp_role = jstr(&ce["group_type"]);
                        let role_hint = if grp_role.trim().is_empty() {
                            default_role.to_string()
                        } else {
                            grp_role
                        };
                        for u in infos {
                            push_item(u, &role_hint);
                        }
                    } else {
                        push_item(ce, default_role);
                    }
                }
            }
        };
        push_arr(&data["main_creator_user_list"], "");
        push_arr(&data["hot_celebrity_user_list"], "");
        push_arr(&data["hot_celebrity_list"], "");
        push_arr(&data["celebrities"], "");
        push_arr(&data["celebrity_list"], "");
        if let Some(map_obj) = data["celebrity_map_list"].as_object() {
            for (k, v) in map_obj {
                push_arr(v, k);
            }
        }
        self.put_cached(
            cache_key,
            CacheVal::Cast(out.clone()),
            Duration::from_secs(self.opts().effective_detail_cache_ttl_secs()),
        );
        Ok(out)
    }

    pub async fn celebrity_homepage(&self, cookie: &str, enc_id: &str) -> Result<Value, String> {
        let enc_id = enc_id.trim();
        if enc_id.is_empty() {
            return Err("创作者标识为空".into());
        }
        let cache_key = format!("celeb_home:{enc_id}");
        if let Some(CacheVal::Json(v)) = self.get_cached(&cache_key) {
            return Ok(v);
        }
        let q = vec![("encrypted_celebrity_id".to_string(), enc_id.to_string())];
        let m = self.call_dynamic_api(cookie, "celebrity_homepage", &q, None).await?;
        if jnum(&m["code"]) as i64 != 0 {
            return Err(nz(jstr(&m["message"]), "创作者主页不可用".into()));
        }
        let info = if m["data"]["celebrity_info"].is_object() {
            m["data"]["celebrity_info"].clone()
        } else {
            m["data"].clone()
        };
        self.put_cached(
            cache_key,
            CacheVal::Json(info.clone()),
            Duration::from_secs(self.opts().effective_detail_cache_ttl_secs()),
        );
        Ok(info)
    }

    pub async fn celebrity_works(
        &self,
        cookie: &str,
        enc_id: &str,
        offset: i64,
        count: i64,
    ) -> Result<SearchResult, String> {
        let enc_id = enc_id.trim();
        if enc_id.is_empty() {
            return Err("创作者标识为空".into());
        }
        let off = offset.max(0);
        let cnt = count.clamp(1, 50);
        let cache_key = format!("celeb_works:{enc_id}:{off}:{cnt}");
        if let Some(CacheVal::Json(v)) = self.get_cached(&cache_key) {
            if let Ok(sr) = serde_json::from_value::<SearchResult>(v) {
                return Ok(sr);
            }
        }
        let q = vec![
            ("encrypted_celebrity_ids".to_string(), enc_id.to_string()),
            ("offset".to_string(), off.to_string()),
            ("count".to_string(), cnt.to_string()),
            ("req_scene".to_string(), "0".to_string()),
        ];
        let m = self.call_dynamic_api(cookie, "celebrity_works", &q, None).await?;
        if jnum(&m["code"]) as i64 != 0 {
            return Err(nz(jstr(&m["message"]), "创作者作品不可用".into()));
        }
        let d = &m["data"];
        let mut items = Vec::new();
        let mut seen = HashSet::new();
        if d["video_list"].is_array() {
            collect_series(&d["video_list"], &mut items, &mut seen);
        } else {
            collect_series(d, &mut items, &mut seen);
        }
        let total = (jnum(&d["total_count"]) as i32).max(items.len() as i32);
        let has_more = d["has_more"].as_bool().unwrap_or(false)
            || (!items.is_empty() && (off + items.len() as i64) < total as i64);
        let page = ((off / cnt) + 1) as i32;
        let sr = SearchResult {
            items,
            total,
            more: has_more,
            page,
        };
        if let Ok(v) = serde_json::to_value(&sr) {
            self.put_cached(cache_key, CacheVal::Json(v), Duration::from_secs(300));
        }
        Ok(sr)
    }

    pub async fn seasons(&self, cookie: &str, series_id: &str, quick: bool) -> Result<Vec<Season>, String> {
        let cur = self.detail(cookie, series_id).await?;
        if !cur.multi_season || cur.album_id.is_empty() {
            return Ok(Vec::new());
        }
        if let Some(CacheVal::Seasons(list)) = self.get_cached(&format!("seasons:{}", cur.album_id)) {
            return Ok(mark_current_season(list, series_id));
        }
        if quick {
            if let Some(CacheVal::Seasons(list)) =
                self.get_cached(&format!("seasons_quick:{}", cur.album_id))
            {
                return Ok(mark_current_season(list, series_id));
            }
        }
        let q = vec![
            ("album_id".into(), cur.album_id.clone()),
            ("count".into(), "100".into()),
            ("offset".into(), "0".into()),
        ];
        let m = self.call_dynamic_api(cookie, "album_videos", &q, None).await?;
        let videos = m["data"]["video_data_list"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        if videos.is_empty() {
            return Ok(Vec::new());
        }

        if quick {
            let mut order: Vec<String> = Vec::new();
            let mut by_title: HashMap<String, (String, String, String, bool)> = HashMap::new();
            for v in &videos {
                let common = &v["common"];
                if !common.is_object() {
                    continue;
                }
                let id = jstr(&v["video_id"]);
                let title = jstr(&common["title"]).trim().to_string();
                if !is_digits(&id) || title.is_empty() {
                    continue;
                }
                let real = jnum(&common["duration"]) > 0.0;
                let cov = img_url(&jstr(&common["cover"]));
                let key = normalize_season_title(&title);
                if let Some(old) = by_title.get_mut(&key) {
                    if real && !old.3 {
                        *old = (id, title, cov, true);
                    }
                } else {
                    by_title.insert(key.clone(), (id, title, cov, real));
                    order.push(key);
                }
            }
            let expected = cur.season_index;
            let cur_pos = order
                .iter()
                .position(|k| by_title[k].0 == series_id)
                .map(|p| p as i32)
                .unwrap_or(-1);
            if expected == 0 || (cur_pos >= 0 && cur_pos + 1 == expected) {
                let mut out = Vec::new();
                for k in order {
                    let (id, title, cov, real) = &by_title[&k];
                    if !*real && !title.contains('季') {
                        continue;
                    }
                    let mut n = explicit_season_number(title);
                    if id == series_id && expected > 0 {
                        n = expected;
                    }
                    let eps = if id == series_id && !cur.episodes.is_empty() {
                        cur.episodes.len() as i32
                    } else if *real {
                        1
                    } else {
                        0
                    };
                    out.push(Season {
                        id: id.clone(),
                        title: title.clone(),
                        cover: cov.clone(),
                        number: n,
                        episodes: eps,
                        current: false,
                    });
                }
                if !out.iter().any(|s| s.number == 0) {
                    assign_season_numbers(&mut out);
                    out.sort_by_key(|s| s.number);
                    if out.len() <= 1 {
                        return Ok(Vec::new());
                    }
                    self.put_cached(
                        format!("seasons_quick:{}", cur.album_id),
                        CacheVal::Seasons(out.clone()),
                        Duration::from_secs(self.opts().effective_detail_cache_ttl_secs()),
                    );
                    return Ok(mark_current_season(out, series_id));
                }
            }
        }

        // Full batch fetch fallback
        let mut ids = Vec::new();
        let mut seen = HashSet::new();
        for v in &videos {
            let id = jstr(&v["video_id"]);
            if is_digits(&id) && seen.insert(id.clone()) {
                ids.push(id);
            }
        }
        if seen.insert(series_id.to_string()) {
            ids.push(series_id.to_string());
        }
        let mut out = Vec::new();
        for chunk in ids.chunks(21) {
            let body = serde_json::json!({ "series_id": chunk.join(",") });
            if let Ok(bm) = self
                .call_dynamic_api(cookie, "detail_batch", &[], Some(&body))
                .await
            {
                let mut data = &bm["data"];
                if data["video_detail_data"].is_object() {
                    data = &data["video_detail_data"];
                }
                if jnum(&bm["code"]) as i64 == 0 && data.is_object() {
                    for id in chunk {
                        let vd = &data[id]["video_data"];
                        if !vd.is_object() {
                            continue;
                        }
                        let rel = jstr(&vd["related_album_id"]);
                        if !rel.is_empty() && rel != cur.album_id {
                            continue;
                        }
                        let title = jstr(&vd["series_title"]);
                        out.push(Season {
                            id: id.clone(),
                            title: title.clone(),
                            cover: img_url(&jstr(&vd["series_cover"])),
                            number: season_number_from_vd(vd, &title),
                            episodes: jnum(&vd["episode_cnt"]) as i32,
                            current: false,
                        });
                    }
                }
            }
        }
        assign_season_numbers(&mut out);
        out.sort_by_key(|s| s.number);
        if out.len() <= 1 {
            return Ok(Vec::new());
        }
        self.put_cached(
            format!("seasons:{}", cur.album_id),
            CacheVal::Seasons(out.clone()),
            Duration::from_secs(self.opts().effective_detail_cache_ttl_secs()),
        );
        Ok(mark_current_season(out, series_id))
    }

    /// 整剧剧评（官网 PC 公开接口，免登录/免签名）。
    ///
    /// 官网 `/api/pc/comments?scope=series` 直接返回公开昵称、头像与 1-10 评分，
    /// 是目前唯一能稳定拿到“有用户名/头像”的整剧剧评来源；分页用 offset。
    pub async fn series_reviews(
        &self,
        series_id: &str,
        offset: i32,
        count: i32,
    ) -> Result<Value, String> {
        let id = series_id.trim();
        if !is_digits(id) {
            return Err("剧集编号无效".into());
        }
        let offset = offset.max(0);
        let count = if count <= 0 {
            WEB_REVIEWS_PAGE_SIZE
        } else {
            count.min(30)
        };
        let opts = self.opts();
        let ttl_secs = opts.effective_series_reviews_cache_ttl_secs();
        let base = opts.effective_series_reviews_base_url();
        let cache_key = format!("series_reviews:{base}:{id}:{offset}:{count}");
        if ttl_secs > 0 {
            if let Some(CacheVal::Json(v)) = self.get_cached(&cache_key) {
                return Ok(v);
            }
        }
        let url = format!("{base}{WEB_REVIEWS_PATH}");
        let offset_s = offset.to_string();
        let count_s = count.to_string();
        let resp = self
            .http
            .get(&url)
            .query(&[
                ("series_id", id),
                ("group_id", id),
                ("scope", "series"),
                ("offset", offset_s.as_str()),
                ("count", count_s.as_str()),
            ])
            .header(
                "User-Agent",
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/122.0.0.0 Safari/537.36",
            )
            .header("Accept", "application/json")
            .header("Accept-Language", "zh-CN,zh;q=0.9")
            .header("Referer", format!("{base}/"))
            .timeout(Duration::from_millis(opts.effective_series_reviews_timeout_ms()))
            .send()
            .await
            .map_err(|e| format!("剧评加载失败: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("剧评加载失败（HTTP {}）", resp.status().as_u16()));
        }
        let m: Value = resp
            .json()
            .await
            .map_err(|e| format!("剧评响应解析失败: {e}"))?;
        if !m["isSuccess"].as_bool().unwrap_or(false) {
            let reason = jstr(&m["reason"]);
            return Err(if reason.is_empty() {
                "剧评加载失败".into()
            } else {
                format!("剧评加载失败: {reason}")
            });
        }
        let d = &m["data"];
        let rows = d["items"].as_array().cloned().unwrap_or_default();
        let total = (jnum(&d["total_count"]) as i64).max(0);
        let items: Vec<Value> = rows.iter().filter_map(render_web_review).collect();
        let next_offset = offset.saturating_add(rows.len() as i32);
        let has_more = d["has_more"].as_bool().unwrap_or(false) && !items.is_empty();
        let out = serde_json::json!({
            "items": items,
            "cursor": next_offset.to_string(),
            "next_offset": next_offset,
            "has_more": has_more,
            "total": total,
            "source": "web",
        });
        self.put_cached(
            cache_key,
            CacheVal::Json(out.clone()),
            Duration::from_secs(ttl_secs),
        );
        Ok(out)
    }

    /// 整剧剧评（App 签名接口 `/reading/ugc/novel_comment/book/v1/`）。
    pub async fn series_reviews_app(
        &self,
        cookie: &str,
        series_id: &str,
        offset: i32,
        count: i32,
    ) -> Result<Value, String> {
        let id = series_id.trim();
        if !is_digits(id) {
            return Err("剧集编号无效".into());
        }
        let offset = offset.max(0);
        let count = if count <= 0 {
            WEB_REVIEWS_PAGE_SIZE
        } else {
            count.min(30)
        };
        let ttl_secs = self.opts().effective_series_reviews_cache_ttl_secs();
        let cache_key = format!("series_reviews_app:{id}:{offset}:{count}");
        if ttl_secs > 0 {
            if let Some(CacheVal::Json(v)) = self.get_cached(&cache_key) {
                return Ok(v);
            }
        }
        let q = vec![
            ("book_id".into(), id.to_string()),
            ("offset".into(), offset.to_string()),
            ("count".into(), count.to_string()),
            ("sort".into(), "0".into()),
            ("query_type".into(), "0".into()),
        ];
        let m = self
            .call_dynamic_api(cookie, "comments_book", &q, None)
            .await?;
        let code = jnum(&m["code"]) as i64;
        if code != 0 {
            let msg = jstr(&m["message"]);
            return Err(if msg.is_empty() {
                format!("App 剧评加载失败（code={code}）")
            } else {
                msg
            });
        }
        let d = &m["data"];
        let rows = d["comment"]
            .as_array()
            .or_else(|| d["comment_list"].as_array())
            .cloned()
            .unwrap_or_default();
        let total = (jnum(&d["comment_cnt"]) as i64).max(rows.len() as i64);
        let items: Vec<Value> = rows.iter().filter_map(render_app_book_review).collect();
        let next_offset = {
            let no = jnum(&d["next_offset"]) as i32;
            if no > offset {
                no
            } else {
                offset.saturating_add(rows.len() as i32)
            }
        };
        let has_more = d["has_more"].as_bool().unwrap_or(false) && !items.is_empty();
        let out = serde_json::json!({
            "items": items,
            "cursor": next_offset.to_string(),
            "next_offset": next_offset,
            "has_more": has_more,
            "total": total,
            "source": "app",
        });
        self.put_cached(
            cache_key,
            CacheVal::Json(out.clone()),
            Duration::from_secs(ttl_secs),
        );
        Ok(out)
    }

    /// 整剧剧评统一入口：按 `CoreOptions.series_reviews_mode` 或单次 `mode_override` 路由。
    pub async fn series_reviews_with_mode(
        &self,
        cookie: &str,
        series_id: &str,
        offset: i32,
        count: i32,
        mode_override: Option<SeriesReviewsMode>,
    ) -> Result<Value, String> {
        let mode = mode_override.unwrap_or(self.opts().series_reviews_mode);
        match mode {
            SeriesReviewsMode::Web => self.series_reviews(series_id, offset, count).await,
            SeriesReviewsMode::App => {
                self.series_reviews_app(cookie, series_id, offset, count)
                    .await
            }
            SeriesReviewsMode::Auto => {
                let sid_t = series_id.trim();
                let sticky_key = format!(
                    "series_reviews_web_empty:{}:{sid_t}",
                    self.opts().effective_series_reviews_base_url()
                );
                if offset > 0 && self.get_cached(&sticky_key).is_some() {
                    return self
                        .series_reviews_app(cookie, series_id, offset, count)
                        .await;
                }
                match self.series_reviews(series_id, offset, count).await {
                    Ok(v) if !v["items"].as_array().map(|a| a.is_empty()).unwrap_or(true) => {
                        if offset == 0 {
                            self.invalidate_cache_keys(&[sticky_key]);
                        }
                        Ok(v)
                    }
                    Ok(web_empty) if offset == 0 => match self
                        .series_reviews_app(cookie, series_id, offset, count)
                        .await
                    {
                        Ok(app_v)
                            if !app_v["items"].as_array().map(|a| a.is_empty()).unwrap_or(true) =>
                        {
                            let ttl = self.opts().effective_series_reviews_cache_ttl_secs().max(60);
                            self.put_cached(
                                sticky_key,
                                CacheVal::Json(Value::Bool(true)),
                                Duration::from_secs(ttl),
                            );
                            Ok(app_v)
                        }
                        _ => Ok(web_empty),
                    },
                    Ok(web_empty) => Ok(web_empty),
                    Err(web_err) => self
                        .series_reviews_app(cookie, series_id, offset, count)
                        .await
                        .map_err(|_| web_err),
                }
            }
        }
    }

    /// 整剧剧评回复（官网 PC 公开接口，免登录/免签名）。
    ///
    /// 与 `series_reviews` 使用同一套评论 ID；官网 `/api/pc/comment-replies`
    /// 返回公开昵称、头像与点赞数，分页用 offset。
    pub async fn series_review_replies(
        &self,
        comment_id: &str,
        offset: i32,
        count: i32,
    ) -> Result<Value, String> {
        let id = comment_id.trim();
        if !is_digits(id) {
            return Err("剧评编号无效".into());
        }
        let offset = offset.max(0);
        let count = if count <= 0 {
            WEB_REVIEWS_PAGE_SIZE
        } else {
            count.min(30)
        };
        let opts = self.opts();
        let ttl_secs = opts.effective_series_reviews_cache_ttl_secs();
        let base = opts.effective_series_reviews_base_url();
        let cache_key = format!("series_review_replies:{base}:{id}:{offset}:{count}");
        if ttl_secs > 0 {
            if let Some(CacheVal::Json(v)) = self.get_cached(&cache_key) {
                return Ok(v);
            }
        }
        let url = format!("{base}{WEB_REVIEW_REPLIES_PATH}");
        let offset_s = offset.to_string();
        let count_s = count.to_string();
        let resp = self
            .http
            .get(&url)
            .query(&[
                ("comment_id", id),
                ("scope", "series"),
                ("offset", offset_s.as_str()),
                ("count", count_s.as_str()),
            ])
            .header(
                "User-Agent",
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/122.0.0.0 Safari/537.36",
            )
            .header("Accept", "application/json")
            .header("Accept-Language", "zh-CN,zh;q=0.9")
            .header("Referer", format!("{base}/"))
            .timeout(Duration::from_millis(opts.effective_series_reviews_timeout_ms()))
            .send()
            .await
            .map_err(|e| format!("剧评回复加载失败: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("剧评回复加载失败（HTTP {}）", resp.status().as_u16()));
        }
        let m: Value = resp
            .json()
            .await
            .map_err(|e| format!("剧评回复响应解析失败: {e}"))?;
        if !m["isSuccess"].as_bool().unwrap_or(false) {
            let reason = jstr(&m["reason"]);
            return Err(if reason.is_empty() {
                "剧评回复加载失败".into()
            } else {
                format!("剧评回复加载失败: {reason}")
            });
        }
        let d = &m["data"];
        let rows = d["items"].as_array().cloned().unwrap_or_default();
        let total = (jnum(&d["total_count"]) as i64).max(0);
        let items: Vec<Value> = rows.iter().filter_map(render_web_review_reply).collect();
        let next_offset = offset.saturating_add(rows.len() as i32);
        let has_more = d["has_more"].as_bool().unwrap_or(false) && !items.is_empty();
        let out = serde_json::json!({
            "items": items,
            "cursor": next_offset.to_string(),
            "next_offset": next_offset,
            "has_more": has_more,
            "total": total,
            "source": "web",
        });
        self.put_cached(
            cache_key,
            CacheVal::Json(out.clone()),
            Duration::from_secs(ttl_secs),
        );
        Ok(out)
    }

    /// 整剧剧评回复统一入口：按 `series_reviews_mode` 或单次 `mode_override` 路由。
    #[allow(clippy::too_many_arguments)]
    pub async fn series_review_replies_with_mode(
        &self,
        cookie: &str,
        series_id: &str,
        comment_id: &str,
        offset: i32,
        count: i32,
        cursor: &str,
        mode_override: Option<SeriesReviewsMode>,
    ) -> Result<Value, String> {
        let mode = mode_override.unwrap_or(self.opts().series_reviews_mode);
        let app_cursor = if cursor.trim().is_empty() && offset > 0 {
            offset.to_string()
        } else {
            cursor.to_string()
        };
        match mode {
            SeriesReviewsMode::Web => {
                self.series_review_replies(comment_id, offset, count).await
            }
            SeriesReviewsMode::App => {
                let mut res = self
                    .comment_replies(cookie, series_id, "", comment_id, &app_cursor)
                    .await?;
                res["source"] = Value::String("app".into());
                Ok(res)
            }
            SeriesReviewsMode::Auto => {
                let cursor_t = cursor.trim();
                // 非纯数字的不透明游标来自 App 分支，直接路由回 App 避免翻页回跳到 Web 第 0 页。
                if !cursor_t.is_empty() && !is_digits(cursor_t) {
                    let mut res = self
                        .comment_replies(cookie, series_id, "", comment_id, &app_cursor)
                        .await?;
                    res["source"] = Value::String("app".into());
                    return Ok(res);
                }
                let cid_t = comment_id.trim();
                let sticky_key = format!(
                    "series_review_replies_web_empty:{}:{cid_t}",
                    self.opts().effective_series_reviews_base_url()
                );
                if offset > 0 && self.get_cached(&sticky_key).is_some() {
                    let mut res = self
                        .comment_replies(cookie, series_id, "", comment_id, &app_cursor)
                        .await?;
                    res["source"] = Value::String("app".into());
                    return Ok(res);
                }
                match self.series_review_replies(comment_id, offset, count).await {
                    Ok(v) if !v["items"].as_array().map(|a| a.is_empty()).unwrap_or(true) => {
                        if offset == 0 && cursor_t.is_empty() {
                            self.invalidate_cache_keys(&[sticky_key]);
                        }
                        Ok(v)
                    }
                    Ok(web_empty) if offset == 0 && cursor_t.is_empty() => {
                        match self
                            .comment_replies(cookie, series_id, "", comment_id, &app_cursor)
                            .await
                        {
                            Ok(mut app_v)
                                if !app_v["items"].as_array().map(|a| a.is_empty()).unwrap_or(true) =>
                            {
                                let ttl = self.opts().effective_series_reviews_cache_ttl_secs().max(60);
                                self.put_cached(
                                    sticky_key,
                                    CacheVal::Json(Value::Bool(true)),
                                    Duration::from_secs(ttl),
                                );
                                app_v["source"] = Value::String("app".into());
                                Ok(app_v)
                            }
                            _ => Ok(web_empty),
                        }
                    }
                    Ok(web_empty) => Ok(web_empty),
                    Err(web_err) => match self
                        .comment_replies(cookie, series_id, "", comment_id, &app_cursor)
                        .await
                    {
                        Ok(mut app_v) => {
                            app_v["source"] = Value::String("app".into());
                            Ok(app_v)
                        }
                        Err(_) => Err(web_err),
                    },
                }
            }
        }
    }

    /// 官方原著资料：以 seriesId 为锚点，返回 book_data。
    pub async fn book_info(&self, cookie: &str, series_id: &str) -> Result<BookInfo, String> {
        if !is_digits(series_id) {
            return Err("剧集编号无效".into());
        }
        let ttl_secs = self.opts().effective_related_works_cache_ttl_secs();
        let cache_key = format!("book_info:{series_id}");
        if ttl_secs > 0 {
            if let Some(CacheVal::Json(v)) = self.get_cached(&cache_key) {
                if let Ok(info) = serde_json::from_value::<BookInfo>(v) {
                    return Ok(info);
                }
            }
        }
        let q = vec![
            ("scene".into(), "10".into()),
            ("from".into(), "single_col_same_ip_series".into()),
            ("offset".into(), "0".into()),
            ("limit".into(), "0".into()),
            ("total_chapter_num".into(), "0".into()),
            ("current_chapter_num".into(), "0".into()),
            ("post_id".into(), "0".into()),
            ("is_horizontal_screen".into(), "false".into()),
            ("bookstore_tab".into(), "0".into()),
            ("bookstore_tab_type".into(), "0".into()),
            ("book_id".into(), series_id.to_string()),
            ("filter_ids".into(), series_id.to_string()),
        ];
        let m = self.call_dynamic_api(cookie, "book_info", &q, None).await?;
        if jnum(&m["code"]) as i64 != 0 {
            return Err(nz(jstr(&m["message"]), "原著信息不可用".into()));
        }
        let mut info = parse_book_info_payload(&m).unwrap_or_default();
        if info.name.is_empty() || info.id.is_empty() {
            if let Ok(detail) = self.detail(cookie, series_id).await {
                let fallback = book_from_detail(&detail);
                if info.name.is_empty() {
                    info.name = fallback.name;
                }
                if info.short_name.is_empty() {
                    info.short_name = fallback.short_name;
                }
                if info.id.is_empty() {
                    info.id = fallback.id;
                }
                if info.author.is_empty() {
                    info.author = fallback.author;
                }
            }
        }
        if !is_digits(&info.id) {
            info = BookInfo::default();
        }
        if let Ok(v) = serde_json::to_value(&info) {
            self.put_cached(cache_key, CacheVal::Json(v), Duration::from_secs(ttl_secs));
        }
        Ok(info)
    }

    /// 官方相关作品：同系列季 + 同 IP 其它剧。返回扁平列表，分组交给前端。
    pub async fn related_works(
        &self,
        cookie: &str,
        series_id: &str,
    ) -> Result<RelatedWorks, String> {
        if !is_digits(series_id) {
            return Err("剧集编号无效".into());
        }
        let ttl_secs = self.opts().effective_related_works_cache_ttl_secs();
        let current_album = self
            .detail(cookie, series_id)
            .await
            .map(|d| d.album_id)
            .unwrap_or_default();
        let album_cache_key = if current_album.is_empty() {
            None
        } else {
            Some(format!("related_works:album:{current_album}"))
        };
        if ttl_secs > 0 {
            if let Some(key) = album_cache_key.as_ref() {
                if let Some(CacheVal::Json(v)) = self.get_cached(key) {
                    if let Ok(out) = serde_json::from_value::<RelatedWorks>(v) {
                        return Ok(restore_related_works(out, series_id));
                    }
                }
            }
        }
        let cache_key = format!("related_works:{series_id}");
        if ttl_secs > 0 {
            if let Some(CacheVal::Json(v)) = self.get_cached(&cache_key) {
                if let Ok(out) = serde_json::from_value::<RelatedWorks>(v) {
                    return Ok(restore_related_works(out, series_id));
                }
            }
        }
        let q = vec![
            ("scene".into(), "10".into()),
            ("from".into(), "detail_page_more_related".into()),
            ("book_id".into(), series_id.to_string()),
            ("new_search_middle_page".into(), "false".into()),
            ("bookstore_tab_type".into(), "0".into()),
            ("query_history_removed".into(), "false".into()),
            ("user_is_login".into(), "0".into()),
            ("bookstore_tab".into(), "0".into()),
            ("search_middle_page_version".into(), "0".into()),
            ("pad_column_detail".into(), "0".into()),
            ("hot_word_exchange".into(), "false".into()),
            ("device_level".into(), "3".into()),
            ("limit".into(), "0".into()),
            ("offset".into(), "0".into()),
            ("is_horizontal_screen".into(), "false".into()),
            ("reader_single_col_from_ip_strategy".into(), "false".into()),
        ];
        let m = self
            .call_dynamic_api(cookie, "related_works", &q, None)
            .await?;
        if jnum(&m["code"]) as i64 != 0 {
            return Err(nz(jstr(&m["message"]), "相关作品不可用".into()));
        }
        let mut out = parse_related_works_payload(&m, series_id);
        self.attach_album_ids(cookie, &mut out.series, &current_album)
            .await;
        out.requested_id = series_id.to_string();
        out.source = "official".into();
        out.total = out.series.len() as i32;
        if let Ok(v) = serde_json::to_value(&out) {
            let key = album_cache_key.unwrap_or(cache_key);
            self.put_cached(key, CacheVal::Json(v), Duration::from_secs(ttl_secs));
        }
        Ok(restore_related_works(out, series_id))
    }

    /// 批量补充官方系列/专辑 ID。detail_batch 单次最多 21 个 seriesId。
    async fn attach_album_ids(&self, cookie: &str, series: &mut [IpSeries], current_album: &str) {
        let mut ids = Vec::new();
        let mut seen = HashSet::new();
        for row in series.iter() {
            if is_digits(&row.id) && seen.insert(row.id.clone()) {
                ids.push(row.id.clone());
            }
        }
        if ids.is_empty() {
            return;
        }
        let batches: Vec<Vec<String>> = ids.chunks(21).map(|c| c.to_vec()).collect();
        let results = join_all(batches.into_iter().map(|chunk| {
            let body = serde_json::json!({ "series_id": chunk.join(",") });
            async move {
                let mut found: Vec<(String, String)> = Vec::new();
                let Ok(bm) = self
                    .call_dynamic_api(cookie, "detail_batch", &[], Some(&body))
                    .await
                else {
                    return found;
                };
                if jnum(&bm["code"]) as i64 != 0 {
                    return found;
                }
                let mut data = &bm["data"];
                if data["video_detail_data"].is_object() {
                    data = &data["video_detail_data"];
                }
                if !data.is_object() {
                    return found;
                }
                for id in chunk {
                    let album = jstr(&data[&id]["video_data"]["related_album_id"]);
                    if !album.is_empty() {
                        found.push((id, album));
                    }
                }
                found
            }
        }))
        .await;
        let mut albums: HashMap<String, String> = HashMap::new();
        for found in results {
            for (id, album) in found {
                albums.insert(id, album);
            }
        }
        for row in series.iter_mut() {
            if let Some(album) = albums.get(&row.id) {
                row.album_id = album.clone();
                continue;
            }
            // 未上线季可能没有 related_album_id；官方标记为「第N季」的行属于当前剧集。
            if row.album_id.is_empty() && !current_album.is_empty() {
                let current_season = [&row.tag, &row.season_label].iter().any(|s| {
                    let t = s.trim();
                    t.starts_with('第') && (t.ends_with('季') || t.ends_with('期'))
                });
                if current_season {
                    row.album_id = current_album.to_string();
                }
            }
        }
    }

    /// 评论区列表（评论形态 comment_type=4，与弹幕形态完全分开）。
    pub async fn comments(
        &self,
        cookie: &str,
        id: &str,
        ep_vid: &str,
        cursor: &str,
    ) -> Result<Value, String> {
        if !is_digits(id) {
            return Err("剧集编号无效".into());
        }
        let group = if ep_vid.is_empty() || !is_digits(ep_vid) {
            id.to_string()
        } else {
            ep_vid.to_string()
        };
        let path = format!("/novel/commentapi/comment/list/{group}/v1/");
        let body = serde_json::json!({
            "aid": 8662,
            "business_param": { "book_id": id, "need_count": true, "req_type": 0 },
            "group_id": group,
            "cursor": cursor,
        });
        let m = self
            .call_dynamic_api_ext(cookie, "comment_list", Some(&path), COMMENT_HEADERS, &[], Some(&body))
            .await?;
        let code = jnum(&m["code"]) as i64;
        if code != 0 {
            let msg = jstr(&m["message"]);
            return Err(if msg.is_empty() {
                format!("评论加载失败（code={code}）")
            } else {
                msg
            });
        }
        let (items, next_cursor, has_more, total) = parse_comment_list(&m["data"]);
        Ok(serde_json::json!({
            "items": items,
            "cursor": next_cursor,
            "has_more": has_more,
            "total": total,
        }))
    }

    /// 发一条评论（评论区形态：data_type=4 / commit_source=3 / offset=0）。
    pub async fn comment_add(
        &self,
        cookie: &str,
        series_id: &str,
        ep_vid: &str,
        text: &str,
    ) -> Result<Value, String> {
        self.comment_add_ext(cookie, series_id, ep_vid, text, &[], 0, None).await
    }

    /// 发表评论/回复，支持附图（本地图片或表情对象）与表情场景标记。
    #[allow(clippy::too_many_arguments)]
    pub async fn comment_add_ext(
        &self,
        cookie: &str,
        series_id: &str,
        ep_vid: &str,
        text: &str,
        images: &[Value],
        emoji_scene: i64,
        reply_to: Option<&str>,
    ) -> Result<Value, String> {
        let series_id = series_id.trim();
        let ep_vid = ep_vid.trim();
        if !is_digits(series_id) || !is_digits(ep_vid) {
            return Err("剧集或分集编号无效".into());
        }
        if cookie.trim().is_empty() {
            return Err("请先登录红果账号后再发表评论".into());
        }
        let clean = clean_danmaku_text(text);
        if clean.is_empty() && images.is_empty() {
            return Err("评论内容不能为空".into());
        }
        if clean.chars().count() > 200 {
            return Err("评论内容不能超过 200 字".into());
        }
        let mut body = serde_json::json!({
            "aid": 8662,
            "business_param": {
                "book_id": series_id,
                "has_aigc_content": false,
                "ignore_urge_rule": false,
                "log_extra": {},
                "offset": 0,
                "preset_text_id": "",
                "shark_param": {
                    "enter_from": "MainFragmentActivity",
                    "page_list": "MainFragmentActivity",
                    "previous_page": ""
                },
                "text_feature": {}
            },
            "commit_source": if reply_to.is_some() { 9 } else { 3 },
            "data_type": 4,
            "group_id": ep_vid,
            "group_type": 30,
            "text": clean
        });
        if !images.is_empty() {
            let norm = normalize_comment_images(images);
            if !norm.is_empty() {
                body["image_data"] = Value::Array(norm);
            }
        }
        if emoji_scene > 0 {
            body["business_param"]["emoji_scene_type"] = serde_json::json!(emoji_scene);
        }
        let target = reply_to.map(|s| s.trim()).filter(|s| is_digits(s));
        if let Some(cid) = target {
            body["reply_to_comment_id"] = serde_json::json!(cid);
        }
        let endpoint = if target.is_some() { "comment_reply_add" } else { "comment_add" };
        let m = self
            .call_dynamic_api_ext(cookie, endpoint, None, COMMENT_HEADERS, &[], Some(&body))
            .await?;
        let code = jnum(&m["code"]) as i64;
        if code == 103006 {
            return Err("登录态已失效，请重新登录".into());
        }
        if code != 0 {
            let msg = jstr(&m["message"]);
            return Err(if msg.is_empty() {
                format!("评论发送失败（code={code}）")
            } else {
                msg
            });
        }
        let c = if m["data"]["comment_info"].is_object() {
            &m["data"]["comment_info"]
        } else if m["data"]["reply_info"].is_object() {
            &m["data"]["reply_info"]
        } else if m["data"]["reply"].is_object() {
            &m["data"]["reply"]
        } else {
            &m["data"]
        };
        let mut out = render_comment(c, true);
        if out["text"].as_str().unwrap_or("").is_empty() {
            out["text"] = serde_json::json!(clean);
        }
        if out["created"].as_i64().unwrap_or(0) <= 0 {
            let now_ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            out["created"] = serde_json::json!(now_ts);
        }
        Ok(out)
    }

    /// 回复某条评论（独立 reply/add 接口）。
    #[allow(clippy::too_many_arguments)]
    pub async fn comment_reply_add(
        &self,
        cookie: &str,
        series_id: &str,
        ep_vid: &str,
        target_comment: &str,
        text: &str,
        images: &[Value],
        emoji_scene: i64,
    ) -> Result<Value, String> {
        self.comment_add_ext(cookie, series_id, ep_vid, text, images, emoji_scene, Some(target_comment))
            .await
    }

    /// 代理评论/回复里的图片：这些签名图只认 App UA，浏览器直接加载会 403。
    pub async fn fetch_image(&self, url: &str) -> Result<(String, Vec<u8>), String> {
        let u = url.trim();
        if !u.starts_with("https://") {
            return Err("图片地址无效".into());
        }
        let host = url::Url::parse(u)
            .ok()
            .and_then(|x| x.host_str().map(|h| h.to_string()))
            .unwrap_or_default();
        let allowed = [
            "fqnovelpic.com",
            "byteimg.com",
            "douyinpic.com",
            "pstatp.com",
            "snssdk.com",
            "douyincdn.com",
        ];
        if !allowed.iter().any(|d| host == *d || host.ends_with(&format!(".{d}"))) {
            return Err("图片域名不在允许范围".into());
        }
        let res = self
            .http
            .get(u)
            .header("User-Agent", &self.cfg.device_profile.ua)
            .header("Accept", "image/avif,image/webp,image/apng,image/*,*/*;q=0.8")
            .send()
            .await
            .map_err(|e| format!("图片加载失败: {e}"))?;
        if !res.status().is_success() {
            return Err(format!("图片加载失败（HTTP {}）", res.status().as_u16()));
        }
        let ctype = res
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("image/jpeg")
            .to_string();
        let bytes = res.bytes().await.map_err(|e| format!("图片读取失败: {e}"))?;
        if bytes.len() > 8 * 1024 * 1024 {
            return Err("图片过大".into());
        }
        Ok((ctype, bytes.to_vec()))
    }

    /// 上传评论附图，返回可直接放进 image_data 的对象。
    pub async fn upload_picture(
        &self,
        cookie: &str,
        bytes: Vec<u8>,
        filename: &str,
        mime: &str,
    ) -> Result<Value, String> {
        if cookie.trim().is_empty() {
            return Err("请先登录红果账号后再上传图片".into());
        }
        if bytes.is_empty() {
            return Err("图片内容为空".into());
        }
        if bytes.len() > 8 * 1024 * 1024 {
            return Err("图片不能超过 8MB".into());
        }
        let (img_w, img_h, img_fmt) = probe_image_meta(&bytes, mime);
        let boundary = format!("----lvguo{:x}", now_ms());
        let mut body = Vec::new();
        let push = |body: &mut Vec<u8>, s: &str| body.extend_from_slice(s.as_bytes());
        push(&mut body, &format!("--{boundary}\r\n"));
        push(&mut body, &format!(
            "Content-Disposition: form-data; name=\"picture\"; filename=\"{}\"\r\n",
            filename.replace('"', "_")
        ));
        push(&mut body, &format!("Content-Type: {mime}\r\n"));
        push(&mut body, "Content-Transfer-Encoding: binary\r\n\r\n");
        body.extend_from_slice(&bytes);
        push(&mut body, "\r\n");
        push(&mut body, &format!("--{boundary}--\r\n"));

        let url = format!("{APP_HOST}/reading/reader/upload/picture/?need_encrypt=0");
        let res = self
            .http
            .post(&url)
            .header("User-Agent", &self.cfg.device_profile.ua)
            .header("Cookie", cookie)
            .header("Content-Type", format!("multipart/form-data; boundary={boundary}"))
            .body(body)
            .send()
            .await
            .map_err(|e| format!("图片上传失败: {e}"))?;
        let text = res.text().await.map_err(|e| format!("图片上传响应异常: {e}"))?;
        let m: Value = serde_json::from_str(&text).map_err(|_| "图片上传响应解析失败".to_string())?;
        let code = jnum(&m["code"]) as i64;
        if code != 0 {
            let msg = jstr(&m["message"]);
            return Err(if msg.is_empty() {
                format!("图片上传失败（code={code}）")
            } else {
                msg
            });
        }
        let url = {
            let s = jstr(&m["data"]);
            if !s.trim().is_empty() {
                s
            } else {
                first_val_str(&[
                    &m["data"]["web_uri"],
                    &m["data"]["uri"],
                    &m["data"]["url"],
                ])
            }
        };
        if url.trim().is_empty() {
            return Err("图片上传未返回地址".into());
        }
        Ok(serde_json::json!({
            "web_uri": url,
            "url": img_url(&url),
            "width": img_w,
            "height": img_h,
            "format": img_fmt,
            "image_type": 1
        }))
    }

    /// 评论点赞 / 取消（comment_type=4、object_type=8）。
    pub async fn comment_like(&self, cookie: &str, comment_id: &str, liked: bool) -> Result<Value, String> {
        let comment_id = comment_id.trim();
        if !is_digits(comment_id) {
            return Err("评论编号无效".into());
        }
        if cookie.trim().is_empty() {
            return Err("请先登录红果账号后再点赞评论".into());
        }
        let body = serde_json::json!({
            "action_type": if liked { 8 } else { 9 },
            "business_param": {
                "shark_param": {
                    "enter_from": "MainFragmentActivity",
                    "page_list": "MainFragmentActivity",
                    "previous_page": ""
                }
            },
            "comment_type": 4,
            "object_id": comment_id,
            "object_type": 8
        });
        let m = self
            .call_dynamic_api_ext(cookie, "comment_action", None, COMMENT_HEADERS, &[], Some(&body))
            .await?;
        check_comment_result(&m, if liked { "点赞" } else { "取消点赞" })?;
        Ok(serde_json::json!({ "ok": true, "id": comment_id, "liked": liked }))
    }


    /// 某条评论下的回复列表（一级展开）。
    pub async fn comment_replies(
        &self,
        cookie: &str,
        series_id: &str,
        vid: &str,
        comment_id: &str,
        cursor: &str,
    ) -> Result<Value, String> {
        let comment_id = comment_id.trim();
        if !is_digits(comment_id) {
            return Err("评论编号无效".into());
        }
        let group = if vid.is_empty() || !is_digits(vid) { series_id } else { vid };
        let path = format!("/novel/commentapi/reply/list/{comment_id}/v1/");
        let body = serde_json::json!({
            "aid": 8662,
            "business_param": { "book_id": series_id, "need_count": false },
            "comment_id": comment_id,
            "group_id": group,
            "cursor": cursor,
        });
        let m = self
            .call_dynamic_api_ext(cookie, "comment_reply_list", Some(&path), COMMENT_HEADERS, &[], Some(&body))
            .await?;
        let code = jnum(&m["code"]) as i64;
        if code != 0 {
            let msg = jstr(&m["message"]);
            return Err(if msg.is_empty() {
                format!("回复加载失败（code={code}）")
            } else {
                msg
            });
        }
        let d = &m["data"];
        let mut items = Vec::new();
        for key in ["reply_list", "data_list", "reply"] {
            if let Some(rows) = d[key].as_array() {
                for row in rows {
                    let item = render_reply(row);
                    if !jstr(&item["id"]).is_empty() && !jstr(&item["text"]).is_empty() {
                        items.push(item);
                    }
                }
                break;
            }
        }
        let info = &d["comment_list_info"];
        let has_more = info["has_more"].as_bool().unwrap_or(false) || jnum(&info["has_more"]) > 0.0;
        let next = jstr(&info["cursor"]);
        Ok(serde_json::json!({
            "items": items,
            "cursor": next,
            "has_more": has_more,
        }))
    }
    /// 删除自己刚发的评论（service_id=4 为评论）。
    pub async fn comment_del(&self, cookie: &str, comment_id: &str) -> Result<Value, String> {
        let comment_id = comment_id.trim();
        if !is_digits(comment_id) {
            return Err("评论编号无效".into());
        }
        if cookie.trim().is_empty() {
            return Err("请先登录红果账号".into());
        }
        let body = serde_json::json!({
            "comment_id": comment_id,
            "data_type": 9,
            "service_id": 4
        });
        let m = self
            .call_dynamic_api_ext(cookie, "comment_del", None, COMMENT_HEADERS, &[], Some(&body))
            .await?;
        check_comment_result(&m, "删除")?;
        Ok(serde_json::json!({ "ok": true, "id": comment_id }))
    }

    /// 查询单页原生时间轴弹幕（按播放时间窗口分页）。
    #[allow(clippy::too_many_arguments)]
    pub async fn danmaku_page(
        &self,
        cookie: &str,
        series_id: &str,
        ep_vid: &str,
        start_ms: i64,
        duration_ms: i64,
        count: i32,
        cursor: &str,
        my_uid: &str,
        owned_ids: &HashSet<String>,
    ) -> Result<DanmakuPage, String> {
        let dev = self.devices.get().await?;
        self.danmaku_page_with_device(
            &dev,
            cookie,
            series_id,
            ep_vid,
            start_ms,
            duration_ms,
            count,
            cursor,
            my_uid,
            owned_ids,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn danmaku_page_with_device(
        &self,
        dev: &Device,
        cookie: &str,
        series_id: &str,
        ep_vid: &str,
        start_ms: i64,
        duration_ms: i64,
        count: i32,
        cursor: &str,
        my_uid: &str,
        owned_ids: &HashSet<String>,
    ) -> Result<DanmakuPage, String> {
        let series_id = series_id.trim();
        let ep_vid = ep_vid.trim();
        if !is_digits(series_id) || !is_digits(ep_vid) {
            return Err("剧集或分集编号无效".into());
        }
        let mut cur_start = start_ms.max(0);
        let mut cur_dur = duration_ms;
        let mut raw_cursor = String::new();
        if !cursor.trim().is_empty() {
            let decoded = decode_danmaku_cursor(cursor.trim())?;
            if decoded.e != ep_vid {
                return Err("弹幕分页游标与当前分集不匹配".into());
            }
            cur_start = decoded.t.max(0);
            cur_dur = decoded.d;
            raw_cursor = decoded.n;
        } else if cur_dur <= 0 {
            cur_dur = self
                .cached_episode_duration_ms(series_id, ep_vid)
                .unwrap_or(DANMAKU_FALLBACK_DURATION_MS);
        }
        if cur_dur > 0 && cur_start >= cur_dur {
            return Ok(DanmakuPage {
                items: Vec::new(),
                start_ms: cur_start,
                end_ms: cur_dur,
                total: 0,
                has_more: false,
                cursor: String::new(),
                next_ms: 0,
            });
        }

        let page_count = if count <= 0 { 90 } else { count.clamp(1, 200) };
        let body = serde_json::json!({
            "count": page_count,
            "cursor": raw_cursor,
            "group_id": ep_vid,
            "business_param": {
                "book_id": series_id,
                "start_offset_time": cur_start,
                "playlet_item_duration": cur_dur.clamp(1000, DANMAKU_MAX_DURATION_MS),
                "need_danmaku_guide_type": [1, 3, 4, 2]
            }
        });
        let path_tpl = self
            .cfg
            .apis
            .get("danmaku_list")
            .map(|c| c.path.as_str())
            .unwrap_or("/novel/commentapi/comment/list/{ep}/v1/");
        let path = path_tpl.replace("{ep}", ep_vid);
        let m = self
            .call_dynamic_api_with_device(
                dev,
                cookie,
                "danmaku_list",
                Some(&path),
                DANMAKU_HEADERS,
                &[],
                Some(&body),
            )
            .await?;
        let parsed = parse_danmaku_response(&m, ep_vid, my_uid, owned_ids)?;
        let mut out = DanmakuPage {
            items: parsed.items,
            start_ms: if parsed.start_ms == 0 && parsed.end_ms == 0 {
                cur_start
            } else {
                parsed.start_ms
            },
            end_ms: parsed.end_ms,
            total: parsed.total,
            has_more: false,
            cursor: String::new(),
            next_ms: 0,
        };
        if let Some(next_ms) = parsed.next_ms {
            if parsed.has_more != Some(false) && next_ms > cur_start && (cur_dur <= 0 || next_ms < cur_dur) {
                out.has_more = true;
                out.next_ms = next_ms;
                out.cursor = encode_danmaku_cursor(&DanmakuCursor {
                    e: ep_vid.to_string(),
                    d: cur_dur,
                    t: next_ms,
                    n: parsed.raw_cursor,
                });
            }
        }
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    async fn danmaku_all_for_device(
        &self,
        dev: &Device,
        cookie: &str,
        series_id: &str,
        ep_vid: &str,
        start_ms: i64,
        duration_ms: i64,
        my_uid: &str,
        owned_ids: &HashSet<String>,
    ) -> Result<DanmakuPage, String> {
        let mut cursor = String::new();
        let mut all_items: Vec<DanmakuItem> = Vec::new();
        let mut total: i64 = 0;
        let mut first_start: Option<i64> = None;
        let mut last_end: i64 = 0;
        let mut empty_streak = 0usize;

        let dm_opts = self.opts();
        let max_pages = dm_opts.effective_danmaku_max_pages();
        let max_items = dm_opts.effective_danmaku_max_items();

        for page_idx in 0..max_pages {
            let page = self
                .danmaku_page_with_device(
                    dev,
                    cookie,
                    series_id,
                    ep_vid,
                    if page_idx == 0 { start_ms } else { 0 },
                    if page_idx == 0 { duration_ms } else { 0 },
                    200,
                    &cursor,
                    my_uid,
                    owned_ids,
                )
                .await?;
            if first_start.is_none() {
                first_start = Some(page.start_ms);
            }
            if page.end_ms > last_end {
                last_end = page.end_ms;
            }
            if page.total > total {
                total = page.total;
            }
            if page.items.is_empty() {
                empty_streak += 1;
            } else {
                empty_streak = 0;
                // 单设备内保留官方返回的全部条目，不做内容或 ID 去重
                for it in page.items {
                    all_items.push(it);
                    if all_items.len() >= max_items {
                        break;
                    }
                }
            }
            if !page.has_more
                || page.cursor.is_empty()
                || all_items.len() >= max_items
                || empty_streak >= DANMAKU_MAX_EMPTY_PAGES
            {
                break;
            }
            cursor = page.cursor;
            tokio::time::sleep(Duration::from_millis(60)).await;
        }
        all_items.sort_by_key(|x| x.offset_ms);
        Ok(DanmakuPage {
            items: all_items,
            start_ms: first_start.unwrap_or(start_ms.max(0)),
            end_ms: last_end,
            total,
            has_more: false,
            cursor: String::new(),
            next_ms: 0,
        })
    }

    async fn probe_danmaku_candidates(
        &self,
        base_dev: &Device,
        series_id: &str,
        ep_vid: &str,
        duration_ms: i64,
        candidate_count: usize,
    ) -> (Vec<Device>, bool) {
        let mut candidates = Vec::with_capacity(candidate_count);
        for _ in 0..candidate_count {
            candidates.push(make_candidate_danmaku_device(base_dev));
        }
        let empty_ids = HashSet::new();
        let futs = candidates.iter().map(|cand| {
            self.danmaku_page_with_device(
                cand,
                "",
                series_id,
                ep_vid,
                0,
                duration_ms,
                200,
                "",
                "",
                &empty_ids,
            )
        });
        let results = join_all(futs).await;
        let mut scored: Vec<(usize, Device)> = candidates
            .into_iter()
            .zip(results)
            .map(|(cand, res)| {
                let n = res.map(|p| p.items.len()).unwrap_or(0);
                (n, cand)
            })
            .collect();
        scored.sort_by_key(|a| std::cmp::Reverse(a.0));
        let any_non_empty = scored.first().is_some_and(|(n, _)| *n > 0);
        let top = scored
            .into_iter()
            .take(DANMAKU_POOL_SIZE)
            .map(|(_, d)| d)
            .collect();
        (top, any_non_empty)
    }

    async fn ensure_danmaku_pool(
        &self,
        base_dev: &Device,
        series_id: &str,
        ep_vid: &str,
        duration_ms: i64,
    ) -> Vec<Device> {
        {
            let guard = self.danmaku_pool.lock().await;
            if let Some(pool) = guard.as_ref() {
                if !pool.is_empty() {
                    return pool.clone();
                }
            }
        }
        let (top, any_non_empty) = self
            .probe_danmaku_candidates(
                base_dev,
                series_id,
                ep_vid,
                duration_ms,
                DANMAKU_PROBE_CANDIDATES,
            )
            .await;
        if any_non_empty {
            let mut guard = self.danmaku_pool.lock().await;
            *guard = Some(top.clone());
        }
        top
    }

    #[allow(clippy::too_many_arguments)]
    async fn fetch_pooled_danmaku_all(
        &self,
        primary_dev: &Device,
        pool: &[Device],
        cookie: &str,
        series_id: &str,
        ep_vid: &str,
        start_ms: i64,
        duration_ms: i64,
        my_uid: &str,
        owned_ids: &HashSet<String>,
    ) -> Result<DanmakuPage, String> {
        let has_cookie = !cookie.trim().is_empty();
        let empty_ids = HashSet::new();
        let mut pages = Vec::new();
        let mut last_err = None;

        if has_cookie {
            let extra_pool: Vec<&Device> = pool
                .iter()
                .filter(|d| d.id != primary_dev.id)
                .take(DANMAKU_POOL_SIZE.saturating_sub(1))
                .collect();
            let primary_fut = self.danmaku_all_for_device(
                primary_dev,
                cookie,
                series_id,
                ep_vid,
                start_ms,
                duration_ms,
                my_uid,
                owned_ids,
            );
            let pool_futs = join_all(extra_pool.into_iter().map(|d| {
                self.danmaku_all_for_device(
                    d,
                    "",
                    series_id,
                    ep_vid,
                    start_ms,
                    duration_ms,
                    "",
                    &empty_ids,
                )
            }));
            let (primary_res, pool_res) = tokio::join!(primary_fut, pool_futs);
            match primary_res {
                Ok(p) => pages.push(p),
                Err(e) => last_err = Some(e),
            }
            for r in pool_res {
                match r {
                    Ok(p) => pages.push(p),
                    Err(e) => last_err = Some(e),
                }
            }
        } else {
            let results = join_all(pool.iter().map(|d| {
                self.danmaku_all_for_device(
                    d,
                    "",
                    series_id,
                    ep_vid,
                    start_ms,
                    duration_ms,
                    my_uid,
                    owned_ids,
                )
            }))
            .await;
            for r in results {
                match r {
                    Ok(p) => pages.push(p),
                    Err(e) => last_err = Some(e),
                }
            }
        }

        if pages.is_empty() {
            return Err(last_err.unwrap_or_else(|| "弹幕请求未返回有效响应".into()));
        }
        Ok(merge_danmaku_pages(pages, start_ms))
    }

    /// 自动翻页并聚合多高配额设备拉取单集全部时间轴弹幕（不混入评论，按非空 comment_id 合并）。
    #[allow(clippy::too_many_arguments)]
    pub async fn danmaku_all(
        &self,
        cookie: &str,
        series_id: &str,
        ep_vid: &str,
        start_ms: i64,
        duration_ms: i64,
        my_uid: &str,
        owned_ids: &HashSet<String>,
    ) -> Result<DanmakuPage, String> {
        let ep_vid = ep_vid.trim();
        let series_id = series_id.trim();
        if start_ms <= 0 {
            let cache_key = format!("{ep_vid}|{my_uid}");
            if let Some(hit) = self.get_cached_danmaku(&cache_key) {
                return Ok(hit);
            }
        }

        let primary_dev = self.devices.get().await?;
        let pool = self
            .ensure_danmaku_pool(&primary_dev, series_id, ep_vid, duration_ms)
            .await;
        let mut merged = self
            .fetch_pooled_danmaku_all(
                &primary_dev,
                &pool,
                cookie,
                series_id,
                ep_vid,
                start_ms,
                duration_ms,
                my_uid,
                owned_ids,
            )
            .await?;

        // 若整集返回 0 条，换一批全新候选设备重测一次，并仅在拿到数据时刷新池
        if merged.items.is_empty() {
            let (retry_pool, any_non_empty) = self
                .probe_danmaku_candidates(
                    &primary_dev,
                    series_id,
                    ep_vid,
                    duration_ms,
                    DANMAKU_RETRY_CANDIDATES,
                )
                .await;
            if any_non_empty {
                if let Ok(retried) = self
                    .fetch_pooled_danmaku_all(
                        &primary_dev,
                        &retry_pool,
                        cookie,
                        series_id,
                        ep_vid,
                        start_ms,
                        duration_ms,
                        my_uid,
                        owned_ids,
                    )
                    .await
                {
                    if !retried.items.is_empty() {
                        *self.danmaku_pool.lock().await = Some(retry_pool);
                        merged = retried;
                    }
                }
            }
        }

        if start_ms <= 0 && !merged.items.is_empty() {
            self.put_cached_danmaku(format!("{ep_vid}|{my_uid}"), merged.clone());
        }
        Ok(merged)
    }

    fn get_cached_danmaku(&self, key: &str) -> Option<DanmakuPage> {
        let ttl_secs = self.opts().effective_danmaku_cache_ttl_secs();
        if ttl_secs == 0 {
            return None;
        }
        let ttl = Duration::from_secs(ttl_secs);
        let mut g = self.danmaku_cache.lock().unwrap();
        if let Some((at, page)) = g.get(key) {
            if at.elapsed() <= ttl {
                return Some(page.clone());
            }
        }
        g.remove(key);
        None
    }

    fn put_cached_danmaku(&self, key: String, page: DanmakuPage) {
        let ttl_secs = self.opts().effective_danmaku_cache_ttl_secs();
        if ttl_secs == 0 {
            return;
        }
        let ttl = Duration::from_secs(ttl_secs);
        let mut g = self.danmaku_cache.lock().unwrap();
        if g.len() > 256 {
            g.retain(|_, (at, _)| at.elapsed() <= ttl);
            if g.len() > 256 {
                g.clear();
            }
        }
        g.insert(key, (Instant::now(), page));
    }

    fn invalidate_danmaku_cache(&self, ep_vid: Option<&str>) {
        let mut g = self.danmaku_cache.lock().unwrap();
        if let Some(ep) = ep_vid {
            let prefix = format!("{ep}|");
            g.retain(|k, _| !k.starts_with(&prefix));
        } else {
            g.clear();
        }
    }

    /// 弹幕点赞 / 取消点赞（需要登录态 Cookie）。
    pub async fn danmaku_like(
        &self,
        cookie: &str,
        comment_id: &str,
        liked: bool,
    ) -> Result<Value, String> {
        let comment_id = comment_id.trim();
        if !is_digits(comment_id) {
            return Err("弹幕编号无效".into());
        }
        if cookie.trim().is_empty() {
            return Err("请先登录红果账号后再点赞弹幕".into());
        }
        let body = serde_json::json!({
            "action_type": if liked { 8 } else { 9 },
            "object_id": comment_id,
            "object_type": 2,
            "comment_type": 20,
            "business_param": {}
        });
        let m = self
            .call_dynamic_api_ext(
                cookie,
                "danmaku_action",
                None,
                DANMAKU_HEADERS,
                &[],
                Some(&body),
            )
            .await?;
        let code = jnum(&m["code"]) as i64;
        if code == 103006 {
            return Err("登录态已失效，请重新登录".into());
        }
        if code != 0 {
            let msg = jstr(&m["message"]);
            return Err(if msg.is_empty() {
                format!("弹幕点赞操作失败（code={code}）")
            } else {
                msg
            });
        }
        self.invalidate_danmaku_cache(None);
        Ok(serde_json::json!({
            "ok": true,
            "id": comment_id,
            "liked": liked
        }))
    }

    /// 发送一条带时间轴位置的原生弹幕（需要登录态 Cookie）。
    #[allow(clippy::too_many_arguments)]
    pub async fn danmaku_send(
        &self,
        cookie: &str,
        series_id: &str,
        ep_vid: &str,
        text: &str,
        offset_ms: i64,
        color: &str,
        mode: &str,
    ) -> Result<DanmakuItem, String> {
        let series_id = series_id.trim();
        let ep_vid = ep_vid.trim();
        let clean_text = clean_danmaku_text(text);
        if !is_digits(series_id) || !is_digits(ep_vid) {
            return Err("剧集或分集编号无效".into());
        }
        if cookie.trim().is_empty() {
            return Err("请先登录红果账号后再发送弹幕".into());
        }
        if clean_text.is_empty() {
            return Err("弹幕内容不能为空".into());
        }
        if clean_text.chars().count() > 100 {
            return Err("弹幕内容不能超过 100 字".into());
        }
        let pos_ms = offset_ms.max(0);
        let norm_color = normalize_danmaku_color_str(color);
        let norm_mode = normalize_danmaku_mode_str(mode);
        let body = serde_json::json!({
            "group_id": ep_vid,
            "text": clean_text,
            "rich_text": [],
            "business_param": {
                "book_id": series_id,
                "ignore_urge_rule": false,
                "shark_param": {"enter_from": "MainFragmentActivity", "previous_page": "", "page_list": "MainFragmentActivity", "type": "short_play", "aid": "8662"},
                "offset_time": pos_ms,
                "offset": pos_ms,
                "color": norm_color,
                "danmaku_type": if norm_mode == "top" { 2 } else if norm_mode == "bottom" { 3 } else { 1 }
            }
        });
        let m = self
            .call_dynamic_api_ext(
                cookie,
                "danmaku_add",
                None,
                DANMAKU_HEADERS,
                &[],
                Some(&body),
            )
            .await?;
        if m.get("code").is_none() {
            return Err("上游未确认提交结果，请先刷新检查，避免重复发送".into());
        }
        let code = jnum(&m["code"]) as i64;
        let base_code = jnum(&m["BaseResp"]["StatusCode"]) as i64;
        if code == 0 && base_code != 0 {
            return Err("上游未确认提交结果，请先刷新检查，避免重复发送".into());
        }
        if code == 103006 {
            return Err("登录态已失效，请重新登录".into());
        }
        if code != 0 {
            let msg = jstr(&m["message"]);
            return Err(if msg.is_empty() {
                format!("发送弹幕失败（code={code}）")
            } else {
                msg
            });
        }
        let d = &m["data"];
        let c = if d["comment_info"].is_object() {
            &d["comment_info"]
        } else if d["comment"].is_object() {
            &d["comment"]
        } else {
            d
        };
        let id = first_val_str(&[
            &c["comment_id"],
            &d["comment_id"],
        ]);
        if !is_digits(&id) || id == "0" {
            return Err("弹幕提交结果缺少确认编号，请先刷新检查，避免重复发送".into());
        }
        let created_at = {
            let ts = jnum(&c["common"]["create_timestamp"]) as i64;
            if ts > 0 { ts } else { now_ms() / 1000 }
        };
        self.invalidate_danmaku_cache(Some(ep_vid));
        Ok(DanmakuItem {
            id,
            text: clean_text,
            offset_ms: pos_ms,
            likes: 0,
            plus_ones: 0,
            liked: false,
            is_mine: true,
            color: norm_color,
            mode: norm_mode,
            created_at,
        })
    }

    fn cached_episode_duration_ms(&self, series_id: &str, ep_vid: &str) -> Option<i64> {
        if let Some(CacheVal::Detail(d)) = self.get_cached(&format!("detail:{series_id}")) {
            for ep in &d.episodes {
                if ep.vid == ep_vid && ep.duration > 0 {
                    return Some((ep.duration as i64) * 1000 + 1000);
                }
            }
        }
        None
    }

    pub async fn search(&self, acct: &Account, query: &str, page: i32) -> Result<SearchResult, String> {
        let query = query.trim();
        if query.is_empty() || query.chars().count() > 100 {
            return Err("请输入剧名，最多100字".into());
        }
        let page = page.max(1);
        // 纯首字母 / 拼音片段（如 tqsy、bylxr）：App 主搜索会返回无关的「猜你喜欢」兜底剧，
        // 必须优先走 Core 聚合的拼音联想直达剧集，精准返回匹配剧集后再兜底。
        if page == 1 && is_pinyin_like(query) {
            let mut sg = self.suggest_rich(acct, query).await;
            if !sg.series.is_empty() {
                self.enrich_and_filter_series(&acct.user.cookie_string(), &mut sg.series)
                    .await;
                if !sg.series.is_empty() {
                    let total = sg.series.len() as i32;
                    return Ok(SearchResult {
                        items: sg.series,
                        total,
                        more: false,
                        page: 1,
                    });
                }
            }
            // 若联想仅给出中文词而未带剧集卡片，则拿首条中文联想词去主搜索
            if let Some(zh_kw) = sg.items.iter().find(|w| !is_pinyin_like(w)) {
                if let Ok(mut r) = self.app_search(acct, zh_kw, 1).await {
                    if !r.items.is_empty() {
                        self.enrich_and_filter_series(&acct.user.cookie_string(), &mut r.items)
                            .await;
                        if !r.items.is_empty() {
                            if !r.more {
                                r.total = r.items.len() as i32;
                            }
                            return Ok(r);
                        }
                    }
                }
            }
            // 纯首字母/拼音确实无匹配时直接返回空结果，绝不回落到上游「猜你喜欢」推荐流
            return Ok(SearchResult {
                items: Vec::new(),
                total: 0,
                more: false,
                page: 1,
            });
        }
        if let Ok(mut r) = self.app_search(acct, query, page).await {
            if !r.items.is_empty() {
                if page == 1 && r.items.len() < 12 {
                    if let Ok(wr) = self.web_search(query, 1).await {
                        let mut seen: HashSet<String> =
                            r.items.iter().map(|s| s.id.clone()).collect();
                        for s in wr.items {
                            if seen.insert(s.id.clone()) {
                                r.items.push(s);
                            }
                        }
                        if wr.more {
                            r.more = true;
                        }
                    }
                }
                if page == 1 {
                    self.enrich_and_filter_series(&acct.user.cookie_string(), &mut r.items)
                        .await;
                    if !r.more {
                        r.total = r.items.len() as i32;
                    }
                }
                if !r.items.is_empty() {
                    return Ok(r);
                }
            }
        }
        match self.web_search(query, page).await {
            Ok(mut wr) if !wr.items.is_empty() => {
                if page == 1 {
                    self.enrich_and_filter_series(&acct.user.cookie_string(), &mut wr.items)
                        .await;
                    if !wr.more {
                        wr.total = wr.items.len() as i32;
                    }
                }
                Ok(wr)
            }
            web_res => {
                // 纯首字母 / 拼音片段直接回车搜索时，自动用联想直达剧集兜底
                if page == 1 && is_pinyin_like(query) {
                    let sg = self.suggest_rich(acct, query).await;
                    if !sg.series.is_empty() {
                        let total = sg.series.len() as i32;
                        return Ok(SearchResult {
                            items: sg.series,
                            total,
                            more: false,
                            page: 1,
                        });
                    }
                }
                web_res
            }
        }
    }

    async fn app_search(&self, acct: &Account, query: &str, page: i32) -> Result<SearchResult, String> {
        let login = if acct.user.logged_in() { "1" } else { "0" };
        let profile = acct.devices.profile();
        let offset = (page.max(1) - 1) * 15;
        let q = vec![
            ("version_code".into(), profile.version_code.clone()),
            ("version_name".into(), profile.version_name.clone()),
            ("manifest_version_code".into(), profile.version_code.clone()),
            ("update_version_code".into(), profile.version_code.clone()),
            ("pv_player".into(), profile.version_code.clone()),
            ("query".into(), query.into()),
            ("count".into(), "0".into()),
            ("tab_type".into(), "11".into()),
            ("offset".into(), offset.to_string()),
            ("bookshelf_search_plan".into(), "4".into()),
            ("search_source".into(), "0".into()),
            ("use_correct".into(), "true".into()),
            ("user_is_login".into(), login.into()),
        ];
        let m = acct
            .signed(APP_HOST, "/reading/bookapi/search/tab/v1/", &q, None)
            .await?;
        if jnum(&m["code"]) as i64 != 0 {
            return Err("搜索服务暂不可用".into());
        }
        if let Some(tabs) = m["search_tabs"].as_array() {
            for tab in tabs {
                if jnum(&tab["tab_type"]) as i32 != 11 {
                    continue;
                }
                let mut items = Vec::new();
                let mut seen = HashSet::new();
                if let Some(rows) = tab["data"].as_array() {
                    for row in rows {
                        collect_app_cell(row, &mut items, &mut seen);
                    }
                }
                let mut total = jnum(&tab["expected_num"]) as i32;
                let has_more_flag = tab["has_more"].as_bool().unwrap_or(false)
                    || jnum(&tab["has_more"]) > 0.0;
                let mut more = has_more_flag || (!items.is_empty() && total > offset + items.len() as i32);
                // 上游无命中时会塞入「猜你喜欢」兜底剧；第 1 页若全部结果都与查询词无任何字面关联则清空
                if page == 1 && !items.is_empty() && !matches_query_any(&items, query) {
                    items.clear();
                    total = 0;
                    more = false;
                }
                return Ok(SearchResult {
                    items,
                    total,
                    more,
                    page,
                });
            }
        }
        Err("搜索响应缺少结果".into())
    }

    async fn web_search(&self, query: &str, page: i32) -> Result<SearchResult, String> {
        let encoded_q: String = url::form_urlencoded::byte_serialize(query.as_bytes()).collect();
        let mut path = format!("/api/search/result?query={encoded_q}");
        if page > 1 {
            path.push_str(&format!("&page={page}"));
        }
        let u = format!("{WEB_SEARCH_BASE}{path}");
        let h = vec![
            ("User-Agent".into(), "Mozilla/5.0 (Linux; Android 10) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/122.0.0.0 Mobile Safari/537.36".into()),
            ("Referer".into(), format!("{WEB_SEARCH_BASE}/")),
            ("Accept".into(), "application/json".into()),
            ("Accept-Language".into(), "zh-CN,zh;q=0.9".into()),
        ];
        let r = do_request(&self.http, "GET", &u, &h, None).await?;
        if r.status != 200 {
            return Err("搜索服务暂不可用，请重试".into());
        }
        let data = r.json().map_err(|_| "搜索服务响应异常，请重试".to_string())?;
        let mut items = Vec::new();
        let mut seen = HashSet::new();
        if let Some(rows) = data["searchList"].as_array() {
            for row in rows {
                if !row["video_data"].is_null() {
                    collect_series(&row["video_data"], &mut items, &mut seen);
                }
            }
        }
        let mut total = jnum(&data["totalCount"]) as i32;
        let mut more = data["hasMore"].as_bool() == Some(true);
        if page == 1 && !items.is_empty() {
            let key = query.replace(' ', "").to_lowercase();
            let hit = items.iter().any(|s| {
                s.title.replace(' ', "").to_lowercase().contains(&key)
                    || s.intro.replace(' ', "").to_lowercase().contains(&key)
            });
            if !hit {
                items.clear();
                total = 0;
                more = false;
            }
        }
        Ok(SearchResult {
            items,
            total,
            more,
            page,
        })
    }

    /// 对缺少封面或集数为 0 的候选剧集做轻量并发详情探测：
    /// - 详情可用：回填真实封面、集数、简介、播放量与首集 vid（并复用 detail 600s 缓存，后续点击秒开）
    /// - 上游明确返回下架/服务异常/详情不可用：直接过滤掉，避免用户点进死链
    async fn enrich_and_filter_series(&self, cookie: &str, items: &mut Vec<Series>) {
        let targets: Vec<(usize, String)> = items
            .iter()
            .enumerate()
            .filter(|(_, s)| s.cover.is_empty() || s.episodes <= 0)
            .take(8)
            .map(|(i, s)| (i, s.id.clone()))
            .collect();
        if targets.is_empty() {
            return;
        }
        let futs = targets.iter().map(|(idx, sid)| {
            let idx = *idx;
            let sid = sid.clone();
            async move {
                let res = tokio::time::timeout(
                    Duration::from_millis(1500),
                    self.detail(cookie, &sid),
                )
                .await;
                (idx, res)
            }
        });
        let results = futures_util::future::join_all(futs).await;
        let mut drop_idx: HashSet<usize> = HashSet::new();
        for (idx, res) in results {
            match res {
                Ok(Ok(d)) => {
                    if let Some(s) = items.get_mut(idx) {
                        if s.cover.is_empty() && !d.cover.is_empty() {
                            s.cover = d.cover;
                        }
                        let ep_cnt = d.count.max(d.episodes.len() as i32);
                        if s.episodes <= 0 && ep_cnt > 0 {
                            s.episodes = ep_cnt;
                        }
                        if s.intro.is_empty() && !d.intro.is_empty() {
                            s.intro = d.intro;
                        }
                        if s.plays <= 0 && d.plays > 0 {
                            s.plays = d.plays;
                        }
                        if s.first_vid.is_empty() {
                            if let Some(first) = d.episodes.first() {
                                s.first_vid = first.vid.clone();
                            }
                        }
                    }
                }
                Ok(Err(msg)) if is_unavailable_detail_err(&msg) => {
                    drop_idx.insert(idx);
                }
                _ => {}
            }
        }
        if !drop_idx.is_empty() {
            let mut i = 0usize;
            items.retain(|_| {
                let keep = !drop_idx.contains(&i);
                i += 1;
                keep
            });
        }
    }

    pub async fn suggest(&self, acct: &Account, query: &str) -> Vec<String> {
        self.suggest_rich(acct, query).await.items
    }

    /// 搜索联想：默认并发请求 App 签名联想与官网公开联想（短超时 + 熔断降级），
    /// 单次调用同时返回精准联想词与完整直达剧集卡片（最多 20 部），带内存缓存。
    pub async fn suggest_rich(&self, acct: &Account, query: &str) -> SuggestResult {
        self.suggest_rich_with_options(acct, query, None, None, false)
            .await
    }

    pub async fn suggest_rich_with_options(
        &self,
        acct: &Account,
        query: &str,
        mode_override: Option<SuggestMode>,
        limit_override: Option<usize>,
        force_refresh: bool,
    ) -> SuggestResult {
        let query = normalize_suggest_query(query);
        if query.is_empty() || query.chars().count() > 50 {
            return SuggestResult::default();
        }
        let cur_opts = self.opts();
        let mode = mode_override.unwrap_or(cur_opts.suggest_mode);
        let max_series = limit_override.unwrap_or(20).clamp(1, 30);
        let ttl_secs = cur_opts.effective_suggest_cache_ttl_secs();
        let cache_key = format!("{}|{}|{}", query.to_lowercase(), match mode {
            SuggestMode::Fused => "f",
            SuggestMode::App => "a",
            SuggestMode::Web => "w",
        }, max_series);
        if !force_refresh && ttl_secs > 0 {
            let ttl = Duration::from_secs(ttl_secs);
            let mut g = self.suggest_cache.lock().unwrap();
            if let Some((at, hit)) = g.get(&cache_key) {
                if at.elapsed() <= ttl {
                    return hit.clone();
                }
            }
            if g.len() > 64 {
                g.retain(|_, (at, _)| at.elapsed() <= ttl);
            }
        }

        let mut words = Vec::new();
        let mut seen_w = HashSet::new();
        let mut series = Vec::new();
        let mut seen_s = HashSet::new();

        let (app_res, web_series) = match mode {
            SuggestMode::Fused => {
                tokio::join!(self.app_suggest(acct, &query), self.web_suggest(&query))
            }
            SuggestMode::App => (self.app_suggest(acct, &query).await, Vec::new()),
            SuggestMode::Web => (SuggestResult::default(), self.web_suggest(&query).await),
        };
        for s in app_res.series {
            if seen_s.insert(s.id.clone()) && series.len() < max_series {
                series.push(s);
            }
        }
        for s in web_series {
            if seen_s.insert(s.id.clone()) && series.len() < max_series {
                series.push(s);
            }
        }
        let max_words = limit_override.map(|n| n.clamp(1, 30)).unwrap_or(10);
        for w in app_res.items {
            if seen_w.insert(w.clone()) && words.len() < max_words {
                words.push(w);
            }
        }

        // 利用内存中的 detail 缓存做 0 耗时封面/集数回填，并剔除既无封面又无集数的无效直达条目
        for s in &mut series {
            if s.cover.is_empty() || s.episodes <= 0 {
                if let Some(CacheVal::Detail(d)) = self.get_cached(&format!("detail:{}", s.id)) {
                    if s.cover.is_empty() && !d.cover.is_empty() {
                        s.cover = d.cover;
                    }
                    let ep_cnt = d.count.max(d.episodes.len() as i32);
                    if s.episodes <= 0 && ep_cnt > 0 {
                        s.episodes = ep_cnt;
                    }
                }
            }
        }
        series.retain(|s| !s.cover.is_empty() || s.episodes > 0);

        let result = SuggestResult {
            items: words,
            series,
        };
        if ttl_secs > 0 && (!result.items.is_empty() || !result.series.is_empty()) {
            let mut g = self.suggest_cache.lock().unwrap();
            if g.len() >= 64 {
                if let Some(oldest_k) = g
                    .iter()
                    .min_by_key(|(_, (at, _))| *at)
                    .map(|(k, _)| k.clone())
                {
                    g.remove(&oldest_k);
                }
            }
            g.insert(cache_key, (Instant::now(), result.clone()));
        }
        result
    }

    async fn app_suggest(&self, acct: &Account, query: &str) -> SuggestResult {
        let mut out = SuggestResult::default();
        let login = if acct.user.logged_in() { "1" } else { "0" };
        let profile = acct.devices.profile();
        let q = vec![
            ("version_code".into(), profile.version_code.clone()),
            ("version_name".into(), profile.version_name.clone()),
            ("manifest_version_code".into(), profile.version_code.clone()),
            ("update_version_code".into(), profile.version_code.clone()),
            ("pv_player".into(), profile.version_code.clone()),
            ("q".into(), query.into()),
            ("count".into(), "0".into()),
            ("tab_type".into(), "11".into()),
            ("bookshelf_search_plan".into(), "4".into()),
            ("search_source".into(), "0".into()),
            ("bookstore_tab".into(), "0".into()),
            ("user_is_login".into(), login.into()),
        ];
        let Ok(m) = acct
            .signed(APP_HOST, "/reading/bookapi/search/suggest/v1/", &q, None)
            .await
        else {
            return out;
        };
        if jnum(&m["code"]) as i64 != 0 {
            return out;
        }
        let mut seen_w = HashSet::new();
        let mut seen_s = HashSet::new();
        if let Some(arr) = m["data"]["query_result_v2"].as_array() {
            for r in arr {
                let show_type = jnum(&r["show_type"]) as i32;
                let name = first_val_str(&[&r["name"], &r["book_name"], &r["title"]])
                    .trim()
                    .to_string();
                let sid = first_val_str(&[
                    &r["series_id"],
                    &r["book_id"],
                    &r["video_data"]["series_id"],
                    &r["book_info"]["book_id"],
                ]);
                if is_digits(&sid) && !name.is_empty() && seen_s.insert(sid.clone()) {
                    let cover = img_url(&first_val_str(&[
                        &r["thumb_url"],
                        &r["cover"],
                        &r["series_cover"],
                        &r["cover_url"],
                        &r["video_data"]["series_cover"],
                        &r["video_data"]["cover"],
                        &r["book_info"]["thumb_url"],
                        &r["book_info"]["cover"],
                    ]));
                    let episodes = (jnum(&r["episode_count"]) as i32)
                        .max(jnum(&r["serial_count"]) as i32)
                        .max(jnum(&r["video_data"]["episode_cnt"]) as i32);
                    let category = first_val_str(&[
                        &r["category"],
                        &r["tag"],
                        &r["video_data"]["category"],
                    ]);
                    out.series.push(Series {
                        id: sid,
                        title: name.clone(),
                        cover,
                        intro: String::new(),
                        category,
                        episodes,
                        plays: 0,
                        first_vid: String::new(),
                        rank: 0,
                    });
                }
                if show_type != 2 && !name.is_empty() && seen_w.insert(name.clone()) && out.items.len() < 10 {
                    out.items.push(name);
                }
            }
        }
        out
    }

    /// 官网公开联想补齐：单次并发请求直接返回带封面/集数的完整剧集卡片，
    /// 超时 1.5s，连续失败 3 次熔断 60s，绝不阻塞主联想链路。
    async fn web_suggest(&self, query: &str) -> Vec<Series> {
        {
            let g = self.web_suggest_cb.lock().unwrap();
            if let Some(until) = g.1 {
                if Instant::now() < until {
                    return Vec::new();
                }
            }
        }
        let req = self
            .http
            .get("https://hongguoduanju.com/incent_resource/suggestion")
            .query(&[("app_id", "8662"), ("count", "20"), ("query", query)])
            .header(
                "User-Agent",
                "Mozilla/5.0 (Linux; Android 10) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/122.0.0.0 Mobile Safari/537.36",
            )
            .header("Accept", "application/json")
            .header("Accept-Language", "zh-CN,zh;q=0.9")
            .header("Referer", "https://hongguoduanju.com/")
            .timeout(Duration::from_millis(
                self.opts().effective_suggest_web_timeout_ms(),
            ));

        let resp = match req.send().await {
            Ok(r) if r.status().is_success() => r,
            _ => {
                self.record_web_suggest_failure();
                return Vec::new();
            }
        };
        let Ok(m) = resp.json::<Value>().await else {
            self.record_web_suggest_failure();
            return Vec::new();
        };
        {
            let mut g = self.web_suggest_cb.lock().unwrap();
            g.0 = 0;
            g.1 = None;
        }
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        if let Some(rows) = m["suggest_list"].as_array() {
            for row in rows {
                if row["word_type"].as_str() != Some("short_play_name") {
                    continue;
                }
                let v = &row["video_data"];
                let sid = first_val_str(&[&v["series_id"]]);
                let title = first_val_str(&[&v["series_title"]]).trim().to_string();
                if !is_digits(&sid) || title.is_empty() || !seen.insert(sid.clone()) {
                    continue;
                }
                let cover = img_url(&first_val_str(&[&v["series_cover"]]));
                let episodes = jnum(&v["episode_cnt"]) as i32;
                let intro = first_val_str(&[&v["series_intro"]]).trim().to_string();
                let category = v["category_list"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|c| c["name"].as_str().map(str::trim).filter(|s| !s.is_empty()))
                            .take(3)
                            .collect::<Vec<_>>()
                            .join("/")
                    })
                    .unwrap_or_default();
                let first_vid = v["vid_list"]
                    .as_array()
                    .and_then(|a| a.first())
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
                out.push(Series {
                    id: sid,
                    title,
                    cover,
                    intro,
                    category,
                    episodes,
                    plays: 0,
                    first_vid,
                    rank: 0,
                });
                if out.len() >= 20 {
                    break;
                }
            }
        }
        out
    }

    fn record_web_suggest_failure(&self) {
        let mut g = self.web_suggest_cb.lock().unwrap();
        g.0 = g.0.saturating_add(1);
        if g.0 >= 3 {
            g.1 = Some(Instant::now() + Duration::from_secs(60));
            g.0 = 0;
        }
    }

    /// 播放用匿名设备身份：落盘复用（有效期 2 小时），进程重启不重新注册——
    /// 同一出口短时间反复注册新设备易触发上游风控导致取播返回空。
    async fn get_playback_identity(&self, force_refresh: bool) -> Result<MiniReelDevice, String> {
        const TTL_MS: i64 = 7_200_000;
        let path = self.devices.dir().join("playback_identity.json");
        let mut g = self.playback_identity.lock().await;
        if !force_refresh {
            if let Some((dev, exp)) = &*g {
                if Instant::now() < *exp {
                    return Ok(dev.clone());
                }
            }
            if let Some((dev, at)) = std::fs::read_to_string(&path)
                .ok()
                .and_then(|raw| serde_json::from_str::<(MiniReelDevice, i64)>(&raw).ok())
            {
                let left = TTL_MS - (now_ms() - at);
                if left > 60_000
                    && left <= TTL_MS
                    && !dev.device_id.is_empty()
                    && !dev.install_id.is_empty()
                    && dev.profile_version == self.cfg.device_profile.version_code
                {
                    *g = Some((dev.clone(), Instant::now() + Duration::from_millis(left as u64)));
                    return Ok(dev);
                }
            }
        }
        let dev = register_mini_reel_device(&self.http, &self.cfg.device_profile).await?;
        *g = Some((dev.clone(), Instant::now() + Duration::from_millis(TTL_MS as u64)));
        if let Ok(json) = serde_json::to_string(&(&dev, now_ms())) {
            let tmp = path.with_extension("json.tmp");
            if std::fs::write(&tmp, json).is_ok() {
                let _ = std::fs::rename(&tmp, &path);
            }
        }
        Ok(dev)
    }

    pub async fn play(&self, vid: &str, fresh: bool) -> Result<Vec<Gear>, String> {
        let started = Instant::now();
        crate::diagnostics::record("lifecycle", "play.resolve.begin", "info",
            "开始获取本集播放模型", serde_json::json!({"videoId":vid,"forceFresh":fresh,"configuredRoutes":self.cfg.routes}));
        if !is_digits(vid) {
            crate::diagnostics::record("error", "play.resolve.validate_vid", "error",
                "视频编号格式无效", serde_json::json!({"videoId":vid,"numericOnly":true}));
            return Err("视频编号无效".into());
        }
        if fresh {
            self.forget_play(vid);
            crate::diagnostics::record("cache", "play.cache.invalidate", "debug",
                "按要求清除播放模型缓存", serde_json::json!({"videoId":vid}));
        } else if let Some(CacheVal::Gears(g)) = self.get_cached(&format!("play|{vid}")) {
            crate::diagnostics::record("cache", "play.cache.hit", "info",
                "播放模型命中内存缓存", serde_json::json!({"videoId":vid,"gearCount":g.len(),"definitions":g.iter().map(|x|x.definition.clone()).collect::<Vec<_>>()}));
            return Ok(g);
        }
        let mut routes = self.cfg.routes.clone();
        let mut previous_favorite = String::new();
        if let Some((fav, at)) = self.last_route.lock().unwrap().clone() {
            previous_favorite = fav.clone();
            if at.elapsed() < Duration::from_secs(600) && routes.contains(&fav) {
                routes.retain(|r| r != &fav);
                routes.insert(0, fav);
            }
        }
        crate::diagnostics::record("lifecycle", "play.route.plan", "info",
            "已确定本次播放线路顺序", serde_json::json!({"videoId":vid,"routeOrder":routes,"previousFavoriteRoute":previous_favorite}));
        let mut failures = Vec::new();
        for (route_index, route) in routes.into_iter().enumerate() {
            let route_started = Instant::now();
            crate::diagnostics::record("lifecycle", "play.route.begin", "info",
                "开始尝试播放线路", serde_json::json!({"videoId":vid,"route":route,"routeIndex":route_index+1}));
            let res = match route.as_str() {
                "single" => self.play_single(vid).await,
                "dynamic" => self.play_multi_model(vid, "player").await,
                "legacy" => self.play_multi_model(vid, "").await,
                "videotab" => self.play_video_tab(vid).await,
                _ => {
                    crate::diagnostics::record("lifecycle", "play.route.skip", "warn",
                        "配置中存在未知播放线路，已跳过", serde_json::json!({"videoId":vid,"route":route,"routeIndex":route_index+1}));
                    continue;
                }
            };
            match res {
                Ok(env) => {
                    crate::diagnostics::record("lifecycle", "play.route.response_shape", "info",
                        "线路返回播放模型，进入解析阶段", serde_json::json!({"videoId":vid,"route":route,"elapsedMs":route_started.elapsed().as_millis(),"rootType":diagnostic_value_type(&env),"rootKeys":diagnostic_object_keys(&env),"dataType":diagnostic_value_type(&env["data"]),"dataKeys":diagnostic_object_keys(&env["data"])}));
                    match parse_play_gears(&self.http, &env, vid).await {
                        Ok(gears) if has_compatible_gear(&gears) => {
                            crate::diagnostics::record("lifecycle", "play.route.success", "info",
                                "线路获得可用播放清晰度", serde_json::json!({"videoId":vid,"route":route,"elapsedMs":route_started.elapsed().as_millis(),"gearCount":gears.len(),"selectedDefinitions":gears.iter().map(|g|g.definition.clone()).collect::<Vec<_>>()}));
                            *self.last_route.lock().unwrap() = Some((route.clone(), Instant::now()));
                            self.put_cached(
                                format!("play|{vid}"),
                                CacheVal::Gears(gears.clone()),
                                Duration::from_secs(60),
                            );
                            crate::diagnostics::record("cache", "play.cache.store", "debug",
                                "已缓存本次解析成功的播放模型", serde_json::json!({"videoId":vid,"route":route,"gearCount":gears.len(),"ttlSeconds":60}));
                            crate::diagnostics::record("lifecycle", "play.resolve.success", "info",
                                "播放模型解析完成", serde_json::json!({"videoId":vid,"elapsedMs":started.elapsed().as_millis(),"route":route,"gearCount":gears.len()}));
                            return Ok(gears);
                        }
                        Ok(gears) => {
                            let detail = format!("{route}: 清晰度筛选：无兼容源");
                            crate::diagnostics::record("model", "play.route.no_compatible_gear", "error",
                                "该线路解析出候选，但兼容性筛选未通过", serde_json::json!({"videoId":vid,"route":route,"candidateCount":gears.len(),"candidates":gears.iter().map(|g|serde_json::json!({"definition":g.definition,"codec":g.codec,"width":g.width,"height":g.height,"encrypted":g.encrypted,"hasSpadeA":!g.spade_a.is_empty()})).collect::<Vec<_>>(),"elapsedMs":route_started.elapsed().as_millis()}));
                            failures.push(detail);
                        }
                        Err(e) => {
                            crate::diagnostics::record("model", "play.route.parse_error", "error",
                                "播放模型解析失败，继续尝试下一线路", serde_json::json!({"videoId":vid,"route":route,"error":diagnostic_error_text(&e),"elapsedMs":route_started.elapsed().as_millis()}));
                            failures.push(format!("{route}: 模型解析：{e}"));
                        }
                    }
                }
                Err(e) => {
                    crate::diagnostics::record("lifecycle", "play.route.error", "error",
                        "播放线路调用失败", serde_json::json!({"videoId":vid,"route":route,"error":diagnostic_error_text(&e),"elapsedMs":route_started.elapsed().as_millis()}));
                    failures.push(format!("{route}: {e}"));
                }
            }
        }
        let detail = if failures.is_empty() { "没有已配置的可识别播放线路".to_string() } else { failures.join("；") };
        crate::diagnostics::record("error", "play.resolve.failed", "error",
            "所有播放线路均未获得可用模型", serde_json::json!({"videoId":vid,"elapsedMs":started.elapsed().as_millis(),"failures":failures}));
        Err(detail)
    }

    async fn play_single(&self, vid: &str) -> Result<Value, String> {
        let mut d = self.get_playback_identity(false).await.map_err(|_| "播放身份获取失败")?;
        let profile = &self.cfg.device_profile;
        let cfg = &self.cfg.single;
        let endpoint = if !cfg.endpoint.trim().is_empty() {
            cfg.endpoint.clone()
        } else {
            crate::config::MINI_REEL_SINGLE_ENDPOINT.to_string()
        };
        let device_level = if cfg.device_level > 0 { cfg.device_level } else { 1 };
        let video_platform = if cfg.video_platform > 0 { cfg.video_platform } else { 3 };
        let need_all = cfg.need_all.unwrap_or(true);
        for attempt in 0..2 {
            let payload = format!(
                r#"{{"biz_param":{{"detail_page_version":0,"device_level":{device_level},"need_all_video_definition":{need_all},"need_mp4_align":false,"use_os_player":false,"use_server_dns":false,"video_platform":{video_platform}}},"video_id":"{vid}"}}"#
            );
            let mut gz = GzEncoder::new(Vec::new(), Compression::default());
            gz.write_all(payload.as_bytes()).map_err(|e| e.to_string())?;
            let gz_bytes = gz.finish().map_err(|e| e.to_string())?;

            let p = mini_reel_v5_query(&d, profile);
            let signer = PlaybackSigner::new(&d.device_id, &profile.version_name).map_err(|_| "签名器初始化失败")?;
            let signed = signer.sign_mobile_v5(&endpoint, &p, Some(&gz_bytes), now_ms(), None).map_err(|e| {
                crate::diagnostics::record("request", "playback.single.sign", "error", "单集播放请求签名失败",
                    serde_json::json!({"videoId":vid,"attempt":attempt+1,"endpoint":diagnostic_endpoint_summary(&endpoint),"profile":diagnostic_profile(profile),"error":diagnostic_error_text(&e.to_string())}));
                "请求签名失败"
            })?;
            crate::diagnostics::record("identity", "playback.identity.profile", "info",
                "单集播放使用的设备身份与客户端配置", serde_json::json!({"videoId":vid,"attempt":attempt+1,"profile":diagnostic_profile(profile),"identity":diagnostic_identity_facts(&d)}));
            crate::diagnostics::record("request", "playback.single.request", "info",
                "即将发送单集播放模型请求", serde_json::json!({
                    "videoId":vid,"attempt":attempt+1,"method":"POST","configuredEndpoint":diagnostic_endpoint_summary(&endpoint),
                    "signedEndpoint":diagnostic_endpoint_summary(&signed.url),"signer":"mobile_v5",
                    "payloadEncoding":"gzip+json","requestBodyBytes":gz_bytes.len(),
                    "requestBodySha256":crate::diagnostics::fingerprint_bytes(&gz_bytes),
                    "queryParamCount":p.len(),"profile":diagnostic_profile(profile)
                }));
            let mut h = vec![
                ("User-Agent".into(), profile.ua.clone()),
                ("Accept".into(), "application/json".into()),
                ("Content-Encoding".into(), "gzip".into()),
            ];
            h.extend(signed.headers);
            let req_started = Instant::now();
            let r = match do_request(&self.http, "POST", &signed.url, &h, Some(&gz_bytes)).await {
                Ok(v) => v,
                Err(e) => {
                    crate::diagnostics::record("request", "playback.single.response", "error", "单集播放 HTTP 请求失败",
                        serde_json::json!({"videoId":vid,"attempt":attempt+1,"method":"POST","endpoint":diagnostic_endpoint_summary(&endpoint),"error":diagnostic_error_text(&e.to_string()),"elapsedMs":req_started.elapsed().as_millis()}));
                    return Err("网络请求失败".to_string());
                }
            };
            crate::diagnostics::record("request", "playback.single.response", if r.status==200 {"info"} else {"error"},
                "单集播放模型 HTTP 响应已接收", serde_json::json!({
                    "videoId":vid,"attempt":attempt+1,"method":"POST","endpoint":diagnostic_endpoint_summary(&endpoint),
                    "httpStatus":r.status,"responseBytes":r.body.len(),"responseIsEmpty":r.body.iter().all(|b|b.is_ascii_whitespace()),
                    "responseSha256":crate::diagnostics::fingerprint_bytes(&r.body),"elapsedMs":req_started.elapsed().as_millis()
                }));
            let diag = |stage: &str| format!("{stage} (HTTP {}, {} bytes)", r.status, r.body.len());
            if r.status != 200 {
                return Err(diag("HTTP 非成功响应"));
            }
            if r.body.iter().all(|b| b.is_ascii_whitespace()) {
                if attempt == 0 {
                    d = self.get_playback_identity(true).await.map_err(|_| "播放身份获取失败")?;
                    continue;
                }
                return Err(diag("空响应"));
            }
            let root = r.json().map_err(|_| diag("响应格式异常"))?;
            crate::diagnostics::record("request", "playback.videotab.json_shape", "info",
                "HTTP 响应已解析为 JSON", serde_json::json!({
                    "videoId":vid,"attempt":attempt+1,"businessCodeType":diagnostic_value_type(root.get("code").or_else(||root.get("Code")).unwrap_or(&Value::Null)),
                    "businessCode":root.get("code").or_else(||root.get("Code")).cloned().unwrap_or(Value::Null),
                    "rootShape":diagnostic_value_shape(&root),"rootKeys":diagnostic_object_keys(&root),
                    "dataShape":diagnostic_value_shape(&root["data"]),"dataKeys":diagnostic_object_keys(&root["data"])
                }));
            crate::diagnostics::record("request", "playback.multi.json_shape", "info",
                "HTTP 响应已解析为 JSON", serde_json::json!({
                    "videoId":vid,"attempt":attempt+1,"businessCodeType":diagnostic_value_type(root.get("code").or_else(||root.get("Code")).unwrap_or(&Value::Null)),
                    "businessCode":root.get("code").or_else(||root.get("Code")).cloned().unwrap_or(Value::Null),
                    "rootShape":diagnostic_value_shape(&root),"rootKeys":diagnostic_object_keys(&root),
                    "dataShape":diagnostic_value_shape(&root["data"]),"dataKeys":diagnostic_object_keys(&root["data"])
                }));
            crate::diagnostics::record("request", "playback.single.json_shape", "info",
                "HTTP 响应已解析为 JSON", serde_json::json!({
                    "videoId":vid,"attempt":attempt+1,"businessCodeType":diagnostic_value_type(root.get("code").or_else(||root.get("Code")).unwrap_or(&Value::Null)),
                    "businessCode":root.get("code").or_else(||root.get("Code")).cloned().unwrap_or(Value::Null),
                    "rootShape":diagnostic_value_shape(&root),"rootKeys":diagnostic_object_keys(&root),
                    "dataShape":diagnostic_value_shape(&root["data"]),"dataKeys":diagnostic_object_keys(&root["data"])
                }));
            if let Some(code) = root.get("code").or_else(|| root.get("Code")) {
                if jstr(code) != "0" {
                    return Err(diag(&format!("业务错误码 {}", playback_error_code(code))));
                }
            }
            let data = &root["data"];
            if !data.is_object() || (data["video_model"].is_null() && data["video_list"].is_null()) {
                return Err(diag("缺少本集播放模型"));
            }
            return Ok(serde_json::json!({ "code": 0, "data": { vid: data } }));
        }
        Err("单集播放模型获取失败".into())
    }

    async fn play_multi_model(&self, vid: &str, dr_scene: &str) -> Result<Value, String> {
        let mut d = self.get_playback_identity(false).await.map_err(|_| "播放身份获取失败")?;
        let profile = &self.cfg.device_profile;
        let cfg = if !dr_scene.is_empty() {
            &self.cfg.dynamic
        } else {
            &self.cfg.legacy
        };
        let eff_scene = if !dr_scene.is_empty() {
            if !cfg.dr_scene.trim().is_empty() {
                cfg.dr_scene.as_str()
            } else {
                dr_scene
            }
        } else {
            ""
        };
        let endpoint = if !eff_scene.is_empty() {
            let prefix = if !cfg.endpoint.trim().is_empty() {
                cfg.endpoint.trim_end_matches('/')
            } else {
                crate::config::DYNAMIC_MULTI_ENDPOINT_PREFIX
            };
            format!("{prefix}/{eff_scene}/v1/")
        } else if !cfg.endpoint.trim().is_empty() {
            cfg.endpoint.clone()
        } else {
            crate::config::LEGACY_MOBILE_ENDPOINT.to_string()
        };
        let device_level = if cfg.device_level > 0 { cfg.device_level } else { 1 };
        let video_platform = if cfg.video_platform > 0 { cfg.video_platform } else { 1024 };
        for attempt in 0..2 {
            let need_all = cfg.need_all.unwrap_or(true);
            // dynamic 走 MGetVideoModelV2Request（无 video_id/content_type），legacy 走 GetVideoModelRequest（无 dr_scene）
            let payload = if !eff_scene.is_empty() {
                format!(
                    r#"{{"biz_param":{{"detail_page_version":0,"device_level":{device_level},"disable_digg_stat":false,"disable_video_relate_book":false,"need_all_video_definition":{need_all},"need_mp4_align":false,"use_os_player":false,"use_server_dns":false,"video_platform":{video_platform},"caller_scene":"player"}},"dr_scene":"{eff_scene}","mixed_video_id_map":{{"1":["{vid}"]}}}}"#
                )
            } else {
                format!(
                    r#"{{"biz_param":{{"detail_page_version":0,"device_level":{device_level},"disable_digg_stat":false,"disable_video_relate_book":false,"need_all_video_definition":{need_all},"need_mp4_align":false,"use_os_player":false,"use_server_dns":false,"video_platform":{video_platform}}},"mixed_video_id_map":{{"1":["{vid}"]}},"video_id":"{vid}","content_type":1}}"#
                )
            };
            let mut gz = GzEncoder::new(Vec::new(), Compression::default());
            gz.write_all(payload.as_bytes()).map_err(|e| e.to_string())?;
            let gz_bytes = gz.finish().map_err(|e| e.to_string())?;

            let p = mini_reel_v5_query(&d, profile);
            let signer = PlaybackSigner::new(&d.device_id, &profile.version_name).map_err(|_| "签名器初始化失败")?;
            let signed = signer.sign_mobile_v5(&endpoint, &p, Some(&gz_bytes), now_ms(), None).map_err(|e| {
                crate::diagnostics::record("request", "playback.multi.sign", "error", "多模型播放请求签名失败",
                    serde_json::json!({"videoId":vid,"attempt":attempt+1,"scene":eff_scene,"endpoint":diagnostic_endpoint_summary(&endpoint),"profile":diagnostic_profile(profile),"error":e.to_string()}));
                "请求签名失败"
            })?;
            crate::diagnostics::record("identity", "playback.identity.profile", "info",
                "多模型播放使用的设备身份与客户端配置", serde_json::json!({"videoId":vid,"attempt":attempt+1,"route":if eff_scene.is_empty() {"legacy"} else {"dynamic"},"profile":diagnostic_profile(profile),"identity":diagnostic_identity_facts(&d)}));
            crate::diagnostics::record("request", "playback.multi.request", "info",
                "即将发送多模型播放请求", serde_json::json!({
                    "videoId":vid,"attempt":attempt+1,"method":"POST","route":if eff_scene.is_empty() {"legacy"} else {"dynamic"},
                    "scene":eff_scene,"configuredEndpoint":diagnostic_endpoint_summary(&endpoint),
                    "signedEndpoint":diagnostic_endpoint_summary(&signed.url),"signer":"mobile_v5",
                    "payloadEncoding":"gzip+json","requestBodyBytes":gz_bytes.len(),
                    "requestBodySha256":crate::diagnostics::fingerprint_bytes(&gz_bytes),
                    "queryParamCount":p.len(),"profile":diagnostic_profile(profile)
                }));
            let mut h = vec![
                ("User-Agent".into(), profile.ua.clone()),
                ("Accept".into(), "application/json".into()),
                ("Content-Encoding".into(), "gzip".into()),
            ];
            h.extend(signed.headers);
            let req_started = Instant::now();
            let r = match do_request(&self.http, "POST", &signed.url, &h, Some(&gz_bytes)).await {
                Ok(v) => v,
                Err(e) => {
                    crate::diagnostics::record("request", "playback.multi.response", "error", "多模型播放 HTTP 请求失败",
                        serde_json::json!({"videoId":vid,"attempt":attempt+1,"route":if eff_scene.is_empty() {"legacy"} else {"dynamic"},"method":"POST","endpoint":diagnostic_endpoint_summary(&endpoint),"error":e.to_string(),"elapsedMs":req_started.elapsed().as_millis()}));
                    return Err(format!("网络请求失败: {e}"));
                }
            };
            crate::diagnostics::record("request", "playback.multi.response", if r.status==200 {"info"} else {"error"},
                "多模型播放 HTTP 响应已接收", serde_json::json!({
                    "videoId":vid,"attempt":attempt+1,"route":if eff_scene.is_empty() {"legacy"} else {"dynamic"},"method":"POST",
                    "endpoint":diagnostic_endpoint_summary(&endpoint),"httpStatus":r.status,
                    "responseBytes":r.body.len(),"responseIsEmpty":r.body.iter().all(|b|b.is_ascii_whitespace()),
                    "responseSha256":crate::diagnostics::fingerprint_bytes(&r.body),"elapsedMs":req_started.elapsed().as_millis()
                }));
            let diag = |stage: &str| format!("{stage} (HTTP {}, {} bytes)", r.status, r.body.len());
            if r.status != 200 {
                return Err(diag("HTTP 非成功响应"));
            }
            if r.body.iter().all(|b| b.is_ascii_whitespace()) {
                if attempt == 0 {
                    d = self.get_playback_identity(true).await
                        .map_err(|_| format!("{}；随后刷新播放身份失败", diag("空响应")))?;
                    continue;
                }
                return Err(diag("空响应"));
            }
            let root = r.json().map_err(|_| diag("响应格式异常"))?;
            if let Some(code) = root.get("code").or_else(|| root.get("Code")) {
                if jstr(code) != "0" {
                    return Err(diag(&format!("业务错误码 {}", playback_error_code(code))));
                }
            }
            let data = &root["data"];
            let node = [&data["1"][vid], &data["1004"][vid], &data[vid]]
                .into_iter()
                .find(|v| v.is_object())
                .ok_or_else(|| diag("缺少本集播放模型"))?;
            return Ok(serde_json::json!({ "code": 0, "data": { vid: node } }));
        }
        Err("播放模型获取失败".into())
    }

    async fn play_video_tab(&self, vid: &str) -> Result<Value, String> {
        let mut d = self.get_playback_identity(false).await.map_err(|_| "播放身份获取失败")?;
        let profile = &self.cfg.device_profile;
        let cfg = &self.cfg.videotab;
        let endpoint = if !cfg.endpoint.trim().is_empty() {
            cfg.endpoint.as_str()
        } else {
            crate::config::VIDEO_TAB_SINGLE_ENDPOINT
        };
        let device_level = if cfg.device_level > 0 { cfg.device_level } else { 1 };
        let video_platform = if cfg.video_platform > 0 { cfg.video_platform } else { 1024 };
        let need_all = cfg.need_all.unwrap_or(true);
        for attempt in 0..2 {
            let mut p = mini_reel_v5_query(&d, profile);
            p.extend([
                ("video_id".into(), vid.into()),
                ("video_id_type".into(), "0".into()),
                ("device_level".into(), device_level.to_string()),
                ("need_all_video_definition".into(), need_all.to_string()),
                ("need_mp4_align".into(), "false".into()),
                ("use_os_player".into(), "false".into()),
                ("video_platform".into(), video_platform.to_string()),
                ("source".into(), "0".into()),
                ("from_video_id".into(), String::new()),
            ]);
            let signer = PlaybackSigner::new(&d.device_id, &profile.version_name).map_err(|_| "签名器初始化失败")?;
            let signed = signer
                .sign_mobile_v5(endpoint, &p, None, now_ms(), None)
                .map_err(|e| {
                    crate::diagnostics::record("request", "playback.videotab.sign", "error", "video_tab 播放请求签名失败",
                        serde_json::json!({"videoId":vid,"attempt":attempt+1,"endpoint":diagnostic_endpoint_summary(endpoint),"profile":diagnostic_profile(profile),"error":e.to_string()}));
                    "请求签名失败"
                })?;
            crate::diagnostics::record("identity", "playback.identity.profile", "info",
                "video_tab 播放使用的设备身份与客户端配置", serde_json::json!({"videoId":vid,"attempt":attempt+1,"profile":diagnostic_profile(profile),"identity":diagnostic_identity_facts(&d)}));
            crate::diagnostics::record("request", "playback.videotab.request", "info",
                "即将发送 video_tab 播放模型请求", serde_json::json!({
                    "videoId":vid,"attempt":attempt+1,"method":"GET","configuredEndpoint":diagnostic_endpoint_summary(endpoint),
                    "signedEndpoint":diagnostic_endpoint_summary(&signed.url),"signer":"mobile_v5",
                    "queryParamCount":p.len(),"payloadPresent":false,"profile":diagnostic_profile(profile)
                }));
            let mut h = vec![
                ("User-Agent".into(), profile.ua.clone()),
                ("Accept".into(), "application/json".into()),
            ];
            for (k, v) in signed.headers {
                if k.eq_ignore_ascii_case("Content-Type") || k.eq_ignore_ascii_case("x-ss-stub") {
                    continue;
                }
                h.push((k, v));
            }
            let req_started = Instant::now();
            let r = match do_request(&self.http, "GET", &signed.url, &h, None).await {
                Ok(v) => v,
                Err(e) => {
                    crate::diagnostics::record("request", "playback.videotab.response", "error", "video_tab HTTP 请求失败",
                        serde_json::json!({"videoId":vid,"attempt":attempt+1,"method":"GET","endpoint":diagnostic_endpoint_summary(endpoint),"error":diagnostic_error_text(&e.to_string()),"elapsedMs":req_started.elapsed().as_millis()}));
                    return Err("网络请求失败".to_string());
                }
            };
            crate::diagnostics::record("request", "playback.videotab.response", if r.status==200 {"info"} else {"error"},
                "video_tab 播放模型 HTTP 响应已接收", serde_json::json!({
                    "videoId":vid,"attempt":attempt+1,"method":"GET","endpoint":diagnostic_endpoint_summary(endpoint),
                    "httpStatus":r.status,"responseBytes":r.body.len(),"responseIsEmpty":r.body.iter().all(|b|b.is_ascii_whitespace()),
                    "responseSha256":crate::diagnostics::fingerprint_bytes(&r.body),"elapsedMs":req_started.elapsed().as_millis()
                }));
            let diag = |stage: &str| format!("{stage} (HTTP {}, {} bytes)", r.status, r.body.len());
            if r.status != 200 {
                return Err(diag("HTTP 非成功响应"));
            }
            if r.body.iter().all(|b| b.is_ascii_whitespace()) {
                if attempt == 0 {
                    d = self.get_playback_identity(true).await
                        .map_err(|_| format!("{}；随后刷新播放身份失败", diag("空响应")))?;
                    continue;
                }
                return Err(diag("空响应"));
            }
            let root = r.json().map_err(|_| diag("响应格式异常"))?;
            if let Some(code) = root.get("code") {
                if jstr(code) != "0" {
                    return Err(diag(&format!("业务错误码 {}", playback_error_code(code))));
                }
            }
            let data = &root["data"];
            let multi_node = &data["video_model_data"][vid];
            let node = if multi_node.is_object() && !multi_node["video_model"].is_null() {
                multi_node
            } else if data.is_object() && (!data["video_model"].is_null() || !data["video_list"].is_null()) {
                data
            } else {
                return Err(diag("缺少本集播放模型"));
            };
            return Ok(serde_json::json!({ "code": 0, "data": { vid: node } }));
        }
        Err("video_tab 播放模型获取失败".into())
    }
}

fn mini_reel_v5_query(d: &MiniReelDevice, profile: &DeviceProfile) -> Params {
    let mut p = vec![
        ("device_platform".into(), "android".into()),
        ("os".into(), "android".into()),
        ("ssmix".into(), "a".into()),
        ("cdid".into(), d.cdid.clone()),
        ("channel".into(), profile.channel.clone()),
        ("aid".into(), "8662".into()),
        ("app_name".into(), "novelread".into()),
        ("version_code".into(), profile.version_code.clone()),
        ("version_name".into(), profile.version_name.clone()),
        ("manifest_version_code".into(), profile.version_code.clone()),
        ("update_version_code".into(), profile.version_code.clone()),
        ("resolution".into(), profile.resolution.clone()),
        ("dpi".into(), profile.dpi.clone()),
        ("device_type".into(), profile.device_type.clone()),
        ("device_brand".into(), profile.device_brand.clone()),
        ("language".into(), "zh".into()),
        ("os_api".into(), profile.os_api.clone()),
        ("os_version".into(), profile.os_version.clone()),
        ("ac".into(), "wifi".into()),
        ("host_abi".into(), "arm64-v8a".into()),
        ("dragon_device_type".into(), "phone".into()),
        ("pv_player".into(), profile.version_code.clone()),
        ("compliance_status".into(), "0".into()),
        ("need_personal_recommend".into(), "1".into()),
        ("player_so_load".into(), "1".into()),
        ("is_android_pad_screen".into(), "0".into()),
        ("rom_version".into(), profile.rom_version.clone()),
        ("iid".into(), d.install_id.clone()),
        ("device_id".into(), d.device_id.clone()),
    ];
    if !d.egdi.is_empty() {
        set_param(&mut p, "klink_egdi", &d.egdi);
    }
    p
}

async fn register_mini_reel_device(http: &Client, profile: &DeviceProfile) -> Result<MiniReelDevice, String> {
    let mut last = String::new();
    for base in MINI_REEL_SINGLE_DEVICE_BASES {
        match register_mini_reel_device_at(http, profile, base).await {
            Ok(dev) => return Ok(dev),
            Err(e) => last = e,
        }
    }
    Err(if last.is_empty() {
        "播放设备注册失败".into()
    } else {
        last
    })
}

async fn register_mini_reel_device_at(
    http: &Client,
    profile: &DeviceProfile,
    base: &str,
) -> Result<MiniReelDevice, String> {
    let cdid = Uuid::new_v4().to_string();
    let clientudid = Uuid::new_v4().to_string();
    let openudid = Uuid::new_v4().simple().to_string()[..16].to_string();
    let stamp = now_ms();
    let version_code_num: i64 = profile.version_code.parse().unwrap_or(74332);
    let os_api_num: i64 = profile.os_api.parse().unwrap_or(31);
    let dpi_num: i64 = profile.dpi.parse().unwrap_or(280);
    let payload = serde_json::to_vec(&serde_json::json!({
        "magic_tag": "ss_app_log",
        "header": {
            "aid": 8662, "access": "wifi", "app_version": profile.version_name, "app_version_minor": profile.version_name, "channel": profile.channel,
            "device_brand": profile.device_brand, "device_manufacturer": profile.device_manufacturer, "device_model": profile.device_type, "device_category": "phone", "device_platform": "android",
            "os": "Android", "os_api": os_api_num, "os_version": profile.os_version, "density_dpi": dpi_num, "display_density": "xhdpi", "resolution": profile.resolution_x(),
            "language": "zh", "timezone": 8, "tz_name": "Asia/Shanghai", "tz_offset": 28800, "region": "CN", "package": "com.phoenix.read",
            "version_code": version_code_num, "manifest_version_code": version_code_num, "update_version_code": version_code_num, "apk_first_install_time": stamp,
            "cdid": cdid, "clientudid": clientudid, "openudid": openudid, "cpu_abi": "arm64-v8a", "display_name": "红果免费短剧",
            "sdk_version": "3.7.2", "sdk_target_version": 29, "sdk_flavor": "china", "guest_mode": 0, "is_system_app": 0, "not_request_sender": 0, "oaid_may_support": true,
            "ipv6_list": [], "sim_serial_number": [], "device_id": "0", "install_id": "0", "req_id": clientudid,
            "oaid": {"req_id": cdid, "hw_id_version_code": "0", "take_ms": "6", "is_track_limited": "false", "query_times": "1", "id": cdid, "time": (stamp - 200).to_string()},
            "custom": {"is_android_fold": 0, "filter_warn": 0, "web_ua": "", "is_android_pad": 0, "client_ipv4": ""},
        },
        "_gen_time": stamp,
    })).map_err(|e| e.to_string())?;

    let mut seed = [0u8; 32];
    rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut seed);
    let body = passport_tt_encrypt(&payload, &seed)?;

    let ts = (stamp / 1000) as u32;
    let q: Vec<(String, String)> = vec![
        ("channel".into(), profile.channel.clone()), ("cdid".into(), cdid.clone()), ("openudid".into(), openudid.clone()),
        ("version_code".into(), profile.version_code.clone()), ("version_name".into(), profile.version_name.clone()),
        ("device_platform".into(), "android".into()), ("os".into(), "android".into()), ("ssmix".into(), "a".into()),
        ("device_type".into(), profile.device_type.clone()), ("device_brand".into(), profile.device_brand.clone()),
        ("language".into(), "zh".into()), ("os_api".into(), profile.os_api.clone()), ("os_version".into(), profile.os_version.clone()),
        ("manifest_version_code".into(), profile.version_code.clone()), ("resolution".into(), profile.resolution.clone()),
        ("dpi".into(), profile.dpi.clone()), ("update_version_code".into(), profile.version_code.clone()), ("host_abi".into(), "arm64-v8a".into()),
        ("dragon_device_type".into(), "phone".into()), ("pv_player".into(), profile.version_code.clone()),
        ("compliance_status".into(), "0".into()), ("need_personal_recommend".into(), "1".into()),
        ("player_so_load".into(), "1".into()), ("is_android_pad_screen".into(), "0".into()),
        ("tt_data".into(), "a".into()), ("ts".into(), ts.to_string()), ("_rticket".into(), stamp.to_string()),
        ("package".into(), "com.phoenix.read".into()),
    ];
    let query_enc = {
        let mut sorted = q;
        sorted.sort_by(|a, b| a.0.cmp(&b.0));
        let mut ser = url::form_urlencoded::Serializer::new(String::new());
        for (k, v) in &sorted {
            ser.append_pair(k, v);
        }
        ser.finish()
    };
    let nonce = protocol_random() as u16;
    let stub = hex::encode(crate::sign::md5_bytes(&body));
    let h = vec![
        ("User-Agent".into(), profile.ua.clone()),
        ("Content-Type".into(), "application/octet-stream;tt-data=a".into()),
        ("Accept".into(), "application/json; charset=utf-8,application/x-protobuf".into()),
        ("Content-Encoding".into(), "gzip".into()),
        ("X-Tt-Request-Tag".into(), "t=0;n=1".into()),
        ("Log-Encode-Type".into(), "gzip".into()),
        ("Lc".into(), "102".into()),
        ("Sdk-Version".into(), "2".into()),
        ("Passport-Sdk-Version".into(), "60755".into()),
        ("Passport-Sdk-Settings".into(), "device_transfer_s_0,device_transfer_ab_1".into()),
        ("X-SS-DP".into(), "8662".into()),
        ("X-Vc-Bdturing-Sdk-Version".into(), "4.0.3.cn".into()),
        ("X-Tt-Store-Region".into(), "cn".into()),
        ("X-Tt-Store-Region-Src".into(), "did".into()),
        ("X-Khronos".into(), ts.to_string()),
        ("X-Argus".into(), crate::sign::b64_encode(&crate::sign::le32(ts))),
        ("X-SS-Req-Ticket".into(), stamp.to_string()),
        ("X-SS-STUB".into(), stub),
        ("X-Gorgon".into(), crate::sign::passport::passport_gorgon(&query_enc, &body, ts, nonce)),
    ];
    let u = format!("{base}/service/2/device_register/?{query_enc}");
    let r = do_request(http, "POST", &u, &h, Some(&body)).await?;
    if r.status != 200 {
        return Err(format!("播放设备注册返回 HTTP {}", r.status));
    }
    let raw_body = if r.body.starts_with(&[0x74, 0x63, 5, 0x10, 0, 0]) {
        passport_tt_decrypt(&r.body)?
    } else {
        r.body
    };
    let p: Value = serde_json::from_slice(&raw_body).map_err(|_| "播放设备注册响应无效".to_string())?;
    let did = first_str(&p, &["device_id_str", "device_id"]);
    let iid = first_str(&p, &["install_id_str", "install_id"]);
    if did.is_empty() || iid.is_empty() || did == "0" || iid == "0" {
        return Err("播放设备注册未返回有效身份".into());
    }
    let egdi = first_str(&p, &["klink_egdi", "egdi"]);
    let act_u = format!(
        "{base}/service/2/app_alert_check/?aid=8662&app_name=novelread&channel={}&device_id={did}&iid={iid}&device_platform=android&os=android&version_code={}&version_name={}&_rticket={}",
        profile.channel,
        profile.version_code,
        profile.version_name,
        now_ms()
    );
    let _ = do_request(http, "GET", &act_u, &[("User-Agent".into(), profile.ua.clone())], None).await;
    Ok(MiniReelDevice {
        device_id: did,
        install_id: iid,
        cdid,
        openudid,
        egdi,
        profile_version: profile.version_code.clone(),
    })
}

fn clean_id_candidate(raw: &str) -> Option<String> {
    let s = raw.trim();
    if (10..=30).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit()) {
        Some(s.to_string())
    } else {
        None
    }
}

/// 从 URL 查询参数、`schemeParams` 或路径（`/player/<book_id>/<item_id>`、`/drama/<id>` 等）解析剧集/分集 ID。
pub(crate) fn extract_share_ids_from_url(url: &url::Url) -> (Option<String>, Option<String>) {
    let mut book_id: Option<String> = None;
    let mut item_id: Option<String> = None;

    for (k, v) in url.query_pairs() {
        match k.as_ref() {
            "video_series_id" | "series_id" | "book_id" => {
                if book_id.is_none() {
                    book_id = clean_id_candidate(v.as_ref());
                }
            }
            "item_id" | "video_id" | "vid" => {
                if item_id.is_none() {
                    item_id = clean_id_candidate(v.as_ref());
                }
            }
            "schemeParams" => {
                let decoded = url::form_urlencoded::parse(v.as_bytes())
                    .map(|(dk, dv)| if dv.is_empty() { dk.into_owned() } else { format!("{dk}={dv}") })
                    .collect::<Vec<_>>()
                    .join("&");
                let text = if decoded.is_empty() { v.as_ref() } else { decoded.as_str() };
                let (b, i) = extract_share_ids_from_text(text);
                if book_id.is_none() {
                    book_id = b;
                }
                if item_id.is_none() {
                    item_id = i;
                }
            }
            _ => {}
        }
    }

    let segs: Vec<&str> = url
        .path_segments()
        .map(|s| s.filter(|x| !x.is_empty()).collect())
        .unwrap_or_default();
    if segs.len() >= 2 && matches!(segs[0], "player" | "page" | "drama" | "detail") {
        if book_id.is_none() {
            book_id = clean_id_candidate(segs[1]);
        }
        if segs.len() >= 3 && item_id.is_none() {
            item_id = clean_id_candidate(segs[2]);
        }
    }

    if (book_id.is_none() || item_id.is_none()) && url.fragment().is_some() {
        let frag = url.fragment().unwrap_or_default();
        let (fb, fi) = extract_share_ids_from_text(frag);
        if book_id.is_none() {
            book_id = fb;
        }
        if item_id.is_none() {
            item_id = fi;
        }
    }

    (book_id, item_id)
}

fn is_safe_share_ipv4(v4: std::net::Ipv4Addr) -> bool {
    !v4.is_private()
        && !v4.is_loopback()
        && !v4.is_link_local()
        && !v4.is_multicast()
        && !v4.is_broadcast()
        && !v4.is_documentation()
        && !v4.is_unspecified()
}

pub(crate) fn is_safe_share_url(url: &url::Url) -> bool {
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let lower = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if lower.is_empty()
        || lower == "localhost"
        || lower.ends_with(".localhost")
        || lower.ends_with(".local")
        || lower.ends_with(".internal")
    {
        return false;
    }
    match url.host() {
        Some(url::Host::Ipv4(v4)) => is_safe_share_ipv4(v4),
        Some(url::Host::Ipv6(v6)) => {
            if v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (v6.segments()[0] & 0xfe00) == 0xfc00
                || (v6.segments()[0] & 0xffc0) == 0xfe80
            {
                return false;
            }
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_safe_share_ipv4(mapped);
            }
            true
        }
        Some(url::Host::Domain(_)) => true,
        None => false,
    }
}

pub(crate) fn extract_share_ids_from_text(text: &str) -> (Option<String>, Option<String>) {
    static RE_BOOK: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    static RE_ITEM: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let re_book = RE_BOOK.get_or_init(|| {
        Regex::new(r#"(?:video_series_id|series_id|book_id)["'=:\s]+(\d{10,30})"#).unwrap()
    });
    let re_item = RE_ITEM.get_or_init(|| {
        Regex::new(r#"(?:video_id|item_id)["'=:\s]+(\d{10,30})"#).unwrap()
    });
    let book_id = re_book
        .captures(text)
        .and_then(|c| c.get(1))
        .and_then(|m| clean_id_candidate(m.as_str()));
    let item_id = re_item
        .captures(text)
        .and_then(|c| c.get(1))
        .and_then(|m| clean_id_candidate(m.as_str()));
    (book_id, item_id)
}

impl Content {
    /// 解析红果分享口令、短链或网页链接，提取剧集 `bookId` 与可选单集 `itemId`。
    pub async fn resolve_share(&self, raw: &str) -> Result<Value, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("分享内容不能为空".into());
        }
        if let Some(id) = clean_id_candidate(trimmed) {
            return Ok(serde_json::json!({
                "bookId": id,
                "itemId": "",
                "resolvedUrl": "",
            }));
        }

        static RE_URL: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
        let re_url = RE_URL
            .get_or_init(|| Regex::new(r#"https?://[^\s<>"'，。）)]+"#).unwrap());
        let first_url = re_url
            .find(trimmed)
            .map(|m| m.as_str().trim_end_matches(&['.', ',', ';', '!', '?', ')', ']', '}'][..]))
            .ok_or_else(|| "未在文本中找到有效的分享链接或剧集编号".to_string())?;

        let mut cur = url::Url::parse(first_url).map_err(|e| format!("分享链接格式无效: {e}"))?;
        let mut last_item_id: Option<String> = None;

        for _ in 0..5 {
            let (book_id, item_id) = extract_share_ids_from_url(&cur);
            if last_item_id.is_none() {
                last_item_id = item_id.clone();
            }
            if let Some(bid) = book_id {
                return Ok(serde_json::json!({
                    "bookId": bid,
                    "itemId": last_item_id.unwrap_or_default(),
                    "resolvedUrl": cur.as_str(),
                }));
            }
            if !is_safe_share_url(&cur) {
                return Err("不支持解析内网或本地地址的分享链接".into());
            }

            let resp = do_request(
                &self.http,
                "GET",
                cur.as_str(),
                &[("User-Agent".into(), self.cfg.device_profile.ua.clone())],
                None,
            )
            .await?;

            if !resp.location.trim().is_empty() {
                if let Ok(next_url) = cur.join(resp.location.trim()) {
                    cur = next_url;
                    continue;
                }
            }

            let body_txt = String::from_utf8_lossy(&resp.body);
            let (body_book, body_item) = extract_share_ids_from_text(&body_txt);
            if last_item_id.is_none() {
                last_item_id = body_item;
            }
            if let Some(bid) = body_book {
                return Ok(serde_json::json!({
                    "bookId": bid,
                    "itemId": last_item_id.unwrap_or_default(),
                    "resolvedUrl": cur.as_str(),
                }));
            }
            break;
        }

        Err("无法从该分享链接中识别红果剧集编号".into())
    }
}

#[cfg(test)]
mod share_tests {
    use super::*;

    #[test]
    fn extracts_ids_from_player_and_query_urls() {
        let u1 = url::Url::parse("https://hongguoduanju.com/player/7703596559572667454/7703596567181151256").unwrap();
        assert_eq!(
            extract_share_ids_from_url(&u1),
            (
                Some("7703596559572667454".into()),
                Some("7703596567181151256".into())
            )
        );

        let u2 = url::Url::parse("https://hongguoduanju.com/player/_/7703596567181151256?video_series_id=7703596559572667454").unwrap();
        assert_eq!(
            extract_share_ids_from_url(&u2),
            (
                Some("7703596559572667454".into()),
                Some("7703596567181151256".into())
            )
        );

        let u3 = url::Url::parse(r#"https://example.com/share?schemeParams=%7B%22series_id%22%3A%227703596559572667454%22%2C%22video_id%22%3A%227703596567181151256%22%7D"#).unwrap();
        assert_eq!(
            extract_share_ids_from_url(&u3),
            (
                Some("7703596559572667454".into()),
                Some("7703596567181151256".into())
            )
        );
    }

    #[test]
    fn share_url_blocks_private_and_loopback_hosts() {
        for bad in [
            "http://127.0.0.1:8780/test",
            "http://localhost/admin",
            "http://192.168.1.1/",
            "http://169.254.169.254/latest/meta-data/",
            "http://[::1]:8080/",
            "file:///etc/passwd",
        ] {
            let u = url::Url::parse(bad).unwrap();
            assert!(!is_safe_share_url(&u), "expected blocked URL: {bad}");
        }
        for good in [
            "https://v.douyin.com/abcdefg/",
            "https://hongguoduanju.com/player/7703596559572667454",
        ] {
            let u = url::Url::parse(good).unwrap();
            assert!(is_safe_share_url(&u), "expected allowed URL: {good}");
        }
    }
}

// Do not propagate arbitrary upstream strings into client-visible diagnostics.
fn playback_error_code(code: &Value) -> String {
    jstr(code).parse::<i64>().map(|v| v.to_string()).unwrap_or_else(|_| "非数值".into())
}

#[cfg(test)]
#[test]
fn playback_error_code_redacts_untrusted_values() {
    assert_eq!(playback_error_code(&serde_json::json!("-23")), "-23");
    assert_eq!(playback_error_code(&serde_json::json!(403)), "403");
    assert_eq!(playback_error_code(&serde_json::json!("secret-url")), "非数值");
}

fn diagnostic_value_type(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn diagnostic_object_keys(v: &Value) -> Vec<String> {
    v.as_object().map(|m| m.keys().cloned().collect()).unwrap_or_default()
}

fn diagnostic_value_shape(v: &Value) -> Value {
    use serde_json::json;
    let mut shape = json!({"type":diagnostic_value_type(v)});
    match v {
        Value::Object(m) => {
            shape["keyCount"] = json!(m.len());
            shape["keys"] = json!(m.keys().collect::<Vec<_>>());
        }
        Value::Array(a) => {
            shape["length"] = json!(a.len());
            shape["elementTypes"] = json!(a.iter().take(24).map(diagnostic_value_type).collect::<Vec<_>>());
        }
        Value::String(s) => {
            shape["length"] = json!(s.len());
            shape["sha256"] = json!(crate::diagnostics::fingerprint_text(s));
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
    shape
}

fn diagnostic_value_snapshot(v: &Value, key_hint: &str, depth: usize) -> Value {
    use serde_json::json;
    let lower = key_hint.to_ascii_lowercase();
    if lower == "spade_a" || lower == "spadea" || lower.contains("raw_key") || lower == "key"
        || lower == "key_bytes" || lower.contains("key_material") || lower == "clear_key"
        || lower == "aes_key" || lower == "decryption_key" {
        let raw = v.as_str().unwrap_or("");
        return json!({
            "omittedSensitiveMaterial": true,
            "present": !raw.is_empty(),
            "length": raw.len(),
            "sha256": crate::diagnostics::fingerprint_text(raw)
        });
    }
    if lower.contains("cookie") || lower.contains("authorization") || lower == "token"
        || lower.ends_with("_token") || lower.contains("signature") || lower == "x-ss-stub"
        || lower == "sign" || lower.ends_with("_sign") || lower.contains("password")
    {
        let raw = v.as_str().unwrap_or("");
        return json!({
            "credentialValueOmitted": true,
            "present": !raw.is_empty(),
            "length": raw.len(),
            "sha256": crate::diagnostics::fingerprint_text(raw)
        });
    }
    if depth >= 9 {
        return json!({"truncated":true,"reason":"max-depth","valueType":diagnostic_value_type(v)});
    }
    match v {
        Value::Object(m) => {
            let mut out = serde_json::Map::new();
            out.insert("__keyCount".to_string(), json!(m.len()));
            for (k, value) in m.iter().take(250) {
                let lk = k.to_ascii_lowercase();
                if (lk == "url" || lk.ends_with("_url") || lk.ends_with("url") || lk == "fallback_api")
                    && value.is_string()
                {
                    out.insert(k.clone(), diagnostic_endpoint_summary(value.as_str().unwrap_or("")));
                } else {
                    out.insert(k.clone(), diagnostic_value_snapshot(value, k, depth + 1));
                }
            }
            if m.len() > 250 { out.insert("__omittedKeyCount".into(), json!(m.len() - 250)); }
            Value::Object(out)
        }
        Value::Array(a) => {
            let rows: Vec<Value> = a.iter().take(80)
                .map(|item| diagnostic_value_snapshot(item, key_hint, depth + 1)).collect();
            json!({"__arrayLength":a.len(),"items":rows,"__omittedItemCount":a.len().saturating_sub(rows.len())})
        }
        Value::String(s) if s.len() > 4096 => json!({
            "__stringTruncated":true,"length":s.len(),
            "sha256":crate::diagnostics::fingerprint_text(s),
            "preview":s.chars().take(256).collect::<String>()
        }),
        _ => v.clone(),
    }
}

pub(crate) fn diagnostic_error_text(raw: &str) -> String {
    // 保留可用于定位的错误文本，但不把可能包含签名 URL 的 query 值写进诊断。
    if let Some(qpos) = raw.find("://") {
        if let Some(query) = raw[qpos..].find('?') {
            let abs = qpos + query;
            let suffix = &raw[abs..];
            if let Some(end) = suffix.find(|c: char| c.is_whitespace() || c == ')' || c == '"' || c == '\'') {
                return format!("{}?query=<omitted>{}", &raw[..abs], &suffix[end..]);
            }
            return format!("{}?query=<omitted>", &raw[..abs]);
        }
    }
    raw.to_string()
}

fn diagnostic_endpoint_summary(raw: &str) -> Value {
    use serde_json::json;
    match url::Url::parse(raw) {
        Ok(u) => json!({
            "scheme":u.scheme(),"host":u.host_str().unwrap_or(""),"port":u.port(),
            "path":u.path(),"queryPresent":u.query().is_some(),
            "queryLength":u.query().map(str::len).unwrap_or(0),
            "queryKeys":u.query_pairs().map(|(k,_)|k.into_owned()).collect::<Vec<_>>()
        }),
        Err(e) => json!({"configuredLength":raw.len(),"configuredSha256":crate::diagnostics::fingerprint_text(raw),"absoluteUrl":false,"parseError":e.to_string()}),
    }
}

fn diagnostic_identity_facts(device: &MiniReelDevice) -> Value {
    serde_json::json!({
        "deviceId":device.device_id,
        "deviceIdLength":device.device_id.len(),
        "deviceIdSha256":crate::diagnostics::fingerprint_text(&device.device_id),
        "installId":device.install_id,
        "installIdLength":device.install_id.len(),
        "installIdSha256":crate::diagnostics::fingerprint_text(&device.install_id),
        "cdid":device.cdid,
        "cdidLength":device.cdid.len(),
        "cdidSha256":crate::diagnostics::fingerprint_text(&device.cdid),
        "openudid":device.openudid,
        "openudidLength":device.openudid.len(),
        "egdi":device.egdi,
        "profileVersion":device.profile_version
    })
}

fn diagnostic_profile(profile: &DeviceProfile) -> Value {
    serde_json::json!({
        "versionCode":profile.version_code,"versionName":profile.version_name,
        "deviceBrand":profile.device_brand,"deviceManufacturer":profile.device_manufacturer,
        "deviceType":profile.device_type,"osVersion":profile.os_version,"osApi":profile.os_api,
        "channel":profile.channel,"resolution":profile.resolution,"dpi":profile.dpi,
        "romVersion":profile.rom_version,"userAgent":profile.ua
    })
}

async fn parse_play_gears(http: &Client, response: &Value, vid: &str) -> Result<Vec<Gear>, String> {
    crate::diagnostics::record("model", "play.model.response_shape", "info",
        "开始分析服务器播放模型结构", serde_json::json!({
            "videoId":vid,"rootShape":diagnostic_value_shape(response),
            "dataShape":diagnostic_value_shape(&response["data"]),
            "videoModelDataShape":diagnostic_value_shape(&response["data"]["video_model_data"]),
            "requestedVideoNodeShape":diagnostic_value_shape(&response["data"][vid]),
            "rootKeys":diagnostic_object_keys(response),
            "dataKeys":diagnostic_object_keys(&response["data"])
        }));
    crate::diagnostics::record("model", "play.model.payload_snapshot", "debug",
        "记录受限的播放响应字段值快照（URL 查询值、凭证字段和原始密钥材料除外）",
        serde_json::json!({
            "videoId":vid,
            "response":diagnostic_value_snapshot(response,"",0)
        }));
    let mut data = &response["data"];
    let vmd = object_or_json(&data["video_model_data"]);
    let data_owned;
    if let Some(m) = vmd {
        crate::diagnostics::record("model", "play.model.video_model_data.unwrap", "debug",
            "video_model_data 可作为对象解析", serde_json::json!({"videoId":vid,"dataKeys":diagnostic_object_keys(&m)}));
        data_owned = m;
        data = &data_owned;
    } else {
        crate::diagnostics::record("model", "play.model.video_model_data.unwrap", "debug",
            "video_model_data 不是可识别的对象/JSON 字符串", serde_json::json!({"videoId":vid,"shape":diagnostic_value_shape(&data["video_model_data"])}));
    }
    let node = &data[vid];
    let node_model = play_model(&node["video_model"]);
    let mut model = node_model;
    if model.is_none() && !node["video_list"].is_null() {
        model = node.as_object().map(|_| node.clone());
    }
    if model.is_none() {
        model = play_model(&data["video_model"]);
    }
    if model.is_none() && !data["video_list"].is_null() {
        model = data.as_object().map(|_| data.clone());
    }
    let model = match model {
        Some(v) => v,
        None => {
            crate::diagnostics::record("model", "play.model.locate", "error",
                "播放响应中没有识别到可用的 video_model/video_list 节点", serde_json::json!({
                    "videoId":vid,"nodeShape":diagnostic_value_shape(node),
                    "videoModelShape":diagnostic_value_shape(&node["video_model"]),
                    "videoListShape":diagnostic_value_shape(&node["video_list"]),
                    "dataShape":diagnostic_value_shape(data),
                    "dataKeys":diagnostic_object_keys(data)
                }));
            return Err("播放节点为空".to_string());
        }
    };
    let raw_rows = play_rows(&model["video_list"]);
    crate::diagnostics::record("model", "play.model.video_list", "info",
        "已定位播放模型候选列表", serde_json::json!({
            "videoId":vid,"modelKeys":diagnostic_object_keys(&model),
            "videoListShape":diagnostic_value_shape(&model["video_list"]),
            "rowCount":raw_rows.len(),
            "firstRows":raw_rows.iter().take(12).map(|v|diagnostic_value_shape(v)).collect::<Vec<_>>(),
            "fallbackApiPresent":!extract_fallback_api(&model["fallback_api"]).is_empty(),
            "encryptInfoShape":diagnostic_value_shape(&raw_rows.first().cloned().unwrap_or(Value::Null)["encrypt_info"])
        }));
    let direct = parse_play_gear_rows(&model, &[]);
    crate::diagnostics::record("model", "play.model.direct_parse", if direct.is_empty() {"error"} else {"info"},
        "直连播放候选解析完成", serde_json::json!({
            "videoId":vid,"inputRows":raw_rows.len(),"parsedGearCount":direct.len(),
            "gears":direct.iter().map(|g|serde_json::json!({
                "definition":g.definition,"codec":g.codec,"width":g.width,"height":g.height,
                "size":g.size,"encrypted":g.encrypted,"spadeAPresent":!g.spade_a.is_empty(),
                "spadeALength":g.spade_a.len(),"spadeASha256":crate::diagnostics::fingerprint_text(&g.spade_a),
                "mainUrl":diagnostic_endpoint_summary(&g.main_url),"backupUrl":diagnostic_endpoint_summary(&g.backup_url),
                "backupUrlCount":g.backup_urls.len()
            })).collect::<Vec<_>>()
        }));
    let mut fallback_gears = Vec::new();
    let fb_api = extract_fallback_api(&model["fallback_api"]);
    if !fb_api.is_empty() {
        crate::diagnostics::record("model", "play.model.fallback.begin", "info",
            "播放模型带有 fallback API，开始尝试", serde_json::json!({"videoId":vid,"fallback":diagnostic_endpoint_summary(&fb_api)}));
        match fetch_compatible_fallback(http, &fb_api).await {
            Ok((inner, seed)) => {
                crate::diagnostics::record("model", "play.model.fallback.response", "info",
                    "fallback API 返回成功", serde_json::json!({
                        "videoId":vid,"responseShape":diagnostic_value_shape(&inner),
                        "responseKeys":diagnostic_object_keys(&inner),
                        "seedLength":seed.len(),"seedSha256":crate::diagnostics::fingerprint_bytes(&seed)
                    }));
                fallback_gears = parse_play_gear_rows(&inner, &seed);
                crate::diagnostics::record("model", "play.model.fallback.parse", if fallback_gears.is_empty() {"warn"} else {"info"},
                    "fallback 播放候选解析完成", serde_json::json!({"videoId":vid,"gearCount":fallback_gears.len()}));
            }
            Err(e) => {
                crate::diagnostics::record("model", "play.model.fallback.error", if direct.is_empty() {"error"} else {"warn"},
                    "fallback API 获取失败", serde_json::json!({"videoId":vid,"fallback":diagnostic_endpoint_summary(&fb_api),"error":e,"directGearCount":direct.len()}));
                if direct.is_empty() {
                    return Err("播放 fallback 取源失败".into());
                }
            }
        }
    } else {
        crate::diagnostics::record("model", "play.model.fallback.skip", "debug",
            "模型未提供可识别的 fallback API", serde_json::json!({"videoId":vid}));
    }
    let mut out = merge_play_gears(direct, fallback_gears);
    let before_codec_filter = out.len();
    if has_compatible_gear(&out) {
        out.retain(|g| !is_bytevc2_codec(&g.codec));
    }
    crate::diagnostics::record("model", "play.model.compatibility_filter", if out.is_empty() {"error"} else {"info"},
        "候选合并和兼容性过滤完成", serde_json::json!({
            "videoId":vid,"beforeCodecFilter":before_codec_filter,"afterCodecFilter":out.len(),
            "compatibleGearPresent":has_compatible_gear(&out),
            "gears":out.iter().map(|g|serde_json::json!({"definition":g.definition,"codec":g.codec,"width":g.width,"height":g.height,"encrypted":g.encrypted,"spadeAPresent":!g.spade_a.is_empty(),"spadeALength":g.spade_a.len(),"spadeASha256":crate::diagnostics::fingerprint_text(&g.spade_a)})).collect::<Vec<_>>()
        }));
    if out.is_empty() {
        crate::diagnostics::record("model", "play.model.empty", "error",
            "模型没有留下可用播放候选", serde_json::json!({"videoId":vid,"inputRows":raw_rows.len(),"directGearCount":before_codec_filter,"fallbackPresent":!fb_api.is_empty()}));
        return Err("播放模型没有直连视频列表".into());
    }
    Ok(out)
}

fn object_or_json(v: &Value) -> Option<Value> {
    if v.is_object() {
        return Some(v.clone());
    }
    if let Some(s) = v.as_str() {
        if let Ok(parsed) = serde_json::from_str::<Value>(s) {
            if parsed.is_object() {
                return Some(parsed);
            }
        }
    }
    None
}

fn play_model(v: &Value) -> Option<Value> {
    object_or_json(v)
}

fn play_rows(v: &Value) -> Vec<Value> {
    match v {
        Value::Array(a) => a.clone(),
        Value::Object(m) => m.values().cloned().collect(),
        Value::String(s) => serde_json::from_str::<Value>(s)
            .ok()
            .map(|p| play_rows(&p))
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

fn parse_play_gear_rows(model: &Value, seed: &[u8]) -> Vec<Gear> {
    let mut out = Vec::new();
    for item in play_rows(&model["video_list"]) {
        let Some(vo) = object_or_json(&item) else {
            continue;
        };
        let meta = object_or_json(&vo["video_meta"]).unwrap_or_else(|| vo.clone());
        let enc = object_or_json(&vo["encrypt_info"]).unwrap_or(Value::Null);
        let def = nz(jstr(&meta["definition"]), jstr(&vo["quality_desc"]));
        let codec = nz(jstr(&meta["codec_type"]), jstr(&vo["codec_type"]));
        let mut width = jnum(&meta["vwidth"]) as i32;
        if width == 0 {
            width = jnum(&vo["width"]) as i32;
        }
        if width == 0 {
            width = jnum(&vo["vwidth"]) as i32;
        }
        let mut height = jnum(&meta["vheight"]) as i32;
        if height == 0 {
            height = jnum(&vo["height"]) as i32;
        }
        if height == 0 {
            height = jnum(&vo["vheight"]) as i32;
        }
        let main_url = play_address(&vo["main_url"], seed);
        if main_url.is_empty() {
            continue;
        }
        let mut backups = Vec::new();
        for key in [
            "backup_url",
            "backup_url_1",
            "backup_url_2",
            "backup_url_3",
            "BackupPlayUrl",
            "backup_url_list",
        ] {
            for addr in play_addresses(&vo[key], seed) {
                if addr != main_url && !backups.contains(&addr) {
                    backups.push(addr);
                }
            }
        }
        let backup_url = backups.first().cloned().unwrap_or_default();
        let spade_a = nz(jstr(&enc["spade_a"]), jstr(&vo["spade_a"]));
        let encrypted = bool_val(&enc["encrypt"]) || bool_val(&vo["encrypt"]);
        out.push(Gear {
            definition: def,
            codec,
            width,
            height,
            size: jnum(&meta["size"]) as i64,
            main_url,
            backup_url,
            backup_urls: backups,
            encrypted,
            spade_a,
        });
    }
    out
}

fn bool_val(v: &Value) -> bool {
    match v {
        Value::Bool(b) => *b,
        Value::String(s) => s.trim().eq_ignore_ascii_case("true") || s.trim() == "1",
        _ => jnum(v) != 0.0,
    }
}

fn decode_play_b64(value: &str) -> Option<Vec<u8>> {
    let t = value.trim();
    STANDARD
        .decode(t)
        .or_else(|_| STANDARD_NO_PAD.decode(t))
        .or_else(|_| URL_SAFE.decode(t))
        .or_else(|_| URL_SAFE_NO_PAD.decode(t))
        .ok()
}

fn play_address(v: &Value, seed: &[u8]) -> String {
    let raw = match v {
        Value::String(s) => s.trim().to_string(),
        Value::Array(a) => a
            .iter()
            .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
            .find(|s| !s.is_empty())
            .unwrap_or_default(),
        _ => String::new(),
    };
    if raw.is_empty() || raw.starts_with("https://") || raw.starts_with("http://") {
        return raw;
    }
    let Some(decoded) = decode_play_b64(&raw) else {
        return raw;
    };
    if !seed.is_empty() && decoded.len() >= 5 && decoded[0] == 0xa8 && decoded[2] == 1 && decoded[3] == 0 {
        let constants = hex::decode("4dd4c2e6b83162090e52b3c7a6733ba41cb2462b829ab58a196b39db57177524f49baf7f08e8d68d26a72e37c1a95a2f1f05a51892aef2949732b62a38aadd58").unwrap();
        let first = Sha512::digest(seed);
        let mut mat = Vec::with_capacity(64 + constants.len());
        mat.extend_from_slice(&first);
        mat.extend_from_slice(&constants);
        let second = Sha512::digest(&mat);
        let cipher_len = (decoded.len() - 4) / 16 * 16;
        if cipher_len > 0 {
            if let Ok(dec) = Aes128CbcDec::new_from_slices(&second[..16], &second[16..32]) {
                let mut buf = decoded[4..4 + cipher_len].to_vec();
                if let Ok(plain) = dec.decrypt_padded_mut::<Pkcs7>(&mut buf) {
                    let s = String::from_utf8_lossy(plain).trim_matches('\0').trim().to_string();
                    if s.starts_with("https://") || s.starts_with("http://") {
                        return s;
                    }
                }
            }
        }
    }
    let text = String::from_utf8_lossy(&decoded).trim().to_string();
    if text.starts_with("https://") || text.starts_with("http://") {
        return text;
    }
    raw
}

fn play_addresses(v: &Value, seed: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    match v {
        Value::String(_) => {
            let a = play_address(v, seed);
            if !a.is_empty() {
                out.push(a);
            }
        }
        Value::Array(arr) => {
            for item in arr {
                for a in play_addresses(item, seed) {
                    if !out.contains(&a) {
                        out.push(a);
                    }
                }
            }
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            for k in keys {
                for a in play_addresses(&map[k], seed) {
                    if !out.contains(&a) {
                        out.push(a);
                    }
                }
            }
        }
        _ => {}
    }
    out
}

fn extract_fallback_api(v: &Value) -> String {
    match v {
        Value::String(s) => {
            let t = s.trim();
            if let Ok(dec) = serde_json::from_str::<Value>(t) {
                if let Some(m) = dec.as_object() {
                    if let Some(fb) = m.get("fallback_api") {
                        let s2 = extract_fallback_api(fb);
                        if !s2.is_empty() {
                            return s2;
                        }
                    }
                } else if let Some(arr) = dec.as_array() {
                    if let Some(first) = arr.first() {
                        return extract_fallback_api(first);
                    }
                }
            }
            t.to_string()
        }
        Value::Array(arr) => arr.first().map(extract_fallback_api).unwrap_or_default(),
        Value::Object(m) => m.get("fallback_api").map(extract_fallback_api).unwrap_or_default(),
        _ => String::new(),
    }
}

fn fallback_codec_url(raw: &str, codec: &str) -> String {
    let (base, query) = raw.split_once('?').unwrap_or((raw, ""));
    let mut kept: Vec<&str> = query
        .split('&')
        .filter(|part| {
            if part.is_empty() {
                return false;
            }
            let name = part.split_once('=').map(|(k, _)| k).unwrap_or(part);
            name != "codec_type" && name != "force_codec"
        })
        .collect();
    kept.push(codec);
    format!("{base}?{}", kept.join("&"))
}

async fn fetch_compatible_fallback(http: &Client, raw: &str) -> Result<(Value, Vec<u8>), String> {
    let mut last_inner = None;
    let mut last_seed = Vec::new();
    let mut last_err = None;
    for codec in [
        "codec_type=1&force_codec=h264",
        "codec_type=1",
        "codec_type=3",
        "codec_type=0&force_codec=h264",
    ] {
        match fetch_play_fallback(http, &fallback_codec_url(raw, codec)).await {
            Ok((cand, seed)) => {
                let rows = play_rows(&cand["video_list"]);
                if !rows.is_empty() && !only_bytevc2_rows(&rows) {
                    return Ok((cand, seed));
                }
                if !rows.is_empty() {
                    last_inner = Some(cand);
                    last_seed = seed;
                }
            }
            Err(e) => last_err = Some(e),
        }
    }
    if let Ok((inner, seed)) = fetch_play_fallback(http, raw).await {
        if !play_rows(&inner["video_list"]).is_empty() {
            return Ok((inner, seed));
        }
    }
    if let Some(inner) = last_inner {
        return Ok((inner, last_seed));
    }
    Err(last_err.unwrap_or_else(|| "fallback 取源失败".into()))
}

async fn fetch_play_fallback(http: &Client, raw: &str) -> Result<(Value, Vec<u8>), String> {
    let u = url::Url::parse(raw.trim()).map_err(|_| "播放 fallback 地址无效".to_string())?;
    let host = u.host_str().unwrap_or("").to_ascii_lowercase();
    if u.scheme() != "https" || (!host.ends_with(".fqnovel.com") && !host.ends_with(".snssdk.com")) {
        return Err("播放 fallback 域名不受支持".into());
    }
    let r = do_request(
        http,
        "GET",
        u.as_str(),
        &[("User-Agent".into(), default_device_profile().ua), ("Accept".into(), "application/json".into())],
        None,
    )
    .await?;
    if r.status != 200 {
        return Err(format!("播放 fallback HTTP {}", r.status));
    }
    let outer = r.json().map_err(|_| "播放 fallback 响应格式异常".to_string())?;
    let inner = if outer["video_info"]["data"].is_object() {
        outer["video_info"]["data"].clone()
    } else if outer["data"].is_object() {
        outer["data"].clone()
    } else {
        return Err("播放 fallback 缺少视频信息".into());
    };
    let enc = jstr(&inner["key_seed"]);
    let seed = if enc.is_empty() {
        Vec::new()
    } else {
        decode_play_b64(&enc).ok_or_else(|| "播放 fallback 密钥格式异常".to_string())?
    };
    Ok((inner, seed))
}

fn only_bytevc2_rows(rows: &[Value]) -> bool {
    if rows.is_empty() {
        return false;
    }
    rows.iter().all(|item| {
        let Some(vo) = object_or_json(item) else {
            return false;
        };
        let codec = nz(jstr(&vo["video_meta"]["codec_type"]), jstr(&vo["codec_type"]));
        is_bytevc2_codec(&codec)
    })
}

fn merge_play_gears(a: Vec<Gear>, b: Vec<Gear>) -> Vec<Gear> {
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut out: Vec<Gear> = Vec::new();
    for gear in a.into_iter().chain(b) {
        let mut key = gear.definition.clone();
        if key.is_empty() {
            key = format!("{}x{}", gear.width, gear.height);
        }
        if key.is_empty() || key == "0x0" {
            key = gear.main_url.clone();
        }
        if let Some(&at) = index.get(&key) {
            if codec_rank(&gear.codec) < codec_rank(&out[at].codec) {
                out[at] = gear;
            }
        } else {
            index.insert(key, out.len());
            out.push(gear);
        }
    }
    out
}

pub fn pick_gear<'a>(gears: &'a [Gear], prefer: &str, limit: i32) -> Option<&'a Gear> {
    let limit = if limit <= 0 { 1080 } else { limit };
    let mut exact: Option<&Gear> = None;
    let mut h264: Option<&Gear> = None;
    let mut best: Option<&Gear> = None;
    for g in gears {
        if is_bytevc2_codec(&g.codec) {
            continue;
        }
        let ss = g.short_side();
        if !prefer.is_empty()
            && g.definition == prefer
            && exact
                .map(|e| codec_rank(&g.codec) < codec_rank(&e.codec))
                .unwrap_or(true)
        {
            exact = Some(g);
        }
        if ss <= 0 || ss > limit {
            continue;
        }
        if is_h264_codec(&g.codec) && better_gear(g, h264) {
            h264 = Some(g);
        }
        if better_gear(g, best) {
            best = Some(g);
        }
    }
    exact.or(h264).or(best)
}

fn better_gear(cand: &Gear, cur: Option<&Gear>) -> bool {
    let Some(c) = cur else { return true };
    if cand.short_side() != c.short_side() {
        return cand.short_side() > c.short_side();
    }
    codec_rank(&cand.codec) < codec_rank(&c.codec)
}

fn codec_rank(codec: &str) -> i32 {
    if is_h264_codec(codec) {
        0
    } else if is_h265_codec(codec) {
        1
    } else if is_bytevc2_codec(codec) {
        3
    } else {
        2
    }
}

fn is_h264_codec(c: &str) -> bool {
    let s = c.trim().to_ascii_lowercase();
    s == "h264" || s == "avc" || s == "avc1" || s.contains("h.264")
}

fn is_h265_codec(c: &str) -> bool {
    let s = c.trim().to_ascii_lowercase();
    s == "h265" || s == "hevc" || s.contains("h.265")
}

pub fn is_bytevc2_codec(c: &str) -> bool {
    let s = c.trim().to_ascii_lowercase();
    s.contains("bytevc") || s.contains("bvc") || s.contains("vvc")
}

fn has_compatible_gear(gears: &[Gear]) -> bool {
    gears.iter().any(|g| !g.main_url.is_empty() && !is_bytevc2_codec(&g.codec))
}

fn category_names(raw: &str) -> String {
    let t = raw.trim();
    if !t.starts_with('[') {
        return t.to_string();
    }
    let Ok(rows) = serde_json::from_str::<Vec<Value>>(t) else {
        return String::new();
    };
    let mut names = Vec::new();
    for r in rows {
        let n = if r.is_object() {
            jstr(&r["name"])
        } else {
            jstr(&r)
        };
        let n = n.trim().to_string();
        if !n.is_empty() && n != "null" {
            names.push(n);
        }
    }
    names.join(",")
}

fn parse_book_info_payload(m: &Value) -> Option<BookInfo> {
    let blocks = m["data"].as_array()?;
    for block in blocks {
        let Some(rows) = block["book_data"].as_array() else {
            continue;
        };
        if let Some(book) = rows.iter().find(|b| b.is_object()) {
            return Some(parse_book_data(book));
        }
    }
    None
}

fn parse_book_data(b: &Value) -> BookInfo {
    let id = first_val_str(&[&b["book_id"], &b["bookId"]]);
    let name = first_val_str(&[&b["book_name"], &b["original_book_name"], &b["name"]]);
    let short_name = {
        let value = first_val_str(&[&b["book_short_name"], &b["short_name"]]);
        if !value.is_empty() {
            value
        } else {
            name.split_once('：')
                .map(|(_, tail)| tail.trim().to_string())
                .filter(|tail| !tail.is_empty())
                .unwrap_or_else(|| name.clone())
        }
    };
    let mut tags = split_tag_list(&first_val_str(&[&b["tags"]]));
    for tag in split_tag_list(&jstr(&b["category"])) {
        if !tags.iter().any(|t| t == &tag) {
            tags.push(tag);
        }
    }
    let creation_status = jstr(&b["creation_status"]);
    BookInfo {
        id,
        short_name,
        name,
        author: first_val_str(&[&b["author"], &b["author_name"]]),
        cover: img_url(&first_val_str(&[
            &b["detail_page_thumb_url"],
            &b["thumb_url"],
            &b["cover"],
        ])),
        intro: first_val_str(&[&b["abstract"], &b["book_abstract_v2"], &b["intro"]]),
        tags,
        read_count: jnum(&b["read_count"]) as i64,
        word_count: jnum(&b["word_number"]) as i64,
        chapter_count: jnum(&b["serial_count"]) as i32,
        score: jstr(&b["score"]),
        status_text: creation_status_text(&creation_status).to_string(),
        creation_status,
    }
}

fn book_from_detail(d: &Detail) -> BookInfo {
    let name = clean_book_name(&d.original_book);
    BookInfo {
        id: d.book_id.clone(),
        short_name: name.clone(),
        name,
        author: d.author.clone(),
        ..Default::default()
    }
}

fn restore_related_works(mut out: RelatedWorks, series_id: &str) -> RelatedWorks {
    out.requested_id = series_id.to_string();
    out.series.retain(|row| row.id != series_id);
    for row in out.series.iter_mut() {
        row.current = false;
    }
    out.total = out.series.len() as i32;
    out
}

fn parse_related_works_payload(m: &Value, requested: &str) -> RelatedWorks {
    let mut out = RelatedWorks {
        requested_id: requested.to_string(),
        ..Default::default()
    };
    let Some(blocks) = m["data"].as_array() else {
        return out;
    };
    let mut seen = HashSet::new();
    for block in blocks {
        let is_related_block = jnum(&block["show_type"]) as i32 == 547
            || jstr(&block["cell_name"]).contains("相关")
            || jstr(&block["cell_name"]).contains("系列");
        if !is_related_block {
            continue;
        }
        let Some(rows) = block["video_data"].as_array() else {
            continue;
        };
        for raw in rows {
            let row = raw
                .get("video_data")
                .filter(|v| v.is_object())
                .unwrap_or(raw);
            let id = first_val_str(&[&row["series_id"], &row["series_id_str"]]);
            if !is_digits(&id) || !seen.insert(id.clone()) {
                continue;
            }
            let content_type = jnum(&row["content_type"]) as i32;
            if !matches!(content_type, 1004 | 1007) {
                continue;
            }
            let title = first_val_str(&[
                &row["series_title"],
                &row["series_name"],
                &row["title"],
            ]);
            if title.is_empty() {
                continue;
            }
            let season_index = jnum(&row["season_index"]) as i32;
            let tag = first_val_str(&[&row["tag_info"]["text"]])
                .trim()
                .to_string();
            let season_label = if !tag.is_empty() {
                tag.clone()
            } else {
                season_label_from_row(row, season_index)
            };
            let episodes = jnum(&row["episode_cnt"]) as i32;
            let vid = jstr(&row["vid"]);
            let upcoming = content_type == 1007
                || episodes <= 0
                || vid.is_empty()
                || row["subscribe_item"].is_object();
            let plays = {
                let p = jnum(&row["play_cnt"]);
                if p > 0.0 {
                    p
                } else {
                    jnum(&row["series_play_cnt"])
                }
            } as i64;
            out.series.push(IpSeries {
                id: id.clone(),
                album_id: String::new(),
                title,
                cover: img_url(&first_val_str(&[
                    &row["cover"],
                    &row["series_cover"],
                    &row["cover_url"],
                ])),
                episodes,
                season_index,
                season_label,
                tag,
                plays,
                current: id == requested,
                upcoming,
                first_vid: vid,
            });
        }
    }
    out.total = out.series.len() as i32;
    out
}

fn creation_status_text(raw: &str) -> &'static str {
    match raw.trim() {
        "0" => "已完结",
        "1" => "连载中",
        _ => "",
    }
}

fn season_label_from_row(row: &Value, season_index: i32) -> String {
    if let Some(arr) = row["secondary_info_list"].as_array() {
        for info in arr {
            let text = jstr(&info["content"]);
            if explicit_season_number(&text) > 0 {
                return text;
            }
        }
    }
    if season_index > 0 {
        format!("第{season_index}季")
    } else {
        String::new()
    }
}

fn split_tag_list(raw: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for token in raw.split([',', '，', '、', '/', ';', '；']) {
        let tag = token.trim();
        if !tag.is_empty() && tag != "null" && !out.iter().any(|t| t == tag) {
            out.push(tag.to_string());
        }
    }
    out
}

fn clean_book_name(raw: &str) -> String {
    let text = raw.trim();
    if let Some(start) = text.find('《') {
        if let Some(end) = text[start..].find('》') {
            let name = &text[start + '《'.len_utf8()..start + end];
            if !name.trim().is_empty() {
                return name.trim().to_string();
            }
        }
    }
    text.to_string()
}

fn collect_series(v: &Value, out: &mut Vec<Series>, seen: &mut HashSet<String>) {
    match v {
        Value::Array(arr) => {
            for e in arr {
                collect_series(e, out, seen);
            }
        }
        Value::Object(map) => {
            let sid = jstr(map.get("series_id").unwrap_or(&Value::Null));
            let title = nz(
                jstr(map.get("series_title").unwrap_or(&Value::Null)),
                nz(
                    jstr(map.get("series_name").unwrap_or(&Value::Null)),
                    jstr(map.get("title").unwrap_or(&Value::Null)),
                ),
            );
            if !sid.is_empty() && sid != "0" && !title.is_empty() && seen.insert(sid.clone()) {
                out.push(Series {
                    id: sid,
                    title,
                    cover: img_url(&nz(
                        jstr(map.get("cover").unwrap_or(&Value::Null)),
                        jstr(map.get("series_cover").unwrap_or(&Value::Null)),
                    )),
                    first_vid: jstr(map.get("vid").unwrap_or(&Value::Null)),
                    episodes: jnum(map.get("episode_cnt").unwrap_or(&Value::Null)) as i32,
                    plays: jnum(&Value::String(nz(
                        jstr(map.get("play_cnt").unwrap_or(&Value::Null)),
                        jstr(map.get("series_play_cnt").unwrap_or(&Value::Null)),
                    ))) as i64,
                    intro: nz(
                        jstr(map.get("video_desc").unwrap_or(&Value::Null)),
                        jstr(map.get("series_intro").unwrap_or(&Value::Null)),
                    ),
                    category: category_names(&jstr(
                        map.get("category_schema").unwrap_or(&Value::Null),
                    )),
                    rank: 0,
                });
            }
            for child in map.values() {
                if child.is_array() || child.is_object() {
                    collect_series(child, out, seen);
                }
            }
        }
        _ => {}
    }
}

fn collect_app_cell(cell: &Value, out: &mut Vec<Series>, seen: &mut HashSet<String>) {
    if !cell.is_object() {
        return;
    }
    let em_re = Regex::new(r"</?em>").unwrap();
    if let Some(arr) = cell["video_data"].as_array() {
        for vo in arr {
            let id = nz(jstr(&vo["series_id"]), jstr(&cell["book_id"]));
            let mut title = nz(jstr(&vo["title"]), jstr(&cell["cell_name"]));
            let hl = jstr(&cell["search_high_light"]["title"]["text"]);
            if !hl.is_empty() {
                title = hl;
            }
            title = em_re.replace_all(&title, "").trim().to_string();
            if id.is_empty() || title.is_empty() || !seen.insert(id.clone()) {
                continue;
            }
            out.push(Series {
                id,
                title,
                cover: img_url(&nz(jstr(&vo["cover"]), jstr(&vo["cover_url"]))),
                intro: jstr(&vo["video_desc"]),
                episodes: jnum(&vo["episode_cnt"]) as i32,
                first_vid: jstr(&vo["vid"]),
                plays: 0,
                category: String::new(),
                rank: 0,
            });
        }
    }
    let raw = jstr(&cell["lynx_data"]);
    if !raw.is_empty() {
        if let Ok(nested) = serde_json::from_str::<Value>(&raw) {
            if let Some(arr) = nested["cell_data"].as_array() {
                for n in arr {
                    collect_app_cell(n, out, seen);
                }
            }
        }
    }
}

fn matches_category(raw: &str, label: &str) -> bool {
    if raw.is_empty() {
        return false;
    }
    match label {
        "历史古代" | "古装" => ["古代", "古风", "古装"].iter().any(|c| raw.contains(c)),
        "校园" => ["校园", "青春"].iter().any(|c| raw.contains(c)),
        _ => raw.contains(label),
    }
}

fn normalize_season_title(s: &str) -> String {
    s.trim()
        .replace('⼀', "一")
        .replace('⼆', "二")
        .replace('⼋', "八")
        .replace('⼗', "十")
        .replace('⻣', "骨")
        .replace('⼑', "刀")
        .replace('⼈', "人")
        .replace('⼤', "大")
        .replace('⼩', "小")
        .replace('⼭', "山")
        .replace('⻛', "风")
        .replace('⻜', "飞")
}

fn explicit_season_number(title: &str) -> i32 {
    let t = normalize_season_title(title);
    let Some(i) = t.find('第') else { return 0 };
    let rest: Vec<char> = t[i + '第'.len_utf8()..].chars().collect();
    let mut n = 0i32;
    let mut end = 0usize;
    for (idx, &r) in rest.iter().enumerate() {
        if r.is_ascii_digit() {
            n = n * 10 + (r as i32 - '0' as i32);
            end = idx + 1;
        } else {
            let v = match r {
                '一' => Some(1),
                '二' | '两' => Some(2),
                '三' => Some(3),
                '四' => Some(4),
                '五' => Some(5),
                '六' => Some(6),
                '七' => Some(7),
                '八' => Some(8),
                '九' => Some(9),
                '十' => Some(10),
                _ => None,
            };
            if let Some(val) = v {
                if r == '十' {
                    n = if n == 0 { 10 } else { n * 10 };
                } else {
                    n += val;
                }
                end = idx + 1;
            } else {
                break;
            }
        }
    }
    if n <= 0 || end >= rest.len() || (rest[end] != '季' && rest[end] != '部') {
        return 0;
    }
    n
}

fn season_number_from_vd(vd: &Value, title: &str) -> i32 {
    if let Some(arr) = vd["secondary_infos"].as_array() {
        for info in arr {
            if jnum(&info["data_type"]) as i64 == 43 {
                let n = explicit_season_number(&jstr(&info["content"]));
                if n > 0 {
                    return n;
                }
            }
        }
    }
    explicit_season_number(title)
}

fn assign_season_numbers(out: &mut [Season]) {
    let mut used = HashSet::new();
    let mut fixed = vec![false; out.len()];
    let mut max_n = 0;
    for (i, s) in out.iter().enumerate() {
        if s.number > 0 && used.insert(s.number) {
            fixed[i] = true;
            max_n = max_n.max(s.number);
        }
    }
    for (i, s) in out.iter_mut().enumerate() {
        if fixed[i] {
            continue;
        }
        let mut cand = (i as i32) + 1;
        if cand <= 0 || used.contains(&cand) {
            cand = max_n + 1;
        }
        while used.contains(&cand) {
            cand += 1;
        }
        s.number = cand;
        used.insert(cand);
        max_n = max_n.max(cand);
    }
}

fn mark_current_season(mut list: Vec<Season>, series_id: &str) -> Vec<Season> {
    for s in &mut list {
        s.current = s.id == series_id;
    }
    list
}

fn merge_json(base: Option<&Value>, over: Option<&Value>) -> Option<Value> {
    match (base, over) {
        (None, None) => None,
        (Some(b), None) => Some(b.clone()),
        (None, Some(o)) => Some(o.clone()),
        (Some(Value::Object(bm)), Some(Value::Object(om))) => {
            let mut out = bm.clone();
            for (k, v) in om {
                let merged = merge_json(out.get(k), Some(v)).unwrap_or_else(|| v.clone());
                out.insert(k.clone(), merged);
            }
            Some(Value::Object(out))
        }
        (Some(_), Some(o)) => Some(o.clone()),
    }
}

fn comment_text(v: &Value) -> String {
    match v {
        Value::String(s) => {
            let t = s.trim();
            if t.starts_with('{') || t.starts_with("[{") {
                if let Ok(j) = serde_json::from_str::<Value>(t) {
                    return comment_text(&j);
                }
            }
            s.clone()
        }
        Value::Array(arr) => arr.iter().map(comment_text).collect::<Vec<_>>().join(""),
        Value::Object(map) => {
            for k in ["text", "content", "description"] {
                if let Some(val) = map.get(k) {
                    let t = comment_text(val);
                    if !t.trim().is_empty() {
                        return t;
                    }
                }
            }
            String::new()
        }
        _ => String::new(),
    }
}


#[allow(dead_code)]
fn _unused_content_keep() {
    let _ = build_http_client;
    let _ = check_ok;
}


const DANMAKU_FALLBACK_DURATION_MS: i64 = 60 * 60 * 1000;
const DANMAKU_MAX_DURATION_MS: i64 = 24 * 60 * 60 * 1000;
const DANMAKU_MAX_ITEMS: usize = 10_000;
const DANMAKU_MAX_EMPTY_PAGES: usize = 5;
const DANMAKU_POOL_SIZE: usize = 3;
const DANMAKU_PROBE_CANDIDATES: usize = 6;
const DANMAKU_RETRY_CANDIDATES: usize = 4;

fn make_candidate_danmaku_device(base: &Device) -> Device {
    let mut rng = rand::thread_rng();
    let tail_id: u64 = rng.gen_range(10_000_000_000_000_000..99_999_999_999_999_999);
    let tail_iid: u64 = rng.gen_range(10_000_000_000_000_000..99_999_999_999_999_999);
    let openudid: u64 = rng.gen();
    Device {
        id: format!("75{tail_id:017}"),
        iid: format!("75{tail_iid:017}"),
        cdid: Uuid::new_v4().to_string(),
        openudid: format!("{openudid:016x}"),
        clientudid: Uuid::new_v4().to_string(),
        region: base.region.clone(),
        egdi: base.egdi.clone(),
        last_config_time: base.last_config_time,
    }
}

/// 合并多设备全集弹幕：跨设备仅按非空 `comment_id` 去重（保留首次出现的条目，主设备优先）；绝不按文本去重，无 ID 条目全部保留。
fn merge_danmaku_pages(pages: Vec<DanmakuPage>, fallback_start_ms: i64) -> DanmakuPage {
    let mut all_items: Vec<DanmakuItem> = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut total: i64 = 0;
    let mut first_start: Option<i64> = None;
    let mut last_end: i64 = 0;

    for page in pages {
        if first_start.is_none() {
            first_start = Some(page.start_ms);
        }
        if page.end_ms > last_end {
            last_end = page.end_ms;
        }
        if page.total > total {
            total = page.total;
        }
        for it in page.items {
            if !it.id.is_empty() && !seen_ids.insert(it.id.clone()) {
                continue;
            }
            all_items.push(it);
            if all_items.len() >= DANMAKU_MAX_ITEMS {
                break;
            }
        }
        if all_items.len() >= DANMAKU_MAX_ITEMS {
            break;
        }
    }
    all_items.sort_by_key(|x| x.offset_ms);
    DanmakuPage {
        items: all_items,
        start_ms: first_start.unwrap_or(fallback_start_ms.max(0)),
        end_ms: last_end,
        total,
        has_more: false,
        cursor: String::new(),
        next_ms: 0,
    }
}
const DANMAKU_HEADERS: &[(&str, &str)] = &[
    ("Comment-Source", "601"),
    ("Server-Channel", "1000"),
    ("Sdk-Version", "2"),
];

const COMMENT_HEADERS: &[(&str, &str)] = &[
    ("Comment-Source", "4"),
    ("Server-Channel", "18"),
    ("Sdk-Version", "2"),
];

fn check_comment_result(m: &Value, action: &str) -> Result<(), String> {
    let code = jnum(&m["code"]) as i64;
    if code == 103006 {
        return Err("登录态已失效，请重新登录".into());
    }
    if code != 0 {
        let msg = jstr(&m["message"]);
        return Err(if msg.is_empty() {
            format!("评论{action}失败（code={code}）")
        } else {
            msg
        });
    }
    let base = jnum(&m["BaseResp"]["StatusCode"]) as i64;
    if base != 0 {
        return Err(format!("评论{action}未成功（status={base}）"));
    }
    Ok(())
}

fn comment_avatar(base: &Value) -> String {
    for k in ["expand_user_avatar", "user_avatar", "avatar"] {
        let v = &base[k];
        if v.is_string() {
            let s = img_url(&jstr(v));
            if !s.is_empty() {
                return s;
            }
        }
        if let Some(list) = v["url_list"].as_array() {
            for u in list {
                let s = img_url(&jstr(u));
                if !s.is_empty() {
                    return s;
                }
            }
        }
    }
    String::new()
}


fn collect_images(c: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    let sources = [
        &c["common"]["content"]["image_data_list"]["image_data"],
        &c["image_data"],
        &c["image_list"],
        &c["common"]["content"]["image_list"],
    ];
    for src in sources {
        if let Some(arr) = src.as_array() {
            for it in arr {
                // 优先用 web_url/web_uri 的 jpeg/webp 变体；expand_web_url 常是 HEIC，
                // 浏览器无法解码。
                let mut url = first_val_str(&[
                    &it["web_url"],
                    &it["web_uri"],
                    &it["dynamic_url"],
                    &it["expand_web_url"],
                    &it["url"],
                ]);
                if url.trim().is_empty() {
                    continue;
                }
                if url.to_ascii_lowercase().contains(".heic") {
                    let alt = first_val_str(&[&it["web_uri"], &it["web_url"], &it["dynamic_url"]]);
                    if !alt.to_ascii_lowercase().contains(".heic") {
                        url = alt;
                    }
                    if url.to_ascii_lowercase().contains(".heic") {
                        continue;
                    }
                }
                let mut thumb = first_val_str(&[&it["web_url"], &it["web_uri"], &it["dynamic_url"]]);
                if thumb.is_empty() { thumb = url.clone(); }
                out.push(serde_json::json!({
                    "url": img_url(&url),
                    "thumb": img_url(&thumb),
                    "width": (jnum(&it["width"]) as i64).max(0),
                    "height": (jnum(&it["height"]) as i64).max(0),
                    "id": jstr(&it["id"]),
                    "imageType": (jnum(&it["image_type"]) as i64).max(0),
                }));
            }
        }
    }
    out
}
fn normalize_suggest_query(raw: &str) -> String {
    raw.replace('·', " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_unavailable_detail_err(msg: &str) -> bool {
    let m = msg.trim();
    ["服务异常", "详情不可用", "详情节点为空", "剧集编号无效", "下架", "不存在", "已删除", "未找到"]
        .iter()
        .any(|k| m.contains(k))
}

fn is_pinyin_like(q: &str) -> bool {
    let mut has_ascii_alpha = false;
    for ch in q.chars() {
        if ch.is_ascii_alphabetic() {
            has_ascii_alpha = true;
        } else if ch.is_ascii_digit() || ch == ' ' || ch == '·' || ch == '\'' {
            continue;
        } else {
            return false;
        }
    }
    has_ascii_alpha
}

fn matches_query_any(items: &[Series], query: &str) -> bool {
    let key: String = query
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '·')
        .flat_map(|c| c.to_lowercase())
        .collect();
    if key.is_empty() {
        return true;
    }
    let chars: Vec<char> = key.chars().collect();
    items.iter().any(|s| {
        let hay = format!("{} {} {}", s.title, s.intro, s.category)
            .replace(' ', "")
            .to_lowercase();
        if hay.contains(&key) {
            return true;
        }
        // 长查询词允许任意 2 字片段命中（兼容剧名简称/带标点/带空格）
        if chars.len() >= 2 {
            for w in chars.windows(2) {
                let seg: String = w.iter().collect();
                if hay.contains(&seg) {
                    return true;
                }
            }
        }
        false
    })
}

/// App 签名整剧剧评条目归一化（`/reading/ugc/novel_comment/book/v1/` 的 `NovelComment`）。
fn render_app_book_review(row: &Value) -> Option<Value> {
    let id = first_val_str(&[&row["comment_id"], &row["id"]])
        .trim()
        .to_string();
    let text = comment_text(&row["text"]).trim().to_string();
    let text = if text.is_empty() {
        comment_text(&row["content"]).trim().to_string()
    } else {
        text
    };
    if id.is_empty() || text.is_empty() {
        return None;
    }
    let user_info = &row["user_info"];
    let user = first_val_str(&[
        &user_info["user_name"],
        &user_info["screen_name"],
        &user_info["name"],
        &row["user_name"],
    ])
    .trim()
    .to_string();
    let avatar = img_url(
        first_val_str(&[
            &user_info["user_avatar"],
            &user_info["avatar_url"],
            &user_info["avatar"],
        ])
        .trim(),
    );
    let rating = (jnum(&row["score"]) as i64).clamp(0, 10);
    let score = if rating > 0 {
        rating.to_string()
    } else {
        String::new()
    };
    let likes = {
        let a = jnum(&row["digg_count"]) as i64;
        if a > 0 {
            a
        } else {
            jnum(&row["common_stat"]["digg_count"]) as i64
        }
    }
    .max(0);
    let reply_count = {
        let a = jnum(&row["reply_count"]) as i64;
        if a > 0 {
            a
        } else {
            jnum(&row["common_stat"]["reply_count"]) as i64
        }
    }
    .max(0);
    let created = (jnum(&row["create_timestamp"]) as i64).max(0);
    Some(serde_json::json!({
        "id": id,
        "user": if user.is_empty() { "红果观众".to_string() } else { user },
        "avatar": avatar,
        "text": text,
        "rating": rating,
        "score": score,
        "likes": likes,
        "replyCount": reply_count,
        "created": created,
        "isMine": false,
    }))
}

/// 官网 PC 整剧剧评条目归一化：保留公开昵称、头像、1-10 评分与点赞/回复数。
fn render_web_review(row: &Value) -> Option<Value> {
    let id = jstr(&row["id"]).trim().to_string();
    let text = comment_text(&row["content"]).trim().to_string();
    if id.is_empty() || text.is_empty() {
        return None;
    }
    let rating = (jnum(&row["rating"]) as i64).clamp(0, 10);
    Some(serde_json::json!({
        "id": id,
        "text": text,
        "user": jstr(&row["user_name"]).trim().to_string(),
        "avatar": img_url(&jstr(&row["user_avatar"])),
        "likes": (jnum(&row["digg_count"]) as i64).max(0),
        "liked": false,
        "created": (jnum(&row["create_time"]) as i64).max(0),
        "isMine": false,
        "images": Vec::<Value>::new(),
        "replyCount": (jnum(&row["reply_count"]) as i64).max(0),
        "serviceId": "",
        "score": if rating > 0 { rating.to_string() } else { String::new() },
        "rating": rating,
    }))
}

/// 官网 PC 整剧剧评回复归一化：保留公开昵称、头像与点赞/回复数。
fn render_web_review_reply(row: &Value) -> Option<Value> {
    let id = jstr(&row["id"]).trim().to_string();
    let text = comment_text(&row["content"]).trim().to_string();
    if id.is_empty() || text.is_empty() {
        return None;
    }
    Some(serde_json::json!({
        "id": id,
        "text": text,
        "user": jstr(&row["user_name"]).trim().to_string(),
        "avatar": img_url(&jstr(&row["user_avatar"])),
        "likes": (jnum(&row["digg_count"]) as i64).max(0),
        "liked": false,
        "created": (jnum(&row["create_time"]) as i64).max(0),
        "isMine": false,
        "images": Vec::<Value>::new(),
        "replyCount": (jnum(&row["reply_count"]) as i64).max(0),
        "serviceId": "",
    }))
}

fn render_comment(c: &Value, force_mine: bool) -> Value {
    let common = &c["common"];
    let base = &common["user_info"]["base_info"];
    let text = comment_text(&common["content"]).trim().to_string();

    serde_json::json!({
        "id": first_val_str(&[&c["comment_id"], &c["reply_id"], &c["id"]]),
        "text": text,
        "user": first_val_str(&[&base["user_name"], &common["user_info"]["user_name"]]),
        "avatar": comment_avatar(base),
        "likes": (jnum(&c["stat"]["digg_count"]) as i64).max(0),
        "liked": c["user_action"]["user_digg"].as_bool().unwrap_or(false)
            || jnum(&c["user_action"]["user_digg"]) > 0.0,
        "created": (jnum(&common["create_timestamp"]) as i64).max(0),
        "isMine": force_mine,
        "images": collect_images(c),
        "replyCount": (jnum(&c["stat"]["reply_count"]) as i64).max(0)
            .max((jnum(&common["reply_count"]) as i64).max(0)),
        "serviceId": first_val_str(&[&common["service_id"], &c["service_id"]])
    })
}


fn render_reply(row: &Value) -> Value {
    let c = if row["reply"].is_object() { &row["reply"] } else { row };
    let common = if c["common"].is_object() { &c["common"] } else { &c["Common"] };
    let base = &common["user_info"]["base_info"];
    serde_json::json!({
        "id": first_val_str(&[&c["reply_id"], &c["comment_id"]]),
        "text": comment_text(&common["content"]).trim().to_string(),
        "user": first_val_str(&[&base["user_name"], &common["user_info"]["user_name"]]),
        "avatar": comment_avatar(base),
        "likes": (jnum(&c["stat"]["digg_count"]) as i64).max(0),
        "liked": c["user_action"]["user_digg"].as_bool().unwrap_or(false),
        "created": (jnum(&common["create_timestamp"]) as i64).max(0),
        "images": collect_images(c),
        "isMine": first_val_str(&[&common["user_tag"], &common["user_info"]["user_tag"]]).contains('我')
    })
}

fn parse_comment_list(d: &Value) -> (Vec<Value>, String, bool, i64) {
    let mut items = Vec::new();
    if let Some(rows) = d["data_list"].as_array() {
        for row in rows {
            let c = &row["comment"];
            if !c.is_object() {
                continue;
            }
            let item = render_comment(c, false);
            if jstr(&item["id"]).is_empty() || jstr(&item["text"]).is_empty() {
                continue;
            }
            items.push(item);
        }
    }
    let info = &d["common_list_info"];
    let cursor = jstr(&info["cursor"]);
    let has_more = info["has_more"].as_bool().unwrap_or(false) || jnum(&info["has_more"]) > 0.0;
    let total = (jnum(&info["total"]) as i64).max(0);
    (items, cursor, has_more, total)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DanmakuCursor {
    e: String,
    d: i64,
    t: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    n: String,
}

fn encode_danmaku_cursor(c: &DanmakuCursor) -> String {
    let raw = serde_json::to_vec(c).unwrap_or_default();
    format!("m1.{}", URL_SAFE_NO_PAD.encode(raw))
}

fn decode_danmaku_cursor(token: &str) -> Result<DanmakuCursor, String> {
    let payload = token
        .strip_prefix("m1.")
        .ok_or_else(|| "弹幕分页游标无效".to_string())?;
    let raw = URL_SAFE_NO_PAD
        .decode(payload)
        .map_err(|_| "弹幕分页游标无效".to_string())?;
    let c: DanmakuCursor =
        serde_json::from_slice(&raw).map_err(|_| "弹幕分页游标无效".to_string())?;
    if !is_digits(&c.e) || c.t <= 0 || c.d <= 0 {
        return Err("弹幕分页游标无效".to_string());
    }
    Ok(c)
}

struct ParsedDanmakuPage {
    items: Vec<DanmakuItem>,
    start_ms: i64,
    end_ms: i64,
    total: i64,
    has_more: Option<bool>,
    next_ms: Option<i64>,
    raw_cursor: String,
}


fn first_val_str(vals: &[&Value]) -> String {
    for v in vals {
        let s = jstr(v);
        if !s.trim().is_empty() {
            return s;
        }
    }
    String::new()
}

fn clean_danmaku_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        let code = ch as u32;
        if code < 0x20 || code == 0x7f || ch == '\u{2028}' || ch == '\u{2029}' {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out.trim().to_string()
}

fn normalize_danmaku_color(val: Option<&Value>) -> String {
    let Some(v) = val else {
        return "#FFFFFF".to_string();
    };
    if let Some(n) = v.as_i64() {
        if n >= 0 {
            return format!("#{:06X}", n & 0xFFFFFF);
        }
        return "#FFFFFF".to_string();
    }
    if let Some(s) = v.as_str() {
        return normalize_danmaku_color_str(s);
    }
    "#FFFFFF".to_string()
}

fn normalize_danmaku_color_str(s: &str) -> String {
    let t = s.trim();
    if t.is_empty() {
        return "#FFFFFF".to_string();
    }
    if t.len() == 7 && t.starts_with('#') && t[1..].bytes().all(|b| b.is_ascii_hexdigit()) {
        return t.to_ascii_uppercase();
    }
    if t.len() == 4 && t.starts_with('#') && t[1..].bytes().all(|b| b.is_ascii_hexdigit()) {
        let b = t.as_bytes();
        return format!(
            "#{}{}{}{}{}{}",
            b[1] as char, b[1] as char, b[2] as char, b[2] as char, b[3] as char, b[3] as char
        )
        .to_ascii_uppercase();
    }
    if let Some(hex_s) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        if let Ok(n) = u64::from_str_radix(hex_s, 16) {
            return format!("#{:06X}", n & 0xFFFFFF);
        }
    }
    if let Ok(n) = t.parse::<u64>() {
        return format!("#{:06X}", n & 0xFFFFFF);
    }
    "#FFFFFF".to_string()
}

fn normalize_danmaku_mode_str(s: &str) -> String {
    match s.trim().to_ascii_lowercase().as_str() {
        "top" | "2" | "fix_top" | "顶部" => "top".to_string(),
        "bottom" | "3" | "fix_bottom" | "底部" => "bottom".to_string(),
        _ => "scroll".to_string(),
    }
}

fn extract_danmaku_mode(holders: &[&Value]) -> String {
    for h in holders {
        if !h.is_object() {
            continue;
        }
        for k in ["mode", "danmaku_type", "position", "fix_type", "danmaku_position"] {
            if let Some(v) = h.get(k) {
                if !v.is_null() {
                    let token = jstr(v);
                    if !token.is_empty() {
                        let m = normalize_danmaku_mode_str(&token);
                        if m != "scroll" {
                            return m;
                        }
                    }
                }
            }
        }
    }
    "scroll".to_string()
}

fn extract_danmaku_color(holders: &[&Value]) -> String {
    for h in holders {
        if !h.is_object() {
            continue;
        }
        for k in ["color", "font_color", "text_color", "col"] {
            if let Some(v) = h.get(k) {
                if !v.is_null() {
                    return normalize_danmaku_color(Some(v));
                }
            }
        }
    }
    "#FFFFFF".to_string()
}

fn parse_optional_bool(v: &Value) -> Option<bool> {
    if let Some(b) = v.as_bool() {
        return Some(b);
    }
    if let Some(n) = v.as_i64() {
        return Some(n != 0);
    }
    if let Some(s) = v.as_str() {
        let t = s.trim().to_ascii_lowercase();
        if matches!(t.as_str(), "1" | "true" | "yes") {
            return Some(true);
        }
        if matches!(t.as_str(), "0" | "false" | "no") {
            return Some(false);
        }
    }
    None
}

fn parse_optional_i64(v: &Value) -> Option<i64> {
    if let Some(n) = v.as_i64() {
        return Some(n);
    }
    if let Some(n) = v.as_u64() {
        return i64::try_from(n).ok();
    }
    if let Some(f) = v.as_f64() {
        if f.is_finite() {
            return Some(f as i64);
        }
    }
    if let Some(s) = v.as_str() {
        return s.trim().parse::<i64>().ok();
    }
    None
}

fn parse_danmaku_response(
    payload: &Value,
    ep_vid: &str,
    my_uid: &str,
    owned_ids: &HashSet<String>,
) -> Result<ParsedDanmakuPage, String> {
    let code = jnum(&payload["code"]) as i64;
    if code != 0 {
        let msg = jstr(&payload["message"]);
        return Err(if msg.is_empty() {
            format!("弹幕接口拒绝请求（code={code}）")
        } else {
            msg
        });
    }
    let data = &payload["data"];
    if !data.is_object() {
        return Ok(ParsedDanmakuPage {
            items: Vec::new(),
            start_ms: 0,
            end_ms: 0,
            total: 0,
            has_more: Some(false),
            next_ms: None,
            raw_cursor: String::new(),
        });
    }

    let mut next_ms = parse_optional_i64(&data["extra"]["next_query_danmaku_list_time"]);
    let info = &data["common_list_info"];
    let has_more = parse_optional_bool(&info["has_more"]);
    let raw_cursor = if let Some(s) = info["cursor"].as_str() {
        s.to_string()
    } else if info["cursor"].is_object() {
        serde_json::to_string(&info["cursor"]).unwrap_or_default()
    } else {
        String::new()
    };

    let mut start_ms: i64 = 0;
    let mut end_ms: i64 = 0;
    let mut total: i64 = 0;
    if let Ok(cur_obj) = serde_json::from_str::<Value>(&raw_cursor) {
        if cur_obj.is_object() {
            start_ms = parse_optional_i64(&cur_obj["start_offset_time"]).unwrap_or(0);
            end_ms = parse_optional_i64(&cur_obj["end_offset_time"]).unwrap_or(0);
            total = parse_optional_i64(&cur_obj["danmaku_count"]).unwrap_or(0);
            for k in ["end_offset_time", "next_offset_time", "offset"] {
                if let Some(cand) = parse_optional_i64(&cur_obj[k]) {
                    if next_ms.is_none_or(|cur| cand > cur) {
                        next_ms = Some(cand);
                    }
                    break;
                }
            }
        }
    }
    if has_more == Some(false) {
        next_ms = None;
    }
    if next_ms.is_some_and(|n| n <= 0) {
        next_ms = None;
    }

    let mut items = Vec::new();
    if let Some(rows) = data["data_list"].as_array() {
        for row in rows {
            let c = &row["comment"];
            if !c.is_object() {
                continue;
            }
            let common = &c["common"];
            let gid = jstr(&common["group_id"]);
            if !gid.is_empty() && !ep_vid.is_empty() && gid != ep_vid {
                continue;
            }
            if !common["status"].is_null() && jstr(&common["status"]) != "1" {
                continue;
            }
            let expand = &c["expand"];
            let offset_ms = match parse_optional_i64(&expand["offset_time"])
                .or_else(|| parse_optional_i64(&c["offset_time"]))
            {
                Some(v) if v >= 0 => v,
                _ => continue,
            };
            let text = clean_danmaku_text(&jstr(&common["content"]["text"]));
            if text.is_empty() || text.chars().count() > 200 {
                continue;
            }
            let id = jstr(&c["comment_id"]);
            let likes = parse_optional_i64(&c["stat"]["digg_count"]).unwrap_or(0).max(0);
            let plus_ones = parse_optional_i64(&c["stat"]["add_one_count"]).unwrap_or(0).max(0);
            let liked = parse_optional_bool(&c["user_action"]["user_digg"]).unwrap_or(false);
            let author_uid = first_val_str(&[
                &common["user_info"]["base_info"]["user_id"],
                &common["user_info"]["user_id"],
                &c["user_id"],
            ]);
            let is_mine = (!my_uid.is_empty() && author_uid == my_uid)
                || (!id.is_empty() && owned_ids.contains(&id));
            let created_at = parse_optional_i64(&common["create_timestamp"]).unwrap_or(0).max(0);
            let color = extract_danmaku_color(&[&common["content"], common, expand, c]);
            let mode = extract_danmaku_mode(&[row, c, expand]);
            items.push(DanmakuItem {
                id,
                text,
                offset_ms,
                likes,
                plus_ones,
                liked,
                is_mine,
                color,
                mode,
                created_at,
            });
        }
    }
    items.sort_by_key(|x| x.offset_ms);
    Ok(ParsedDanmakuPage {
        items,
        start_ms,
        end_ms,
        total,
        has_more,
        next_ms,
        raw_cursor,
    })
}

#[cfg(test)]
mod series_reviews_tests {
    use super::*;

    #[test]
    fn render_web_review_keeps_identity_rating_and_counts() {
        let row = serde_json::json!({
            "id": "7705685502448993049",
            "user_name": "江影沉沉",
            "user_avatar": "http://p3-reading-sign.fqnovelpic.com/foo~tplv-s.jpeg?x=1",
            "rating": 10,
            "content": "好看[赞]",
            "digg_count": "238",
            "reply_count": "3",
            "create_time": "1794124600"
        });
        let item = render_web_review(&row).expect("review");
        assert_eq!(item["id"], "7705685502448993049");
        assert_eq!(item["user"], "江影沉沉");
        assert!(item["avatar"].as_str().unwrap().starts_with("https://"));
        assert_eq!(item["rating"], 10);
        assert_eq!(item["score"], "10");
        assert_eq!(item["likes"], 238);
        assert_eq!(item["replyCount"], 3);
        assert_eq!(item["created"], 1794124600);
        assert_eq!(item["liked"], false);
        assert_eq!(item["isMine"], false);
    }

    #[test]
    fn render_web_review_skips_empty_id_or_text() {
        assert!(render_web_review(&serde_json::json!({ "id": "1", "content": "  " })).is_none());
        assert!(render_web_review(&serde_json::json!({ "id": "", "content": "hi" })).is_none());
    }

    #[test]
    fn render_web_review_without_rating_has_empty_score() {
        let row = serde_json::json!({
            "id": "1",
            "content": "ok",
            "user_name": "观众",
            "user_avatar": ""
        });
        let item = render_web_review(&row).expect("review");
        assert_eq!(item["rating"], 0);
        assert_eq!(item["score"], "");
    }

    #[test]
    fn render_web_review_reply_keeps_identity_and_counts() {
        let row = serde_json::json!({
            "id": "7716060244851606334",
            "user_name": "不好意思我这人说话直",
            "user_avatar": "http://p3-reading-sign.fqnovelpic.com/foo~tplv-s.jpeg?x=1",
            "content": "还有一点我觉得也值得夸一下",
            "digg_count": "4",
            "reply_count": "0",
            "create_time": "1796540398"
        });
        let item = render_web_review_reply(&row).expect("reply");
        assert_eq!(item["id"], "7716060244851606334");
        assert_eq!(item["user"], "不好意思我这人说话直");
        assert!(item["avatar"].as_str().unwrap().starts_with("https://"));
        assert_eq!(item["likes"], 4);
        assert_eq!(item["created"], 1796540398);
        assert_eq!(item["liked"], false);
        assert_eq!(item["isMine"], false);
        assert_eq!(item["replyCount"], 0);
        assert!(item.get("rating").is_none());
    }

    #[test]
    fn render_web_review_reply_skips_empty_id_or_text() {
        assert!(render_web_review_reply(&serde_json::json!({ "id": "1", "content": " " })).is_none());
        assert!(render_web_review_reply(&serde_json::json!({ "id": "", "content": "hi" })).is_none());
    }

    #[test]
    fn update_options_evicts_affected_caches() {
        let dir = std::env::temp_dir().join(format!("lvguo-opt-cache-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let http = build_http_client(5);
        let config = default_playback_config();
        let devices = Arc::new(DeviceStore::new_with_profile(
            &dir,
            http.clone(),
            config.device_profile.clone(),
        ));
        let content = Content::new_with_config(http, devices, config);
        let ttl = Duration::from_secs(600);
        content.put_cached(
            "series_reviews:https://a.example:1:0:20".into(),
            CacheVal::Json(serde_json::json!({ "ok": 1 })),
            ttl,
        );
        content.put_cached(
            "series_review_replies:https://a.example:2:0:20".into(),
            CacheVal::Json(serde_json::json!({ "ok": 2 })),
            ttl,
        );
        content.put_cached(
            "related_works:123".into(),
            CacheVal::Json(serde_json::json!({ "ok": 3 })),
            ttl,
        );
        content.put_cached(
            "book_info:123".into(),
            CacheVal::Json(serde_json::json!({ "ok": 4 })),
            ttl,
        );

        // Changing seriesReviewsBaseUrl evicts review caches but leaves related/book_info intact.
        let mut opts = CoreOptions {
            series_reviews_base_url: Some("https://b.example".into()),
            ..Default::default()
        };
        content.update_options(opts.clone());
        assert!(content.get_cached("series_reviews:https://a.example:1:0:20").is_none());
        assert!(content.get_cached("series_review_replies:https://a.example:2:0:20").is_none());
        assert!(content.get_cached("related_works:123").is_some());
        assert!(content.get_cached("book_info:123").is_some());

        // Setting relatedWorksCacheTtlSecs to 0 evicts related_works and book_info; re-enabling does not resurrect them.
        opts.related_works_cache_ttl_secs = Some(0);
        content.update_options(opts.clone());
        assert!(content.get_cached("related_works:123").is_none());
        assert!(content.get_cached("book_info:123").is_none());
        opts.related_works_cache_ttl_secs = Some(600);
        content.update_options(opts);
        assert!(content.get_cached("related_works:123").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod live_series_reviews_tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires live upstream network"]
    async fn live_series_reviews_return_public_identity_and_rating() {
        // 用仓库 target 目录，避免部分沙箱环境禁止在系统临时目录创建子目录。
        let root = std::env::current_dir()
            .unwrap_or_else(|_| std::env::temp_dir())
            .join("target");
        let dir = root.join(format!("lvguo-reviews-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let http = build_http_client(15);
        let config = default_playback_config();
        let devices = Arc::new(DeviceStore::new_with_profile(
            &dir,
            http.clone(),
            config.device_profile.clone(),
        ));
        let content = Content::new_with_config(http, devices, config);

        let page = content
            .series_reviews("7703820735365532734", 0, 20)
            .await
            .expect("series_reviews should succeed");
        let items = page["items"].as_array().expect("items");
        assert!(!items.is_empty(), "expected non-empty series reviews");
        assert!(page["total"].as_i64().unwrap_or(0) > 0, "expected total");
        let first = &items[0];
        assert!(!first["user"].as_str().unwrap_or("").is_empty(), "expected user name");
        assert!(!first["avatar"].as_str().unwrap_or("").is_empty(), "expected avatar");
        assert!(first["rating"].as_i64().unwrap_or(0) >= 0, "expected rating");
        println!(
            "series reviews: total={}, first_user={}, first_rating={}, first_likes={}",
            page["total"],
            first["user"],
            first["rating"],
            first["likes"]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    #[ignore = "requires live upstream network"]
    async fn live_series_review_replies_return_public_identity() {
        let root = std::env::current_dir()
            .unwrap_or_else(|_| std::env::temp_dir())
            .join("target");
        let dir = root.join(format!("lvguo-replies-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let http = build_http_client(15);
        let config = default_playback_config();
        let devices = Arc::new(DeviceStore::new_with_profile(
            &dir,
            http.clone(),
            config.device_profile.clone(),
        ));
        let content = Content::new_with_config(http, devices, config);

        let page = content
            .series_review_replies("7705685502448993049", 0, 20)
            .await
            .expect("series_review_replies should succeed");
        let items = page["items"].as_array().expect("items");
        assert!(!items.is_empty(), "expected non-empty series review replies");
        let first = &items[0];
        assert!(!first["user"].as_str().unwrap_or("").is_empty(), "expected user name");
        assert!(!first["avatar"].as_str().unwrap_or("").is_empty(), "expected avatar");
        println!(
            "series review replies: total={}, first_user={}, first_likes={}",
            page["total"], first["user"], first["likes"]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    #[ignore = "requires live upstream network"]
    async fn live_series_reviews_app_mode_returns_items() {
        let root = std::env::current_dir()
            .unwrap_or_else(|_| std::env::temp_dir())
            .join("target");
        let dir = root.join(format!("lvguo-reviews-app-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let http = build_http_client(15);
        let config = default_playback_config();
        let devices = Arc::new(DeviceStore::new_with_profile(
            &dir,
            http.clone(),
            config.device_profile.clone(),
        ));
        let content = Content::new_with_config(http, devices, config);

        let res = content
            .series_reviews_with_mode(
                "",
                "7703820735365532734",
                0,
                10,
                Some(SeriesReviewsMode::App),
            )
            .await
            .expect("app series reviews should succeed");
        let items = res["items"].as_array().expect("items array");
        println!(
            "app series reviews: source={:?}, total={}, count={}, first={:?}",
            res["source"],
            res["total"],
            items.len(),
            items.first()
        );
        assert_eq!(res["source"], "app");
        assert!(!items.is_empty(), "app series reviews should return non-empty items");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod danmaku_tests {
    use super::*;

    #[test]
    fn parse_danmaku_window_and_sort_and_ownership() {
        let raw = serde_json::json!({
            "code": 0,
            "data": {
                "common_list_info": {
                    "cursor": "{\"start_offset_time\":0,\"end_offset_time\":30000,\"danmaku_count\":8093}",
                    "has_more": true
                },
                "extra": { "next_query_danmaku_list_time": 30000 },
                "data_list": [
                    {
                        "data_type": 4,
                        "comment": {
                            "comment_id": "7100000000002102",
                            "common": {
                                "status": 1,
                                "content": { "text": "高能预警" },
                                "create_timestamp": 1787839400,
                                "user_info": { "base_info": { "user_id": "998877" } }
                            },
                            "expand": { "offset_time": 12500 },
                            "stat": { "digg_count": 42, "add_one_count": 5 },
                            "user_action": { "user_digg": true }
                        }
                    },
                    {
                        "data_type": 4,
                        "comment": {
                            "comment_id": "7100000000002101",
                            "common": {
                                "status": 1,
                                "content": { "text": "前排打卡" },
                                "create_timestamp": 1787839345
                            },
                            "expand": { "offset_time": 329 },
                            "stat": { "digg_count": 15, "add_one_count": 7 }
                        }
                    },
                    {
                        "data_type": 4,
                        "comment": {
                            "comment_id": "7100000000002103",
                            "common": { "status": 1, "content": { "text": "   " } },
                            "expand": { "offset_time": 20000 }
                        }
                    }
                ]
            }
        });
        let mut owned = HashSet::new();
        owned.insert("7100000000002101".to_string());
        let parsed = parse_danmaku_response(&raw, "7100000000000201", "998877", &owned).unwrap();
        assert_eq!(parsed.items.len(), 2);
        assert_eq!(parsed.items[0].id, "7100000000002101");
        assert_eq!(parsed.items[0].offset_ms, 329);
        assert_eq!(parsed.items[0].likes, 15);
        assert!(parsed.items[0].is_mine);
        assert!(!parsed.items[0].liked);

        assert_eq!(parsed.items[1].id, "7100000000002102");
        assert_eq!(parsed.items[1].offset_ms, 12500);
        assert_eq!(parsed.items[1].likes, 42);
        assert!(parsed.items[1].liked);
        assert!(parsed.items[1].is_mine);
        assert_eq!(parsed.total, 8093);
        assert_eq!(parsed.next_ms, Some(30000));
    }

    #[test]
    fn danmaku_cursor_roundtrip_and_color_norm() {
        let cur = DanmakuCursor {
            e: "7100000000000201".to_string(),
            d: 96000,
            t: 30000,
            n: "{\"end_offset_time\":30000}".to_string(),
        };
        let tok = encode_danmaku_cursor(&cur);
        assert!(tok.starts_with("m1."));
        let dec = decode_danmaku_cursor(&tok).unwrap();
        assert_eq!(dec.e, cur.e);
        assert_eq!(dec.d, cur.d);
        assert_eq!(dec.t, cur.t);
        assert_eq!(dec.n, cur.n);
        assert!(decode_danmaku_cursor("bad.token").is_err());

        assert_eq!(normalize_danmaku_color_str("#f0a"), "#FF00AA");
        assert_eq!(normalize_danmaku_color_str("16711680"), "#FF0000");
        assert_eq!(normalize_danmaku_color_str(""), "#FFFFFF");
    }

    #[test]
    fn merge_danmaku_keeps_same_text_different_ids_and_dedups_by_id_only() {
        let mk = |id: &str, text: &str, offset_ms: i64, liked: bool| DanmakuItem {
            id: id.to_string(),
            text: text.to_string(),
            offset_ms,
            likes: 1,
            plus_ones: 0,
            liked,
            is_mine: liked,
            color: "#FFFFFF".to_string(),
            mode: "scroll".to_string(),
            created_at: 0,
        };
        let p_primary = DanmakuPage {
            items: vec![
                mk("1001", "前方高能", 2000, true),
                mk("1002", "前方高能", 5000, false),
                mk("", "无编号1", 3000, false),
            ],
            start_ms: 0,
            end_ms: 60000,
            total: 4000,
            has_more: false,
            cursor: String::new(),
            next_ms: 0,
        };
        let p_pool = DanmakuPage {
            items: vec![
                mk("1001", "前方高能", 2000, false),
                mk("1003", "前方高能", 1000, false),
                mk("", "无编号1", 3000, false),
            ],
            start_ms: 0,
            end_ms: 90000,
            total: 4300,
            has_more: false,
            cursor: String::new(),
            next_ms: 0,
        };
        let merged = merge_danmaku_pages(vec![p_primary, p_pool], 0);
        // 1001(primary), 1002, 1003, plus both empty-id entries => 5 items
        assert_eq!(merged.items.len(), 5);
        assert_eq!(merged.items[0].id, "1003");
        assert_eq!(merged.items[1].id, "1001");
        assert!(merged.items[1].liked);
        assert_eq!(merged.total, 4300);
        assert_eq!(merged.end_ms, 90000);
    }
}

#[cfg(test)]
mod live_playback_tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires live upstream network"]
    async fn live_playback_routes_smoke() {
        let dir = std::env::temp_dir().join(format!("lvguo-live-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let http = build_http_client(15);
        let config = default_playback_config();
        let devices = Arc::new(DeviceStore::new_with_profile(
            &dir,
            http.clone(),
            config.device_profile.clone(),
        ));
        let content = Content::new_with_config(http.clone(), devices, config);
        let vid = "7711774195520130072";

        let route_results = vec![
            ("videotab", content.play_video_tab(vid).await),
            ("single", content.play_single(vid).await),
            ("dynamic", content.play_multi_model(vid, "player").await),
            ("legacy", content.play_multi_model(vid, "").await),
        ];
        for (name, res) in route_results {
            match res {
                Ok(env) => match parse_play_gears(&http, &env, vid).await {
                    Ok(gears) => {
                        let defs: Vec<String> = gears
                            .iter()
                            .map(|g| format!("{}:{}", g.definition, g.codec))
                            .collect();
                        println!(
                            "route={name}: OK, gears={}, compatible={}, defs={defs:?}",
                            gears.len(),
                            has_compatible_gear(&gears)
                        );
                    }
                    Err(e) => println!("route={name}: PARSE_ERR: {e}"),
                },
                Err(e) => println!("route={name}: ERR: {e}"),
            }
        }

        let gears = content.play(vid, true).await.expect("Content::play should succeed");
        let route = content
            .last_route
            .lock()
            .unwrap()
            .as_ref()
            .map(|(r, _)| r.clone())
            .unwrap_or_default();
        println!("Content::play succeeded route={route}, gears={}", gears.len());
        for g in &gears {
            assert!(!g.main_url.is_empty(), "gear main_url should not be empty");
        }
        assert!(!gears.is_empty(), "expected at least one gear");

        let detail = content
            .detail("", "7711774188112972825")
            .await
            .expect("Content::detail should succeed");
        assert!(!detail.episodes.is_empty(), "expected non-empty episodes from detail");
        println!("Content::detail succeeded episodes={}", detail.episodes.len());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    #[ignore = "requires live upstream network"]
    async fn live_book_info_and_related_works_smoke() {
        let dir = std::env::temp_dir().join(format!("lvguo-ip-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let http = build_http_client(15);
        let config = default_playback_config();
        let devices = Arc::new(DeviceStore::new_with_profile(
            &dir,
            http.clone(),
            config.device_profile.clone(),
        ));
        let content = Content::new_with_config(http.clone(), devices, config);
        let series_id = "7673855639302442008";

        let book = content
            .book_info("", series_id)
            .await
            .expect("Content::book_info should succeed");
        assert!(!book.name.is_empty(), "expected book name");
        assert!(!book.creation_status.is_empty(), "expected creation status");
        println!(
            "book: name={:?}, status={:?}/{:?}, chapters={}",
            book.name, book.creation_status, book.status_text, book.chapter_count
        );

        let works = content
            .related_works("", series_id)
            .await
            .expect("Content::related_works should succeed");
        assert!(!works.series.is_empty(), "expected related works");
        println!("related: rows={}", works.series.len());

        let jin = content
            .related_works("", "7701907156169133118")
            .await
            .expect("Content::related_works for jin should succeed");
        let season_one = jin
            .series
            .iter()
            .find(|row| row.id == "7647789981687106622")
            .expect("jin season 1");
        let other_album = jin
            .series
            .iter()
            .find(|row| row.id == "7654579310786776089")
            .expect("jin other album season 1");
        assert_eq!(season_one.album_id, "7651961612143709208");
        assert_eq!(other_album.album_id, "7657535381348305944");
        assert_ne!(season_one.album_id, other_album.album_id);
        println!(
            "albums: {} / {}",
            season_one.album_id, other_album.album_id
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    #[ignore = "requires live upstream network and LVGUO_DANMAKU_DEVICE_DIR"]
    async fn live_danmaku_count_repeats() {
        let dir = std::env::var("LVGUO_DANMAKU_DEVICE_DIR")
            .expect("set LVGUO_DANMAKU_DEVICE_DIR to a temporary directory containing device.json");
        let config = default_playback_config();
        let http = build_http_client(30);
        let devices = Arc::new(DeviceStore::new_with_profile(
            std::path::Path::new(&dir),
            http.clone(),
            config.device_profile.clone(),
        ));
        let content = Content::new_with_config(http, devices, config);

        let requested_series_id = std::env::var("LVGUO_DANMAKU_SERIES_ID").unwrap_or_default();
        let requested_episode_vid = std::env::var("LVGUO_DANMAKU_EPISODE_VID").unwrap_or_default();
        assert!(
            requested_series_id.is_empty() || requested_series_id.chars().all(|c| c.is_ascii_digit()),
            "LVGUO_DANMAKU_SERIES_ID must contain digits only"
        );
        assert!(
            requested_episode_vid.is_empty() || requested_episode_vid.chars().all(|c| c.is_ascii_digit()),
            "LVGUO_DANMAKU_EPISODE_VID must contain digits only"
        );

        let (series_id, episode_vid, duration_ms) =
            if !requested_series_id.is_empty() && !requested_episode_vid.is_empty() {
                let duration_ms = std::env::var("LVGUO_DANMAKU_DURATION_MS")
                    .ok()
                    .and_then(|value| value.parse::<i64>().ok())
                    .unwrap_or(0)
                    .max(0);
                (requested_series_id, requested_episode_vid, duration_ms)
            } else {
                let series_id = if requested_series_id.is_empty() {
                    content
                        .rank("", BOARD_HOT, 0, "")
                        .await
                        .unwrap_or_else(|_| {
                            panic!("live hot-ranking request failed (details redacted)")
                        })
                        .items
                        .into_iter()
                        .find(|series| !series.id.is_empty())
                        .map(|series| series.id)
                        .expect("hot ranking returned no series")
                } else {
                    requested_series_id
                };
                let detail = content.detail("", &series_id).await.unwrap_or_else(|_| {
                    panic!("live series-detail request failed (details redacted)")
                });
                let episode = if requested_episode_vid.is_empty() {
                    detail.episodes.first()
                } else {
                    detail
                        .episodes
                        .iter()
                        .find(|ep| ep.vid == requested_episode_vid)
                }
                .expect("selected series has no matching episode");
                (
                    series_id,
                    episode.vid.clone(),
                    i64::from(episode.duration.max(0)) * 1000,
                )
            };
        let owned_ids = HashSet::new();

        for run in 1..=2 {
            let result = content
                .danmaku_all("", &series_id, &episode_vid, 0, duration_ms, "", &owned_ids)
                .await
                .unwrap_or_else(|_| panic!("live danmaku request failed (details redacted)"));
            eprintln!(
                "live_danmaku_run_{run}: items={} total={} start_ms={} end_ms={}",
                result.items.len(),
                result.total,
                result.start_ms,
                result.end_ms
            );
        }
    }

    #[test]
    fn season_number_prefers_upstream_secondary_info_over_title() {
        let vd_s17 = serde_json::json!({
            "series_title": "万妖图录传之云州异客",
            "secondary_infos": [
                { "data_type": 43, "content": "第17季" },
                { "data_type": 3, "content": "奇幻" }
            ]
        });
        assert_eq!(season_number_from_vd(&vd_s17, "万妖图录传之云州异客"), 17);

        let mut list = vec![
            Season {
                id: "s15".into(),
                title: "万妖图录传第十五季".into(),
                cover: String::new(),
                number: 15,
                episodes: 187,
                current: false,
            },
            Season {
                id: "s16".into(),
                title: "万妖图录传第十六季".into(),
                cover: String::new(),
                number: 16,
                episodes: 0,
                current: false,
            },
            Season {
                id: "s17".into(),
                title: "万妖图录传之云州异客".into(),
                cover: String::new(),
                number: season_number_from_vd(&vd_s17, "万妖图录传之云州异客"),
                episodes: 84,
                current: false,
            },
        ];
        assign_season_numbers(&mut list);
        list.sort_by_key(|s| s.number);
        assert_eq!(list[0].number, 15);
        assert_eq!(list[1].number, 16);
        assert_eq!(list[1].episodes, 0);
        assert_eq!(list[2].number, 17);
        assert_eq!(list[2].title, "万妖图录传之云州异客");
    }

    #[test]
    fn detail_serializes_creator_fields_and_skips_when_empty() {
        let bare = Detail {
            id: "1".into(),
            title: "测试".into(),
            ..Default::default()
        };
        let bare_json = serde_json::to_value(&bare).unwrap();
        assert!(bare_json.get("author").is_none());
        assert!(bare_json.get("authorId").is_none());
        assert!(bare_json.get("originalBook").is_none());
        assert!(bare_json.get("bookId").is_none());
        assert!(bare_json.get("cast").is_none());

        let rich = Detail {
            id: "2".into(),
            title: "万妖图录传".into(),
            actors: vec!["张三".into()],
            author: "佚名".into(),
            author_id: "u123".into(),
            original_book: "改编自番茄小说《万妖图录传》".into(),
            book_id: "7544766518324644889".into(),
            cast: vec![CastMember {
                name: "张三".into(),
                role: "主角".into(),
                avatar: "https://example.com/a.jpg".into(),
                id: "99".into(),
                encrypted_id: "enc99".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let rich_json = serde_json::to_value(&rich).unwrap();
        assert_eq!(rich_json["author"], "佚名");
        assert_eq!(rich_json["authorId"], "u123");
        assert_eq!(rich_json["originalBook"], "改编自番茄小说《万妖图录传》");
        assert_eq!(rich_json["bookId"], "7544766518324644889");
        assert_eq!(rich_json["cast"][0]["name"], "张三");
        assert_eq!(rich_json["cast"][0]["role"], "主角");
        assert_eq!(rich_json["cast"][0]["id"], "99");
        assert_eq!(rich_json["cast"][0]["encryptedId"], "enc99");
    }

    #[test]
    fn book_info_parses_status_and_metadata() {
        let payload = serde_json::json!({
            "code": 0,
            "data": [{
                "book_data": [{
                    "book_id": "7675413202804411416",
                    "book_name": "新婚腻爱",
                    "book_short_name": "新婚腻爱",
                    "author": "香果味奶茶",
                    "abstract": "简介",
                    "word_number": "415527",
                    "serial_count": "205",
                    "read_count": "1054381",
                    "score": "8.6",
                    "tags": "豪门总裁,现代言情",
                    "thumb_url": "https://p3-reading-sign.fqnovelpic.com/novel-pic/92dc5dce5ac4e9d07a4900d21e87743f~tplv-a.heic",
                    "creation_status": "0"
                }]
            }]
        });
        let book = parse_book_info_payload(&payload).expect("book");
        assert_eq!(book.id, "7675413202804411416");
        assert_eq!(book.name, "新婚腻爱");
        assert_eq!(book.creation_status, "0");
        assert_eq!(book.status_text, "已完结");
        assert_eq!(book.chapter_count, 205);
        assert_eq!(book.word_count, 415527);
        assert_eq!(book.tags, vec!["豪门总裁", "现代言情"]);
        assert!(book.cover.ends_with("~tplv-noop.jpeg"));
        assert_eq!(creation_status_text("1"), "连载中");
    }

    #[test]
    fn related_works_parses_tags_types_and_skips_books() {
        let payload = serde_json::json!({
            "code": 0,
            "data": [{
                "show_type": 547,
                "cell_name": "相关作品",
                "video_data": [{
                    "series_id": "111",
                    "title": "聚宝仙盆之杂灵根才是真BOSS",
                    "content_type": 1004,
                    "episode_cnt": 99,
                    "season_index": 1,
                    "vid": "1001",
                    "tag_info": {"text": "第1季"},
                    "category_schema": "[{\"name\":\"玄幻\"}]"
                }, {
                    "series_id": "222",
                    "title": "聚宝仙盆神界篇第一季",
                    "content_type": 1004,
                    "episode_cnt": 100,
                    "season_index": 1,
                    "vid": "1002",
                    "tag_info": {"text": "同IP"}
                }, {
                    "series_id": "333",
                    "title": "聚宝仙盆神界篇第二季",
                    "content_type": 1007,
                    "episode_cnt": 0,
                    "season_index": 2,
                    "tag_info": {"text": "同IP"}
                }, {
                    "series_id": "444",
                    "title": "原著小说",
                    "content_type": 1
                }, {
                    "book_id": "999",
                    "title": "书籍卡"
                }]
            }]
        });
        let works = parse_related_works_payload(&payload, "111");
        assert_eq!(works.series.len(), 3);
        assert_eq!(works.series[0].tag, "第1季");
        assert!(works.series[0].current);
        assert_eq!(works.series[1].tag, "同IP");
        assert!(works.series[2].upcoming);
    }

    #[test]
    fn clean_book_name_extracts_title() {
        assert_eq!(
            clean_book_name("改编自番茄小说《万妖图录传》"),
            "万妖图录传"
        );
        assert_eq!(clean_book_name("万妖图录传"), "万妖图录传");
    }

    #[test]
    fn probe_image_meta_parses_png_gif_and_jpeg() {
        // Minimal 32x48 PNG signature + IHDR chunk
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&32u32.to_be_bytes());
        png.extend_from_slice(&48u32.to_be_bytes());
        png.extend_from_slice(&[8, 6, 0, 0, 0]);
        assert_eq!(probe_image_meta(&png, "image/png"), (32, 48, "png"));

        // Minimal 120x80 GIF89a header
        let mut gif = b"GIF89a".to_vec();
        gif.extend_from_slice(&120u16.to_le_bytes());
        gif.extend_from_slice(&80u16.to_le_bytes());
        assert_eq!(probe_image_meta(&gif, "image/gif"), (120, 80, "gif"));

        // Minimal JPEG with SOF0 frame (64x96, 3 components, seg_len=17)
        let jpeg = [
            0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x11, 0x08, 0x00, 0x60, 0x00, 0x40, 0x03, 0x01, 0x22,
            0x00, 0x02, 0x11, 0x01, 0x03, 0x11, 0x01, 0xFF, 0xD9,
        ];
        assert_eq!(probe_image_meta(&jpeg, "image/jpeg"), (64, 96, "jpeg"));
    }

    #[test]
    fn normalize_comment_images_strips_extra_fields_and_fills_defaults() {
        let raw = vec![serde_json::json!({
            "web_uri": "tos-cn-i-foo/bar",
            "url": "https://p3-novel.byteimg.com/tos-cn-i-foo/bar",
            "width": 0,
            "height": 0,
            "format": "",
            "image_type": 1
        })];
        let norm = normalize_comment_images(&raw);
        assert_eq!(norm.len(), 1);
        assert_eq!(norm[0]["web_uri"], "tos-cn-i-foo/bar");
        assert!(norm[0].get("url").is_none());
        assert_eq!(norm[0]["width"], 1);
        assert_eq!(norm[0]["height"], 1);
        assert_eq!(norm[0]["format"], "jpeg");
        assert_eq!(norm[0]["image_type"], 1);
    }

    #[test]
    fn parse_celebrity_obj_handles_ugc_user_info_and_groups() {
        let ugc = serde_json::json!({
            "user_id": "1001",
            "base_info": {
                "user_name": "百花宗主",
                "user_avatar": "https://p6-novel-sign.byteimg.com/novel-pic/704b27826fcf801bcbd8be8ef2d81fae~tplv-resize:200:0.heic?x=1",
                "actor_id": 0,
                "actor_id_str": "75999",
                "encode_user_id": "enc_u_1001",
                "description": "主创简介"
            },
            "user_expand": {
                "sub_title_list": [{"text": "主演 · 百花宗主"}],
                "actor_schema": "sslocal://celebrity?encrypted_celebrity_id=enc_from_schema"
            }
        });
        let m = parse_celebrity_obj(&ugc, "特邀").unwrap();
        assert_eq!(m.name, "百花宗主");
        assert_eq!(m.role, "主演 · 百花宗主");
        assert_eq!(
            m.avatar,
            "https://p3-novel.byteimg.com/img/novel-pic/704b27826fcf801bcbd8be8ef2d81fae~tplv-noop.jpeg"
        );
        assert_eq!(m.id, "75999");
        assert_eq!(m.encrypted_id, "enc_u_1001");
        assert_eq!(m.intro, "主创简介");

        let fallback_enc = serde_json::json!({
            "base_info": {
                "user_name": "将月初",
                "actor_id": 0,
                "user_id": "2002"
            },
            "user_expand": {
                "actor_schema": "dragonread://actor?sec_uid=sec_9988"
            }
        });
        let m2 = parse_celebrity_obj(&fallback_enc, "导演").unwrap();
        assert_eq!(m2.name, "将月初");
        assert_eq!(m2.role, "导演");
        assert_eq!(m2.id, "2002");
        assert_eq!(m2.encrypted_id, "sec_9988");
    }
}

fn first_nonzero_val_str(vals: &[&Value]) -> String {
    for v in vals {
        let s = jstr(v);
        let t = s.trim();
        if !t.is_empty() && t != "0" {
            return t.to_string();
        }
    }
    String::new()
}

fn extract_encrypted_id_from_schema(schema: &str) -> String {
    let s = schema.trim();
    if s.is_empty() {
        return String::new();
    }
    if let Ok(u) = url::Url::parse(s) {
        for (k, v) in u.query_pairs() {
            if matches!(
                k.as_ref(),
                "encrypted_celebrity_id" | "sec_uid" | "sec_user_id" | "encode_user_id"
            ) && !v.trim().is_empty()
            {
                return v.trim().to_string();
            }
        }
    }
    String::new()
}

fn parse_celebrity_obj(raw: &Value, default_role: &str) -> Option<CastMember> {
    let ce = if raw["celebrity_info"].is_object() {
        &raw["celebrity_info"]
    } else if raw["user_info"].is_object() {
        &raw["user_info"]
    } else {
        raw
    };
    let base = &ce["base_info"];
    let exp = &ce["user_expand"];
    let extra = &ce["expand_extra"];

    let name = first_val_str(&[
        &ce["nickname"],
        &ce["name"],
        &ce["user_name"],
        &base["user_name"],
        &exp["real_name"],
        &exp["pen_name"],
        &raw["nickname"],
        &raw["name"],
    ]);
    let name = name.trim().to_string();
    if name.is_empty() {
        return None;
    }

    let first_sub = exp["sub_title_list"]
        .as_array()
        .and_then(|arr| arr.first())
        .map(|it| {
            first_val_str(&[&it["text"], &it["title"], &it["name"], &it["desc"], it])
        })
        .unwrap_or_default();

    let mut role = first_val_str(&[
        &ce["role_name"],
        &ce["character_name"],
        &ce["role"],
        &exp["sub_title_info"],
        &Value::String(first_sub),
        &extra["role_name"],
        &extra["character_name"],
        &extra["role"],
        &ce["desc"],
        &raw["role_name"],
        &raw["character_name"],
        &raw["role"],
    ]);
    if role.trim().is_empty() {
        role = default_role.trim().to_string();
    }

    let raw_avatar = first_val_str(&[
        &ce["avatar_url"],
        &ce["avatar"],
        &base["user_avatar"],
        &base["expand_user_avatar"],
        &raw["avatar_url"],
        &raw["avatar"],
    ]);
    let avatar = if raw_avatar.trim().is_empty() {
        String::new()
    } else {
        img_url(&raw_avatar)
    };

    let id = first_nonzero_val_str(&[
        &ce["celebrity_id"],
        &base["actor_id_str"],
        &base["actor_id"],
        &exp["comic_celebrity_id"],
        &ce["user_id"],
        &base["user_id"],
        &base["biz_user_id"],
        &ce["id"],
        &raw["celebrity_id"],
        &raw["user_id"],
    ]);

    let mut encrypted_id = first_val_str(&[
        &ce["encrypted_celebrity_id"],
        &ce["sec_user_id"],
        &ce["encrypted_id"],
        &base["encode_user_id"],
        &base["douyin_sec_uid"],
        &raw["encrypted_celebrity_id"],
    ]);
    if encrypted_id.trim().is_empty() {
        let schema = first_val_str(&[&exp["actor_schema"], &ce["actor_schema"], &raw["actor_schema"]]);
        encrypted_id = extract_encrypted_id_from_schema(&schema);
    }

    let intro = first_val_str(&[&ce["intro"], &ce["description"], &base["description"], &raw["intro"]]);
    Some(CastMember {
        name,
        role: role.trim().to_string(),
        avatar,
        id: id.trim().to_string(),
        encrypted_id: encrypted_id.trim().to_string(),
        intro: intro.trim().to_string(),
    })
}

fn normalize_comment_images(images: &[Value]) -> Vec<Value> {
    images
        .iter()
        .filter_map(|it| {
            let web_uri = first_val_str(&[&it["web_uri"], &it["uri"], &it["url"]]);
            if web_uri.trim().is_empty() {
                return None;
            }
            let w = (jnum(&it["width"]) as i64).max(1);
            let h = (jnum(&it["height"]) as i64).max(1);
            let fmt = {
                let f = jstr(&it["format"]);
                if f.trim().is_empty() {
                    "jpeg".to_string()
                } else {
                    f.trim().to_ascii_lowercase()
                }
            };
            let itype = {
                let t = jnum(&it["image_type"]) as i64;
                if t > 0 { t } else { 1 }
            };
            Some(serde_json::json!({
                "web_uri": web_uri,
                "width": w,
                "height": h,
                "format": fmt,
                "image_type": itype,
            }))
        })
        .collect()
}

fn probe_image_meta(bytes: &[u8], mime: &str) -> (i64, i64, &'static str) {
    if bytes.len() >= 24
        && bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A])
        && &bytes[12..16] == b"IHDR"
    {
        let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]) as i64;
        let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]) as i64;
        return (w, h, "png");
    }
    if bytes.len() >= 10 && (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        let w = u16::from_le_bytes([bytes[6], bytes[7]]) as i64;
        let h = u16::from_le_bytes([bytes[8], bytes[9]]) as i64;
        return (w, h, "gif");
    }
    if bytes.len() >= 30 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        if &bytes[12..16] == b"VP8X" {
            let w = (u32::from_le_bytes([bytes[24], bytes[25], bytes[26], 0]) + 1) as i64;
            let h = (u32::from_le_bytes([bytes[27], bytes[28], bytes[29], 0]) + 1) as i64;
            return (w, h, "webp");
        }
        if &bytes[12..16] == b"VP8L" && bytes.len() >= 25 {
            let bits = u32::from_le_bytes([bytes[21], bytes[22], bytes[23], bytes[24]]);
            let w = ((bits & 0x3FFF) + 1) as i64;
            let h = (((bits >> 14) & 0x3FFF) + 1) as i64;
            return (w, h, "webp");
        }
        if &bytes[12..16] == b"VP8 " {
            let w = (u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3FFF) as i64;
            let h = (u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3FFF) as i64;
            return (w, h, "webp");
        }
        return (0, 0, "webp");
    }
    if bytes.len() >= 4 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
        let mut i = 2usize;
        while i + 3 < bytes.len() {
            if bytes[i] != 0xFF {
                i += 1;
                continue;
            }
            while i < bytes.len() && bytes[i] == 0xFF {
                i += 1;
            }
            if i >= bytes.len() {
                break;
            }
            let marker = bytes[i];
            i += 1;
            if marker == 0xD8 || marker == 0xD9 || marker == 0x00 || (0xD0..=0xD7).contains(&marker) {
                continue;
            }
            if marker == 0xDA || i + 1 >= bytes.len() {
                break;
            }
            let seg_len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
            if seg_len < 2 || i + seg_len > bytes.len() {
                break;
            }
            if matches!(marker, 0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF)
                && seg_len >= 7
            {
                let h = u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]) as i64;
                let w = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]) as i64;
                return (w, h, "jpeg");
            }
            i += seg_len;
        }
        return (0, 0, "jpeg");
    }
    let m = mime.to_ascii_lowercase();
    let fmt = if m.contains("png") {
        "png"
    } else if m.contains("webp") {
        "webp"
    } else if m.contains("gif") {
        "gif"
    } else {
        "jpeg"
    };
    (0, 0, fmt)
}

/// 规范化推荐流去重用的 `filter_ids`：仅保留纯数字剧集 ID，去重并限制上限。
fn sanitize_filter_ids(raw: &str, max_ids: usize) -> String {
    if raw.trim().is_empty() || max_ids == 0 {
        return String::new();
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for part in raw.split(',') {
        let id = part.trim();
        if id.is_empty() || !is_digits(id) {
            continue;
        }
        if seen.insert(id) {
            out.push(id);
            if out.len() >= max_ids {
                break;
            }
        }
    }
    out.join(",")
}

/// 按红果 `ClientReqType` 约定区分首刷刷新（Refresh=1）与翻页加载更多（LoadMore=2）。
fn feed_client_req_type(offset: i32, session: &str) -> &'static str {
    if offset <= 0 && session.trim().is_empty() {
        "1"
    } else {
        "2"
    }
}

/// 从已规范化的 `filter_ids` 中提取最近曝光剧集 ID 供上游排除。
fn feed_recent_impr_gid(clean_filter_ids: &str) -> &str {
    clean_filter_ids.split(',').next().unwrap_or("")
}

#[cfg(test)]
#[test]
fn sanitize_filter_ids_filters_dedups_and_caps() {
    assert_eq!(sanitize_filter_ids("", 60), "");
    assert_eq!(sanitize_filter_ids(" , abc , ", 60), "");
    assert_eq!(
        sanitize_filter_ids(" 101, 202, 101 , bad_id, 303, 202 ", 60),
        "101,202,303"
    );
    let many = (1..=80).map(|n| n.to_string()).collect::<Vec<_>>().join(",");
    let capped = sanitize_filter_ids(&many, 60);
    let parts: Vec<&str> = capped.split(',').collect();
    assert_eq!(parts.len(), 60);
    assert_eq!(parts.first().copied(), Some("1"));
    assert_eq!(parts.last().copied(), Some("60"));

    assert_eq!(feed_client_req_type(0, ""), "1");
    assert_eq!(feed_client_req_type(0, "   "), "1");
    assert_eq!(feed_client_req_type(6, ""), "2");
    assert_eq!(feed_client_req_type(0, "sess123"), "2");

    assert_eq!(feed_recent_impr_gid(""), "");
    assert_eq!(feed_recent_impr_gid("101"), "101");
    assert_eq!(feed_recent_impr_gid("101,202,303"), "101");
}
