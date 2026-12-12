//! IP 地理标注（登录风险明细/Top 来源/封禁 chips），四层查询：
//!
//! 1. **ip2region xdb**（`~/.sshrust/geoip/ip2region.xdb`，约 11MB）：CN 城市
//!    精度对标百度/淘宝库（含 ISP），外国段也带城市——**质量最高，优先**。
//!    小库启动**自动下载**（缺省时）/35 天静默换新；下载源 npmmirror（国内
//!    直连，tarball 提取 `data/ip2region_v4.xdb`）。注意这是 **structure 2/3
//!    新格式**（2025 起）：段行内 IP 为小端、向量表存段区指针区间（end 可能
//!    开区间 +14），与旧 v2 文档（大端 IP）不兼容。
//! 2. **MaxMind mmdb**（`city.mmdb`，mmap）：存在即加载（超 35 天后台换新）；
//!    **缺失不自动下载**（120MB 由用户在「设置 › 网络 › IP 地理库」按需下载）。
//! 3. **本地 API 缓存**：`api-cache.json`——在线结果落盘，命中 30 天有效、
//!    负缓存 1 小时。
//! 4. **在线批量查询**（ip-api.com /batch，zh-CN，单批 ≤100，本机 curl）：
//!    查不到的 IP 入队，worker 排批 → 写缓存 → 1s ticker 重绘带回界面。
//!
//! 隐私口径：第 1-3 层 IP 不出本机；第 4 层会把查询的 IP 发给 ip-api.com
//!（仅前两层都未命中时发生）。查询从不阻塞，µs 级返回当前最优值。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

/// 离线库过期阈值（天）：数据月更，35 天触发后台换新（失败保留旧库）。
const STALE_AFTER_DAYS: u64 = 35;
/// 在线查询结果有效期 / 负缓存时长（秒）。
const CACHE_TTL_SECS: i64 = 30 * 86400;
const NEG_TTL_SECS: i64 = 3600;
/// 单批查询上限（ip-api /batch 上限 100）。
const API_BATCH_MAX: usize = 100;

/// GitHub 镜像：GeoLite2-City（含 zh-CN 国名/城市名），latest 固定地址；
/// 国内直连不稳时由 db-ip 兜底（按月 URL，当月→上月）。
const SRC_MIRROR: &str =
    "https://github.com/P3TERX/GeoLite.mmdb/releases/latest/download/GeoLite2-City.mmdb";
/// ip2region npm 包元数据（tarball 内含 v4/v6 xdb；npmmirror 国内直连）。
const XDB_NPM_META: &str = "https://registry.npmmirror.com/ip2region/latest";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GeoStatus {
    /// 启动载库中。
    Loading,
    /// 设置触发的下载/更新进行中。
    Updating,
    Ready,
    Failed(String),
}

/// 一次命中：ISO 国家码 + 国家名（zh-CN 优先）+ 城市（可空）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GeoHit {
    pub iso: String,
    pub country: String,
    pub city: String,
}

/// API 缓存条目（JSON 落盘结构；ok=false 为负缓存）。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct CacheEnt {
    iso: String,
    country: String,
    city: String,
    /// 写入时刻（epoch 秒）。
    t: i64,
    ok: bool,
    /// 抓取语言（true=zh-CN；界面语言切换后旧语言条目视为过期重取）。
    #[serde(default = "default_lang_zh")]
    zh: bool,
}

fn default_lang_zh() -> bool {
    true
}

struct GeoState {
    /// ip2region（structure 2/3）读取器（整体读入，约 11MB）。
    xdb: Option<Xdb>,
    reader: Option<maxminddb::Reader<maxminddb::Mmap>>,
    /// API 层缓存（含负缓存）。
    cache: HashMap<String, CacheEnt>,
    failed: Option<String>,
    /// 启动载库 / 设置触发更新 两个进行中标记。
    loading: bool,
    updating: bool,
    /// 待在线查询队列（渲染线程 push、worker drain；in_flight 期间不重排）。
    queued: Vec<String>,
    in_flight: Vec<String>,
    /// 缓存脏标记（worker 空闲时落盘）。
    dirty: bool,
    /// 界面语言镜像（lookup 每次刷新；worker 决定 ip-api 的 lang 参数）。
    lang: crate::i18n::Locale,
    /// 启动初始化（xdb/mmdb 载入或首下中）：期间 worker 不发查询——面板在
    /// xdb 载完前的查询先留队，避免本可离线命中的 IP 误走在线层落缓存。
    initializing: bool,
}

static GEO: OnceLock<Mutex<GeoState>> = OnceLock::new();
static STARTED: OnceLock<()> = OnceLock::new();

fn state() -> &'static Mutex<GeoState> {
    GEO.get_or_init(|| {
        Mutex::new(GeoState {
            xdb: None,
            reader: None,
            cache: HashMap::new(),
            failed: None,
            loading: false,
            updating: false,
            queued: Vec::new(),
            in_flight: Vec::new(),
            dirty: false,
            lang: crate::i18n::Locale::Zh,
            initializing: true,
        })
    })
}

fn db_dir() -> PathBuf {
    let mut p = PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| ".".into()));
    p.push(".sshrust");
    p.push("geoip");
    p
}

fn db_path() -> PathBuf {
    db_dir().join("city.mmdb")
}

fn xdb_path() -> PathBuf {
    db_dir().join("ip2region.xdb")
}

fn api_cache_path() -> PathBuf {
    db_dir().join("api-cache.json")
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 启动初始化（幂等；main 在 runtime 就绪后调用一次）：载 API 缓存 +
/// xdb（缺失自动下载，11MB）/ mmdb（缺省跳过、过期后台换新）+ 在线 worker。
pub(crate) fn ensure_started() {
    if STARTED.set(()).is_err() {
        return;
    }
    let rt = crate::RUNTIME.get().expect("tokio runtime");
    rt.spawn(async move {
        // API 缓存先就位（小文件，同步读）。
        if let Ok(txt) = std::fs::read_to_string(api_cache_path()) {
            let loaded: HashMap<String, CacheEnt> = serde_json::from_str(&txt).unwrap_or_default();
            if let Ok(mut st) = state().lock() {
                st.cache = loaded;
            }
        }
        // ip2region：小库，缺省自动下载；过期后台换新。
        {
            let p = xdb_path();
            let exists = p.exists();
            let loaded = exists
                && Xdb::load(&p)
                    .map(|x| {
                        if let Ok(mut st) = state().lock() {
                            st.xdb = Some(x);
                        }
                    })
                    .is_some();
            if !loaded || is_stale(&p) {
                // 首次/损坏：await——在初始化窗口内完成，worker 闸门兜住
                // 面板首查不误走在线层；仅过期换新：后台跑（旧库已服务）。
                if loaded {
                    rt.spawn(async move {
                        let _ = tokio::task::spawn_blocking(download_xdb).await;
                    });
                } else {
                    let _ = tokio::task::spawn_blocking(download_xdb).await;
                }
            }
        }
        // mmdb：存在才载入；过期起后台换新（不阻塞、失败保留旧库）。
        let p = db_path();
        if p.exists() {
            if let Ok(mut st) = state().lock() {
                st.loading = true;
            }
            let _ = tokio::task::spawn_blocking(load_db).await;
            if let Ok(mut st) = state().lock() {
                st.loading = false;
            }
            if is_stale(&p) {
                rt.spawn(async move {
                    let _ = tokio::task::spawn_blocking(download_db).await;
                });
            }
        }
        // 初始化窗口结束：放行在线 worker（留队的查询此时才发出）。
        if let Ok(mut st) = state().lock() {
            st.initializing = false;
        }
        api_worker().await;
    });
}

/// 设置「下载/更新」按钮：无论缺库/过期，显式下载并换库（进行中忽略重复点击）。
pub(crate) fn request_update() {
    let rt = crate::RUNTIME.get().expect("tokio runtime");
    if let Ok(mut st) = state().lock() {
        if st.updating || st.loading {
            return;
        }
        st.updating = true;
    }
    rt.spawn(async move {
        let ok = tokio::task::spawn_blocking(download_db).await.unwrap_or(false);
        if let Ok(mut st) = state().lock() {
            st.updating = false;
            if !ok {
                st.failed = Some("download failed".into());
            }
        }
    });
}

/// 设置页展示用：mmdb 信息（大小字节 + `YYYY-MM-DD` 更新日期）；缺库 None。
pub(crate) fn db_info() -> Option<(u64, String)> {
    db_meta(&db_path())
}

/// 设置页展示用：ip2region xdb 信息。
pub(crate) fn xdb_info() -> Option<(u64, String)> {
    db_meta(&xdb_path())
}

fn db_meta(p: &std::path::Path) -> Option<(u64, String)> {
    let meta = std::fs::metadata(p).ok()?;
    let date = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| epoch_to_iso(d.as_secs() as i64))
        .unwrap_or_else(|| "—".into());
    Some((meta.len(), date))
}

/// epoch 秒 → `YYYY-MM-DD`（UTC 天粒度，展示用途足够）。
fn epoch_to_iso(secs: i64) -> String {
    let days = secs.div_euclid(86400);
    let (y, m, d) = crate::security_panel::civil_from_days_pub(days);
    format!("{y:04}-{m:02}-{d:02}")
}

/// 当前状态（render 每帧取；就绪静默）。
pub(crate) fn status() -> GeoStatus {
    match state().lock() {
        Ok(st) if st.reader.is_some() || st.xdb.is_some() => GeoStatus::Ready,
        Ok(st) if st.loading => GeoStatus::Loading,
        Ok(st) if st.updating => GeoStatus::Updating,
        Ok(st) => GeoStatus::Failed(st.failed.clone().unwrap_or_else(|| "not loaded".into())),
        Err(_) => GeoStatus::Failed("state poisoned".into()),
    }
}

/// 查询入口（永不阻塞）：xdb → mmdb → 有效缓存 → 入队在线查询。
/// `loc` 决定国名/城市语言：xdb 外国段原生英文、CN 段仅中文（英文模式退
///化为仅 China）；mmdb 双语名按语言取；在线层按语言带 lang 参数（缓存条
///目语言不符视为过期重取）。
pub(crate) fn lookup(ip: &str, loc: crate::i18n::Locale) -> Option<GeoHit> {
    let mut st = state().lock().ok()?;
    st.lang = loc;
    // ① ip2region：质量最高（CN 城市级 + ISP；外国段也常带城市）。
    if let Some(x) = st.xdb.as_ref() {
        if let Some(h) = x.lookup(ip, loc) {
            return Some(h);
        }
    }
    // ② mmdb（GeoLite2/dbip，zh-CN 国名）。
    if let Some(r) = st.reader.as_ref() {
        if let Ok(addr) = ip.parse::<std::net::IpAddr>() {
            if let Ok(city) = r.lookup::<maxminddb::geoip2::City>(addr) {
                // 模型字段借用自 reader 缓冲（&str）：立即拷出 String 再用。
                if let Some(c) = city.country.as_ref() {
                    if let Some(iso) = c.iso_code {
                        let name = |m: Option<&std::collections::BTreeMap<&str, &str>>| {
                            let (k1, k2) = match loc {
                                crate::i18n::Locale::Zh => ("zh-CN", "en"),
                                crate::i18n::Locale::En => ("en", "zh-CN"),
                            };
                            m.and_then(|n| n.get(k1).or_else(|| n.get(k2)))
                                .map(|s| s.to_string())
                        };
                        let country = name(c.names.as_ref()).unwrap_or_else(|| iso.to_string());
                        let city_name = city
                            .city
                            .as_ref()
                            .and_then(|ct| name(ct.names.as_ref()))
                            .unwrap_or_default();
                        return Some(GeoHit {
                            iso: iso.to_string(),
                            country,
                            city: city_name,
                        });
                    }
                }
            }
        }
    }
    // ③ 缓存：命中且未过期**且语言一致**直接用；负缓存不区分语言。
    let now = now_secs();
    if let Some(e) = st.cache.get(ip) {
        let ttl = if e.ok { CACHE_TTL_SECS } else { NEG_TTL_SECS };
        let lang_ok = !e.ok
            || e.zh == matches!(loc, crate::i18n::Locale::Zh);
        if now - e.t < ttl && lang_ok {
            return (e.ok).then(|| GeoHit {
                iso: e.iso.clone(),
                country: e.country.clone(),
                city: e.city.clone(),
            });
        }
    }
    // ④ 入队在线查询。
    if !st.queued.iter().any(|q| q == ip) && !st.in_flight.iter().any(|q| q == ip) {
        if st.queued.len() < 512 {
            st.queued.push(ip.to_string());
        }
    }
    None
}

// ---------- ip2region xdb（structure 2/3）读取器 ----------

/// ip2region 新版 xdb（structure 2/3，2025 起）：头 256B（LE）+ 向量索引
/// 65536×8B + 段区（IPv4 每行 14B：起止 IP **小端** u32 + 数据长 u16 + 数据
/// 指针 u32）+ 数据区（`国家|区域/省|城市|ISP|CC`，"0"=空）。
/// 与旧 v2 文档差异：IP 小端（v2 为大端）、向量表存段区**指针区间**（end
/// 可能开区间 +14）、数据 5 列含 ISO 码。
struct Xdb {
    buf: Vec<u8>,
}

impl Xdb {
    fn load(p: &std::path::Path) -> Option<Xdb> {
        let buf = std::fs::read(p).ok()?;
        if buf.len() < 256 + 65536 * 8 + 14 {
            return None;
        }
        let (ver, policy) = (u16le(&buf, 0), u16le(&buf, 2));
        if !(ver == 2 || ver == 3) || policy != 1 {
            return None;
        }
        // structure 3 带 family（@16）/指针宽（@18）；只支持 IPv4 库。
        if ver == 3 && u16le(&buf, 16) != 4 {
            return None;
        }
        let first = u32le(&buf, 8) as usize;
        let last = u32le(&buf, 12) as usize;
        if first < 256 + 65536 * 8 || last < first || last + 14 > buf.len() {
            return None;
        }
        Some(Xdb { buf })
    }

    /// IPv4 查询 → 组装 GeoHit（语言随界面：CN 段 zh=国+省市 / en=仅 China；
    /// 外国段 zh=ISO→中文表、en=原生英文国名+城市）。
    fn lookup(&self, ip: &str, loc: crate::i18n::Locale) -> Option<GeoHit> {
        let v: std::net::Ipv4Addr = ip.parse().ok()?;
        let b = v.octets();
        let bucket = b[0] as usize * 256 + b[1] as usize;
        let vbase = 256 + bucket * 8;
        let start = u32le(&self.buf, vbase) as usize;
        let end = u32le(&self.buf, vbase + 4) as usize;
        if start == 0 || end < start {
            return None;
        }
        // 向量 end 存在开区间形态（+14）：按行数二分，多算的一行比对不中即无碍。
        let rows = (end - start) / 14 + 1;
        let (mut lo, mut hi) = (0i64, rows as i64 - 1);
        while lo <= hi {
            let mid = ((lo + hi) / 2) as usize;
            let at = start + mid * 14;
            if at + 14 > self.buf.len() {
                break;
            }
            let s = rev4(&self.buf[at..at + 4]);
            let e = rev4(&self.buf[at + 4..at + 8]);
            if b < s {
                hi = mid as i64 - 1;
            } else if b > e {
                lo = mid as i64 + 1;
            } else {
                let dlen = u16le(&self.buf, at + 8) as usize;
                let dptr = u32le(&self.buf, at + 10) as usize;
                if dptr + dlen > self.buf.len() || dlen == 0 {
                    return None;
                }
                let txt = std::str::from_utf8(&self.buf[dptr..dptr + dlen]).ok()?;
                return Some(Self::hit(txt, loc));
            }
        }
        None
    }

    /// `国家|区域/省|城市|ISP|CC` → GeoHit。CN：zh=国+省市（中文原生）、
    /// en=仅 China（xdb CN 段无英文）；外国：zh=ISO→中文表、en=原生英文。
    fn hit(txt: &str, loc: crate::i18n::Locale) -> GeoHit {
        let f: Vec<&str> = txt.splitn(5, '|').collect();
        let get = |i: usize| f.get(i).copied().unwrap_or("0");
        fn clean(s: &str) -> Option<&str> {
            (!s.is_empty() && s != "0" && s != "Reserved").then_some(s)
        }
        let country = clean(get(0)).unwrap_or("");
        let region = clean(get(1)).unwrap_or("");
        let city = clean(get(2)).unwrap_or("");
        let cc = clean(get(4)).unwrap_or("");
        if country == "中国" || cc == "CN" {
            match loc {
                crate::i18n::Locale::Zh => {
                    let place = [region, city].iter().filter(|s| !s.is_empty()).cloned().collect::<Vec<_>>().join(" ");
                    GeoHit { iso: "CN".into(), country: "中国".into(), city: place }
                }
                crate::i18n::Locale::En => {
                    GeoHit { iso: "CN".into(), country: "China".into(), city: String::new() }
                }
            }
        } else {
            let cname = match loc {
                crate::i18n::Locale::Zh => ISO_ZH.get(cc).copied().unwrap_or(country).to_string(),
                crate::i18n::Locale::En => country.to_string(),
            };
            GeoHit { iso: cc.to_string(), country: cname, city: city.to_string() }
        }
    }
}

fn u16le(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn u32le(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

/// 段行内的 IP 是小端存储：反转得网络序字节。
fn rev4(b: &[u8]) -> [u8; 4] {
    [b[3], b[2], b[1], b[0]]
}

/// 常见国家 ISO → 中文（xdb 外国段国名原文为英文；mmdb/ip-api 层自带中文
/// 不经此表）。未收录的显示英文原文。
static ISO_ZH: std::sync::LazyLock<HashMap<&'static str, &'static str>> =
    std::sync::LazyLock::new(|| {
        HashMap::from([
            ("US", "美国"), ("GB", "英国"), ("NL", "荷兰"), ("DE", "德国"), ("FR", "法国"),
            ("JP", "日本"), ("KR", "韩国"), ("SG", "新加坡"), ("HK", "中国香港"), ("TW", "中国台湾"),
            ("MO", "中国澳门"), ("RU", "俄罗斯"), ("IN", "印度"), ("CA", "加拿大"), ("AU", "澳大利亚"),
            ("BR", "巴西"), ("IT", "意大利"), ("ES", "西班牙"), ("PT", "葡萄牙"), ("SE", "瑞典"),
            ("NO", "挪威"), ("FI", "芬兰"), ("DK", "丹麦"), ("PL", "波兰"), ("CZ", "捷克"),
            ("SK", "斯洛伐克"), ("HU", "匈牙利"), ("RO", "罗马尼亚"), ("BG", "保加利亚"), ("GR", "希腊"),
            ("TR", "土耳其"), ("UA", "乌克兰"), ("BY", "白俄罗斯"), ("LT", "立陶宛"), ("LV", "拉脱维亚"),
            ("EE", "爱沙尼亚"), ("IE", "爱尔兰"), ("IS", "冰岛"), ("AT", "奥地利"), ("CH", "瑞士"),
            ("BE", "比利时"), ("LU", "卢森堡"), ("MC", "摩纳哥"), ("AD", "安道尔"), ("MT", "马耳他"),
            ("CY", "塞浦路斯"), ("HR", "克罗地亚"), ("RS", "塞尔维亚"), ("SI", "斯洛文尼亚"), ("BA", "波黑"),
            ("MK", "北马其顿"), ("AL", "阿尔巴尼亚"), ("ME", "黑山"), ("MD", "摩尔多瓦"), ("GE", "格鲁吉亚"),
            ("AM", "亚美尼亚"), ("AZ", "阿塞拜疆"), ("KZ", "哈萨克斯坦"), ("UZ", "乌兹别克斯坦"), ("KG", "吉尔吉斯斯坦"),
            ("VN", "越南"), ("TH", "泰国"), ("MY", "马来西亚"), ("ID", "印度尼西亚"), ("PH", "菲律宾"),
            ("MM", "缅甸"), ("KH", "柬埔寨"), ("LA", "老挝"), ("NP", "尼泊尔"), ("LK", "斯里兰卡"),
            ("PK", "巴基斯坦"), ("BD", "孟加拉国"), ("IR", "伊朗"), ("IQ", "伊拉克"), ("SA", "沙特阿拉伯"),
            ("AE", "阿联酋"), ("IL", "以色列"), ("JO", "约旦"), ("LB", "黎巴嫩"), ("SY", "叙利亚"),
            ("EG", "埃及"), ("ZA", "南非"), ("NG", "尼日利亚"), ("KE", "肯尼亚"), ("MA", "摩洛哥"),
            ("TN", "突尼斯"), ("DZ", "阿尔及利亚"), ("LY", "利比亚"), ("ET", "埃塞俄比亚"), ("GH", "加纳"),
            ("MX", "墨西哥"), ("AR", "阿根廷"), ("CL", "智利"), ("CO", "哥伦比亚"), ("PE", "秘鲁"),
            ("VE", "委内瑞拉"), ("EC", "厄瓜多尔"), ("BO", "玻利维亚"), ("PY", "巴拉圭"), ("UY", "乌拉圭"),
            ("PA", "巴拿马"), ("CR", "哥斯达黎加"), ("GT", "危地马拉"), ("CU", "古巴"), ("DO", "多米尼加"),
            ("CN", "中国"), ("MN", "蒙古"), ("KP", "朝鲜"), ("AF", "阿富汗"), ("QA", "卡塔尔"),
            ("KW", "科威特"), ("BH", "巴林"), ("OM", "阿曼"), ("YE", "也门"), ("FJ", "斐济"),
            ("NZ", "新西兰"),
        ])
    });

// ---------- 内部：库载入 / 下载 ----------

fn is_stale(p: &std::path::Path) -> bool {
    std::fs::metadata(p)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.elapsed().ok())
        .map(|d| d.as_secs() >= STALE_AFTER_DAYS * 86400)
        .unwrap_or(false)
}

/// mmap 载入 mmdb + 8.8.8.8 试查（截断/损坏库元数据在文件尾，open 即失败）。
fn load_db() -> bool {
    let p = db_path();
    let Ok(reader) = maxminddb::Reader::open_mmap(&p) else { return false };
    let probe: Result<maxminddb::geoip2::City, _> =
        reader.lookup("8.8.8.8".parse().expect("valid ip"));
    let ok = probe.ok().and_then(|c| c.country.and_then(|x| x.iso_code)).is_some();
    if ok {
        if let Ok(mut st) = state().lock() {
            st.reader = Some(reader);
            st.failed = None;
        }
    }
    ok
}

/// 下载 mmdb（curl 子进程，整体在 spawn_blocking 中）：镜像 → db-ip 当月 →
/// 上月。换库成功即热载入。
fn download_db() -> bool {
    let _ = std::fs::create_dir_all(db_dir());
    let p = db_path();
    let part = db_dir().join(".city.part");
    for url in sources() {
        let st = std::process::Command::new("curl")
            .args(["-L", "--fail", "--silent", "--show-error", "--max-time", "900"])
            .arg("-o")
            .arg(&part)
            .arg(&url)
            .status();
        let ok = matches!(st, Ok(s) if s.success())
            && std::fs::metadata(&part).map(|m| m.len() > 1_000_000).unwrap_or(false);
        if !ok {
            let _ = std::fs::remove_file(&part);
            continue;
        }
        // db-ip 是 .gz：解压落位；镜像源是裸 mmdb 直接换名。
        let placed = if url.ends_with(".gz") {
            gunzip_to(&part, &p)
        } else {
            std::fs::rename(&part, &p).is_ok()
        };
        if placed {
            let _ = std::fs::remove_file(&part);
            return load_db();
        }
        let _ = std::fs::remove_file(&part);
    }
    false
}

/// 下载 ip2region xdb：npmmirror 拿 latest tarball → tar 解包提取
/// `package/data/ip2region_v4.xdb`（npmmirror 国内直连；gitee raw 大文件 403、
/// GitHub raw/jsdelivr 均不可达的替代路线）。成功即热载入。
fn download_xdb() -> bool {
    let _ = std::fs::create_dir_all(db_dir());
    let tmp = db_dir().join(".xdb.dl");
    let _ = std::fs::create_dir_all(&tmp);
    // latest 元数据 → tarball 地址。
    let meta = std::process::Command::new("curl")
        .args(["-s", "--fail", "--max-time", "30"])
        .arg(XDB_NPM_META)
        .output();
    let tarball = meta.ok().and_then(|o| {
        if !o.status.success() {
            return None;
        }
        serde_json::from_slice::<serde_json::Value>(&o.stdout)
            .ok()
            .and_then(|v| {
                v.get("dist")
                    .and_then(|d| d.get("tarball"))
                    .and_then(|t| t.as_str())
                    .map(str::to_string)
            })
    });
    let Some(tarball) = tarball else { return false };
    let tgz = tmp.join("pkg.tgz");
    let st = std::process::Command::new("curl")
        .args(["-L", "--fail", "--silent", "--show-error", "--max-time", "300"])
        .arg("-o")
        .arg(&tgz)
        .arg(&tarball)
        .status();
    if !matches!(st, Ok(s) if s.success()) {
        let _ = std::fs::remove_dir_all(&tmp);
        return false;
    }
    let ex = std::process::Command::new("tar")
        .args(["-xzf"])
        .arg(&tgz)
        .arg("-C")
        .arg(&tmp)
        .output();
    if !matches!(ex, Ok(o) if o.status.success()) {
        let _ = std::fs::remove_dir_all(&tmp);
        return false;
    }
    let src = tmp.join("package").join("data").join("ip2region_v4.xdb");
    let ok = std::fs::copy(&src, xdb_path()).is_ok();
    let _ = std::fs::remove_dir_all(&tmp);
    ok && load_xdb()
}

fn load_xdb() -> bool {
    match Xdb::load(&xdb_path()) {
        Some(x) => {
            if let Ok(mut st) = state().lock() {
                st.xdb = Some(x);
            }
            true
        }
        None => false,
    }
}

fn gunzip_to(gz: &std::path::Path, out: &std::path::Path) -> bool {
    let Ok(g) = std::process::Command::new("gunzip").arg("-c").arg(gz).output() else {
        return false;
    };
    if !g.status.success() {
        return false;
    }
    std::fs::File::create(out)
        .and_then(|mut f| std::io::Write::write_all(&mut f, &g.stdout))
        .is_ok()
}

/// 候选源：镜像固定地址 → db-ip 当月 → 上月。
fn sources() -> Vec<String> {
    let mut v = vec![SRC_MIRROR.to_string()];
    let today = crate::security_panel::date_today_iso();
    let (y, m, _) = crate::security_panel::iso_ymd(&today);
    let prev = if m == 1 { (y - 1, 12u64) } else { (y, m - 1) };
    for (yy, mm) in [(y, m), prev] {
        v.push(format!("https://download.db-ip.com/free/dbip-city-lite-{yy}-{mm:02}.mmdb.gz"));
    }
    v
}

// ---------- 内部：在线批量查询 worker ----------

/// 常驻 worker：排批查询队列（新 IP 由渲染线程入队），写缓存 + 空闲落盘。
async fn api_worker() {
    loop {
        tokio::time::sleep(std::time::Duration::from_millis(700)).await;
        // 取一批（离开队列进 in_flight，渲染线程不再重排）；初始化窗口内
        // 不发查询——xdb 载完后面板重查即离线命中，队列里的再按需发。
        let (batch, fetch_zh): (Vec<String>, bool) = match state().lock() {
            Ok(mut st) if st.initializing => continue,
            Ok(mut st) => {
                let take = st.queued.len().min(API_BATCH_MAX);
                let b: Vec<String> = st.queued.drain(..take).collect();
                st.in_flight.extend(b.iter().cloned());
                let zh = matches!(st.lang, crate::i18n::Locale::Zh);
                (b, zh)
            }
            Err(_) => continue,
        };
        if batch.is_empty() {
            // 顺手把脏缓存落盘（仅空闲时，低频）。
            let snap = {
                let Ok(mut st) = state().lock() else { continue };
                if !st.dirty {
                    continue;
                }
                st.dirty = false;
                st.cache.clone()
            };
            persist_cache(&snap);
            continue;
        }
        let fallback: Vec<(String, Option<GeoHit>)> =
            batch.iter().map(|ip| (ip.clone(), None)).collect();
        let res = tokio::task::spawn_blocking(move || api_batch_query(&batch, fetch_zh)).await;
        let entries: Vec<(String, Option<GeoHit>)> = res.unwrap_or(fallback);
        if let Ok(mut st) = state().lock() {
            let now = now_secs();
            for (ip, hit) in entries {
                st.in_flight.retain(|q| q != &ip);
                let ent = match hit {
                    Some(h) => CacheEnt {
                        iso: h.iso,
                        country: h.country,
                        city: h.city,
                        t: now,
                        ok: true,
                        zh: fetch_zh,
                    },
                    // 查询失败（网络/限流）：负缓存 1 小时，避免反复打接口。
                    None => CacheEnt {
                        iso: String::new(),
                        country: String::new(),
                        city: String::new(),
                        t: now,
                        ok: false,
                        zh: fetch_zh,
                    },
                };
                st.cache.insert(ip, ent);
            }
            st.dirty = true;
        }
    }
}

/// 一批 IP → ip-api /batch（curl POST，国名语言随界面；返回与入参同序）。
fn api_batch_query(ips: &[String], zh: bool) -> Vec<(String, Option<GeoHit>)> {
    let body = serde_json::to_string(ips).unwrap_or_else(|_| "[]".into());
    let url = if zh {
        "http://ip-api.com/batch?fields=status,country,countryCode,city,query&lang=zh-CN"
    } else {
        "http://ip-api.com/batch?fields=status,country,countryCode,city,query"
    };
    let out = std::process::Command::new("curl")
        .args(["-s", "--max-time", "10", "-X", "POST"])
        .args(["-H", "Content-Type: application/json"])
        .arg("-d")
        .arg(&body)
        .arg(url)
        .output();
    let parsed: Option<Vec<serde_json::Value>> = out
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| serde_json::from_slice(&o.stdout).ok());
    let mut map: HashMap<String, GeoHit> = HashMap::new();
    if let Some(arr) = parsed {
        for v in arr {
            let (Some(q), Some(status)) = (
                v.get("query").and_then(|x| x.as_str()),
                v.get("status").and_then(|x| x.as_str()),
            ) else {
                continue;
            };
            if status != "success" {
                continue;
            }
            let hit = GeoHit {
                iso: v.get("countryCode").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                country: v.get("country").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                city: v.get("city").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            };
            if !hit.iso.is_empty() {
                map.insert(q.to_string(), hit);
            }
        }
    }
    ips.iter().map(|ip| (ip.clone(), map.get(ip).cloned())).collect()
}

fn persist_cache(snap: &HashMap<String, CacheEnt>) {
    if let Ok(txt) = serde_json::to_string(snap) {
        let tmp = db_dir().join(".api-cache.json.part");
        if std::fs::write(&tmp, txt).is_ok() {
            let _ = std::fs::rename(&tmp, &api_cache_path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 本机已有 xdb 则验格式与关键 IP（质量基准：61.130=浙江宁波、
    /// 223.5.5.5=浙江杭州；CI/无文件环境自动跳过）。
    #[test]
    fn xdb_loads_and_hits_if_present() {
        let p = xdb_path();
        if !p.exists() {
            return;
        }
        let x = Xdb::load(&p).expect("xdb 存在但格式解析失败");
        use crate::i18n::Locale;
        let cn1 = x.lookup("61.130.104.186", Locale::Zh).expect("用户 IP 必命中");
        assert_eq!(cn1.iso, "CN");
        assert!(cn1.city.contains("浙江"), "cn1 = {cn1:?}");
        let cn2 = x.lookup("223.5.5.5", Locale::Zh).expect("阿里 DNS 必命中");
        assert!(cn2.city.contains("杭州"), "cn2 = {cn2:?}");
        let us = x.lookup("8.8.8.8", Locale::Zh).expect("8.8.8.8 必命中");
        assert_eq!(us.iso, "US");
        assert_eq!(us.country, "美国");
        // 英文模式：外国段原生英文、CN 段退化为仅 China。
        let us_en = x.lookup("8.8.8.8", Locale::En).expect("8.8.8.8 必命中");
        assert_eq!(us_en.country, "United States");
        let cn_en = x.lookup("223.5.5.5", Locale::En).expect("CN 段必命中");
        assert_eq!(cn_en.country, "China");
        assert!(cn_en.city.is_empty(), "CN 段无英文城市，英文模式不显示: {cn_en:?}");
        let nl_en = x.lookup("195.178.110.218", Locale::En).expect("NL 段必命中");
        assert_eq!(nl_en.country, "Netherlands");
        assert_eq!(nl_en.city, "Amsterdam");
        for ip in ["195.178.110.218", "193.32.162.20", "92.118.39.59"] {
            eprintln!("{ip} -> {:?}", x.lookup(ip, Locale::Zh));
        }
    }

    /// 本机已下载 mmdb 则验载入 + 试查（无文件环境自动跳过）。
    #[test]
    fn real_db_loads_if_present() {
        let p = db_path();
        if !p.exists() {
            return;
        }
        assert!(load_db(), "库存在但加载失败");
        let us = lookup_layer2("8.8.8.8", crate::i18n::Locale::Zh).expect("8.8.8.8 必命中");
        assert_eq!(us.iso, "US");
    }

    /// 仅走 mmdb 层的查询（测试隔离 xdb 优先级用）。
    fn lookup_layer2(ip: &str, loc: crate::i18n::Locale) -> Option<GeoHit> {
        let st = state().lock().ok()?;
        let r = st.reader.as_ref()?;
        let addr: std::net::IpAddr = ip.parse().ok()?;
        let city: maxminddb::geoip2::City = r.lookup(addr).ok()?;
        let c = city.country.as_ref()?;
        let (k1, k2) = match loc {
            crate::i18n::Locale::Zh => ("zh-CN", "en"),
            crate::i18n::Locale::En => ("en", "zh-CN"),
        };
        Some(GeoHit {
            iso: c.iso_code?.to_string(),
            country: c
                .names
                .as_ref()
                .and_then(|n| n.get(k1).or_else(|| n.get(k2)))
                .map(|s| s.to_string())
                .unwrap_or_default(),
            city: city
                .city
                .as_ref()
                .and_then(|ct| ct.names.as_ref())
                .and_then(|n| n.get(k1).or_else(|| n.get(k2)))
                .map(|s| s.to_string())
                .unwrap_or_default(),
        })
    }

    /// ip-api /batch 真连一次（网络不可达则自动跳过）。
    #[test]
    fn api_batch_live_if_reachable() {
        let r = api_batch_query(&["8.8.8.8".to_string(), "223.5.5.5".to_string()], true);
        let hits: Vec<_> = r.iter().filter_map(|(_, h)| h.clone()).collect();
        if hits.is_empty() {
            return;
        }
        assert_eq!(hits[0].iso, "US");
        assert_eq!(hits[1].iso, "CN");
    }
}
