//! 安全面板：按连接的服务器展示 SSH 防护统计（fail2ban + 今日/昨日/近7天
//! 窗口统计）/ 登录风险（失败总数 + Top 攻击来源 + 最新 50 条明细虚拟滚动，
//! IP 经离线地理库标注国家/城市）/ 安全配置（sshd 关键项 + authorized_keys +
//! 防火墙）四张卡，外加「安全概览」风险提示卡（纯派生规则分析）。
//!
//! 取数与系统信息面板同一套 exec 通道：一条 [`PROBE_CMD`]（`@@sec-*` 分节
//! 标记，POSIX sh 可执行、无 bashism、POSIX ERE 兼容 busybox grep）一次带回
//! 全部数据，客户端 [`parse_probe`] 解析。跨发行版降级链：登录日志
//! auth.log → secure → journalctl；sshd 生效配置 root 走 `sshd -T`、非 root
//! 退化为 grep sshd_config；窗口统计 zgrep 跨轮转文件按日聚合（传统格式
//! 时间戳无年份，客户端按服务器今日反推）。
//!
//! 刷新节奏：打开面板（set_interest）立即探一次，1s ticker 节流 60s
//! （[`SEC_PROBE_MIN_INTERVAL`]），标题栏「↻」手动强制立即。RDP 无数据面，
//! 右面板整体隐藏。IP 地理标注走 [`crate::geoip`] 离线库（IP 不出本机）。

use std::collections::HashMap;
use std::time::{Duration, Instant};

use gpui::{prelude::*, px, rgb, AnyElement, App, ClickEvent, Context, Entity, Window, div};

use crate::host::{SessionHost, TabKind};
use crate::i18n::{self, Locale, Tr};
use crate::icons;
use crate::theme::{self, PalFx};
use ui_kit::base::button::{button_for, ButtonKind, ButtonSize};
use ui_kit::base::panel::{Panel, PanelSize};
use ui_kit::base::text_input::{InputField, InputSize};
use ui_kit::pro::scroll_area::ScrollArea;

// ---------- 探针命令 ----------

/// 一次 exec 取全部安全信息；`@@sec-*` 分节、`@@jail <名>` 子标记（fail2ban
/// 逐 jail 块）。每节 `|| true` 兜底；`LC_ALL=C` 固定输出词序（星期/月份），
/// `last/lastb -i` 恒输出数字 IP。权限差异在远端分支内消化（root 与否），
/// 不可读的分节输出为空 → 对应字段 None，不阻塞其余分节。
/// fail2ban 段先落 INSTALLED/NOT_INSTALLED 再逐 jail——client 在而服务未跑
/// 时 jail 清单为空，靠该标记区分「装了没跑」与「没装」。
pub(crate) const PROBE_CMD: &str = r#"
LC_ALL=C; export LC_ALL
echo @@sec-id; id -u 2>/dev/null || true
echo @@sec-lastb; lastb -i -n 500 2>/dev/null || true
echo @@sec-sshd
if [ "$(id -u 2>/dev/null)" = 0 ]; then
  SSHDBIN=$(command -v sshd 2>/dev/null || echo /usr/sbin/sshd)
  "$SSHDBIN" -T 2>/dev/null | grep -E '^(port|permitrootlogin|passwordauthentication|pubkeyauthentication) ' || true
else
  grep -hiE '^[[:space:]]*(port|permitrootlogin|passwordauthentication|pubkeyauthentication)[[:space:]]+' /etc/ssh/sshd_config /etc/ssh/sshd_config.d/*.conf 2>/dev/null || true
fi
echo @@sec-keys
if [ -f "$HOME/.ssh/authorized_keys" ]; then
  wc -l < "$HOME/.ssh/authorized_keys" 2>/dev/null || true
  stat -c '%y' "$HOME/.ssh/authorized_keys" 2>/dev/null || stat -f '%Sm' "$HOME/.ssh/authorized_keys" 2>/dev/null || true
fi
echo @@sec-f2b
if command -v fail2ban-client >/dev/null 2>&1; then
  echo INSTALLED
  for j in $(fail2ban-client status 2>/dev/null | sed -n 's/.*Jail list:[[:space:]]*//p' | tr ',' ' '); do
    echo "@@jail $j"
    fail2ban-client status "$j" 2>/dev/null || true
  done
else
  echo NOT_INSTALLED
fi
echo @@sec-log
LOGDONE=0
for f in /var/log/auth.log /var/log/secure; do
  if [ "$LOGDONE" = 0 ] && [ -r "$f" ]; then
    echo "FILE $f"
    grep -c 'Failed password' "$f" 2>/dev/null || true
    grep 'Failed password' "$f" 2>/dev/null | grep -oE 'from [0-9.]+' | sort | uniq -c | sort -rn | head -n 8 || true
    LOGDONE=1
  fi
done
if [ "$LOGDONE" = 0 ] && command -v journalctl >/dev/null 2>&1; then
  echo "FILE journal"
  journalctl -u ssh -u sshd --no-pager --since -48h 2>/dev/null | grep -c 'Failed password' || true
  journalctl -u ssh -u sshd --no-pager --since -48h 2>/dev/null | grep 'Failed password' | grep -oE 'from [0-9.]+' | sort | uniq -c | sort -rn | head -n 8 || true
fi
LOGF=""
for f in /var/log/auth.log /var/log/secure; do if [ -r "$f" ]; then LOGF=$f; break; fi; done
if [ -n "$LOGF" ]; then
  echo @@sec-detail-fail; grep 'Failed password' "$LOGF" 2>/dev/null | tail -n 50 || true
  echo @@sec-detail-ok; grep -E 'Accepted (password|publickey)' "$LOGF" 2>/dev/null | tail -n 50 || true
  echo @@sec-detail-all; grep -hE 'Failed password|Accepted (password|publickey)' "$LOGF" 2>/dev/null | tail -n 50 || true
elif command -v journalctl >/dev/null 2>&1; then
  echo @@sec-detail-fail; journalctl -u ssh -u sshd --no-pager -n 300 -o short-iso 2>/dev/null | grep 'Failed password' | tail -n 50 || true
  echo @@sec-detail-ok; journalctl -u ssh -u sshd --no-pager -n 300 -o short-iso 2>/dev/null | grep -E 'Accepted (password|publickey)' | tail -n 50 || true
  echo @@sec-detail-all; journalctl -u ssh -u sshd --no-pager -n 300 -o short-iso 2>/dev/null | grep -hE 'Failed password|Accepted (password|publickey)' | tail -n 50 || true
fi
echo @@sec-daily
echo "TODAY $(date +%F 2>/dev/null || true)"
for f in /var/log/auth.log /var/log/secure; do
  if [ -r "$f" ]; then
    FL="$f"
    for x in "$f.1" "$f.2" "$f.3" "$f.4"; do [ -r "$x" ] && FL="$FL $x"; done
    for x in "$f".*.gz; do [ -r "$x" ] && FL="$FL $x"; done
    zgrep -h 'Failed password' $FL 2>/dev/null | awk '{d=(substr($1,1,2)=="20")? substr($1,1,10) : $1" "$2; c[d]++} END {for (k in c) print "F", k, c[k]}' || true
    break
  fi
done
FB=""
for x in /var/log/fail2ban.log /var/log/fail2ban.log.1 /var/log/fail2ban.log.2 /var/log/fail2ban.log.3 /var/log/fail2ban.log.4 /var/log/fail2ban.log.*.gz; do [ -r "$x" ] && FB="$FB $x"; done
if [ -n "$FB" ]; then
  zgrep -h ' Ban ' $FB 2>/dev/null | awk '{c[substr($1,1,10)]++} END {for (k in c) print "B", k, c[k]}' || true
fi
echo @@sec-pkg
for m in apt-get dnf yum zypper pacman apk; do command -v $m >/dev/null 2>&1 && echo $m && break; done
echo @@sec-f2bcfg
if command -v fail2ban-client >/dev/null 2>&1 && fail2ban-client status >/dev/null 2>&1; then
  fail2ban-client get sshd bantime 2>/dev/null || true
  fail2ban-client get sshd maxretry 2>/dev/null || true
  fail2ban-client get sshd ignoreip 2>/dev/null || true
fi
echo @@sec-fw
echo "UFW $(ufw status 2>/dev/null | head -n 1)"
echo "FWD $(systemctl is-active firewalld 2>/dev/null)"
if command -v nft >/dev/null 2>&1 && nft list ruleset >/dev/null 2>&1; then echo "NFT $(nft list ruleset 2>/dev/null | wc -l)"; fi
echo @@sec-end
"#;

/// 安全探针超时：fail2ban 多 jail 逐个查询 + zgrep 跨轮转聚合留余量。
const SEC_EXEC_TIMEOUT: Duration = Duration::from_secs(15);
/// 一键安装超时（含包索引更新与下载）。
const SEC_INSTALL_TIMEOUT: Duration = Duration::from_secs(300);
/// 应用配置（写 drop-in + reload）超时。
const SEC_CFG_TIMEOUT: Duration = Duration::from_secs(60);
/// fail2ban 配置区 UI 开关：封禁参数按 jail 维度设计定稿前先隐藏
///（动作与探针数据保留，安装入口不受影响）。
const F2B_CFG_UI: bool = false;
/// 封禁时长预设（秒）。
const BANTIME_PRESETS: [u32; 4] = [600, 3600, 86400, 604_800];
/// 最大尝试预设。
const MAXRETRY_PRESETS: [u32; 3] = [3, 5, 10];
/// ticker 节流：安全数据变化慢，60s 自动刷新一次（手动「↻」不受限）。
const SEC_PROBE_MIN_INTERVAL: Duration = Duration::from_secs(60);
/// 明细行高 / 明细视口高（虚拟滚动，约 5.5 行可见）。
const DETAIL_ROW_H: f32 = 32.;
const DETAIL_VP_H: f32 = 176.;

// ---------- 数据模型 ----------

/// 一条登录事件（登录日志 tail -50 / lastb 兜底同构）。
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct AuthEvent {
    /// 时间原文（ISO 全串或 `Nov  4 08:30:50`；展示经 [`fmt_when`] 归一）。
    pub when: String,
    pub user: String,
    pub ip: String,
    pub port: Option<u16>,
    /// true = Accepted（成功）；false = Failed password。
    pub ok: bool,
}

/// last/lastb 行（`-i` 恒数字 IP；`when` 为远端原文时间串）。
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct LoginEntry {
    pub user: String,
    pub tty: String,
    pub host: String,
    pub when: String,
    pub tail: String,
}

/// sshd 关键项（`sshd -T` 生效值；非 root 为配置文件显式值的近似）。
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct SshdConf {
    /// 逗号拼接的去重端口（多 ListenAddress 会重复输出）。
    pub port: Option<String>,
    pub permit_root: Option<String>,
    pub password_auth: Option<String>,
    pub pubkey_auth: Option<String>,
}

/// 一个 fail2ban jail 的统计（`fail2ban-client status <jail>` 解析产物）。
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct F2bJail {
    pub name: String,
    pub cur_failed: u64,
    pub total_failed: u64,
    pub cur_banned: u64,
    pub total_banned: u64,
    /// 当前封禁 IP 清单（原文按空格分隔）。
    pub banned_ips: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct F2b {
    /// fail2ban-client 在 PATH 上；运行与否由 jails 是否为空判断。
    pub installed: bool,
    pub jails: Vec<F2bJail>,
}

/// 防火墙三项（None = 未知/未装/无权限判断）。
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Fw {
    pub ufw: Option<bool>,
    pub firewalld: Option<bool>,
    /// nftables 规则集行数（>0 即有规则在管）。
    pub nft_rules: Option<usize>,
}

/// fail2ban sshd jail 当前生效配置（fail2ban-client get …）。
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct F2bCfg {
    /// bantime 原文（新版本秒数如 `600`，旧版如 `10m`）。
    pub bantime: String,
    pub maxretry: String,
    /// ignoreip 原文（已剥离列表符号，空格分隔）。
    pub ignoreip: String,
}

/// 一次探针的解析产物（缺失分节为 None / 空集合）。
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct SecData {
    pub is_root: bool,
    /// 最新登录事件·全部（新→旧；登录日志 tail -50，无日志时 lastb 前 50 兜底）。
    pub details: Vec<AuthEvent>,
    /// 仅失败 / 仅成功：**独立取数**（各 tail -50，非全量过滤）。
    pub details_fail: Vec<AuthEvent>,
    pub details_ok: Vec<AuthEvent>,
    /// lastb 解析到的失败条数（≤500 条的窗口值，None = btmp 不可读/无命令）。
    pub lastb_count: Option<u64>,
    /// lastb 窗口内按来源 IP 聚合 Top。
    pub lastb_top: Vec<(String, u64)>,
    pub sshd: Option<SshdConf>,
    /// authorized_keys（行数 + mtime 原文，mtime 可为空）。
    pub keys: Option<(u64, String)>,
    pub f2b: F2b,
    /// 登录日志来源（文件路径或 `journal`；None = 三个来源全不可用）。
    pub log_src: Option<String>,
    /// 当前日志内的 `Failed password` 总数。
    pub failed_in_log: Option<u64>,
    /// 日志内失败按来源 IP 聚合 Top（`  2346 from 1.2.3.4` 行）。
    pub log_top: Vec<(String, u64)>,
    /// 服务器今日（`date +%F`，窗口对齐基准）。
    pub server_today: Option<String>,
    /// 按日失败数（键 ISO 或传统 `Nov 4`，跨轮转 zgrep 聚合）。
    pub daily_fail: Vec<(String, u64)>,
    /// 按日封禁数（fail2ban.log 的 Ban 行按日聚合）。
    pub daily_ban: Vec<(String, u64)>,
    /// 包管理器（apt-get/dnf/yum/zypper/pacman/apk；一键安装依据）。
    pub pkg: Option<String>,
    /// fail2ban sshd jail 生效配置（未装/未运行为 None）。
    pub f2b_cfg: Option<F2bCfg>,
    pub fw: Fw,
}

/// 今日/昨日/近7天窗口统计（失败, 封禁）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct WinStats {
    pub today: (u64, u64),
    pub yest: (u64, u64),
    pub d7: (u64, u64),
}

/// 登录风险卡内页签：统计（失败总数 + Top 来源）/ 明细（最新事件列表）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum RiskTab {
    #[default]
    Stats,
    Details,
}

/// 明细列表筛选：全部 / 仅失败 / 仅成功。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum DetailFilter {
    #[default]
    All,
    Fail,
    Ok,
}

/// 一个已连接 tab 的安全面板状态。
pub(crate) struct SecState {
    /// 最近一次探针错误（已有数据后失败保持旧值静默，不写 error）。
    pub error: Option<String>,
    pub data: Option<SecData>,
    /// 探针在飞（防 ticker 重复并发）。
    pub probing: bool,
    /// 上次发起时刻（ticker 节流用）。
    pub last_probe_at: Option<Instant>,
    /// 登录风险卡页签（统计/明细）。
    pub risk_tab: RiskTab,
    /// 明细列表筛选（全部/失败/成功）。
    pub detail_filter: DetailFilter,
    /// 一键安装 fail2ban 进行中。
    pub installing: bool,
    pub install_err: Option<String>,
    /// 配置区展开态。
    pub cfg_open: bool,
    /// 配置区选中值（bantime 秒 / maxretry 次）。
    pub cfg_bantime: u32,
    pub cfg_maxretry: u32,
    /// 白名单 IP 输入（惰性创建）。
    pub ignore_input: Option<Entity<ui_kit::base::text_input::TextField>>,
    pub applying: bool,
    pub apply_err: Option<String>,
}

impl SecState {
    pub(crate) fn new() -> Self {
        Self {
            error: None,
            data: None,
            probing: false,
            last_probe_at: None,
            risk_tab: RiskTab::Stats,
            detail_filter: DetailFilter::All,
            installing: false,
            install_err: None,
            cfg_open: false,
            cfg_bantime: 3600,
            cfg_maxretry: 5,
            ignore_input: None,
            applying: false,
            apply_err: None,
        }
    }
}

// ---------- 日期工具（无 chrono：Hinnant 历日互转；geoip 的 dbip 月 URL 也用） ----------

const MONTH_ABBR: &[&str] = &["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

fn days_from_civil(y: i64, m: u64, d: u64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = ((m + 9) % 12) as i64;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn civil_from_days(z: i64) -> (i64, u64, u64) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u64;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u64;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// geoip 的 db_info 日期显示用（epoch 天 → 年月日）。
pub(crate) fn civil_from_days_pub(z: i64) -> (i64, u64, u64) {
    civil_from_days(z)
}

/// 本地今日 `YYYY-MM-DD`（UTC 天，对「今日/昨日」粒度足够）。
pub(crate) fn date_today_iso() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let (y, m, d) = civil_from_days(secs.div_euclid(86400));
    format!("{y:04}-{m:02}-{d:02}")
}

/// `YYYY-MM-DD` → (年, 月, 日)；非法返回 (1970,1,1)。
pub(crate) fn iso_ymd(iso: &str) -> (i64, u64, u64) {
    let p: Vec<&str> = iso.split('-').collect();
    if p.len() == 3 {
        if let (Ok(y), Ok(m), Ok(d)) = (p[0].parse(), p[1].parse(), p[2].parse()) {
            if (1..=12).contains(&m) && (1..=31).contains(&d) {
                return (y, m, d);
            }
        }
    }
    (1970, 1, 1)
}

fn iso_days(iso: &str) -> Option<i64> {
    let p: Vec<&str> = iso.split('-').collect();
    if p.len() != 3 {
        return None;
    }
    let (y, m, d): (i64, u64, u64) =
        (p[0].parse().ok()?, p[1].parse().ok()?, p[2].parse().ok()?);
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || p[0].len() != 4 {
        return None;
    }
    Some(days_from_civil(y, m, d))
}

fn iso_add_days(iso: &str, n: i64) -> Option<String> {
    let z = iso_days(iso)? + n;
    let (y, m, d) = civil_from_days(z);
    Some(format!("{y:04}-{m:02}-{d:02}"))
}

/// 传统日志键 `Nov 4`（无年份）→ ISO：以服务器今日为基准，晚于今日则取去年
///（跨年日志：1 月初看到 12 月的键）。查无此月返回 None。
fn trad_to_iso(key: &str, today: &str) -> Option<String> {
    let mut it = key.split_whitespace();
    let mon = it.next()?;
    let day: u32 = it.next()?.parse().ok()?;
    let m = MONTH_ABBR.iter().position(|x| *x == mon)? as u64 + 1;
    let (ty, _, _) = iso_ymd(today);
    let t_days = iso_days(today)?;
    for y in [ty, ty - 1] {
        let cand = format!("{y:04}-{m:02}-{day:02}");
        if let Some(dd) = iso_days(&cand) {
            if dd <= t_days {
                return Some(cand);
            }
        }
    }
    None
}

// ---------- 解析（纯函数） ----------

const DOW: &[&str] = &["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];

/// 解析探针输出：`@@` 起节（`@@jail <名>` 为 fail2ban 子节）、行归节；
/// 未知节忽略。
pub(crate) fn parse_probe(out: &str) -> SecData {
    let mut d = SecData::default();
    let mut ports: Vec<String> = Vec::new();
    let mut sshd = SshdConf::default();
    let mut sshd_hit = false;
    let mut jail: Option<F2bJail> = None;
    let mut lastb: Vec<LoginEntry> = Vec::new();
    let mut lastb_agg: HashMap<String, u64> = HashMap::new();
    let mut keys_pending: Option<u64> = None;
    let mut id_seen = false;
    let mut detail_raw: Vec<AuthEvent> = Vec::new();
    let mut detail_fail_raw: Vec<AuthEvent> = Vec::new();
    let mut detail_ok_raw: Vec<AuthEvent> = Vec::new();
    let mut cur = "";
    let flush_keys = |d: &mut SecData, pending: &mut Option<u64>| {
        if let Some(n) = pending.take() {
            if d.keys.is_none() {
                d.keys = Some((n, String::new()));
            }
        }
    };
    for line in out.lines() {
        if let Some(name) = line.strip_prefix("@@") {
            // 分节切换：归档在途的 jail 块 / keys 行数。
            if let Some(j) = jail.take() {
                d.f2b.jails.push(j);
            }
            flush_keys(&mut d, &mut keys_pending);
            let name = name.trim();
            if let Some(j) = name.strip_prefix("jail ") {
                jail = Some(F2bJail { name: j.trim().to_string(), ..Default::default() });
                cur = "f2bjail";
            } else {
                cur = name;
            }
            continue;
        }
        match cur {
            "sec-id" => {
                if line.trim().is_empty() {
                    continue;
                }
                if !id_seen {
                    id_seen = true;
                    d.is_root = line.trim() == "0";
                }
            }
            "sec-lastb" => {
                if let Some(e) = parse_last_line(line) {
                    *lastb_agg.entry(e.host.clone()).or_insert(0) += 1;
                    lastb.push(e);
                }
            }
            "sec-sshd" => {
                let t: Vec<&str> = line.split_whitespace().collect();
                if t.len() < 2 {
                    continue;
                }
                sshd_hit = true;
                match t[0].to_ascii_lowercase().as_str() {
                    "port" => {
                        let v = t[1].to_string();
                        if !ports.contains(&v) {
                            ports.push(v);
                        }
                    }
                    "permitrootlogin" => sshd.permit_root = Some(t[1].to_ascii_lowercase()),
                    "passwordauthentication" => sshd.password_auth = Some(t[1].to_ascii_lowercase()),
                    "pubkeyauthentication" => sshd.pubkey_auth = Some(t[1].to_ascii_lowercase()),
                    _ => {}
                }
            }
            "sec-keys" => {
                if keys_pending.is_none() {
                    keys_pending = line.trim().parse().ok();
                } else if d.keys.is_none() {
                    let mtime = line.trim();
                    if !mtime.is_empty() {
                        d.keys = Some((keys_pending.unwrap_or(0), mtime.to_string()));
                    }
                }
            }
            "sec-f2b" => match line.trim() {
                "INSTALLED" => d.f2b.installed = true,
                "NOT_INSTALLED" => d.f2b.installed = false,
                _ => {}
            },
            "f2bjail" => parse_jail_line(line, jail.as_mut()),
            "sec-log" => {
                if let Some(f) = line.strip_prefix("FILE ") {
                    d.log_src = Some(f.trim().to_string());
                } else if d.log_src.is_some() && d.failed_in_log.is_none() {
                    d.failed_in_log = line.trim().parse().ok();
                } else if d.log_src.is_some() {
                    let t: Vec<&str> = line.split_whitespace().collect();
                    if t.len() >= 2 {
                        if let Ok(n) = t[0].parse::<u64>() {
                            let ip = t[t.len() - 1].trim_start_matches("from");
                            d.log_top.push((ip.to_string(), n));
                        }
                    }
                }
            }
            "sec-detail-fail" => {
                if let Some(e) = parse_event_line(line) {
                    detail_fail_raw.push(e);
                }
            }
            "sec-detail-ok" => {
                if let Some(e) = parse_event_line(line) {
                    detail_ok_raw.push(e);
                }
            }
            "sec-detail-all" => {
                if let Some(e) = parse_event_line(line) {
                    detail_raw.push(e);
                }
            }
            "sec-daily" => {
                // `TODAY 2026-11-04` / `F 2026-11-04 831`（ISO 键 3 token）
                // / `F Nov 3 100`（传统键带空格 4 token）——键取首尾之间全部。
                let t: Vec<&str> = line.split_whitespace().collect();
                if t.len() == 2 && t[0] == "TODAY" {
                    d.server_today = Some(t[1].to_string());
                } else if t.len() >= 3 {
                    if let Ok(n) = t[t.len() - 1].parse::<u64>() {
                        let key = t[1..t.len() - 1].join(" ");
                        match t[0] {
                            "F" => d.daily_fail.push((key, n)),
                            "B" => d.daily_ban.push((key, n)),
                            _ => {}
                        }
                    }
                }
            }
            "sec-pkg" => {
                if d.pkg.is_none() && !line.trim().is_empty() {
                    d.pkg = Some(line.trim().to_string());
                }
            }
            "sec-f2bcfg" => {
                // 输出形态：bantime 一行、maxretry 一行、ignoreip **多行**
                //（1.x 为提示行 `These IP addresses…` + 每条 `` `- `` 前缀；
                //  老版为 `['127.0.0.1/8']` 单行——统一剥离符号后按条合并）。
                let t = line.trim();
                if t.is_empty() || t.starts_with("These IP") {
                    continue;
                }
                let cfg = d.f2b_cfg.get_or_insert_with(F2bCfg::default);
                if cfg.bantime.is_empty() {
                    cfg.bantime = t.to_string();
                } else if cfg.maxretry.is_empty() {
                    cfg.maxretry = t.to_string();
                } else {
                    let cleaned: String = t
                        .trim_start_matches(|c: char| c == '`' || c == '-')
                        .trim()
                        .chars()
                        .map(|c| match c {
                            '[' | ']' | '\'' | '"' | ',' | '|' => ' ',
                            other => other,
                        })
                        .collect();
                    let item = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
                    if !item.is_empty() {
                        if cfg.ignoreip.is_empty() {
                            cfg.ignoreip = item;
                        } else {
                            cfg.ignoreip.push(' ');
                            cfg.ignoreip.push_str(&item);
                        }
                    }
                }
            }
            "sec-fw" => {
                if let Some(v) = line.strip_prefix("UFW ") {
                    d.fw.ufw = match v.trim() {
                        "Status: active" => Some(true),
                        "Status: inactive" => Some(false),
                        _ => None,
                    };
                } else if let Some(v) = line.strip_prefix("FWD ") {
                    let v = v.trim();
                    if !v.is_empty() {
                        d.fw.firewalld = Some(v == "active");
                    }
                } else if let Some(v) = line.strip_prefix("NFT ") {
                    d.fw.nft_rules = v.trim().parse().ok();
                }
            }
            _ => {}
        }
    }
    if let Some(j) = jail.take() {
        d.f2b.jails.push(j);
    }
    flush_keys(&mut d, &mut keys_pending);
    if !lastb.is_empty() {
        d.lastb_count = Some(lastb.len() as u64);
        let mut tops: Vec<(String, u64)> = lastb_agg.into_iter().collect();
        tops.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        d.lastb_top = tops.into_iter().take(5).collect();
    }
    // 明细三源：日志 tail 是旧→新，反转为新→旧；无日志时 lastb 前 50 兜底
    //（lastb 输出本就新→旧；端口未知；btmp 全是失败 → ok 源为空）。
    if !detail_raw.is_empty() {
        detail_raw.reverse();
        d.details = detail_raw;
    } else if !lastb.is_empty() {
        d.details = lastb
            .iter()
            .take(50)
            .map(|e| AuthEvent {
                when: e.when.clone(),
                user: e.user.clone(),
                ip: e.host.clone(),
                port: None,
                ok: false,
            })
            .collect();
    }
    if !detail_fail_raw.is_empty() {
        detail_fail_raw.reverse();
        d.details_fail = detail_fail_raw;
    } else if !lastb.is_empty() {
        d.details_fail = d.details.clone();
    }
    if !detail_ok_raw.is_empty() {
        detail_ok_raw.reverse();
        d.details_ok = detail_ok_raw;
    }
    if sshd_hit {
        sshd.port = (!ports.is_empty()).then(|| ports.join(", "));
        d.sshd = Some(sshd);
    }
    d
}

impl SecData {
    /// 今日/昨日/近7天（含今日，共 7 个日键）窗口统计；无服务器今日或无
    /// 任何日桶时返回 None（防护卡不渲染该小表）。
    pub(crate) fn window_stats(&self) -> Option<WinStats> {
        let today = self.server_today.as_ref()?;
        let t_days = iso_days(today)?;
        let mut m: HashMap<String, (u64, u64)> = HashMap::new();
        let norm = |k: &str| -> Option<String> {
            if k.starts_with("20") {
                Some(k.to_string())
            } else {
                trad_to_iso(k, today)
            }
        };
        for (k, n) in &self.daily_fail {
            if let Some(k) = norm(k) {
                m.entry(k).or_default().0 += *n;
            }
        }
        for (k, n) in &self.daily_ban {
            if let Some(k) = norm(k) {
                m.entry(k).or_default().1 += *n;
            }
        }
        if m.is_empty() {
            return None;
        }
        let at = |off: i64| -> Option<(u64, u64)> {
            let key = iso_add_days(today, off)?;
            Some(*m.get(&key).unwrap_or(&(0, 0)))
        };
        let d7 = m
            .iter()
            .filter(|(k, _)| {
                iso_days(k).map(|dd| dd >= t_days - 6 && dd <= t_days).unwrap_or(false)
            })
            .fold((0u64, 0u64), |a, (_, v)| (a.0 + v.0, a.1 + v.1));
        Some(WinStats { today: at(0)?, yest: at(-1).unwrap_or((0, 0)), d7 })
    }
}

/// `fail2ban-client status <jail>` 行 → 计数（剥掉 `|  |- ` 前缀后按键名匹配；
/// 键名互不为前缀，子串匹配无歧义）。
fn parse_jail_line(line: &str, jail: Option<&mut F2bJail>) {
    let Some(j) = jail else { return };
    let Some((k, v)) = line.split_once(':') else { return };
    let val = v.trim();
    let k = k.trim_start_matches(|c: char| c == '|' || c == '`' || c == '-' || c == ' ');
    match k {
        "Currently failed" => j.cur_failed = val.parse().unwrap_or(0),
        "Total failed" => j.total_failed = val.parse().unwrap_or(0),
        "Currently banned" => j.cur_banned = val.parse().unwrap_or(0),
        "Total banned" => j.total_banned = val.parse().unwrap_or(0),
        "Banned IP list" => j.banned_ips = val.split_whitespace().map(str::to_string).collect(),
        _ => {}
    }
}

/// `last`/`lastb` 行：`root pts/1 1.2.3.4 Tue Nov 4 09:15 still logged in`。
/// 定位星期词（LC_ALL=C 恒英文三字母）为锚；跳过 wtmp/btmp 尾注与 reboot。
fn parse_last_line(line: &str) -> Option<LoginEntry> {
    if line.trim().is_empty()
        || line.starts_with("wtmp")
        || line.starts_with("btmp")
        || line.starts_with("reboot")
        || line.starts_with("shutdown")
    {
        return None;
    }
    let t: Vec<&str> = line.split_whitespace().collect();
    if t.len() < 6 {
        return None;
    }
    let dow = t.iter().skip(2).position(|x| DOW.contains(x))? + 2;
    let host = t[2..dow].join(" ");
    let when_end = (dow + 4).min(t.len());
    let when = t[dow..when_end].join(" ");
    let tail = t[when_end..].join(" ");
    Some(LoginEntry { user: t[0].to_string(), tty: t[1].to_string(), host, when, tail })
}

/// 登录日志事件行（ISO 与传统时间戳两种前缀；`from`/`port`/`for` 锚定取值）：
/// `2026-11-04T08:30:50+08:00 h sshd[..]: Failed password for invalid user admin
///  from 1.2.3.4 port 40022 ssh2` / `Accepted publickey for root from … port …`。
fn parse_event_line(line: &str) -> Option<AuthEvent> {
    let fail = line.contains("Failed password");
    let ok = !fail && line.contains("Accepted");
    if !fail && !ok {
        return None;
    }
    let t: Vec<&str> = line.split_whitespace().collect();
    if t.len() < 6 {
        return None;
    }
    let when = if t[0].starts_with("20") {
        t[0].to_string()
    } else {
        t[0..3].join(" ")
    };
    let from = t.iter().position(|x| *x == "from")?;
    let ip = t.get(from + 1)?.to_string();
    let port = if t.get(from + 2) == Some(&"port") {
        t.get(from + 3).and_then(|s| s.parse().ok())
    } else {
        None
    };
    let forx = t.iter().position(|x| *x == "for")?;
    // "for invalid user admin from"（跳过 invalid user 两词）/ "for root from"。
    let mut ui = forx + 1;
    if t.get(ui) == Some(&"invalid") {
        ui += 2;
    }
    let user = if ui < from { t[ui].to_string() } else { "-".into() };
    Some(AuthEvent { when, user, ip, port, ok })
}

// ---------- fail2ban 安装/配置命令（POSIX sh） ----------

/// 按包管理器生成安装脚本；结尾 `fail2ban-client status` 作为成功判据
///（exec_output 仅在退出码 0 时返回 Ok）。
fn install_cmd(pkg: &str) -> String {
    format!(
        r#"
case "{pkg}" in
  apt-get) export DEBIAN_FRONTEND=noninteractive; apt-get update -qq || true; apt-get install -y fail2ban ;;
  dnf) dnf install -y epel-release || true; dnf install -y fail2ban ;;
  yum) yum install -y epel-release || true; yum install -y fail2ban ;;
  zypper) zypper --non-interactive install fail2ban ;;
  pacman) pacman -S --noconfirm fail2ban ;;
  apk) apk add fail2ban ;;
  *) exit 9 ;;
esac
systemctl enable --now fail2ban 2>/dev/null || service fail2ban start 2>/dev/null || rc-service fail2ban start 2>/dev/null || true
if [ -d /etc/fail2ban/jail.d ] && [ ! -f /etc/fail2ban/jail.d/sshrust.local ]; then
  printf '[sshd]\nenabled = true\n' > /etc/fail2ban/jail.d/sshrust.local 2>/dev/null || true
fi
systemctl restart fail2ban 2>/dev/null || service fail2ban restart 2>/dev/null || true
fail2ban-client status >/dev/null 2>&1
"#
    )
}

/// 写本面板管理的 drop-in（jail.d/sshrust.local，晚于 jail.local 加载即
/// 覆盖同名键；不动 jail.local/其他 jail 配置）+ reload。
fn f2b_apply_cmd(bantime: u32, maxretry: u32, ignoreip: &str) -> String {
    let ignore_line = if ignoreip.is_empty() {
        String::new()
    } else {
        format!("ignoreip = {ignoreip}\n")
    };
    format!(
        r#"
mkdir -p /etc/fail2ban/jail.d
cat > /etc/fail2ban/jail.d/sshrust.local <<'EOF'
[sshd]
enabled = true
bantime = {bantime}
maxretry = {maxretry}
{ignore_line}EOF
fail2ban-client reload 2>/dev/null || systemctl restart fail2ban 2>/dev/null || service fail2ban restart 2>/dev/null
fail2ban-client get sshd bantime >/dev/null 2>&1
"#
    )
}

// ---------- 风险提示（纯派生规则） ----------

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RiskLevel {
    Red,
    Yellow,
    Green,
    Info,
}

/// 概览卡风险清单：红色/黄色项优先，无红黄则给绿色「未发现明显风险」；
/// 爆破频度恒附为 Info（不构成失陷证据，公网常态）。第三项为 `tf` 参数
/// （None = 无占位）。
pub(crate) fn risks(d: &SecData) -> Vec<(RiskLevel, Tr, Option<String>)> {
    let mut out = Vec::new();
    if !d.f2b.installed || d.f2b.jails.is_empty() {
        out.push((RiskLevel::Red, Tr::SecRiskNoF2b, None));
    }
    if d.sshd.as_ref().and_then(|c| c.password_auth.as_deref()) == Some("yes") {
        out.push((RiskLevel::Yellow, Tr::SecRiskPassword, None));
    }
    if d.sshd.as_ref().and_then(|c| c.permit_root.as_deref()) == Some("yes") {
        out.push((RiskLevel::Yellow, Tr::SecRiskRoot, None));
    }
    let fw_known = d.fw.ufw.is_some() || d.fw.firewalld.is_some() || d.fw.nft_rules.is_some();
    let fw_ok = d.fw.ufw == Some(true)
        || d.fw.firewalld == Some(true)
        || d.fw.nft_rules.map(|n| n > 0).unwrap_or(false);
    if fw_known && !fw_ok {
        out.push((RiskLevel::Yellow, Tr::SecRiskNoFw, None));
    }
    if let Some(n) = d.failed_in_log {
        if n > 1000 {
            out.push((RiskLevel::Info, Tr::SecRiskBrute, Some(n.to_string())));
        }
    }
    if !out.iter().any(|(lv, _, _)| matches!(lv, RiskLevel::Red | RiskLevel::Yellow)) {
        out.insert(0, (RiskLevel::Green, Tr::SecRiskOk, None));
    }
    out
}

// ---------- 格式化 ----------

/// 大数本地化（zh 万/亿 / en K·M；小数原样）。
fn fmt_count(loc: Locale, n: u64) -> String {
    match loc {
        Locale::Zh => {
            if n >= 100_000_000 {
                format!("{:.2}亿", n as f64 / 1e8)
            } else if n >= 10_000 {
                format!("{:.1}万", n as f64 / 1e4)
            } else {
                n.to_string()
            }
        }
        Locale::En => {
            if n >= 1_000_000 {
                format!("{:.2}M", n as f64 / 1e6)
            } else if n >= 10_000 {
                format!("{:.1}K", n as f64 / 1e3)
            } else {
                n.to_string()
            }
        }
    }
}

/// authorized_keys 的 GNU stat mtime → `YYYY-MM-DD hh:mm`（前 16 字符）。
fn fmt_mtime(s: &str) -> String {
    s.chars().take(16).collect()
}

/// 事件时间归一显示：ISO `2026-11-04T08:30:50…` → `11-04 08:30`；
/// 传统 `Nov  4 08:30:50` → `Nov 4 08:30`。
fn fmt_when(w: &str) -> String {
    if w.starts_with("20") {
        let c: Vec<char> = w.chars().collect();
        if c.len() >= 16 {
            return c[5..10].iter().chain(std::iter::once(&' ')).chain(c[11..16].iter()).collect();
        }
        w.to_string()
    } else {
        let t: Vec<&str> = w.split_whitespace().collect();
        if t.len() == 3 {
            let hhmm: String = t[2].chars().take(5).collect();
            format!("{} {} {}", t[0], t[1], hhmm)
        } else {
            w.to_string()
        }
    }
}

/// 明细行地理文本：`立陶宛 · 维尔纽斯`（无城市只国名；无命中空串；
/// 语言随界面）。
fn geo_text(ip: &str, loc: Locale) -> String {
    match crate::geoip::lookup(ip, loc) {
        Some(h) if h.city.is_empty() => h.country,
        Some(h) => format!("{} · {}", h.country, h.city),
        None => String::new(),
    }
}

// ---------- 行为（宿主扩展） ----------

impl SessionHost {
    /// ticker / 页面切换入口：面板可见（interest.security）且在线时触发一次
    /// 探针（在飞或距上次发起 <60s 跳过）。
    pub(crate) fn maybe_probe_security(&mut self, cx: &mut Context<Self>) {
        if !self.interest.security {
            return;
        }
        if !matches!(self.kind, TabKind::Live { .. }) {
            return;
        }
        if self.sec.probing {
            return;
        }
        if let Some(t0) = self.sec.last_probe_at {
            if t0.elapsed() < SEC_PROBE_MIN_INTERVAL {
                return;
            }
        }
        self.sec.probing = true;
        self.sec.last_probe_at = Some(Instant::now());
        self.security_probe(cx);
    }

    /// 手动「↻」：绕过 60s 节流立即探（在飞仍跳过）。
    pub(crate) fn security_probe_now(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.kind, TabKind::Live { .. }) || self.sec.probing {
            return;
        }
        self.sec.probing = true;
        self.sec.last_probe_at = Some(Instant::now());
        self.security_probe(cx);
    }

    /// 后台跑探针；解析入状态并刷新。
    fn security_probe(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.live_session() else {
            self.sec.probing = false;
            return;
        };
        cx.spawn(async move |this: gpui::WeakEntity<Self>, cx: &mut gpui::AsyncApp| {
            let ran = crate::RUNTIME
                .get()
                .expect("tokio runtime")
                .spawn(async move {
                    tokio::time::timeout(SEC_EXEC_TIMEOUT, session.exec_output(PROBE_CMD)).await
                })
                .await;
            let out: Result<String, String> = match ran {
                Ok(Ok(r)) => r,
                Ok(Err(_)) => Err("timeout".into()),
                Err(_) => Err("background task failed".into()),
            };
            let _ = this.update(cx, |h, cx| {
                h.sec.probing = false;
                match out {
                    Ok(text) => {
                        h.sec.error = None;
                        h.sec.data = Some(parse_probe(&text));
                    }
                    // 已有数据后偶发失败保持旧值静默；从未成功过才显示错误。
                    Err(e) => {
                        if h.sec.data.is_none() {
                            h.sec.error = Some(e);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    // ---------- fail2ban 安装 / 配置（exec 动作） ----------

    /// 一键安装 fail2ban：按探测到的包管理器安装 + enable/start +（RHEL 系
    /// 未启用任何 jail 的兜底）写入 sshd 启用 drop-in；完成后强制重探。
    pub(crate) fn install_fail2ban(&mut self, cx: &mut Context<Self>) {
        if self.sec.installing || !matches!(self.kind, TabKind::Live { .. }) {
            return;
        }
        let Some(pkg) = self.sec.data.as_ref().and_then(|d| d.pkg.clone()) else {
            return;
        };
        let Some(session) = self.live_session() else { return };
        self.sec.installing = true;
        self.sec.install_err = None;
        let cmd = install_cmd(&pkg);
        cx.spawn(async move |this: gpui::WeakEntity<Self>, cx: &mut gpui::AsyncApp| {
            let ran = crate::RUNTIME
                .get()
                .expect("tokio runtime")
                .spawn(async move {
                    tokio::time::timeout(SEC_INSTALL_TIMEOUT, session.exec_output(cmd)).await
                })
                .await;
            let out: Result<String, String> = match ran {
                Ok(Ok(r)) => r,
                Ok(Err(_)) => Err("timeout".into()),
                Err(_) => Err("background task failed".into()),
            };
            let _ = this.update(cx, |h, cx| {
                h.sec.installing = false;
                if let Err(e) = out {
                    h.sec.install_err = Some(e);
                }
                // 无论成败都刷新一遍（成功即亮绿灯）。
                h.security_probe_now(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// 展开/收起配置区：首次展开惰性创建白名单输入框并预填当前生效值。
    pub(crate) fn f2b_toggle_cfg(&mut self, cx: &mut Context<Self>) {
        self.sec.cfg_open = !self.sec.cfg_open;
        if self.sec.cfg_open {
            let cur = self.sec.data.as_ref().and_then(|d| d.f2b_cfg.clone());
            // 预设初值：取当前生效值（不在预设内则取最近档）。
            if let Some(c) = &cur {
                let secs = c
                    .bantime
                    .chars()
                    .filter(|ch| ch.is_ascii_digit())
                    .collect::<String>()
                    .parse::<u32>()
                    .unwrap_or(3600);
                self.sec.cfg_bantime = BANTIME_PRESETS
                    .iter()
                    .copied()
                    .min_by_key(|v| v.abs_diff(secs))
                    .unwrap_or(3600);
                self.sec.cfg_maxretry = c
                    .maxretry
                    .parse::<u32>()
                    .ok()
                    .and_then(|n| MAXRETRY_PRESETS.iter().copied().find(|v| *v >= n))
                    .unwrap_or(5);
            }
            let init = cur
                .as_ref()
                .map(|c| c.ignoreip.clone())
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| "127.0.0.1/8".into());
            if self.sec.ignore_input.is_none() {
                let ph = i18n::t(cx, Tr::SecCfgIgnorePh).to_string();
                self.sec.ignore_input =
                    Some(cx.new(|cx| ui_kit::base::text_input::TextField::new(
                        &ph,
                        ui_kit::base::text_input::InputType::Text,
                        cx,
                    )));
            }
            if let Some(f) = &self.sec.ignore_input {
                f.update(cx, |f, cx| f.set_value(init, cx));
            }
            self.sec.apply_err = None;
        }
        cx.notify();
    }

    /// 配置区预设选择。
    pub(crate) fn f2b_pick_bantime(&mut self, v: u32, cx: &mut Context<Self>) {
        self.sec.cfg_bantime = v;
        cx.notify();
    }

    pub(crate) fn f2b_pick_maxretry(&mut self, v: u32, cx: &mut Context<Self>) {
        self.sec.cfg_maxretry = v;
        cx.notify();
    }

    /// 应用配置：写 `/etc/fail2ban/jail.d/sshrust.local`（仅本面板管理的
    /// drop-in，不动 jail.local 与用户其他配置）+ reload + 强制重探。
    pub(crate) fn apply_f2b_config(&mut self, cx: &mut Context<Self>) {
        if self.sec.applying || !matches!(self.kind, TabKind::Live { .. }) {
            return;
        }
        let Some(session) = self.live_session() else { return };
        let ignore = self
            .sec
            .ignore_input
            .as_ref()
            .map(|f| f.read(cx).value().trim().to_string())
            .unwrap_or_default();
        // 白名单字符白名单校验（进入 heredoc 前防注入）。
        if !ignore.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | ':' | '/' | ' ' | ',')) {
            self.sec.apply_err = Some(i18n::t(cx, Tr::SecCfgIgnoreBad).to_string());
            cx.notify();
            return;
        }
        self.sec.applying = true;
        self.sec.apply_err = None;
        let cmd = f2b_apply_cmd(self.sec.cfg_bantime, self.sec.cfg_maxretry, &ignore);
        cx.spawn(async move |this: gpui::WeakEntity<Self>, cx: &mut gpui::AsyncApp| {
            let ran = crate::RUNTIME
                .get()
                .expect("tokio runtime")
                .spawn(async move {
                    tokio::time::timeout(SEC_CFG_TIMEOUT, session.exec_output(cmd)).await
                })
                .await;
            let out: Result<String, String> = match ran {
                Ok(Ok(r)) => r,
                Ok(Err(_)) => Err("timeout".into()),
                Err(_) => Err("background task failed".into()),
            };
            let _ = this.update(cx, |h, cx| {
                h.sec.applying = false;
                if let Err(e) = out {
                    h.sec.apply_err = Some(e);
                }
                h.security_probe_now(cx);
                cx.notify();
            });
        })
        .detach();
    }

    // ---------- 内容渲染（关联函数：主窗与连接窗共用） ----------

    /// 标题行：「安全 · 服务器名」+ 右侧「↻」手动刷新。
    pub(crate) fn render_sec_title(host: Option<&Entity<Self>>, cx: &App) -> AnyElement {
        let pal = theme::current(cx);
        let kit = pal.kit();
        let mut row = div()
            .id("sec-title")
            .flex()
            .items_center()
            .h(px(crate::dir_panel::DIR_TITLE_H))
            .px_3()
            .flex_none()
            .text_size(px(11.))
            .text_color(rgb(pal.dim))
            .child(div().child(i18n::t(cx, Tr::SecTitle)));
        if let Some(h) = host {
            let (live, name) = {
                let r = h.read(cx);
                (matches!(r.kind, TabKind::Live { .. }), r.title.chars().take(18).collect::<String>())
            };
            if live {
                let hh = h.clone();
                row = row
                    .child(div().text_color(rgb(pal.muted)).child(format!(" · {name}")))
                    .child(div().flex_1())
                    .child(
                        div()
                            .id("sec-refresh")
                            .flex()
                            .items_center()
                            .px_2()
                            .h(px(20.))
                            .rounded_md()
                            .cursor_pointer()
                            .text_size(px(13.))
                            .text_color(rgb(pal.muted))
                            .hover(|s| s.bg(pal.surface(pal.card)).text_color(rgb(pal.accent)))
                            .on_click(move |_ev: &ClickEvent, _w: &mut Window, cx: &mut App| {
                                hh.update(cx, |h, cx| h.security_probe_now(cx));
                            })
                            .tooltip(move |_, cx| {
                                ui_kit::base::tooltip::tip(
                                    i18n::t(cx, Tr::SecRefreshTip),
                                    kit,
                                    cx,
                                )
                            })
                            .child("↻"),
                    );
            }
        }
        row.into_any_element()
    }

    /// 内容区四态：未连接 / 首探失败 / 首探在飞 / 滚动分区内容。
    pub(crate) fn render_sec_area(host: Option<&Entity<Self>>, right_w: f32, cx: &App) -> AnyElement {
        let pal = theme::current(cx);
        let h = host.map(|e| e.read(cx));
        let st = match &h {
            Some(r) if matches!(r.kind, TabKind::Live { .. }) => {
                Some((r, r.sec_scroll.clone(), r.sec_detail_scroll.clone()))
            }
            _ => None,
        };
        let area = div()
            .id("sec-area")
            .absolute()
            .top(px(crate::dir_panel::DIR_TITLE_H))
            .bottom_0()
            .left_0()
            .right_0();
        let hint = |el: gpui::Stateful<gpui::Div>, color: u32, text: String| {
            el.flex()
                .items_center()
                .justify_center()
                .child(div().px_3().text_size(px(11.)).text_color(rgb(color)).child(text))
                .into_any_element()
        };
        match st {
            None => hint(area, pal.dim, i18n::t(cx, Tr::SecEmptyHint).into()),
            Some((r, _, _)) if r.sec.data.is_none() && r.sec.error.is_some() => {
                hint(area, pal.error, r.sec.error.clone().unwrap_or_default())
            }
            Some((r, _, _)) if r.sec.data.is_none() => {
                hint(area, pal.dim, i18n::t(cx, Tr::SecNoData).into())
            }
            Some((r, scroll, dscroll)) => area
                .child(
                    ScrollArea::new(
                        scroll,
                        render_sec_sections(host, &r.sec, dscroll, right_w, cx),
                    )
                    .theme(pal.kit()),
                )
                .into_any_element(),
        }
    }
}

// ---------- 壳侧容器（AppUi 扩展：整页布局 + 宽度拖柄） ----------

impl crate::app_ui::AppUi {
    /// 安全面板右面板整页（标题行 + 滚动内容 + 宽度拖柄）。
    pub(crate) fn render_security_panel(&self, win_h: f32, cx: &Context<Self>) -> AnyElement {
        let pal = self.theme();
        let host = match self.active_host(cx) {
            Some(crate::app_ui::AnyHost::Ssh(h)) => Some(h),
            _ => None,
        };
        div()
            .id("right-panel-sec")
            .absolute()
            .top_0()
            .right(px(crate::theme::RIGHT_TOOLBAR_W))
            .w(px(self.right_w))
            .h(px(win_h))
            .flex_col()
            .bg(pal.surface(pal.panel))
            .border_l_1()
            .border_color(rgb(pal.divider()))
            .overflow_hidden()
            .child(SessionHost::render_sec_title(host.as_ref(), cx))
            .child(SessionHost::render_sec_area(host.as_ref(), self.right_w, cx))
            .child(self.render_right_width_handle(cx))
            .into_any_element()
    }
}

// ---------- 分区内容 ----------

/// 四张 ui-kit Panel 卡（安全概览 / SSH 防护 / 登录风险 / 安全配置）。
fn render_sec_sections(
    host: Option<&Entity<SessionHost>>,
    sec: &SecState,
    detail_scroll: Entity<ui_kit::pro::scroll_area::ScrollAreaState>,
    right_w: f32,
    cx: &App,
) -> AnyElement {
    let pal = theme::current(cx);
    let kit = pal.kit();
    let content_w = (right_w - 14.).max(120.);
    let inner = content_w - PanelSize::Sm.content_inset();
    let loc = i18n::current(cx);
    let d = sec.data.as_ref().expect("render_sec_sections 仅在有数据时调用");
    let risk_tab = sec.risk_tab;
    let detail_filter = sec.detail_filter;

    // —— ① 安全概览：风险提示行（彩点 + 文案） ——
    let overview_body = div().flex().flex_col().gap_1_5().children(
        risks(d).into_iter().map(|(lv, tr, arg)| {
            let color = match lv {
                RiskLevel::Red => pal.error,
                RiskLevel::Yellow => pal.warn,
                RiskLevel::Green => pal.ok,
                RiskLevel::Info => pal.accent,
            };
            let text = match arg {
                Some(a) => i18n::tf(cx, tr, &[&a]),
                None => i18n::t(cx, tr).to_string(),
            };
            div()
                .flex()
                .items_start()
                .gap_2()
                .child(div().mt(px(3.)).size(px(7.)).flex_none().rounded_full().bg(rgb(color)))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(10.5))
                        .text_color(rgb(pal.muted))
                        .child(text),
                )
        }),
    );

    // —— ② SSH 防护：fail2ban 状态行（含安装/配置入口）+ jail 表 +
    // 三窗口统计 + 封禁 chips ——
    let hh0 = host.expect("live 分支必有宿主").clone();
    let f2b_dead = !d.f2b.installed || d.f2b.jails.is_empty();
    let (st_color, st_text) = if d.f2b.installed && d.f2b.jails.is_empty() {
        (pal.error, i18n::t(cx, Tr::SecF2bNoResp).to_string())
    } else if f2b_dead {
        (pal.error, i18n::t(cx, Tr::SecF2bNone).to_string())
    } else {
        (pal.ok, i18n::tf(cx, Tr::SecF2bRunning, &[&d.f2b.jails.len().to_string()]))
    };
    // 状态行右侧动作：未装→一键安装（root + 已知包管理器）；已装运行→配置。
    let action = if !d.f2b.installed {
        if sec.installing {
            None
        } else if !d.is_root {
            Some(
                div()
                    .text_size(px(9.5))
                    .text_color(rgb(pal.dim))
                    .child(i18n::t(cx, Tr::SecNeedRoot))
                    .into_any_element(),
            )
        } else if d.pkg.is_some() {
            Some(button_for(
                "f2b-install",
                i18n::t(cx, Tr::SecInstallBtn),
                ButtonKind::Secondary,
                ButtonSize::Sm,
                !sec.installing,
                kit,
                hh0.clone(),
                |h, _ev, _w, cx| h.install_fail2ban(cx),
            ))
        } else {
            None
        }
    } else if F2B_CFG_UI && !f2b_dead {
        Some(button_for(
            "f2b-cfg-toggle",
            i18n::t(cx, Tr::SecCfgBtn),
            ButtonKind::Secondary,
            ButtonSize::Sm,
            true,
            kit,
            hh0.clone(),
            |h, _ev, _w, cx| h.f2b_toggle_cfg(cx),
        ))
    } else {
        None
    };
    let mut status_row = div()
        .flex()
        .items_center()
        .gap_2()
        .min_w_0()
        .child(div().size(px(7.)).flex_none().rounded_full().bg(rgb(st_color)))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(10.5))
                .text_color(rgb(pal.muted))
                .child(st_text),
        );
    if let Some(a) = action {
        status_row = status_row.child(a);
    }
    let mut f2b_body = div().flex().flex_col().gap_2().child(status_row);
    if sec.installing {
        f2b_body = f2b_body.child(
            div()
                .text_size(px(9.5))
                .text_color(rgb(pal.dim))
                .child(i18n::t(cx, Tr::SecInstalling)),
        );
    }
    if let Some(e) = &sec.install_err {
        f2b_body = f2b_body.child(
            div()
                .min_w_0()
                .text_size(px(9.5))
                .text_color(rgb(pal.error))
                .child(e.clone()),
        );
    }
    f2b_body = f2b_body
        .child(jail_table(&d.f2b.jails, loc, &pal))
        .children(win_table(d.window_stats(), loc, &pal));
    // 配置区（已装且展开时；F2B_CFG_UI 关闭时不渲染）：预设 + 白名单 + 应用。
    if F2B_CFG_UI && d.f2b.installed && sec.cfg_open {
        let hh = host.expect("live 分支必有宿主").clone();
        let hh2 = hh.clone();
        let hh3 = hh.clone();
        let label = |tr: Tr| {
            div()
                .w(px(64.))
                .flex_none()
                .text_size(px(10.5))
                .text_color(rgb(pal.dim))
                .child(i18n::t(cx, tr))
        };
        let mut cfg = div().flex().flex_col().gap_1_5().pt(px(2.));
        cfg = cfg
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .min_w_0()
                    .child(label(Tr::SecCfgBantime))
                    .child(div().flex_1().min_w_0().child(
                        ui_kit::base::form::segmented_app(
                            "f2b-bt",
                            &[
                                (i18n::t(cx, Tr::SecBt10m), BANTIME_PRESETS[0]),
                                (i18n::t(cx, Tr::SecBt1h), BANTIME_PRESETS[1]),
                                (i18n::t(cx, Tr::SecBt1d), BANTIME_PRESETS[2]),
                                (i18n::t(cx, Tr::SecBt7d), BANTIME_PRESETS[3]),
                            ],
                            sec.cfg_bantime,
                            kit,
                            move |v, _w, cx2| {
                                hh.update(cx2, |h, cx| h.f2b_pick_bantime(v, cx));
                            },
                        ),
                    )),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .min_w_0()
                    .child(label(Tr::SecCfgMaxretry))
                    .child(div().flex_1().min_w_0().child(
                        ui_kit::base::form::segmented_app(
                            "f2b-mr",
                            &[("3", MAXRETRY_PRESETS[0]), ("5", MAXRETRY_PRESETS[1]), ("10", MAXRETRY_PRESETS[2])],
                            sec.cfg_maxretry,
                            kit,
                            move |v, _w, cx2| {
                                hh2.update(cx2, |h, cx| h.f2b_pick_maxretry(v, cx));
                            },
                        ),
                    )),
            );
        // 白名单输入（min_w_0 双保险防塌陷）。
        if let Some(f) = &sec.ignore_input {
            cfg = cfg.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .min_w_0()
                    .child(label(Tr::SecCfgIgnoreip))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(InputField::new(f.clone()).size(InputSize::Sm).theme(kit)),
                    ),
            );
        }
        cfg = cfg.child(
            div()
                .pl(px(72.))
                .min_w_0()
                .text_size(px(9.5))
                .text_color(rgb(pal.dim))
                .child(i18n::t(cx, Tr::SecCfgIgnoreHint)),
        );
        if let Some(c) = &d.f2b_cfg {
            let ig = if c.ignoreip.is_empty() { "—".into() } else { c.ignoreip.clone() };
            cfg = cfg.child(
                div()
                    .pl(px(72.))
                    .min_w_0()
                    .text_size(px(9.5))
                    .text_color(rgb(pal.dim))
                    .child(i18n::tf(
                        cx,
                        Tr::SecCfgCur,
                        &[&c.bantime, &c.maxretry, &ig],
                    )),
            );
        }
        cfg = cfg.child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .pl(px(72.))
                .child(button_for(
                    "f2b-apply",
                    if sec.applying {
                        i18n::t(cx, Tr::SecCfgApplying)
                    } else {
                        i18n::t(cx, Tr::SecCfgApply)
                    },
                    ButtonKind::Secondary,
                    ButtonSize::Sm,
                    !sec.applying,
                    kit,
                    hh3,
                    |h, _ev, _w, cx| h.apply_f2b_config(cx),
                )),
        );
        if let Some(e) = &sec.apply_err {
            cfg = cfg.child(
                div()
                    .pl(px(72.))
                    .min_w_0()
                    .text_size(px(9.5))
                    .text_color(rgb(pal.error))
                    .child(e.clone()),
            );
        }
        f2b_body = f2b_body.child(cfg);
    }
    let banned: Vec<&str> = d
        .f2b
        .jails
        .iter()
        .flat_map(|j| j.banned_ips.iter().map(String::as_str))
        .collect();
    if !banned.is_empty() {
        const SHOW: usize = 10;
        let mut chips = div().flex().flex_wrap().gap_1();
        for ip in banned.iter().take(SHOW) {
            // 国名随地理三层查询就绪（mmdb/API 缓存/在线）自动补上。
            let label = match crate::geoip::lookup(ip, loc) {
                Some(h) => format!("{ip} · {}", h.country),
                None => ip.to_string(),
            };
            chips = chips.child(
                div()
                    .px_2()
                    .py(px(1.))
                    .rounded_md()
                    .bg(pal.surface(pal.border))
                    .text_size(px(10.))
                    .text_color(rgb(pal.muted))
                    .child(label),
            );
        }
        if banned.len() > SHOW {
            chips = chips.child(
                div()
                    .px_1()
                    .text_size(px(10.))
                    .text_color(rgb(pal.dim))
                    .child(format!("+{}", banned.len() - SHOW)),
            );
        }
        f2b_body = f2b_body.child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_size(px(10.))
                        .text_color(rgb(pal.dim))
                        .child(i18n::t(cx, Tr::SecBannedIps)),
                )
                .child(chips),
        );
    }

    // —— ③ 登录风险：统计/明细 页签（segmented_app；页签态在宿主上） ——
    let mut risk_body = div().flex().flex_col().gap_2();
    {
        let hh = host.expect("live 分支必有宿主").clone();
        risk_body = risk_body.child(ui_kit::base::form::tabs_app(
            "sec-risk-tab",
            &[
                (i18n::t(cx, Tr::SecRiskTabStats), RiskTab::Stats),
                (i18n::t(cx, Tr::SecRiskTabDetails), RiskTab::Details),
            ],
            risk_tab,
            kit,
            move |v, _w, cx| {
                hh.update(cx, |h, cx| {
                    if h.sec.risk_tab != v {
                        h.sec.risk_tab = v;
                        cx.notify();
                    }
                });
            },
        ));
    }
    match risk_tab {
        RiskTab::Stats => {
            if let (Some(n), Some(src)) = (d.failed_in_log, d.log_src.as_ref()) {
                let short = src.rsplit('/').next().unwrap_or(src);
                risk_body = risk_body
                    .child(sec_row(
                        cx,
                        Tr::SecFailedInLog,
                        format!("{} · {}", fmt_count(loc, n), short),
                        pal.muted,
                        &pal,
                    ))
                    .children(attacker_rows(&d.log_top, inner, loc, &pal));
            } else if !d.lastb_top.is_empty() {
                let note =
                    i18n::tf(cx, Tr::SecLastbNote, &[&d.lastb_count.unwrap_or(0).to_string()]);
                risk_body = risk_body
                    .child(div().text_size(px(10.)).text_color(rgb(pal.dim)).child(note))
                    .children(attacker_rows(&d.lastb_top, inner, loc, &pal));
            } else {
                risk_body = risk_body.child(
                    div().text_size(px(10.5)).text_color(rgb(pal.dim)).child(i18n::t(cx, Tr::SecNoLog)),
                );
            }
        }
        RiskTab::Details => {
            if d.details.is_empty() {
                risk_body = risk_body.child(
                    div().text_size(px(10.5)).text_color(rgb(pal.dim)).child(i18n::t(cx, Tr::SecNoLog)),
                );
            } else {
                // 三源独立（各 tail -50），筛选即换源，非客户端过滤。
                let (rows, count): (Vec<&AuthEvent>, usize) = match detail_filter {
                    DetailFilter::All => (d.details.iter().collect(), d.details.len()),
                    DetailFilter::Fail => (d.details_fail.iter().collect(), d.details_fail.len()),
                    DetailFilter::Ok => (d.details_ok.iter().collect(), d.details_ok.len()),
                };
                // 筛选（radio_group 单选；态在宿主上）+ 计数行（跟随所选源）。
                let hh = host.expect("live 分支必有宿主").clone();
                let filter_row = div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(10.))
                            .text_color(rgb(pal.dim))
                            .child(i18n::tf(cx, Tr::SecDetailCount, &[&count.to_string()])),
                    )
                    .child(ui_kit::base::form::radio_group_app(
                        "sec-detail-filter",
                        &[
                            (i18n::t(cx, Tr::SecFilterAll), DetailFilter::All),
                            (i18n::t(cx, Tr::SecDFail), DetailFilter::Fail),
                            (i18n::t(cx, Tr::SecDOk), DetailFilter::Ok),
                        ],
                        detail_filter,
                        kit,
                        move |v, _w, cx| {
                            hh.update(cx, |h, cx| {
                                if h.sec.detail_filter != v {
                                    h.sec.detail_filter = v;
                                    cx.notify();
                                }
                            });
                        },
                    ));
                risk_body = risk_body.child(filter_row);
                if rows.is_empty() {
                    risk_body = risk_body.child(
                        div().text_size(px(10.5)).text_color(rgb(pal.dim)).child(i18n::t(cx, Tr::SecDetailEmpty)),
                    );
                } else {
                    risk_body =
                        risk_body.child(detail_list(&rows, detail_scroll, inner, &pal, cx));
                }
            }
        }
    }
    // 地理库状态（就绪静默；载入/下载中/失败给一行说明，随 1s ticker 自然刷新）。
    match crate::geoip::status() {
        crate::geoip::GeoStatus::Loading | crate::geoip::GeoStatus::Updating => {
            risk_body = risk_body.child(
                div()
                    .text_size(px(9.5))
                    .text_color(rgb(pal.dim))
                    .child(i18n::t(cx, Tr::SecGeoLoading)),
            );
        }
        crate::geoip::GeoStatus::Failed(_) => {
            risk_body = risk_body.child(
                div()
                    .text_size(px(9.5))
                    .text_color(rgb(pal.dim))
                    .child(i18n::t(cx, Tr::SecGeoFailed)),
            );
        }
        crate::geoip::GeoStatus::Ready => {}
    }

    // —— ④ 安全配置：sshd 关键项（值着色）+ 授权密钥 + 防火墙 ——
    let mut conf_body = div().flex().flex_col().gap_1_5();
    if let Some(c) = &d.sshd {
        let (pv, pc) = on_off(cx, c.password_auth.as_deref(), false, &pal);
        let (rv, rc) = match c.permit_root.as_deref() {
            Some("yes") => (i18n::t(cx, Tr::SecOn).to_string(), pal.warn),
            Some("without-password") | Some("prohibit-password") => {
                (i18n::t(cx, Tr::SecRootKP).to_string(), pal.ok)
            }
            Some("no") => (i18n::t(cx, Tr::SecRootNo).to_string(), pal.ok),
            _ => ("—".into(), pal.dim),
        };
        let (kv, kc) = on_off(cx, c.pubkey_auth.as_deref(), true, &pal);
        conf_body = conf_body
            .child(sec_row(cx, Tr::SecSshdPort, c.port.clone().unwrap_or_else(|| "—".into()), pal.muted, &pal))
            .child(sec_row(cx, Tr::SecSshdRoot, rv, rc, &pal))
            .child(sec_row(cx, Tr::SecSshdPasswd, pv, pc, &pal))
            .child(sec_row(cx, Tr::SecSshdPubkey, kv, kc, &pal));
    }
    if let Some((n, mtime)) = &d.keys {
        let v = if mtime.is_empty() {
            fmt_count(loc, *n)
        } else {
            format!("{} · {}", fmt_count(loc, *n), fmt_mtime(mtime))
        };
        conf_body = conf_body.child(sec_row(cx, Tr::SecKeys, v, pal.muted, &pal));
    }
    let fw_row = |tr, on: Option<bool>| match on {
        Some(true) => {
            sec_row(cx, tr, i18n::t(cx, Tr::SecFwActive).to_string(), pal.ok, &pal)
        }
        Some(false) => {
            sec_row(cx, tr, i18n::t(cx, Tr::SecFwInactive).to_string(), pal.dim, &pal)
        }
        None => sec_row(cx, tr, "—".into(), pal.dim, &pal),
    };
    conf_body = conf_body
        .child(fw_row(Tr::SecFwUfw, d.fw.ufw))
        .child(fw_row(Tr::SecFwFirewalld, d.fw.firewalld))
        .child(match d.fw.nft_rules {
            Some(n) => sec_row(
                cx,
                Tr::SecFwNft,
                n.to_string(),
                if n > 0 { pal.ok } else { pal.dim },
                &pal,
            ),
            None => sec_row(cx, Tr::SecFwNft, "—".into(), pal.dim, &pal),
        });

    div()
        .id("sec-sections")
        .w(px(content_w))
        .py_1()
        .pl_1()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            Panel::new()
                .size(PanelSize::Sm)
                .icon(icons::asset_path(icons::SHIELD))
                .title(i18n::t(cx, Tr::SecSecOverview))
                .body(overview_body)
                .theme(kit),
        )
        .child(
            Panel::new()
                .size(PanelSize::Sm)
                .icon(icons::asset_path(icons::LOCK))
                .title(i18n::t(cx, Tr::SecSecF2b))
                .body(f2b_body)
                .theme(kit),
        )
        .child(
            Panel::new()
                .size(PanelSize::Sm)
                .icon(icons::asset_path(icons::ACTIVITY))
                .title(i18n::t(cx, Tr::SecSecRisk))
                .body(risk_body)
                .theme(kit),
        )
        .child(
            Panel::new()
                .size(PanelSize::Sm)
                .icon(icons::asset_path(icons::KEY))
                .title(i18n::t(cx, Tr::SecSecConf))
                .body(conf_body)
                .theme(kit),
        )
        .into_any_element()
}

/// `Some("yes")/Some("no")` → （文案, 颜色）；good_when_yes=true 时 yes 为正向
/// （公钥认证），否则 yes 为负向（密码认证）。
fn on_off(cx: &App, v: Option<&str>, good_when_yes: bool, pal: &PalFx) -> (String, u32) {
    match v {
        Some("yes") => {
            let c = if good_when_yes { pal.ok } else { pal.error };
            (i18n::t(cx, Tr::SecOn).to_string(), c)
        }
        Some("no") => {
            let c = if good_when_yes { pal.error } else { pal.ok };
            (i18n::t(cx, Tr::SecOff).to_string(), c)
        }
        _ => ("—".into(), pal.dim),
    }
}

/// jail 迷你表：表头 + 每行（名 | 累计失败 | 累计封禁 | 当前封禁）。
fn jail_table(jails: &[F2bJail], loc: Locale, pal: &PalFx) -> gpui::Div {
    if jails.is_empty() {
        return div();
    }
    let col = |w: f32| {
        div()
            .w(px(w))
            .flex_none()
            .flex()
            .justify_end()
            .text_size(px(9.5))
            .text_color(rgb(pal.dim))
    };
    let mut body = div().flex().flex_col().gap_1();
    body = body.child(
        div()
            .flex()
            .items_center()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(9.5))
                    .text_color(rgb(pal.dim))
                    .child(i18n::tl(loc, Tr::SecF2bJail)),
            )
            .child(col(56.).child(i18n::tl(loc, Tr::SecF2bFailed)))
            .child(col(56.).child(i18n::tl(loc, Tr::SecF2bBanned)))
            .child(col(44.).child(i18n::tl(loc, Tr::SecF2bCur))),
    );
    for j in jails {
        body = body.child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(10.5))
                        .text_color(rgb(pal.muted))
                        .child(j.name.clone()),
                )
                .child(
                    col(56.)
                        .text_size(px(10.5))
                        .text_color(rgb(pal.dim))
                        .child(fmt_count(loc, j.total_failed)),
                )
                .child(
                    col(56.)
                        .text_size(px(10.5))
                        .text_color(rgb(pal.dim))
                        .child(fmt_count(loc, j.total_banned)),
                )
                .child(
                    col(44.)
                        .text_size(px(10.5))
                        .text_color(rgb(if j.cur_banned > 0 { pal.accent } else { pal.dim }))
                        .child(j.cur_banned.to_string()),
                ),
        );
    }
    body
}

/// 三窗口统计小表：今日 / 昨日 / 近7天 ×（失败 | 封禁）。
fn win_table(w: Option<WinStats>, loc: Locale, pal: &PalFx) -> Option<gpui::Div> {
    let w = w?;
    let col = |wpx: f32| {
        div()
            .w(px(wpx))
            .flex_none()
            .flex()
            .justify_end()
            .text_size(px(9.5))
            .text_color(rgb(pal.dim))
    };
    let row = |label: &str, (f, b): (u64, u64)| {
        div()
            .flex()
            .items_center()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(10.5))
                    .text_color(rgb(pal.muted))
                    .child(label.to_string()),
            )
            .child(
                col(56.)
                    .text_size(px(10.5))
                    .text_color(rgb(pal.dim))
                    .child(fmt_count(loc, f)),
            )
            .child(
                col(56.)
                    .text_size(px(10.5))
                    .text_color(rgb(pal.dim))
                    .child(fmt_count(loc, b)),
            )
    };
    let mut body = div().flex().flex_col().gap_1();
    body = body
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(div().flex_1().min_w_0())
                .child(col(56.).child(i18n::tl(loc, Tr::SecWinFail)))
                .child(col(56.).child(i18n::tl(loc, Tr::SecWinBan))),
        )
        .child(row(i18n::tl(loc, Tr::SecWinToday), w.today))
        .child(row(i18n::tl(loc, Tr::SecWinYesterday), w.yest))
        .child(row(i18n::tl(loc, Tr::SecWin7d), w.d7));
    Some(body)
}

/// Top 攻击来源行：IP（+ISO 国码，离线地理库命中时）+ 占用条 + 次数。
fn attacker_rows(
    tops: &[(String, u64)],
    inner: f32,
    loc: Locale,
    pal: &PalFx,
) -> Vec<AnyElement> {
    let max = tops.first().map(|(_, n)| *n).unwrap_or(1).max(1) as f32;
    tops.iter()
        .take(5)
        .map(|(ip, n)| {
            let bar_w = (inner - 108. - 48. - 16.).max(40.);
            let ip_text = match crate::geoip::lookup(ip, loc) {
                Some(h) => format!("{ip} · {}", h.iso),
                None => ip.clone(),
            };
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .w(px(108.))
                        .flex_none()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(10.))
                        .text_color(rgb(pal.muted))
                        .child(ip_text),
                )
                .child(
                    div()
                        .w(px(bar_w))
                        .h(px(5.))
                        .flex_none()
                        .rounded_full()
                        .bg(rgb(pal.border))
                        .overflow_hidden()
                        .child(
                            div()
                                .h_full()
                                .w(px((*n as f32 / max).clamp(0., 1.) * bar_w))
                                .rounded_full()
                                .bg(rgb(pal.error)),
                        ),
                )
                .child(
                    div()
                        .w(px(48.))
                        .flex_none()
                        .flex()
                        .justify_end()
                        .text_size(px(10.))
                        .text_color(rgb(pal.dim))
                        .child(fmt_count(loc, *n)),
                )
                .into_any_element()
        })
        .collect()
}

/// 最新明细列表：固定视口虚拟滚动（复用 ui-kit ScrollArea 虚拟模式，
/// procs 同款链路：滚轮→on_scroll_delta、拖拽→on_goto、宿主自管偏移）。
/// 每条两行：L1 状态点+IP+时间；L2 地理+用户+端口+状态。
/// 明细列规格常量：表头与数据行由同一组宽度生成 → 跨行严格对齐。
/// usable = inner − 14：右侧预留给内层滚动条 overlay（scroll_area 的 thumb
/// 绝对定位不占布局位，行宽不预留会压住末列文字）。
const D_LEAD: f32 = 14.;
const D_TIME: f32 = 64.;
const D_USER: f32 = 56.;
const D_PORT: f32 = 34.;
const D_STATUS: f32 = 30.;
const D_GAP: f32 = 8.;
// 列头顺序：L1「IP · 地区」；L2「用户 端口 状态 时间」（时间在状态之后）。

/// 最新明细列表：固定视口虚拟滚动（ui-kit ScrollArea 虚拟模式，procs 同款
/// 链路）。列头两行网格与数据行同构（L1：IP/时间；L2：地区/用户/端口/状态）。
/// 最新明细列表：**真实滚动模式**（≤50 条无需虚拟化；gpui 原生嵌套滚动，
/// 鼠标焦点处内层先滚、到边才传外层——虚拟模式的滚轮回调链与外层原生
/// 滚动派发次序不合，曾出现「外层滚完才动内层」）。行宽 usable = inner−14
/// 预留滚动条 overlay 槽。
fn detail_list(
    rows: &[&AuthEvent],
    scroll: Entity<ui_kit::pro::scroll_area::ScrollAreaState>,
    inner: f32,
    pal: &PalFx,
    cx: &App,
) -> AnyElement {
    let usable = (inner - 14.).max(120.);
    // 右对齐固定列（表头与行共用同一宽度常量）。
    let dim_text = |el: gpui::Div| el.text_size(px(9.5)).text_color(rgb(pal.dim));
    let hcol = |w: f32, text: &str| {
        dim_text(
            div()
                .w(px(w))
                .flex_none()
                .flex()
                .justify_end()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis(),
        )
        .child(text.to_string())
    };
    // 列头两行：与数据行 L1/L2 完全同构（左缩进 14 + flex + 同宽右列）。
    // L1 仅「IP · 地区」；L2 = 用户/端口/状态/时间（时间在状态之后）。
    let head = div()
        .w(px(usable))
        .flex()
        .flex_col()
        .gap(px(1.))
        .child(
            div()
                .flex()
                .items_center()
                .pl(px(D_LEAD))
                .child(
                    dim_text(div().flex_1().min_w_0())
                        .child(i18n::t(cx, Tr::SecDColGeo).to_string()),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(D_GAP))
                .pl(px(D_LEAD))
                .child(dim_text(div().flex_1().min_w_0()))
                .child(hcol(D_USER, i18n::t(cx, Tr::SecDColUser)))
                .child(hcol(D_PORT, i18n::t(cx, Tr::SecDColPort)))
                .child(hcol(D_STATUS, i18n::t(cx, Tr::SecDColStatus)))
                .child(hcol(D_TIME, i18n::t(cx, Tr::SecDColTime))),
        );
    let body = div()
        .id("sec-detail-rows")
        .w(px(usable))
        .flex()
        .flex_col()
        .children(rows.iter().map(|e| detail_row(e, pal, cx)));
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(head)
        // 固定视口高：真实滚动模式 root size_full 需外层给定高度。
        .child(
            div()
                .h(px(DETAIL_VP_H))
                .child(
                    ScrollArea::new(scroll, body)
                        // 嵌套滚动捕获：鼠标在明细区滚动优先滚明细（到边
                        // 才放行外层面板）。
                        .capture_wheel()
                        .theme(pal.kit()),
                ),
        )
        .into_any_element()
}

/// 明细行（两行结构，列宽取 D_* 常量与列头对齐）：
/// L1 [状态点 6 + gap 8 = LEAD][IP flex]；
/// L2 [缩进 LEAD][国家·城市 flex][用户 D_USER][端口 D_PORT][状态 D_STATUS]
/// [时间 D_TIME]（时间在状态之后，与列头一致）。
fn detail_row(e: &AuthEvent, pal: &PalFx, cx: &App) -> AnyElement {
    let (dot, st_color, st_text) = if e.ok {
        (pal.ok, pal.ok, i18n::t(cx, Tr::SecDOk))
    } else {
        (pal.error, pal.error, i18n::t(cx, Tr::SecDFail))
    };
    let geo = geo_text(&e.ip, i18n::current(cx));
    div()
        .flex_none()
        .w_full()
        .h(px(DETAIL_ROW_H))
        .flex()
        .flex_col()
        .justify_center()
        .gap(px(1.))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(D_GAP))
                .child(div().size(px(6.)).flex_none().rounded_full().bg(rgb(dot)))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(10.))
                        .text_color(rgb(pal.muted))
                        .child(e.ip.clone()),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(D_GAP))
                .pl(px(D_LEAD))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(9.5))
                        .text_color(rgb(pal.dim))
                        .child(if geo.is_empty() { "—".to_string() } else { geo }),
                )
                .child(
                    div()
                        .w(px(D_USER))
                        .flex_none()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .flex()
                        .justify_end()
                        .text_size(px(9.5))
                        .text_color(rgb(pal.dim))
                        .child(e.user.clone()),
                )
                .child(
                    div()
                        .w(px(D_PORT))
                        .flex_none()
                        .flex()
                        .justify_end()
                        .text_size(px(9.5))
                        .text_color(rgb(pal.dim))
                        .child(e.port.map(|p| p.to_string()).unwrap_or_else(|| "—".into())),
                )
                .child(
                    div()
                        .w(px(D_STATUS))
                        .flex_none()
                        .flex()
                        .justify_end()
                        .text_size(px(9.5))
                        .text_color(rgb(st_color))
                        .child(st_text),
                )
                .child(
                    div()
                        .w(px(D_TIME))
                        .flex_none()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .flex()
                        .justify_end()
                        .text_size(px(9.5))
                        .text_color(rgb(pal.dim))
                        .child(fmt_when(&e.when)),
                ),
        )
        .into_any_element()
}

/// 左右行（值可着色；sys_row 的本面板版）。
fn sec_row(cx: &App, label: Tr, value: String, value_color: u32, pal: &PalFx) -> gpui::Div {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap_2()
        .child(
            div()
                .flex_none()
                .text_size(px(10.5))
                .text_color(rgb(pal.dim))
                .child(i18n::t(cx, label)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(px(10.5))
                .text_color(rgb(value_color))
                .flex()
                .justify_end()
                .child(value),
        )
}

// ---------- 单元测试（fixture 取自真机 101.37.208.156 抓取输出） ----------

#[cfg(test)]
mod tests {
    use super::*;

    /// 真机 fail2ban-client status sshd 原文（2026-11-04 抓取）。
    const JAIL_SSHD: &str = "Status for the jail: sshd\n|- Filter\n|  |- Currently failed:\t3\n|  |- Total failed:\t2625611\n|  `- File list:\t/var/log/auth.log\n`- Actions\n   |- Currently banned:\t1\n   |- Total banned:\t31467\n   `- Banned IP list:\t193.32.162.20";

    #[test]
    fn parse_full_probe() {
        let out = format!(
            concat!(
                "\n@@sec-id\n0\n",
                "@@sec-lastb\n",
                "root     ssh:notty   193.32.162.20     Tue Nov  4 08:26 - 08:26  (00:00)\n",
                "root     ssh:notty   193.32.162.20     Tue Nov  4 08:25 - 08:25  (00:00)\n",
                "admin    ssh:notty   92.118.39.59      Tue Nov  4 08:24 - 08:24  (00:00)\n",
                "\nbtmp begins Mon Jun 23 08:00:12 2025\n",
                "@@sec-sshd\n",
                "port 2222\nport 2222\npermitrootlogin without-password\npasswordauthentication yes\npubkeyauthentication yes\n",
                "@@sec-keys\n",
                "1\n2026-10-12 03:14:52.123456789 +0800\n",
                "@@sec-f2b\nINSTALLED\n@@jail sshd\n{jail}\n",
                "@@sec-log\n",
                "FILE /var/log/auth.log\n",
                "9187\n",
                "   2346 from 193.32.162.20\n   2345 from 92.118.39.59\n   1286 from 188.166.222.118\n",
                "@@sec-detail-fail\n",
                "2026-11-04T08:20:01.100+08:00 iZ sshd[11]: Failed password for invalid user admin from 193.32.162.20 port 40022 ssh2\n",
                "2026-11-04T08:25:02.200+08:00 iZ sshd[12]: Failed password for root from 92.118.39.59 port 51004 ssh2\n",
                "@@sec-detail-ok\n",
                "2026-11-04T08:30:50.617+08:00 iZ sshd[13]: Accepted publickey for root from 61.130.104.186 port 50438 ssh2: ED25519 SHA256:x\n",
                "@@sec-detail-all\n",
                "2026-11-04T08:20:01.100+08:00 iZ sshd[11]: Failed password for invalid user admin from 193.32.162.20 port 40022 ssh2\n",
                "2026-11-04T08:25:02.200+08:00 iZ sshd[12]: Failed password for root from 92.118.39.59 port 51004 ssh2\n",
                "2026-11-04T08:30:50.617+08:00 iZ sshd[13]: Accepted publickey for root from 61.130.104.186 port 50438 ssh2: ED25519 SHA256:x\n",
                "@@sec-daily\n",
                "TODAY 2026-11-04\n",
                "F 2026-11-04 831\nF 2026-11-03 2622\nF 2026-10-29 3193\nF 2026-10-20 5\nB 2026-11-04 75\nB 2026-11-03 231\n",
                "@@sec-pkg\n",
                "apt-get\n",
                "@@sec-f2bcfg\n",
                "600\n5\nThese IP addresses/networks are ignored:\n`- 127.0.0.0/8\n`- 10.0.0.0/8\n",
                "@@sec-fw\n",
                "UFW Status: inactive\nFWD inactive\nNFT 24\n",
                "@@sec-end\n",
            ),
            jail = JAIL_SSHD,
        );
        let d = parse_probe(&out);
        assert!(d.is_root);
        assert_eq!(d.lastb_count, Some(3));
        assert_eq!(d.lastb_top[0], ("193.32.162.20".to_string(), 2));
        assert_eq!(d.lastb_top[1], ("92.118.39.59".to_string(), 1));
        let sshd = d.sshd.clone().unwrap();
        assert_eq!(sshd.port.as_deref(), Some("2222"));
        assert_eq!(sshd.permit_root.as_deref(), Some("without-password"));
        assert_eq!(sshd.password_auth.as_deref(), Some("yes"));
        assert_eq!(
            d.keys,
            Some((1, "2026-10-12 03:14:52.123456789 +0800".to_string()))
        );
        assert!(d.f2b.installed);
        assert_eq!(d.f2b.jails.len(), 1);
        let j = &d.f2b.jails[0];
        assert_eq!(
            (j.cur_failed, j.total_failed, j.cur_banned, j.total_banned),
            (3, 2625611, 1, 31467)
        );
        assert_eq!(j.banned_ips, vec!["193.32.162.20"]);
        assert_eq!(d.log_src.as_deref(), Some("/var/log/auth.log"));
        assert_eq!(d.failed_in_log, Some(9187));
        assert_eq!(d.log_top[0], ("193.32.162.20".to_string(), 2346));
        // 明细三源独立：全部 3 条（新→旧，Accepted 在前）、失败 2、成功 1。
        assert_eq!(d.details.len(), 3);
        assert_eq!(d.details_fail.len(), 2);
        assert!(d.details_fail.iter().all(|e| !e.ok));
        assert_eq!(d.details_ok.len(), 1);
        assert!(d.details_ok[0].ok);
        assert!(d.details[0].ok);
        assert_eq!(d.details[0].ip, "61.130.104.186");
        assert_eq!(d.details[0].port, Some(50438));
        assert_eq!(d.details[0].user, "root");
        assert!(!d.details[1].ok);
        assert_eq!(d.details[1].user, "root");
        assert_eq!(d.details[2].user, "admin"); // invalid user admin → admin
        assert_eq!(d.details[2].port, Some(40022));
        // 窗口：今日/昨日/近7天（10-20 在窗口外不计）。
        let w = d.window_stats().unwrap();
        assert_eq!(w.today, (831, 75));
        assert_eq!(w.yest, (2622, 231));
        assert_eq!(w.d7, (831 + 2622 + 3193, 75 + 231));
        assert_eq!(d.fw.ufw, Some(false));
        assert_eq!(d.fw.nft_rules, Some(24));
        // 包管理器 + fail2ban 生效配置（ignoreip 剥离列表符号）。
        assert_eq!(d.pkg.as_deref(), Some("apt-get"));
        let cfg = d.f2b_cfg.as_ref().unwrap();
        assert_eq!(cfg.bantime, "600");
        assert_eq!(cfg.maxretry, "5");
        assert_eq!(cfg.ignoreip, "127.0.0.0/8 10.0.0.0/8");
    }

    #[test]
    fn parse_f2b_not_installed_and_journal_fallback() {
        let out = concat!(
            "@@sec-id\n1000\n",
            "@@sec-lastb\n\n",
            "@@sec-sshd\nPort 2222\nPasswordAuthentication no\n",
            "@@sec-keys\n",
            "@@sec-f2b\nNOT_INSTALLED\n",
            "@@sec-log\nFILE journal\n0\n",
            "@@sec-fw\nUFW \nFWD \n",
            "@@sec-end\n",
        );
        let d = parse_probe(out);
        assert!(!d.is_root);
        assert!(!d.f2b.installed);
        assert!(d.f2b.jails.is_empty());
        // 非 root：配置文件显式值（键大小写归一）。
        let sshd = d.sshd.clone().unwrap();
        assert_eq!(sshd.port.as_deref(), Some("2222"));
        assert_eq!(sshd.password_auth.as_deref(), Some("no"));
        assert_eq!(d.log_src.as_deref(), Some("journal"));
        assert_eq!(d.failed_in_log, Some(0));
        assert!(d.log_top.is_empty());
        assert_eq!(d.fw.ufw, None);
        assert_eq!(d.fw.nft_rules, None);
        assert!(d.keys.is_none());
        assert!(d.lastb_count.is_none());
    }

    #[test]
    fn parse_installed_but_dead_f2b() {
        // client 在但服务未跑：INSTALLED 无 jail。
        let out = concat!("@@sec-f2b\nINSTALLED\n@@sec-end\n");
        let d = parse_probe(out);
        assert!(d.f2b.installed);
        assert!(d.f2b.jails.is_empty());
    }

    #[test]
    fn parse_keys_without_mtime() {
        // stat 不可用：仅行数，mtime 空。
        let out = concat!("@@sec-keys\n2\n@@sec-end\n");
        let d = parse_probe(out);
        assert_eq!(d.keys, Some((2, String::new())));
    }

    #[test]
    fn details_from_lastb_when_no_log() {
        // 无日志文件 → 明细由 lastb 前 50 兜底（新→旧、端口未知）。
        let out = concat!(
            "@@sec-lastb\n",
            "root     ssh:notty   1.1.1.1          Tue Nov  4 08:26 - 08:26  (00:00)\n",
            "admin    ssh:notty   2.2.2.2          Tue Nov  4 08:25 - 08:25  (00:00)\n",
            "@@sec-end\n",
        );
        let d = parse_probe(out);
        assert_eq!(d.details.len(), 2);
        assert_eq!(d.details[0].ip, "1.1.1.1");
        assert_eq!(d.details[0].port, None);
        assert!(!d.details[0].ok);
        assert_eq!(d.details[1].user, "admin");
        // lastb 兜底：失败源=同批；成功源空。
        assert_eq!(d.details_fail.len(), 2);
        assert!(d.details_ok.is_empty());
    }

    #[test]
    fn parse_traditional_event_and_daily_key() {
        // 传统时间戳事件行 + 传统日键（无年份，按 TODAY 反推）。
        let out = concat!(
            "@@sec-detail-all\n",
            "Nov  4 08:30:50 iZ sshd[13]: Failed password for root from 1.2.3.4 port 22 ssh2\n",
            "@@sec-daily\n",
            "TODAY 2026-11-04\n",
            "F Nov 3 100\n",
            "F Nov 4 50\n",
            "F Dec 30 7\n",
            "@@sec-end\n",
        );
        let d = parse_probe(out);
        assert_eq!(d.details.len(), 1);
        assert_eq!(d.details[0].when, "Nov 4 08:30:50");
        assert_eq!(fmt_when(&d.details[0].when), "Nov 4 08:30");
        let w = d.window_stats().unwrap();
        assert_eq!(w.today, (50, 0));
        assert_eq!(w.yest, (100, 0));
        // 12-30 晚于今日 → 归 2025 年，不计入 7 天窗口。
        assert_eq!(w.d7, (150, 0));
    }

    #[test]
    fn iso_when_format() {
        assert_eq!(fmt_when("2026-11-04T08:30:50.648171+08:00"), "11-04 08:30");
        assert_eq!(fmt_when("2026-11-04T08:30:50+08:00"), "11-04 08:30");
    }

    #[test]
    fn date_helpers() {
        assert_eq!(date_today_iso().len(), 10);
        let days = iso_days("2026-11-04").unwrap();
        assert_eq!(iso_add_days("2026-11-04", -1).as_deref(), Some("2026-11-03"));
        assert_eq!(iso_add_days("2026-01-01", -1).as_deref(), Some("2025-12-31"));
        assert_eq!(iso_days("2026-11-04").unwrap(), days);
        assert!(iso_days("2026-13-01").is_none());
        assert_eq!(trad_to_iso("Nov 3", "2026-11-04").as_deref(), Some("2026-11-03"));
        assert_eq!(trad_to_iso("Dec 30", "2026-01-02").as_deref(), Some("2025-12-30"));
        assert!(trad_to_iso("Foo 3", "2026-11-04").is_none());
    }

    #[test]
    fn risk_rules() {
        // 恶劣配置：无 f2b + 密码开 + root 可密码登 + 防火墙可见但全关。
        let mut d = SecData::default();
        d.f2b = F2b { installed: false, jails: vec![] };
        d.sshd = Some(SshdConf {
            password_auth: Some("yes".into()),
            permit_root: Some("yes".into()),
            ..Default::default()
        });
        d.fw.ufw = Some(false);
        let r = risks(&d);
        assert!(r.iter().any(|(lv, _, _)| matches!(lv, RiskLevel::Red)));
        assert_eq!(
            r.iter().filter(|(lv, _, _)| matches!(lv, RiskLevel::Yellow)).count(),
            3
        );

        // 健康配置：全绿 + 大失败数 Info。
        let mut d = SecData::default();
        d.f2b = F2b {
            installed: true,
            jails: vec![F2bJail { name: "sshd".into(), ..Default::default() }],
        };
        d.sshd = Some(SshdConf {
            password_auth: Some("no".into()),
            permit_root: Some("prohibit-password".into()),
            pubkey_auth: Some("yes".into()),
            ..Default::default()
        });
        d.fw.ufw = Some(true);
        d.failed_in_log = Some(2_625_611);
        let r = risks(&d);
        assert!(r.iter().any(|(lv, _, _)| matches!(lv, RiskLevel::Green)));
        assert!(r.iter().any(|(lv, _, _)| matches!(lv, RiskLevel::Info)));
        assert!(!r.iter().any(|(lv, _, _)| matches!(lv, RiskLevel::Red | RiskLevel::Yellow)));
    }

    #[test]
    fn fmt_count_locale() {
        assert_eq!(fmt_count(Locale::Zh, 2625611), "262.6万");
        assert_eq!(fmt_count(Locale::Zh, 31467), "3.1万");
        assert_eq!(fmt_count(Locale::Zh, 9999), "9999");
        assert_eq!(fmt_count(Locale::En, 2625611), "2.63M");
        assert_eq!(fmt_count(Locale::En, 31467), "31.5K");
    }
}

