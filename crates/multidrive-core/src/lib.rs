//! Shared types for isolated Android lanes, credential storage and command replay.
mod auth;
mod ledger;
mod viewport;

pub use auth::{AuthStore, Credentials, http_client};
pub use ledger::IdempotencyLedger;
pub use viewport::{ViewportCell, ViewportGeometry, aligned_edge};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{fmt, str::FromStr};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct LaneId {
    serial: String,
    slot: String,
}

impl LaneId {
    pub fn new(serial: impl Into<String>, slot: impl Into<String>) -> Result<Self> {
        let serial = serial.into();
        let slot = slot.into();
        ensure!(
            !serial.is_empty()
                && serial
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".:_-[]%".contains(&b)),
            "invalid ADB serial"
        );
        let n = slot
            .strip_prefix("display")
            .or_else(|| slot.strip_prefix("vd"))
            .context("expected vdN or displayN")?;
        ensure!(
            n.parse::<u32>()?.to_string() == n,
            "expected canonical slot index"
        );
        Ok(Self { serial, slot })
    }
    pub fn serial(&self) -> &str {
        &self.serial
    }
    pub fn slot(&self) -> &str {
        &self.slot
    }

    /// Physical display selection. Virtual lanes get their display number at boot.
    pub fn display_id(&self) -> Option<u32> {
        self.slot.strip_prefix("display")?.parse().ok()
    }
}

impl fmt::Display for LaneId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}#{}", self.serial, self.slot)
    }
}
impl FromStr for LaneId {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        let (serial, slot) = s.split_once('#').context("expected serial#slot")?;
        Self::new(serial, slot)
    }
}
impl TryFrom<String> for LaneId {
    type Error = anyhow::Error;
    fn try_from(value: String) -> Result<Self> {
        value.parse()
    }
}
impl From<LaneId> for String {
    fn from(id: LaneId) -> String {
        id.to_string()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VirtualDisplaySpec {
    pub width: Option<u16>,
    pub height: Option<u16>,
    pub dpi: Option<u16>,
    pub destroy_content: bool,
    pub system_decorations: bool,
    pub ime_policy: String,
    pub initial_app: Option<String>,
}

impl Default for VirtualDisplaySpec {
    fn default() -> Self {
        Self {
            width: None,
            height: None,
            dpi: None,
            destroy_content: true,
            system_decorations: false,
            ime_policy: "local".into(),
            initial_app: None,
        }
    }
}
impl VirtualDisplaySpec {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            matches!(
                (self.width, self.height, self.dpi),
                (None, None, None) | (Some(1..), Some(1..), None | Some(1..))
            ),
            "expected positive width and height with optional positive dpi"
        );
        ensure!(
            matches!(self.ime_policy.as_str(), "local" | "fallback" | "hide"),
            "unknown IME policy"
        );
        if let Some(app) = &self.initial_app {
            AppCatalog::resolve(app, None)?;
        }
        Ok(())
    }
}
impl FromStr for VirtualDisplaySpec {
    type Err = anyhow::Error;
    fn from_str(input: &str) -> Result<Self> {
        if matches!(input, "" | "default" | "new_display") {
            return Ok(Self::default());
        }
        let (size, dpi) = match input.split_once('/') {
            Some((size, dpi)) => (size, Some(dpi.parse()?)),
            None => (input, None),
        };
        let (w, h) = size
            .split_once('x')
            .context("expected WIDTHxHEIGHT[/DPI]")?;
        let spec = Self {
            width: Some(w.parse()?),
            height: Some(h.parse()?),
            dpi,
            ..Self::default()
        };
        spec.validate()?;
        Ok(spec)
    }
}
impl fmt::Display for VirtualDisplaySpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let (Some(w), Some(h)) = (self.width, self.height) {
            write!(f, "{w}x{h}")?;
            if let Some(dpi) = self.dpi {
                write!(f, "/{dpi}")?
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledApp {
    pub package: String,
    pub slug: String,
    pub label_zh: String,
    pub label_en: String,
    pub category: String,
    #[serde(default)]
    pub devices: Vec<String>,
}

struct KnownApp {
    slug: &'static str,
    package: &'static str,
    zh: &'static str,
    en: &'static str,
    category: &'static str,
    aliases: &'static [&'static str],
}

const KNOWN_APPS: &[KnownApp] = &[
    KnownApp {
        slug: "xiaohongshu",
        package: "com.xingin.xhs",
        zh: "小红书",
        en: "Xiaohongshu",
        category: "social",
        aliases: &["xhs", "rednote"],
    },
    KnownApp {
        slug: "douyin",
        package: "com.ss.android.ugc.aweme",
        zh: "抖音",
        en: "Douyin",
        category: "video",
        aliases: &["tiktok"],
    },
    KnownApp {
        slug: "bilibili",
        package: "tv.danmaku.bili",
        zh: "哔哩哔哩",
        en: "Bilibili",
        category: "video",
        aliases: &["b站", "bili"],
    },
    KnownApp {
        slug: "wechat",
        package: "com.tencent.mm",
        zh: "微信",
        en: "WeChat",
        category: "messaging",
        aliases: &["weixin"],
    },
    KnownApp {
        slug: "wecom",
        package: "com.tencent.wework",
        zh: "企业微信",
        en: "WeCom",
        category: "work",
        aliases: &["wework", "企微"],
    },
    KnownApp {
        slug: "feishu",
        package: "com.ss.android.lark",
        zh: "飞书",
        en: "Feishu",
        category: "work",
        aliases: &["lark"],
    },
    KnownApp {
        slug: "dingtalk",
        package: "com.alibaba.android.rimet",
        zh: "钉钉",
        en: "DingTalk",
        category: "work",
        aliases: &[],
    },
    KnownApp {
        slug: "alipay",
        package: "com.eg.android.AlipayGphone",
        zh: "支付宝",
        en: "Alipay",
        category: "finance",
        aliases: &[],
    },
    KnownApp {
        slug: "taobao",
        package: "com.taobao.taobao",
        zh: "淘宝",
        en: "Taobao",
        category: "shopping",
        aliases: &[],
    },
    KnownApp {
        slug: "xianyu",
        package: "com.taobao.idlefish",
        zh: "闲鱼",
        en: "Xianyu",
        category: "shopping",
        aliases: &["idlefish", "goofish"],
    },
    KnownApp {
        slug: "jd",
        package: "com.jingdong.app.mall",
        zh: "京东",
        en: "JD",
        category: "shopping",
        aliases: &["jingdong"],
    },
    KnownApp {
        slug: "pinduoduo",
        package: "com.xunmeng.pinduoduo",
        zh: "拼多多",
        en: "Pinduoduo",
        category: "shopping",
        aliases: &["pdd"],
    },
    KnownApp {
        slug: "dewu",
        package: "com.shizhuang.duapp",
        zh: "得物",
        en: "Dewu",
        category: "shopping",
        aliases: &["poizon"],
    },
    KnownApp {
        slug: "hema",
        package: "com.wudaokou.hippo",
        zh: "盒马",
        en: "Freshippo",
        category: "shopping",
        aliases: &["freshippo", "盒马鲜生"],
    },
    KnownApp {
        slug: "samsclub",
        package: "cn.samsclub.app",
        zh: "山姆会员商店",
        en: "Sam's Club",
        category: "shopping",
        aliases: &["山姆", "sams"],
    },
    KnownApp {
        slug: "meituan",
        package: "com.sankuai.meituan",
        zh: "美团",
        en: "Meituan",
        category: "local",
        aliases: &[],
    },
    KnownApp {
        slug: "dianping",
        package: "com.dianping.v1",
        zh: "大众点评",
        en: "Dianping",
        category: "local",
        aliases: &["点评"],
    },
    KnownApp {
        slug: "eleme",
        package: "me.ele",
        zh: "饿了么",
        en: "Ele.me",
        category: "local",
        aliases: &[],
    },
    KnownApp {
        slug: "amap",
        package: "com.autonavi.minimap",
        zh: "高德地图",
        en: "Amap",
        category: "travel",
        aliases: &["高德", "gaode"],
    },
    KnownApp {
        slug: "baidumap",
        package: "com.baidu.BaiduMap",
        zh: "百度地图",
        en: "Baidu Maps",
        category: "travel",
        aliases: &[],
    },
    KnownApp {
        slug: "didi",
        package: "com.sdu.didi.psnger",
        zh: "滴滴出行",
        en: "DiDi",
        category: "travel",
        aliases: &["滴滴"],
    },
    KnownApp {
        slug: "ctrip",
        package: "ctrip.android.view",
        zh: "携程旅行",
        en: "Trip.com",
        category: "travel",
        aliases: &["携程", "trip"],
    },
    KnownApp {
        slug: "qunar",
        package: "com.Qunar",
        zh: "去哪儿旅行",
        en: "Qunar",
        category: "travel",
        aliases: &["去哪儿"],
    },
    KnownApp {
        slug: "fliggy",
        package: "com.taobao.trip",
        zh: "飞猪旅行",
        en: "Fliggy",
        category: "travel",
        aliases: &["飞猪"],
    },
    KnownApp {
        slug: "railway12306",
        package: "com.MobileTicket",
        zh: "铁路12306",
        en: "Railway 12306",
        category: "travel",
        aliases: &["12306"],
    },
    KnownApp {
        slug: "umetrip",
        package: "com.umetrip.android.msky.app",
        zh: "航旅纵横",
        en: "Umetrip",
        category: "travel",
        aliases: &[],
    },
    KnownApp {
        slug: "weibo",
        package: "com.sina.weibo",
        zh: "微博",
        en: "Weibo",
        category: "social",
        aliases: &[],
    },
    KnownApp {
        slug: "zhihu",
        package: "com.zhihu.android",
        zh: "知乎",
        en: "Zhihu",
        category: "social",
        aliases: &[],
    },
    KnownApp {
        slug: "douban",
        package: "com.douban.frodo",
        zh: "豆瓣",
        en: "Douban",
        category: "social",
        aliases: &[],
    },
    KnownApp {
        slug: "qq",
        package: "com.tencent.mobileqq",
        zh: "QQ",
        en: "QQ",
        category: "messaging",
        aliases: &[],
    },
    KnownApp {
        slug: "bosszhipin",
        package: "com.hpbr.bosszhipin",
        zh: "BOSS直聘",
        en: "BOSS Zhipin",
        category: "career",
        aliases: &["boss"],
    },
    KnownApp {
        slug: "neteasemusic",
        package: "com.netease.cloudmusic",
        zh: "网易云音乐",
        en: "NetEase Cloud Music",
        category: "media",
        aliases: &["网易云"],
    },
    KnownApp {
        slug: "qqmusic",
        package: "com.tencent.qqmusic",
        zh: "QQ音乐",
        en: "QQ Music",
        category: "media",
        aliases: &[],
    },
    KnownApp {
        slug: "xiaoyuzhou",
        package: "app.podcast.cosmos",
        zh: "小宇宙",
        en: "Xiaoyuzhou",
        category: "media",
        aliases: &[],
    },
    KnownApp {
        slug: "keep",
        package: "com.gotokeep.keep",
        zh: "Keep",
        en: "Keep",
        category: "lifestyle",
        aliases: &[],
    },
    KnownApp {
        slug: "telegram",
        package: "org.telegram.messenger",
        zh: "Telegram",
        en: "Telegram",
        category: "messaging",
        aliases: &["tg"],
    },
    KnownApp {
        slug: "x",
        package: "com.twitter.android",
        zh: "X",
        en: "X",
        category: "social",
        aliases: &["twitter"],
    },
    KnownApp {
        slug: "youtube",
        package: "com.google.android.youtube",
        zh: "YouTube",
        en: "YouTube",
        category: "video",
        aliases: &[],
    },
    KnownApp {
        slug: "gmail",
        package: "com.google.android.gm",
        zh: "Gmail",
        en: "Gmail",
        category: "work",
        aliases: &[],
    },
    KnownApp {
        slug: "notion",
        package: "notion.id",
        zh: "Notion",
        en: "Notion",
        category: "work",
        aliases: &[],
    },
    KnownApp {
        slug: "slack",
        package: "com.Slack",
        zh: "Slack",
        en: "Slack",
        category: "work",
        aliases: &[],
    },
    KnownApp {
        slug: "chrome",
        package: "com.android.chrome",
        zh: "浏览器",
        en: "Chrome",
        category: "system",
        aliases: &["browser"],
    },
    KnownApp {
        slug: "settings",
        package: "com.android.settings",
        zh: "设置",
        en: "Settings",
        category: "system",
        aliases: &[],
    },
];

fn fallback_label(package: &str) -> String {
    let seg = package
        .rsplit('.')
        .find(|part| {
            !matches!(
                part.to_ascii_lowercase().as_str(),
                "app" | "android" | "client" | "mobile" | "main" | "ui" | "view"
            )
        })
        .unwrap_or_else(|| package.rsplit('.').next().unwrap_or(package));
    let mut out = String::new();
    for word in seg.split('_').filter(|w| !w.is_empty()) {
        if !out.is_empty() {
            out.push(' ');
        }
        let mut chars = word.chars();
        if let Some(first) = chars.next() {
            out.extend(first.to_uppercase());
            out.push_str(chars.as_str());
        }
    }
    if out.is_empty() {
        package.to_owned()
    } else {
        out
    }
}

pub struct AppCatalog;
impl AppCatalog {
    pub fn validate_package(pkg: &str) -> Result<()> {
        ensure!(
            pkg.contains('.')
                && pkg.split('.').all(|part| {
                    part.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
                        && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                }),
            "invalid Android package"
        );
        ensure!(pkg.len() <= 254, "package exceeds control packet limit");
        Ok(())
    }

    pub fn describe(package: &str, device_label: Option<&str>) -> InstalledApp {
        let pkg = package.trim().strip_prefix('+').unwrap_or(package.trim());
        let custom = device_label
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.chars().any(char::is_control));
        if let Some(known) = KNOWN_APPS
            .iter()
            .find(|k| k.package.eq_ignore_ascii_case(pkg))
        {
            return InstalledApp {
                package: known.package.into(),
                slug: known.slug.into(),
                label_zh: custom.unwrap_or(known.zh).into(),
                label_en: known.en.into(),
                category: known.category.into(),
                devices: Vec::new(),
            };
        }
        let label = custom
            .map(str::to_owned)
            .unwrap_or_else(|| fallback_label(pkg));
        InstalledApp {
            package: pkg.into(),
            slug: pkg.to_ascii_lowercase(),
            label_zh: label.clone(),
            label_en: label,
            category: "app".into(),
            devices: Vec::new(),
        }
    }

    /// Resolve a human alias or keep a case-sensitive Android package intact.
    pub fn resolve(name: &str, brand: Option<&str>) -> Result<String> {
        Self::resolve_installed(name, brand, &[])
    }

    /// Resolve against discovered apps installed on connected phones first, then known aliases or raw packages.
    pub fn resolve_installed(
        name: &str,
        brand: Option<&str>,
        installed: &[InstalledApp],
    ) -> Result<String> {
        let name = name.trim();
        let restart = name.starts_with('+');
        let raw = name.strip_prefix('+').unwrap_or(name).trim();
        ensure!(
            !raw.is_empty() && !raw.starts_with('+'),
            "invalid Android package"
        );
        let lower = raw.to_lowercase();
        let pkg = if let Some(found) = installed.iter().find(|app| {
            app.package.eq_ignore_ascii_case(raw)
                || app.slug.eq_ignore_ascii_case(raw)
                || app.label_zh.to_lowercase() == lower
                || app.label_en.to_lowercase() == lower
        }) {
            found.package.as_str()
        } else if matches!(lower.as_str(), "camera" | "相机") {
            let brand = brand.unwrap_or_default().to_ascii_lowercase();
            if brand.contains("samsung") {
                "com.sec.android.app.camera"
            } else if brand.contains("google") || brand.contains("pixel") {
                "com.google.android.GoogleCamera"
            } else if brand.contains("huawei") {
                "com.huawei.camera"
            } else if brand.contains("honor") {
                "com.hihonor.camera"
            } else if brand.contains("oppo")
                || brand.contains("oneplus")
                || brand.contains("realme")
            {
                "com.oplus.camera"
            } else if brand.contains("xiaomi") || brand.contains("redmi") || brand.contains("vivo")
            {
                "com.android.camera"
            } else {
                "com.android.camera2"
            }
        } else if let Some(known) = KNOWN_APPS.iter().find(|k| {
            k.slug.eq_ignore_ascii_case(raw)
                || k.zh.to_lowercase() == lower
                || k.en.to_lowercase() == lower
                || k.aliases.iter().any(|a| a.to_lowercase() == lower)
        }) {
            known.package
        } else {
            raw
        };
        Self::validate_package(pkg)?;
        ensure!(
            pkg.len() + usize::from(restart) <= 255,
            "package exceeds control packet limit"
        );
        Ok(if restart {
            format!("+{pkg}")
        } else {
            pkg.into()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn slots_are_canonical() {
        for name in [
            "R5CT1234#vd0",
            "127.0.0.1:16384#vd2",
            "emulator-5554#display0",
        ] {
            let id: LaneId = name.parse().unwrap();
            assert_eq!(id.to_string(), name);
            assert_eq!(serde_json::to_value(&id).unwrap(), name);
            assert_eq!(id.display_id().is_some(), name.contains("display"));
        }
        for bad in [
            "#vd0",
            "phone#vd01",
            "phone#vd",
            "phone#vd0#display0",
            "phone#vd1;echo",
            "foo#xyz",
        ] {
            assert!(bad.parse::<LaneId>().is_err());
        }
    }
    #[test]
    fn dimensions() {
        for s in ["", "720x1280", "1080x2400/420"] {
            assert_eq!(s.parse::<VirtualDisplaySpec>().unwrap().to_string(), s);
        }
        for bad in ["0x5", "1x0", "/0", "5x5/0", "650000x2", "5x5/1/2"] {
            assert!(bad.parse::<VirtualDisplaySpec>().is_err());
        }
    }
    #[test]
    fn aliases() {
        for (en, cn) in [
            ("WeChat", "微信"),
            ("alipay", "支付宝"),
            ("taobao", "淘宝"),
            ("jd", "京东"),
            ("pinduoduo", "拼多多"),
            ("meituan", "美团"),
            ("xiaohongshu", "小红书"),
            ("douyin", "抖音"),
            ("bilibili", "B站"),
            ("amap", "高德"),
            ("weibo", "微博"),
            ("chrome", "浏览器"),
            ("settings", "设置"),
            ("camera", "相机"),
        ] {
            let package = AppCatalog::resolve(en, None).unwrap();
            assert_eq!(
                AppCatalog::resolve(&format!("+{cn}"), None).unwrap(),
                format!("+{package}")
            );
            assert_eq!(AppCatalog::resolve(&package, None).unwrap(), package);
        }
        assert_eq!(
            AppCatalog::resolve("camera", Some("Samsung")).unwrap(),
            "com.sec.android.app.camera"
        );
        let custom = AppCatalog::describe("com.acme.member_club", Some("私享会员社"));
        assert_eq!(custom.label_zh, "私享会员社");
        assert_eq!(
            AppCatalog::resolve_installed("私享会员社", None, std::slice::from_ref(&custom))
                .unwrap(),
            "com.acme.member_club"
        );
        let derived = AppCatalog::describe("org.vendor.smart_ledger.app", None);
        assert_eq!(derived.label_en, "Smart Ledger");
        assert!(AppCatalog::resolve("++settings", None).is_err());
        assert!(AppCatalog::resolve(&"a".repeat(256), None).is_err());
    }
}
