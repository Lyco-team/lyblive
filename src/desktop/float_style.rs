//! 桌面悬浮弹幕的观感：字号、字体、颜色、描边、模式、位置。
//!
//! 为什么把样式放在桌面进程而不是 lilyco 后端：字号/字体/颜色只是「这台机器这块屏」
//! 的呈现偏好，跟房间、账号无关；做成后端命令会让 schema、MCP 工具表、策略白名单
//! 一起膨胀，收益却只有桌面层的绘制线程用得上。
//!
//! 数据流：托盘菜单（或手改文件）写 `~/​.config/lyblive/float-style.json`，
//! 绘制线程每 0.5 秒看一次 mtime，一变就重读 → 改完立刻生效，不用重启浮层。
use std::fs;
use std::path::PathBuf;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

/// 字号下限/上限：再小看不清，再大一行放不下几个字。
pub const FONT_MIN: i32 = 18;
/// 水平偏移的绝对值上限（逻辑像素）
pub const OFFSET_LIMIT: i32 = 3840;
pub const FONT_MAX: i32 = 72;

pub const MODE_LYRICS: &str = "lyrics";
pub const MODE_SCROLL: &str = "scroll";

/// 字体预设 `(id, 中文名, pango family)`；family 为空表示用系统默认。
///
/// 学 lyco_music 的做法：只给预设栈，不让用户填任意字体名——填错时字体替换是静默的，
/// 用户只会觉得「设置没生效」，比不给设置更糟。
pub const FONT_PRESETS: &[(&str, &str, &str)] = &[
    ("default", "默认", ""),
    ("hei", "黑体", "Noto Sans CJK SC"),
    ("yuan", "圆体", "HYZhongYuanB5"),
    ("song", "宋体", "Noto Serif CJK SC"),
    ("mono", "等宽", "Noto Sans Mono CJK SC"),
    ("black", "粗黑", "Noto Sans CJK SC Black"),
];

/// 配色预设 `(色值, 名称)`，前 8 个与 lyco_music 桌面歌词同一套盘。
pub const COLOR_PRESETS: &[(&str, &str)] = &[
    ("#ffffff", "白"),
    ("#ffec90", "米黄"),
    ("#90ffce", "薄荷"),
    ("#20ff84", "绿"),
    ("#39cbff", "天蓝"),
    ("#d939ff", "紫"),
    ("#ff3947", "红"),
    ("#ffb347", "橙"),
];

/// 字号档位 `(像素, 名称)`，托盘里直接点。
pub const SIZE_PRESETS: &[(i32, &str)] = &[
    (24, "小"),
    (30, "中"),
    (36, "大"),
    (44, "特大"),
    (56, "巨型"),
];

/// 描边档位 `(粗细, 名称)`，0 = 只留阴影。
pub const STROKE_PRESETS: &[(i32, &str)] = &[(0, "无"), (1, "细"), (2, "中"), (3, "粗")];

/// 纵向位置档位 `(百分比, 名称)`。
pub const POSITION_PRESETS: &[(f64, &str)] = &[
    (10.0, "顶部"),
    (30.0, "中上"),
    (42.0, "中间"),
    (60.0, "中下"),
    (80.0, "底部"),
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct FloatStyle {
    /// `lyrics` 像桌面歌词那样居中停留；`scroll` 从右往左跑马灯。
    pub mode: String,
    pub font_size: i32,
    /// [`FONT_PRESETS`] 里的 id
    pub font: String,
    /// 正文颜色 `#rrggbb`
    pub color: String,
    /// 用户名颜色 `#rrggbb`
    pub user_color: String,
    /// 描边档位 0..=3
    pub stroke: i32,
    /// 整体不透明度
    pub opacity: f64,
    /// 跑马灯轨道数
    pub lanes: usize,
    /// 跑马灯速度（每帧 16ms 移动的逻辑像素）
    pub speed: f64,
    /// 纵向位置：占屏高百分比
    pub top_percent: f64,
    /// 歌词模式同时显示几条
    pub lines: usize,
    /// 歌词模式每条停留多久（毫秒）
    pub hold_ms: i64,
    /// 锁定 = 鼠标穿透（默认）。解锁后浮层接管那条带子里的鼠标，可以拖着挪位置。
    pub locked: bool,
    /// 水平偏移（逻辑像素）：拖动时改它，文字以屏宽中心 + 偏移为居中点
    pub offset_x: i32,
    /// 是否把「XX 进入直播间」也画上屏。默认关：一场直播进场能到几百条，
    /// 弹幕只有十几条，混在一起等于把真正的弹幕挤掉。
    pub show_enter: bool,
    /// 成员窗的数据来源：true = 只显示高能榜在线观众（B 站 wss 唯一能拿到的
    /// 「当前在线」近似源）；false = 显示进过房间的历史成员。默认 false。
    pub show_online_only: bool,
    /// 是否显示浮层顶部「在线人数 + 成员头像」一行（托盘可开关，默认关）
    pub show_members: bool,
    /// 在线成员面板左上角位置（逻辑像素），拖动时改它
    pub members_x: i32,
    pub members_y: i32,
    /// 在线成员面板是否锁定：锁定时鼠标穿透、不可拖；解锁后才能拖动定位
    pub members_locked: bool,
}

impl Default for FloatStyle {
    fn default() -> Self {
        Self {
            mode: MODE_LYRICS.into(),
            font_size: 36,
            font: "default".into(),
            color: "#ffffff".into(),
            user_color: "#39cbff".into(),
            stroke: 2,
            opacity: 0.95,
            lanes: 3,
            speed: 3.2,
            top_percent: 42.0,
            lines: 2,
            hold_ms: 6000,
            locked: true,
            offset_x: 0,
            show_enter: false,
            show_online_only: false,
            show_members: false,
            members_x: 24,
            members_y: 96,
            members_locked: true,
        }
    }
}

impl FloatStyle {
    pub fn path() -> PathBuf {
        crate::settings::config_dir().join("float-style.json")
    }

    /// 读文件；文件不存在/损坏/字段越界都退回默认值，绝不因为一个样式文件让浮层起不来。
    pub fn load() -> Self {
        let mut style = fs::read_to_string(Self::path())
            .ok()
            .and_then(|text| serde_json::from_str::<Self>(&text).ok())
            .unwrap_or_default();
        style.normalize();
        style
    }

    pub fn save(&self) -> std::io::Result<()> {
        let mut style = self.clone();
        style.normalize();
        let path = Self::path();
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let text = serde_json::to_string_pretty(&style)
            .map_err(|err| std::io::Error::other(err.to_string()))?;
        fs::write(path, text + "\n")
    }

    pub fn mtime() -> Option<SystemTime> {
        fs::metadata(Self::path())
            .and_then(|meta| meta.modified())
            .ok()
    }

    /// 把外部（手改 JSON / 旧版本字段）来的值夹进合法区间。
    pub fn normalize(&mut self) {
        if self.mode != MODE_LYRICS && self.mode != MODE_SCROLL {
            self.mode = MODE_LYRICS.into();
        }
        self.font_size = self.font_size.clamp(FONT_MIN, FONT_MAX);
        if family_of(&self.font).is_none() {
            self.font = "default".into();
        }
        if parse_hex(&self.color).is_none() {
            self.color = "#ffffff".into();
        }
        if parse_hex(&self.user_color).is_none() {
            self.user_color = "#39cbff".into();
        }
        self.stroke = self.stroke.clamp(0, 3);
        self.opacity = clamp_f64(self.opacity, 0.2, 1.0, 0.95);
        self.lanes = self.lanes.clamp(1, 8);
        self.speed = clamp_f64(self.speed, 0.5, 20.0, 3.2);
        // 取到 0.5%：拖动算出来的是一长串小数，写进文件太丑，0.5% 在 900 高的屏上是 4.5px，够细
        self.top_percent = clamp_f64(self.top_percent, 0.0, 95.0, 42.0);
        self.top_percent = (self.top_percent * 2.0).round() / 2.0;
        self.lines = self.lines.clamp(1, 4);
        self.hold_ms = self.hold_ms.clamp(800, 30_000);
        // 8K 屏也够用了：再大就说明是坏数据
        self.offset_x = self.offset_x.clamp(-OFFSET_LIMIT, OFFSET_LIMIT);
        // 成员面板位置：先按屏幕外沿留点余量夹住，实际绘制时再按屏幕尺寸二次夹
        self.members_x = self.members_x.clamp(-200, 8000);
        self.members_y = self.members_y.clamp(-200, 8000);
    }

    pub fn is_lyrics(&self) -> bool {
        self.mode == MODE_LYRICS
    }

    /// 这条事件要不要画上屏。
    ///
    /// 进场事件默认过滤：`recent` 里 50 条可能全是「进入直播间」，弹幕一条没有，
    /// 混着画等于把真正的弹幕挤出轨道。礼物照画（观众看得见的东西）。
    pub fn shows_kind(&self, kind: &str) -> bool {
        match kind {
            "enter" => self.show_enter,
            _ => true,
        }
    }

    /// 当前字体对应的 pango family；默认预设返回 None（用系统默认字体）。
    pub fn family(&self) -> Option<&'static str> {
        match family_of(&self.font) {
            Some("") | None => None,
            Some(family) => Some(family),
        }
    }

    pub fn color_rgb(&self) -> (f64, f64, f64) {
        parse_hex(&self.color).unwrap_or((1.0, 1.0, 1.0))
    }

    pub fn user_color_rgb(&self) -> (f64, f64, f64) {
        parse_hex(&self.user_color).unwrap_or((0.22, 0.8, 1.0))
    }

    /// 一行占多高：字号 * 1.5，给描边和行距留余量。
    pub fn line_height(&self) -> i32 {
        ((self.font_size as f64) * 1.5).round() as i32
    }

    /// 悬浮层表面高度：歌词模式按显示行数算，跑马灯模式按轨道数算；
    /// 打开「在线成员」时额外留一行给头像带。
    pub fn surface_height(&self) -> u32 {
        let rows = if self.is_lyrics() {
            self.lines.max(1)
        } else {
            self.lanes.max(1)
        };
        let base = rows as i32 * self.line_height() + self.line_height() / 2;
        base.max(32) as u32
    }

    /// 界面上显示当前值的短标签，例如「歌词 · 36px · 圆体」。
    pub fn summary(&self) -> String {
        let mode = if self.is_lyrics() {
            "歌词"
        } else {
            "跑马灯"
        };
        format!(
            "{mode} · {}px · {} · 描边{}",
            self.font_size,
            name_of(&self.font),
            self.stroke
        )
    }
}

fn family_of(id: &str) -> Option<&'static str> {
    FONT_PRESETS
        .iter()
        .find(|(key, _, _)| *key == id)
        .map(|(_, _, family)| *family)
}

pub fn name_of(id: &str) -> &'static str {
    FONT_PRESETS
        .iter()
        .find(|(key, _, _)| *key == id)
        .map(|(_, name, _)| *name)
        .unwrap_or("默认")
}

pub fn color_name(hex: &str) -> &'static str {
    COLOR_PRESETS
        .iter()
        .find(|(value, _)| value.eq_ignore_ascii_case(hex))
        .map(|(_, name)| *name)
        .unwrap_or("自定义")
}

fn clamp_f64(value: f64, min: f64, max: f64, fallback: f64) -> f64 {
    if !value.is_finite() {
        return fallback;
    }
    value.clamp(min, max)
}

/// `#rrggbb` → 0..1 的 rgb；`#` 可省（手改 JSON 时常忘），非法值返回 None
/// （调用方决定退回默认色）。
pub fn parse_hex(text: &str) -> Option<(f64, f64, f64)> {
    let trimmed = text.trim();
    let hex = trimmed.strip_prefix('#').unwrap_or(trimmed);
    if hex.len() != 6 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let channel = |range: std::ops::Range<usize>| {
        u8::from_str_radix(&hex[range], 16)
            .ok()
            .map(|v| v as f64 / 255.0)
    };
    Some((channel(0..2)?, channel(2..4)?, channel(4..6)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 默认值本身就是合法的() {
        let mut style = FloatStyle::default();
        let before = style.clone();
        style.normalize();
        assert_eq!(style, before);
    }

    #[test]
    fn 越界值会被夹住而不是被丢掉() {
        let mut style = FloatStyle {
            font_size: 500,
            stroke: -3,
            opacity: 9.0,
            lanes: 99,
            lines: 0,
            hold_ms: 1,
            speed: f64::NAN,
            top_percent: 300.0,
            ..FloatStyle::default()
        };
        style.normalize();
        assert_eq!(style.font_size, FONT_MAX);
        assert_eq!(style.stroke, 0);
        assert_eq!(style.opacity, 1.0);
        assert_eq!(style.lanes, 8);
        assert_eq!(style.lines, 1);
        assert_eq!(style.hold_ms, 800);
        assert_eq!(style.speed, 3.2, "NaN 要退回默认值");
        assert_eq!(style.top_percent, 95.0);
    }

    #[test]
    fn 未知字体和坏色值退回默认() {
        let mut style = FloatStyle {
            mode: "random".into(),
            font: "comic-sans".into(),
            color: "red".into(),
            user_color: "#12345".into(),
            ..FloatStyle::default()
        };
        style.normalize();
        assert_eq!(style.mode, MODE_LYRICS);
        assert_eq!(style.font, "default");
        assert_eq!(style.color, "#ffffff");
        assert_eq!(style.user_color, "#39cbff");
    }

    #[test]
    fn 十六进制颜色解析() {
        assert_eq!(parse_hex("#ffffff"), Some((1.0, 1.0, 1.0)));
        assert_eq!(parse_hex("000000"), Some((0.0, 0.0, 0.0)));
        let (r, g, b) = parse_hex("#39cbff").unwrap();
        assert!((r - 57.0 / 255.0).abs() < 1e-9);
        assert!((g - 203.0 / 255.0).abs() < 1e-9);
        assert!((b - 1.0).abs() < 1e-9);
        assert_eq!(parse_hex("#gggggg"), None);
        assert_eq!(parse_hex(""), None);
    }

    #[test]
    fn 预设的_id_唯一且有中文名() {
        for (i, (id, name, _)) in FONT_PRESETS.iter().enumerate() {
            assert!(!id.is_empty() && !name.is_empty());
            assert!(FONT_PRESETS[i + 1..]
                .iter()
                .all(|(other, _, _)| other != id));
            assert_eq!(name_of(id), *name);
        }
        assert_eq!(color_name("#39cbff"), "天蓝");
        assert_eq!(color_name("#123456"), "自定义");
    }

    #[test]
    fn 表面高度跟着字号和行数走() {
        let mut style = FloatStyle::default();
        let small = style.surface_height();
        style.font_size = 56;
        assert!(style.surface_height() > small);
        style.mode = MODE_SCROLL.into();
        style.lanes = 1;
        style.font_size = 24;
        assert_eq!(style.surface_height(), 24 * 3 / 2 + 24 * 3 / 4);
    }
}
