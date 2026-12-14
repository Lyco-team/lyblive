//! 系统托盘（KDE StatusNotifierItem）：关闭悬浮/主界面后仍可从这里恢复。
//!
//! 观感设置也挂在这里：改字号/字体/颜色不该要求用户去翻 JSON 或重开浮层，
//! 所以每个档位都是一个单选组，点一下 → 写 `float-style.json` → 绘制线程热重载。
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use ksni::menu::{RadioGroup, RadioItem, StandardItem, SubMenu};

use crate::desktop::float_style::{
    color_name, name_of, FloatStyle, COLOR_PRESETS, FONT_PRESETS, MODE_LYRICS, MODE_SCROLL,
    POSITION_PRESETS, SIZE_PRESETS, STROKE_PRESETS,
};

/// 用户主动「退出悬浮层」时用的退出码。
///
/// unit 是 `Restart=always`（为了让崩溃/意外干净退出也能自动恢复），
/// 但用户主动退出不该被立刻拉起。systemd 的 `RestartPreventExitStatus=`
/// 列了这个码，所以用它退出 = 真正关掉；其它退出码仍会被拉起。
pub const EXIT_USER_QUIT: i32 = 3;

pub struct Tray {
    pub visible: Arc<AtomicBool>,
    /// X11 回退路径的鼠标穿透开关。Wayland 路径改用样式里的 `locked`：
    /// 锁定 = 穿透（默认），解锁 = 那条带子接住鼠标、可以拖着挪位置。
    pub pass_through: Arc<AtomicBool>,
    /// 「测试弹幕」按钮的计数器：绘制线程看到它变化就画一条样例
    pub test_ping: Arc<AtomicU64>,
    /// 观感设置目前只有 Wayland layer-shell 路径会读；X11 回退时把菜单藏掉，
    /// 免得点了没反应还以为坏了
    pub style_enabled: bool,
    pub port: u16,
}

/// 托盘只用来给用户点「退出 / 切换样式」——它挂了不该带走浮层本体。
///
/// 旧版严格 ksni 0.2 的 `spawn()` 在内部 `run().unwrap()`：会话刚启动时
/// `StatusNotifierWatcher` 还没应答（或没起）就会 panic 掉托盘线程，浮层照常显示
/// 但永远没有托盘图标、也关不掉。所以这里：
/// - `assume_sni_available(true)`：watcher 暂不可用时等它上线，而不是直接报错；
/// - 失败只打日志，进程继续跑；watcher 恢复后由 ksni 自动重新注册。
pub fn spawn_tray(tray: Tray) -> Option<ksni::blocking::Handle<Tray>> {
    use ksni::blocking::TrayMethods as _;
    match tray.assume_sni_available(true).spawn() {
        Ok(handle) => Some(handle),
        Err(err) => {
            eprintln!("lyblive float: 托盘启动失败（浮层不受影响）: {err}");
            None
        }
    }
}

impl Tray {
    /// 托盘只负责读改写文件；绘制线程自己盯着 mtime，两边不用共享锁。
    fn patch(&self, change: impl FnOnce(&mut FloatStyle)) {
        let mut style = FloatStyle::load();
        change(&mut style);
        style.normalize();
        if let Err(err) = style.save() {
            eprintln!("lyblive float: 保存样式失败: {err}");
        }
    }

    fn style_menu(&self, style: &FloatStyle) -> Vec<ksni::MenuItem<Self>> {
        vec![
            radio(
                if style.is_lyrics() { 0 } else { 1 },
                vec!["歌词（居中停留）".into(), "跑马灯（从右往左）".into()],
                |this, index| {
                    this.patch(|style| {
                        style.mode = if index == 0 { MODE_LYRICS } else { MODE_SCROLL }.into()
                    });
                },
            ),
            radio(
                nearest_index(
                    SIZE_PRESETS.iter().map(|(px, _)| *px as f64),
                    style.font_size as f64,
                ),
                SIZE_PRESETS
                    .iter()
                    .map(|(px, name)| format!("{px}px · {name}"))
                    .collect(),
                move |this, index| {
                    let px = SIZE_PRESETS[index.min(SIZE_PRESETS.len() - 1)].0;
                    this.patch(|style| style.font_size = px);
                },
            ),
            radio(
                preset_index(FONT_PRESETS.iter().map(|(id, _, _)| *id), &style.font),
                FONT_PRESETS
                    .iter()
                    .map(|(_, name, _)| (*name).to_string())
                    .collect(),
                move |this, index| {
                    let id = FONT_PRESETS[index.min(FONT_PRESETS.len() - 1)].0;
                    this.patch(|style| style.font = id.to_string());
                },
            ),
            radio(
                color_index(&style.color),
                COLOR_PRESETS
                    .iter()
                    .map(|(_, name)| format!("弹幕 · {name}"))
                    .collect(),
                move |this, index| {
                    let hex = COLOR_PRESETS[index.min(COLOR_PRESETS.len() - 1)].0;
                    this.patch(|style| style.color = hex.to_string());
                },
            ),
            radio(
                color_index(&style.user_color),
                COLOR_PRESETS
                    .iter()
                    .map(|(_, name)| format!("用户名 · {name}"))
                    .collect(),
                move |this, index| {
                    let hex = COLOR_PRESETS[index.min(COLOR_PRESETS.len() - 1)].0;
                    this.patch(|style| style.user_color = hex.to_string());
                },
            ),
            radio(
                nearest_index(
                    STROKE_PRESETS.iter().map(|(level, _)| *level as f64),
                    style.stroke as f64,
                ),
                STROKE_PRESETS
                    .iter()
                    .map(|(_, name)| format!("描边 · {name}"))
                    .collect(),
                move |this, index| {
                    let level = STROKE_PRESETS[index.min(STROKE_PRESETS.len() - 1)].0;
                    this.patch(|style| style.stroke = level);
                },
            ),
            radio(
                nearest_index(
                    POSITION_PRESETS.iter().map(|(percent, _)| *percent),
                    style.top_percent,
                ),
                POSITION_PRESETS
                    .iter()
                    .map(|(_, name)| format!("位置 · {name}"))
                    .collect(),
                move |this, index| {
                    let percent = POSITION_PRESETS[index.min(POSITION_PRESETS.len() - 1)].0;
                    this.patch(|style| style.top_percent = percent);
                },
            ),
            radio(
                style.lines.clamp(1, 4) - 1,
                (1..=4).map(|n| format!("同时显示 {n} 条")).collect(),
                move |this, index| {
                    this.patch(|style| style.lines = index.min(3) + 1);
                },
            ),
        ]
    }
}

/// 单选组：`labels` 是可读文案，`apply` 在选中第 index 项时执行。
fn radio(
    selected: usize,
    labels: Vec<String>,
    apply: impl Fn(&mut Tray, usize) + Send + 'static,
) -> ksni::MenuItem<Tray> {
    RadioGroup {
        selected,
        select: Box::new(apply),
        options: labels
            .into_iter()
            .map(|label| RadioItem {
                label,
                ..Default::default()
            })
            .collect(),
    }
    .into()
}

fn preset_index<'a>(ids: impl Iterator<Item = &'a str>, current: &str) -> usize {
    let mut ids = ids;
    ids.position(|id| id == current).unwrap_or(0)
}

fn nearest_index(values: impl Iterator<Item = f64>, current: f64) -> usize {
    let mut best = (0usize, f64::MAX);
    for (index, value) in values.enumerate() {
        let distance = (value - current).abs();
        if distance < best.1 {
            best = (index, distance);
        }
    }
    best.0
}

fn color_index(hex: &str) -> usize {
    COLOR_PRESETS
        .iter()
        .position(|(value, _)| value.eq_ignore_ascii_case(hex))
        .unwrap_or(0)
}

impl ksni::Tray for Tray {
    fn id(&self) -> String {
        "lyblive-float".into()
    }

    fn title(&self) -> String {
        "lyblive 弹幕".into()
    }

    fn icon_name(&self) -> String {
        "applications-multimedia".into()
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        let next = !self.visible.load(Ordering::SeqCst);
        self.visible.store(next, Ordering::SeqCst);
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        let style = FloatStyle::load();
        vec![
            StandardItem {
                label: format!("当前：{} · {}", style.summary(), color_name(&style.color)),
                enabled: false,
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "显示 / 隐藏悬浮弹幕".into(),
                activate: Box::new(|this: &mut Self| {
                    let next = !this.visible.load(Ordering::SeqCst);
                    this.visible.store(next, Ordering::SeqCst);
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "画一条测试弹幕".into(),
                visible: self.style_enabled,
                activate: Box::new(|this: &mut Self| {
                    this.test_ping.fetch_add(1, Ordering::SeqCst);
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: if style.show_enter {
                    "进场提示：已显示（点击隐藏）".into()
                } else {
                    "进场提示：已隐藏（点击显示「XX 进入直播间」）".into()
                },
                visible: self.style_enabled,
                activate: Box::new(|this: &mut Self| {
                    this.patch(|style| style.show_enter = !style.show_enter);
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: if style.show_members {
                    "在线成员：已显示（点击隐藏）".into()
                } else {
                    "在线成员：已隐藏（点击显示头像）".into()
                },
                visible: self.style_enabled,
                activate: Box::new(|this: &mut Self| {
                    this.patch(|style| style.show_members = !style.show_members);
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: if style.show_online_only {
                    "成员来源：仅高能榜在线（点击切回全部历史）".into()
                } else {
                    "成员来源：全部历史（点击只看高能榜在线）".into()
                },
                visible: self.style_enabled,
                activate: Box::new(|this: &mut Self| {
                    this.patch(|style| style.show_online_only = !style.show_online_only);
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: if style.members_locked {
                    "成员窗：已锁定（点击解锁拖动）".into()
                } else {
                    "成员窗：可拖动（点击锁定）".into()
                },
                visible: self.style_enabled,
                activate: Box::new(|this: &mut Self| {
                    this.patch(|style| style.members_locked = !style.members_locked);
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "成员窗位置复位（左上角）".into(),
                visible: self.style_enabled,
                activate: Box::new(|this: &mut Self| {
                    this.patch(|style| {
                        style.members_x = 24;
                        style.members_y = 96;
                    });
                }),
                ..Default::default()
            }
            .into(),
            SubMenu {
                label: "样式".into(),
                visible: self.style_enabled,
                submenu: if self.style_enabled {
                    self.style_menu(&style)
                } else {
                    Vec::new()
                },
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: format!("字体：{}", name_of(&style.font)),
                enabled: false,
                visible: false,
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: if style.locked {
                    "解锁：拖动调整位置".into()
                } else {
                    "锁定：恢复鼠标穿透".into()
                },
                visible: self.style_enabled,
                activate: Box::new(|this: &mut Self| {
                    this.patch(|style| style.locked = !style.locked);
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "位置复位（水平居中 · 42%）".into(),
                visible: self.style_enabled,
                activate: Box::new(|this: &mut Self| {
                    this.patch(|style| {
                        style.offset_x = 0;
                        style.top_percent = 42.0;
                    });
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: if self.pass_through.load(Ordering::SeqCst) {
                    "鼠标穿透：已开启（点击关闭，才能拖动窗口）".into()
                } else {
                    "鼠标穿透：已关闭（点击开启，不挡操作）".into()
                },
                visible: !self.style_enabled,
                activate: Box::new(|this: &mut Self| {
                    let next = !this.pass_through.load(Ordering::SeqCst);
                    this.pass_through.store(next, Ordering::SeqCst);
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "打开 Web 控制台".into(),
                activate: Box::new(|this: &mut Self| {
                    let _ = webbrowser::open(&format!("http://127.0.0.1:{}/", this.port));
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "退出 lyblive 悬浮层".into(),
                activate: Box::new(|_: &mut Self| std::process::exit(EXIT_USER_QUIT)),
                ..Default::default()
            }
            .into(),
        ]
    }
}
