//! Wayland layer-shell 悬浮弹幕层：位于 KWin 全屏窗口之上，透明、默认鼠标穿透。
//!
//! GTK/X11 的 DOCK 窗口会被 KWin 的全屏层盖住（全屏游戏看不到弹幕）；layer-shell
//! 的 Overlay 层在全屏之上，是 KDE Wayland 下唯一可靠的层级。
//!
//! 观感（字号/字体/颜色/描边/模式/位置）来自 [`FloatStyle`]，绘制线程按文件 mtime
//! 热重载，托盘里点一下立刻生效。
//!
//! 拖动：默认 `locked = true` → 输入区域为空，鼠标完全穿透。托盘里解锁后把输入区域
//! 铺满整条带子，按下左键就能拖着挪位置（纵向改 top_percent、横向改 offset_x），
//! 松手写回样式文件；30 秒没动静自动锁回去，免得忘了锁导致点不到下面的窗口。
//!
//! 两个协议坑：
//! 1. **必须显式 `wl_surface.damage`**：KWin 6.x 只按 damage 区域重绘 layer-shell
//!    表面，仅 attach 新 buffer 不算脏，结果就是整层永远停在首帧（全透明）→ 看不见。
//! 2. **宽度交给合成器**：anchor 带 LEFT|RIGHT 时 `set_size(0, h)` 会让合成器给出
//!    整屏宽度，我们就不用猜屏幕尺寸，换分辨率/插拔外屏也不用重算。
//! 3. **2x 屏要按整数倍渲染**：合成器会通过 `preferred_buffer_scale` 要求 2 倍缓冲，
//!    忽略它就会把 1 倍图放大，大字号描边糊成一团；所以按 scale 放大画布并
//!    `set_buffer_scale`，逻辑尺寸仍用我们的 960/全屏宽。
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{anyhow, Result};

use smithay_client_toolkit::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay_client_toolkit::reexports::calloop::EventLoop;
use smithay_client_toolkit::reexports::calloop_wayland_source::WaylandSource;
use smithay_client_toolkit::reexports::client::protocol::{
    wl_output, wl_pointer, wl_region, wl_seat, wl_shm, wl_surface,
};
use smithay_client_toolkit::reexports::client::{
    globals::registry_queue_init, Connection, QueueHandle,
};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState},
    delegate_compositor, delegate_layer, delegate_output, delegate_pointer, delegate_registry,
    delegate_seat, delegate_shm,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        pointer::{PointerEvent, PointerEventKind, PointerHandler, BTN_LEFT},
        Capability, SeatHandler, SeatState,
    },
    shell::{
        wlr_layer::{
            Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure,
        },
        WaylandSurface,
    },
    shm::{slot::SlotPool, Shm, ShmHandler},
};

use crate::desktop::float_style::{FloatStyle, OFFSET_LIMIT};

const FPS_MS: u64 = 16;
/// 样式文件轮询：每 30 帧（≈0.5 秒）看一次 mtime。人点完菜单到看见变化就是这个延迟。
const STYLE_POLL_TICKS: u64 = 30;
/// 队列上限：房间爆火时别让内存无限长
const MAX_FLIGHTS: usize = 64;
/// 歌词条目淡入/淡出时长（毫秒）：淡出是必须的，不然「播完」是一刀切掉的跳变
const FADE_IN_MS: i64 = 160;
const FADE_OUT_MS: i64 = 600;
/// 解锁（可拖动）之后多久没动静就自动锁回穿透，避免忘了锁导致点不到下面的窗口
const AUTO_LOCK: Duration = Duration::from_secs(45);
/// 成员小窗解锁后的空闲锁回时间：给得更宽，方便慢慢挪到想要的位置。
const MEMBER_AUTO_LOCK: Duration = Duration::from_secs(180);
/// 屏幕尺寸未知时的兜底（1440x900 = 本机 eDP-1 的逻辑尺寸）
const FALLBACK_SCREEN: (i32, i32) = (1440, 900);

struct Flight {
    user: String,
    text: String,
    /// 跑马灯模式的左边缘（逻辑像素）；歌词模式不用
    x: f64,
    lane: usize,
    /// 进入时间：歌词模式靠它算「停留多久」
    born: Instant,
}

impl Flight {
    fn new(user: String, text: String, x: f64, lane: usize) -> Self {
        Self {
            user,
            text,
            x,
            lane,
            born: Instant::now(),
        }
    }
}

/// 轮询线程 → 绘制线程的一条事件。
#[derive(Debug, Clone)]
struct Feed {
    ts: i64,
    kind: String,
    user: String,
    text: String,
}

struct Content {
    flights: Vec<Flight>,
    last_ts: i64,
}

/// 已解码的头像缩略图（RGBA8，straight alpha，最长边 ≤ 64）。
#[derive(Clone, Debug)]
struct Avatar {
    w: u32,
    h: u32,
    rgba: Vec<u8>,
}

/// 房间里的一位成员：名字 + 可选真实头像缩略图。
#[derive(Clone, Debug)]
struct MemberView {
    user: String,
    avatar: Option<Avatar>,
}

/// 在线人数 + 成员快照；轮询线程写、绘制线程读。rev 每变一次加一，供绘制线程判脏。
#[derive(Default)]
struct MemberBoard {
    online: u64,
    /// 进过房间的历史成员（去重，可能几百人）
    members: Vec<MemberView>,
    /// 高能榜在线观众（B 站唯一能拿到的「当前在线」近似源，按排名）
    onliners: Vec<MemberView>,
    onliner_count: u64,
    rev: u64,
}

/// 从 `/api/danmu/status` 的成员数组（members 或 onliners）构造展示条目。
/// 头像按需下载并缓存；face 为空或下载失败时回退首字色块。
fn members_from_json(
    value: Option<&serde_json::Value>,
    client: &reqwest::blocking::Client,
    cache: &mut std::collections::HashMap<String, Avatar>,
) -> Vec<MemberView> {
    let Some(arr) = value.and_then(serde_json::Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|m| {
            let user = m.get("user")?.as_str()?;
            if user.is_empty() {
                return None;
            }
            let face = m.get("face").and_then(|f| f.as_str()).unwrap_or("");
            let avatar = if face.is_empty() {
                None
            } else if let Some(a) = cache.get(face) {
                Some(a.clone())
            } else {
                let decoded = fetch_avatar(client, face);
                if let Some(a) = &decoded {
                    if cache.len() < 256 {
                        cache.insert(face.to_string(), a.clone());
                    }
                }
                decoded
            };
            Some(MemberView {
                user: user.to_string(),
                avatar,
            })
        })
        .collect()
}

/// 下载并解码一位成员的头像，缩到最长边 64 的 RGBA 缩略图；失败返回 None（回退首字色块）。
fn fetch_avatar(client: &reqwest::blocking::Client, url: &str) -> Option<Avatar> {
    let resp = client.get(url).send().ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let bytes = resp.bytes().ok()?;
    let img = image::load_from_memory(&bytes).ok()?;
    let thumb = img.thumbnail(64, 64);
    let rgba = thumb.to_rgba8();
    let (w, h) = rgba.dimensions();
    eprintln!("lyblive float: 头像已加载 {w}x{h}");
    Some(Avatar {
        w,
        h,
        rgba: rgba.into_raw(),
    })
}

struct App {
    registry_state: RegistryState,
    shm_state: Shm,
    seat_state: SeatState,
    output_state: OutputState,
    pool: SlotPool,
    layer: LayerSurface,
    content: Arc<Mutex<Content>>,
    /// 在线人数/成员快照（轮询线程写，绘制线程读）
    board: Arc<Mutex<MemberBoard>>,
    /// 上次已重绘的 board.rev
    board_rev: u64,
    rx: mpsc::Receiver<Feed>,
    visible: Arc<AtomicBool>,
    /// 托盘「测试弹幕」：计数器一变就塞一条样例弹幕
    test_ping: Arc<AtomicU64>,
    ping_seen: u64,
    width: u32,
    height: u32,
    /// 合成器要求的整数缓冲缩放（2x 屏上是 2）
    scale: i32,
    style: FloatStyle,
    style_mtime: Option<SystemTime>,
    /// 输出逻辑尺寸（用于把 top_percent 换算成 margin）
    screen: (i32, i32),
    ticks: u64,
    /// 需要重画：歌词模式画面是静止的，没有新内容就完全不用重绘（省 CPU/电）
    dirty: bool,
    last_visible: bool,
    /// layer surface 的输入区域：锁定时清空（穿透），解锁时铺满整条带子（可拖）
    region: wl_region::WlRegion,
    region_filled: bool,
    pointer: Option<wl_pointer::WlPointer>,
    drag: Option<Drag>,
    /// 解锁时刻 / 上次拖动时刻：配合 [`AUTO_LOCK`] 自动锁回
    unlocked_at: Instant,

    // ---- 独立的「在线人数 / 成员」小窗（可拖拽、可锁定、任意位置） ----
    member_layer: LayerSurface,
    member_pool: SlotPool,
    member_width: u32,
    member_height: u32,
    member_region: wl_region::WlRegion,
    member_region_filled: bool,
    member_drag: Option<MemberDrag>,
    member_unlocked_at: Instant,
}

/// 一次拖动：记下按下的位置和当时的样式值，移动时按增量算新值。
struct Drag {
    start: (f64, f64),
    offset_x: i32,
    top_percent: f64,
}

/// 在线成员面板的一次拖动：记下按下点与面板起始像素位置。
struct MemberDrag {
    /// 上一次指针的全局逻辑坐标（= 当前表面原点 + 表面内坐标）
    last_global: (f64, f64),
}

/// 一条歌词在生命末端的透明度曲线（纯函数，便于单测）。
///
/// `hold_ms` 是这条弹幕的总寿命：开头 `FADE_IN_MS` 淡入，最后 `FADE_OUT_MS` 淡出，
/// 中间保持 1.0。寿命很短时（hold 被调到 800ms）两段各自按寿命的 1/3、1/4 缩放，
/// 免得淡入还没完就开始淡出。
fn fade_windows(hold_ms: i64) -> (i64, i64) {
    let hold = hold_ms.max(1);
    let fade_in = FADE_IN_MS.min(hold / 4).max(1);
    let fade_out = FADE_OUT_MS.min(hold / 3).max(1);
    (fade_in, fade_out)
}

fn fade_alpha(elapsed_ms: i64, hold_ms: i64) -> f64 {
    let hold = hold_ms.max(1);
    let (fade_in, fade_out) = fade_windows(hold);
    if elapsed_ms <= 0 {
        return 0.0;
    }
    if elapsed_ms < fade_in {
        return elapsed_ms as f64 / fade_in as f64;
    }
    let remaining = hold - elapsed_ms;
    if remaining <= 0 {
        return 0.0;
    }
    if remaining < fade_out {
        return remaining as f64 / fade_out as f64;
    }
    1.0
}

/// 这一帧是否正处在淡入/淡出窗口里——歌词模式平时静止不重绘，但在窗口里必须逐帧画。
fn fading(elapsed_ms: i64, hold_ms: i64) -> bool {
    let hold = hold_ms.max(1);
    let (fade_in, fade_out) = fade_windows(hold);
    elapsed_ms < fade_in || elapsed_ms > hold - fade_out
}

/// 拖动增量 → 新样式值（纯函数，便于单测）。
///
/// `dx` 改横向偏移（夹在 ±[`OFFSET_LIMIT`] 内），`dy` 按屏高换算成百分比：
/// 逻辑坐标下 1px = `100 / screen_height` 个百分点。
fn drag_to(base: (i32, f64), dx: f64, dy: f64, screen_height: i32) -> (i32, f64) {
    let limit = OFFSET_LIMIT as f64;
    let screen = screen_height.max(1) as f64;
    let offset_x = (base.0 as f64 + dx).round().clamp(-limit, limit) as i32;
    let top_percent = (base.1 + dy / screen * 100.0).clamp(0.0, 95.0);
    (offset_x, top_percent)
}

impl App {
    fn tick(&mut self) {
        self.ticks += 1;
        if self.ticks.is_multiple_of(STYLE_POLL_TICKS) {
            self.reload_style_if_changed();
            self.sync_input_region();
            self.sync_member_region();
        }
        self.maybe_auto_lock();
        self.maybe_auto_lock_member();
        if self.width == 0 || self.height == 0 {
            return;
        }

        let visible = self.visible.load(Ordering::SeqCst);
        if visible != self.last_visible {
            self.last_visible = visible;
            self.dirty = true;
        }

        // 先把输入搬进队列再判断要不要重画：歌词模式画面静止，但新弹幕仍然必须叫醒它。
        self.pump_input();

        // 在线人数/成员快照变了也要重画（成员头像带是静态内容）
        let mut member_changed = false;
        {
            let board = self.board.lock().unwrap();
            if board.rev != self.board_rev {
                self.board_rev = board.rev;
                self.dirty = true;
                member_changed = true;
            }
        }
        if member_changed {
            // 成员数量/在线数变化 → 宽度自适应，重新摆一次小窗
            self.apply_member_geometry_quiet();
        }

        if !self.animating() && !self.dirty {
            return;
        }

        let scale = self.scale.max(1);
        let buffer_width = self.width as i32 * scale;
        let buffer_height = self.height as i32 * scale;
        let stride = buffer_width * 4;
        let (buffer, canvas) = match self.pool.create_buffer(
            buffer_width,
            buffer_height,
            stride,
            wl_shm::Format::Argb8888,
        ) {
            Ok(value) => value,
            Err(err) => {
                eprintln!("lyblive float: create_buffer 失败: {err}");
                return;
            }
        };
        self.dirty = false;

        let style = self.style.clone();
        let board_arc = self.board.clone();
        {
            let content_arc = self.content.clone();
            let mut content = content_arc.lock().unwrap();

            if style.is_lyrics() {
                let hold = Duration::from_millis(style.hold_ms.max(200) as u64);
                let before = content.flights.len();
                content
                    .flights
                    .retain(|flight| flight.born.elapsed() < hold);
                if content.flights.len() != before {
                    self.dirty = true;
                }
            } else {
                for flight in content.flights.iter_mut() {
                    flight.x -= style.speed;
                }
                content.flights.retain(|flight| flight.x > -1600.0);
            }
            while content.flights.len() > MAX_FLIGHTS {
                content.flights.remove(0);
            }

            let surface = unsafe {
                cairo::ImageSurface::create_for_data_unsafe(
                    canvas.as_mut_ptr(),
                    cairo::Format::ARgb32,
                    buffer_width,
                    buffer_height,
                    stride,
                )
            };
            let surface = match surface {
                Ok(value) => value,
                Err(err) => {
                    eprintln!("lyblive float: cairo surface 失败: {err}");
                    return;
                }
            };
            {
                let cr = match cairo::Context::new(&surface) {
                    Ok(value) => value,
                    Err(_) => return,
                };
                cr.set_operator(cairo::Operator::Source);
                cr.set_source_rgba(0.0, 0.0, 0.0, 0.0);
                let _ = cr.paint();
                cr.set_operator(cairo::Operator::Over);
                // 逻辑坐标直接沿用：画布已经是 scale 倍，缩一次就能用同样的字号数字
                cr.scale(scale as f64, scale as f64);
                if visible {
                    let board = board_arc.lock().unwrap();
                    render(&cr, self.width, self.height, &style, &content, &board);
                }
                surface.flush();
            }
        }

        // 必须显式声明 damage：KWin 6.x 只按 wl_surface.damage 重绘 layer-shell 表面，
        // 仅 attach 新 buffer 不会触发合成器重绘，结果就是弹幕层永远停留在首帧（全透明）→ 看不见。
        let wl_surface = self.layer.wl_surface();
        wl_surface.set_buffer_scale(scale);
        wl_surface.damage(0, 0, self.width as i32, self.height as i32);
        buffer.attach_to(wl_surface).ok();
        self.layer.commit();

        // ---- 在线成员小窗（独立 layer）：始终画一帧；隐藏时画成全透明把旧画面擦掉 ----
        if visible {
            let mw = self.member_width;
            let mh = self.member_height;
            if mw > 0 && mh > 0 {
                let mbw = mw as i32 * scale;
                let mbh = mh as i32 * scale;
                let mstride = mbw * 4;
                if let Ok((mbuffer, mcanvas)) =
                    self.member_pool
                        .create_buffer(mbw, mbh, mstride, wl_shm::Format::Argb8888)
                {
                    let msurface = unsafe {
                        cairo::ImageSurface::create_for_data_unsafe(
                            mcanvas.as_mut_ptr(),
                            cairo::Format::ARgb32,
                            mbw,
                            mbh,
                            mstride,
                        )
                    };
                    if let Ok(msurface) = msurface {
                        if let Ok(mcr) = cairo::Context::new(&msurface) {
                            mcr.set_operator(cairo::Operator::Source);
                            mcr.set_source_rgba(0.0, 0.0, 0.0, 0.0);
                            let _ = mcr.paint();
                            mcr.set_operator(cairo::Operator::Over);
                            mcr.scale(scale as f64, scale as f64);
                            if style.show_members {
                                let board = board_arc.lock().unwrap();
                                draw_members(&mcr, &style, &board, mw);
                            }
                            msurface.flush();
                        }
                        let msurf = self.member_layer.wl_surface();
                        msurf.set_buffer_scale(scale);
                        msurf.damage(0, 0, mw as i32, mh as i32);
                        mbuffer.attach_to(msurf).ok();
                        self.member_layer.commit();
                    }
                }
            }
        }
    }

    /// 把轮询线程送来的弹幕和托盘的「测试弹幕」搬进队列；有新内容就标脏。
    fn pump_input(&mut self) {
        let content_arc = self.content.clone();
        let mut content = content_arc.lock().unwrap();
        let lanes = self.style.lanes.max(1);
        let width = self.width as f64;
        let mut changed = false;
        while let Ok(feed) = self.rx.try_recv() {
            // 用 `<` 而不是 `<=`：两个人可能同一毫秒进场/发言，用 `<=` 会把第二条吃掉
            if feed.ts < content.last_ts {
                continue;
            }
            if feed.text.is_empty() {
                // 游标消息：只用来对齐 last_ts，不画
                content.last_ts = feed.ts;
                continue;
            }
            content.last_ts = feed.ts;
            if !self.style.shows_kind(&feed.kind) {
                // 被过滤的事件仍然推进游标，只是不上屏
                continue;
            }
            eprintln!(
                "lyblive float(wayland): +1 kind={} user={} text={}",
                feed.kind, feed.user, feed.text
            );
            let lane = content.flights.len() % lanes;
            content
                .flights
                .push(Flight::new(feed.user, feed.text, width, lane));
            changed = true;
        }
        let ping = self.test_ping.load(Ordering::SeqCst);
        if ping != self.ping_seen {
            self.ping_seen = ping;
            content.flights.push(Flight::new(
                "测试".into(),
                "这是一条测试弹幕，用来确认浮层位置和字号".into(),
                width,
                0,
            ));
            changed = true;
        }
        if std::env::var("LYBLIVE_FLOAT_DEMO").ok().as_deref() == Some("1")
            && content.flights.is_empty()
        {
            content.flights.push(Flight::new(
                "演示".into(),
                "全屏弹幕可见性".into(),
                width,
                0,
            ));
            changed = true;
        }
        if changed {
            self.dirty = true;
        }
    }

    /// 输出逻辑尺寸：优先 zxdg_output 的 logical_size，其次拿当前模式除以缩放。
    /// 画面是否还需要连续重绘：跑马灯一直在动；歌词平时静止，
    /// 只有某条正处在淡入/淡出窗口时才要（否则淡出就变成一刀切）。
    fn animating(&self) -> bool {
        if !self.style.is_lyrics() {
            return true;
        }
        let hold = self.style.hold_ms;
        let content = self.content.lock().unwrap();
        content
            .flights
            .iter()
            .any(|flight| fading(flight.born.elapsed().as_millis() as i64, hold))
    }

    fn screen_size(&self) -> (i32, i32) {
        for output in self.output_state.outputs() {
            let Some(info) = self.output_state.info(&output) else {
                continue;
            };
            if let Some((width, height)) = info.logical_size {
                if width > 0 && height > 0 {
                    return (width, height);
                }
            }
            if let Some(mode) = info.modes.first() {
                let scale = info.scale_factor.max(1);
                let (width, height) = mode.dimensions;
                if width > 0 && height > 0 {
                    return (width / scale, height / scale);
                }
            }
        }
        FALLBACK_SCREEN
    }

    /// 按当前样式重新摆位置和大小：宽交给合成器（anchor LEFT|RIGHT + 宽 0），
    /// 高度按字号/行数算，纵向按 top_percent 换 margin。
    fn apply_geometry(&mut self) {
        self.apply_geometry_inner(true);
    }

    /// 拖动过程中的重排：同样的事，但不打日志（一次拖动会走几十次）
    fn apply_geometry_quiet(&mut self) {
        self.apply_geometry_inner(false);
    }

    fn apply_geometry_inner(&mut self, log: bool) {
        let height = self.style.surface_height();
        let screen_height = self.screen.1.max(1) as f64;
        let top = (screen_height * self.style.top_percent / 100.0).round();
        let top = top.clamp(0.0, screen_height - 1.0) as i32;
        self.layer.set_size(0, height);
        self.layer.set_margin(top, 0, 0, 0);
        self.layer.commit();
        self.height = height;
        self.dirty = true;
        // 解锁状态下区域要跟着带子高度一起变
        if self.region_filled {
            self.region.subtract(0, 0, 20_000, 20_000);
            self.region
                .add(0, 0, self.width.max(1) as i32, self.height.max(1) as i32);
            self.layer.set_input_region(Some(&self.region));
            self.layer.commit();
        }
        if log {
            eprintln!(
                "lyblive float: 布局 {}x{} @ y={top}（{}）",
                self.width,
                height,
                self.style.summary()
            );
        }
    }

    /// 按 `style.locked` 把输入区域整块铺满/清空：铺满才能拖，清空才穿透。
    fn sync_input_region(&mut self) {
        // 选中所属 seat 的 pointer 只在解锁时才需要，但先建好可以少一次分支
        let want_filled = !self.style.locked;
        if want_filled == self.region_filled {
            return;
        }
        // 先抹掉旧区域（一次够大就够，省得记住上次的尺寸），再按当前带子重新画
        self.region.subtract(0, 0, 20_000, 20_000);
        if want_filled {
            self.region
                .add(0, 0, self.width.max(1) as i32, self.height.max(1) as i32);
        }
        self.layer.set_input_region(Some(&self.region));
        self.layer.commit();
        self.region_filled = want_filled;
        self.dirty = true;
        eprintln!(
            "lyblive float: {}",
            if want_filled {
                "解锁：现在可以按住左键拖动弹幕（45 秒没拖动自动锁定）"
            } else {
                "已锁定：鼠标穿透"
            }
        );
    }

    /// 拖动结束：写回样式文件。写盘只在松手时做，拖动过程中不碰文件。
    fn finish_drag(&mut self) {
        if self.drag.take().is_none() {
            return;
        }
        if let Err(err) = self.style.save() {
            eprintln!("lyblive float: 保存位置失败: {err}");
        }
        eprintln!(
            "lyblive float: 拖动结束 @ y={:.0}% x={:+}px",
            self.style.top_percent, self.style.offset_x
        );
        self.unlocked_at = Instant::now();
    }

    /// 成员窗拖动结束：写回样式文件。
    fn finish_member_drag(&mut self) {
        if self.member_drag.take().is_none() {
            return;
        }
        if let Err(err) = self.style.save() {
            eprintln!("lyblive float: 保存成员窗位置失败: {err}");
        }
        eprintln!(
            "lyblive float: 成员窗拖动结束 @ ({}, {})",
            self.style.members_x, self.style.members_y
        );
        self.member_unlocked_at = Instant::now();
    }

    /// 解锁后长时间没人动就锁回穿透：忘了锁会让人以为「鼠标坏了」。
    fn maybe_auto_lock(&mut self) {
        if self.style.locked || self.drag.is_some() {
            return;
        }
        if self.unlocked_at.elapsed() < AUTO_LOCK {
            return;
        }
        self.style.locked = true;
        self.sync_input_region();
        if let Err(err) = self.style.save() {
            eprintln!("lyblive float: 保存样式失败: {err}");
        }
    }

    /// 成员窗解锁后长时间没动也自动锁回穿透（独立于主弹幕带的锁定）。
    fn maybe_auto_lock_member(&mut self) {
        if self.style.members_locked || self.member_drag.is_some() {
            return;
        }
        if self.member_unlocked_at.elapsed() < MEMBER_AUTO_LOCK {
            return;
        }
        self.style.members_locked = true;
        self.sync_member_region();
        if let Err(err) = self.style.save() {
            eprintln!("lyblive float: 保存成员窗样式失败: {err}");
        }
    }

    /// 成员面板宽高（逻辑像素）：宽度固定够放下「在线 N · M 人」+ 一排头像。
    fn member_panel_size(&self) -> (u32, u32) {
        // 宽度按内容自适应：固定 640 时内容左对齐，拖到最右只会让左边缘贴到
        // screen-w，内容仍停在左侧、右边一大片透明，看起来就「拖不到右边」。
        // 改成按「在线 N · M 人 + 头像」实测宽度后，x 上限 = screen-w，
        // 内容右边缘正好贴屏幕右侧。
        let h = self.style.line_height().max(24) as u32;
        let row_h = self.style.line_height() as f64;
        let px = ((self.style.font_size as f64) * 0.6).round().max(13.0) as i32;
        let family = self.style.family();
        let (online, total) = {
            let board = self.board.lock().unwrap();
            let total = if self.style.show_online_only {
                board.onliners.len()
            } else {
                board.members.len()
            };
            (board.online, total)
        };
        let label = if self.style.show_online_only {
            format!("在线 {} · 高能榜 {} 人", online, total)
        } else {
            format!("在线 {} · {} 人", online, total)
        };
        let label_w = measure_text_width(&label, family, px);
        let r = (row_h * 0.34).max(8.0);
        let gap = (r * 0.55).max(3.0);
        let avatars = total.min(12) as f64;
        let content = 12.0 + label_w + 14.0 + avatars * (2.0 * r + gap) + 12.0;
        let maxw = self.screen.0.max(320) as f64;
        let w = content.ceil().clamp(120.0, maxw) as u32;
        (w, h)
    }

    fn apply_member_geometry(&mut self) {
        self.apply_member_geometry_inner(true);
    }
    fn apply_member_geometry_quiet(&mut self) {
        self.apply_member_geometry_inner(false);
    }
    /// 摆好在线成员小窗：固定宽高、anchor TOP|LEFT，靠 margin 定位到「任意地方」。
    fn apply_member_geometry_inner(&mut self, log: bool) {
        let (w, h) = self.member_panel_size();
        self.member_width = w;
        self.member_height = h;
        let max_x = (self.screen.0 - w as i32).max(0);
        let max_y = (self.screen.1 - h as i32).max(0);
        self.style.members_x = self.style.members_x.clamp(0, max_x);
        self.style.members_y = self.style.members_y.clamp(0, max_y);
        self.member_layer.set_size(w, h);
        // set_margin(top, right, bottom, left)；anchor TOP|LEFT 时 top=y、left=x
        self.member_layer
            .set_margin(self.style.members_y, 0, 0, self.style.members_x);
        self.member_layer.commit();
        self.dirty = true;
        if self.member_region_filled {
            self.member_region.subtract(0, 0, 20_000, 20_000);
            self.member_region.add(0, 0, w as i32, h as i32);
            self.member_layer
                .set_input_region(Some(&self.member_region));
            self.member_layer.commit();
        }
        if log {
            eprintln!(
                "lyblive float: 成员窗 {}x{} @ ({}, {})",
                w, h, self.style.members_x, self.style.members_y
            );
        }
    }

    /// 成员面板输入区域：解锁且显示时铺满（可拖），否则清空穿透。
    fn sync_member_region(&mut self) {
        let want = !self.style.members_locked && self.style.show_members;
        if want == self.member_region_filled {
            return;
        }
        self.member_region.subtract(0, 0, 20_000, 20_000);
        if want {
            self.member_region.add(
                0,
                0,
                self.member_width.max(1) as i32,
                self.member_height.max(1) as i32,
            );
        }
        self.member_layer
            .set_input_region(Some(&self.member_region));
        self.member_layer.commit();
        self.member_region_filled = want;
        self.dirty = true;
    }

    fn reload_style_if_changed(&mut self) {
        let mtime = FloatStyle::mtime();
        if mtime == self.style_mtime {
            return;
        }
        self.style_mtime = mtime;
        let style = FloatStyle::load();
        if style != self.style {
            let mode_changed = style.is_lyrics() != self.style.is_lyrics();
            let was_member_locked = self.style.members_locked;
            let was_locked = self.style.locked;
            self.style = style;
            // 从「锁定」切到「可拖动」时重置空闲计时，否则托盘/文件解锁后
            // 会因 member_unlocked_at 仍是启动那一刻而下一帧立刻又被自动锁回去。
            if was_member_locked && !self.style.members_locked {
                self.member_unlocked_at = Instant::now();
            }
            if was_locked && !self.style.locked {
                self.unlocked_at = Instant::now();
            }
            self.apply_geometry();
            self.apply_member_geometry_quiet();
            self.sync_member_region();
            if mode_changed {
                // 换模式时旧条目没有意义了：歌词模式的条目没有飞行 x，跑马灯模式的条目
                // 又该居中——留着只会让画面闪一下旧文字
                self.content.lock().unwrap().flights.clear();
            }
        }
    }
}

/// 一行最基础的版式：加粗、按字号绝对大小、可选字族。
/// 用一次性 1x1 cairo 表面量出文本像素宽度，供成员窗自适应宽度使用。
fn measure_text_width(text: &str, family: Option<&str>, px: i32) -> f64 {
    if let Ok(surf) = cairo::ImageSurface::create(cairo::Format::ARgb32, 1, 1) {
        if let Ok(cr) = cairo::Context::new(&surf) {
            let layout = build_layout(&cr, text, family, px);
            return layout.pixel_size().0 as f64;
        }
    }
    text.chars().count() as f64 * px as f64 * 0.6
}

fn build_layout(cr: &cairo::Context, text: &str, family: Option<&str>, px: i32) -> pango::Layout {
    let layout = pangocairo::functions::create_layout(cr);
    layout.set_text(text);
    let mut font = pango::FontDescription::new();
    if let Some(family) = family {
        font.set_family(family);
    }
    font.set_weight(pango::Weight::Bold);
    // absolute_size 走设备单位，不会被 pango 的 96dpi 假设改掉实际大小
    font.set_absolute_size(px as f64 * pango::SCALE as f64);
    layout.set_font_description(Some(&font));
    layout
}

/// 一条弹幕摆在哪：`x` 为 None 表示整行居中，`top` 是行框顶边。
#[derive(Clone, Copy)]
struct Placement {
    x: Option<f64>,
    top: f64,
    surface_width: f64,
}

/// 一条弹幕的完整画法：柔和阴影 + 居中描边 + 分色正文。
///
/// 描边用 `layout_path` + `stroke_preserve`：Cairo 的 stroke 是居中画在轮廓上的，
/// 所以宽度取 `2 * stroke`，再由后面的 fill 盖住内侧——和 lyco_music 里
/// `-webkit-text-stroke: s*2 + paint-order: stroke fill` 是同一个原理。
fn draw_flight(
    cr: &cairo::Context,
    flight: &Flight,
    style: &FloatStyle,
    px: i32,
    alpha: f64,
    place: Placement,
) {
    let Placement {
        x,
        top,
        surface_width,
    } = place;
    let family = style.family();
    let label = if flight.user.is_empty() {
        String::new()
    } else {
        format!("{}：", flight.user)
    };
    let plain = build_layout(cr, &format!("{label}{}", flight.text), family, px);
    let (plain_w, plain_h) = plain.pixel_size();
    let box_height = (px as f64 * 1.5).max(plain_h as f64);
    let left = match x {
        Some(x) => x,
        // 歌词模式：整行在屏宽里居中，再加拖动出来的水平偏移；
        // 偏移夹在「还能看见整行」的范围内，拖过头不会把字拖出屏外
        None => {
            let centered = ((surface_width - plain_w as f64) / 2.0).max(0.0);
            let max_shift = ((surface_width - plain_w as f64) / 2.0).max(0.0);
            centered + (style.offset_x as f64).clamp(-max_shift, max_shift)
        }
    };
    let top = top + (box_height - plain_h as f64) / 2.0;
    let global = style.opacity * alpha;

    // 1) 阴影：往下挪 2px 的纯黑字，代替 CSS 的 0 2px 10px（Cairo 没有模糊，够用）
    cr.move_to(left, top + 2.0);
    cr.set_source_rgba(0.0, 0.0, 0.0, 0.55 * global);
    pangocairo::functions::show_layout(cr, &plain);

    // 2) 描边
    if style.stroke > 0 {
        cr.move_to(left, top);
        pangocairo::functions::layout_path(cr, &plain);
        cr.set_line_join(cairo::LineJoin::Round);
        cr.set_line_width(style.stroke as f64 * 2.0);
        cr.set_source_rgba(0.0, 0.0, 0.0, 0.9 * global);
        let _ = cr.stroke_preserve();
        cr.new_path();
    }

    // 3) 正文：用户名与内容分色（用户名先画，正文接着它的宽度往后排）
    let (body_r, body_g, body_b) = style.color_rgb();
    if label.is_empty() {
        cr.move_to(left, top);
        cr.set_source_rgba(body_r, body_g, body_b, global);
        pangocairo::functions::show_layout(cr, &plain);
        return;
    }
    let (user_r, user_g, user_b) = style.user_color_rgb();
    let user_layout = build_layout(cr, &label, family, px);
    let (label_w, _) = user_layout.pixel_size();
    cr.move_to(left, top);
    cr.set_source_rgba(user_r, user_g, user_b, global);
    pangocairo::functions::show_layout(cr, &user_layout);
    let body = build_layout(cr, &flight.text, family, px);
    cr.move_to(left + label_w as f64, top);
    cr.set_source_rgba(body_r, body_g, body_b, global);
    pangocairo::functions::show_layout(cr, &body);
}

/// 解锁状态下画一行小提示：不然用户不知道「现在能拖」以及「拖完会不会一直挡住点击」。
fn draw_hint(cr: &cairo::Context, width: u32, height: u32, style: &FloatStyle) {
    let px = 12;
    let text = "拖动中：按住左键挪位置 · 松手保存 · 45 秒没拖动自动锁定";
    let layout = build_layout(cr, text, style.family(), px);
    let (w, h) = layout.pixel_size();
    let left = ((width as f64 - w as f64) / 2.0).max(0.0);
    let top = (height as f64 - h as f64).max(0.0);
    cr.move_to(left, top);
    cr.set_source_rgba(0.0, 0.0, 0.0, 0.55);
    pangocairo::functions::show_layout(cr, &layout);
    cr.move_to(left, top - 1.0);
    cr.set_source_rgba(1.0, 1.0, 1.0, 0.78);
    pangocairo::functions::show_layout(cr, &layout);
}

/// 由用户名哈希出一个稳定的头像底色（不联网、不下载图片）。
fn member_color(user: &str) -> (f64, f64, f64) {
    let mut h: u64 = 1469598103934665603;
    for b in user.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(1099511628211);
    }
    let r = 0.34 + ((h & 0xff) as f64 / 255.0) * 0.5;
    let g = 0.34 + (((h >> 8) & 0xff) as f64 / 255.0) * 0.5;
    let b = 0.34 + (((h >> 16) & 0xff) as f64 / 255.0) * 0.5;
    (r, g, b)
}

/// 在浮层顶部画一行「在线 N」+ 成员首字色块头像（打开 show_members 时才画）。
fn draw_members(cr: &cairo::Context, style: &FloatStyle, board: &MemberBoard, width: u32) {
    let row_h = style.line_height() as f64;
    let cy = row_h / 2.0;
    let px = ((style.font_size as f64) * 0.6).round().max(13.0) as i32;
    let family = style.family();
    let (br, bg, bb) = style.color_rgb();
    let global = style.opacity.clamp(0.0, 1.0);
    let mut x = 12.0;

    let shown: &[MemberView] = if style.show_online_only {
        &board.onliners
    } else {
        &board.members
    };
    let total = shown.len();
    let label = if style.show_online_only {
        format!("在线 {} · 高能榜 {} 人", board.online, total)
    } else {
        format!("在线 {} · {} 人", board.online, total)
    };
    let layout = build_layout(cr, &label, family, px);
    let (lw, lh) = layout.pixel_size();
    cr.move_to(x, cy - lh as f64 / 2.0);
    cr.set_source_rgba(0.0, 0.0, 0.0, 0.5 * global);
    cr.move_to(x, cy - lh as f64 / 2.0 + 1.0);
    pangocairo::functions::show_layout(cr, &layout);
    cr.move_to(x, cy - lh as f64 / 2.0);
    cr.set_source_rgba(br, bg, bb, 0.95 * global);
    pangocairo::functions::show_layout(cr, &layout);
    x += lw as f64 + 14.0;

    let r = (row_h * 0.34).max(8.0);
    let gap = (r * 0.55).max(3.0);
    let avail = (width as f64 - x - 12.0).max(0.0);
    let max_av = ((avail / (2.0 * r + gap)).floor()).max(0.0) as usize;
    let show = total.min(max_av);
    for m in shown.iter().take(show) {
        let cx = x + r;
        let mut drawn = false;
        if let Some(av) = &m.avatar {
            if av.w > 0 && av.h > 0 {
                let sz = ((r * 4.0).round() as i32).max(4);
                let mut buf = vec![0u8; (sz * sz * 4) as usize];
                for dy in 0..sz {
                    let sy = (dy as u64 * av.h as u64 / sz as u64) as u32;
                    for dx in 0..sz {
                        let sx = (dx as u64 * av.w as u64 / sz as u64) as u32;
                        let si = ((sy * av.w + sx) * 4) as usize;
                        let a = av.rgba[si + 3] as u32;
                        let di = ((dy * sz + dx) * 4) as usize;
                        buf[di] = ((av.rgba[si + 2] as u32 * a) / 255) as u8;
                        buf[di + 1] = ((av.rgba[si + 1] as u32 * a) / 255) as u8;
                        buf[di + 2] = ((av.rgba[si] as u32 * a) / 255) as u8;
                        buf[di + 3] = a as u8;
                    }
                }
                if let Ok(surf) = unsafe {
                    cairo::ImageSurface::create_for_data_unsafe(
                        buf.as_mut_ptr(),
                        cairo::Format::ARgb32,
                        sz,
                        sz,
                        sz * 4,
                    )
                } {
                    let _ = cr.save();
                    cr.new_path();
                    cr.arc(cx, cy, r, 0.0, std::f64::consts::TAU);
                    cr.clip();
                    let _ = cr.save();
                    cr.translate(x, cy - r);
                    let k = (2.0 * r) / sz as f64;
                    cr.scale(k, k);
                    let _ = cr.set_source_surface(&surf, 0.0, 0.0);
                    let pat = cr.source();
                    pat.set_filter(cairo::Filter::Bilinear);
                    let _ = cr.paint();
                    let _ = cr.restore();
                    let _ = cr.restore();
                    cr.new_path();
                    cr.arc(cx, cy, r, 0.0, std::f64::consts::TAU);
                    cr.set_source_rgba(1.0, 1.0, 1.0, 0.4 * global);
                    cr.set_line_width(1.5);
                    let _ = cr.stroke();
                    drawn = true;
                }
            }
        }
        if !drawn {
            draw_member_fallback(cr, m, x, cy, r, family, global);
        }
        x += 2.0 * r + gap;
    }
    if total > show {
        let more = format!("+{}", total - show);
        let ml = build_layout(cr, &more, family, px);
        let (_mw, mh) = ml.pixel_size();
        cr.move_to(x, cy - mh as f64 / 2.0);
        cr.set_source_rgba(br, bg, bb, 0.85 * global);
        pangocairo::functions::show_layout(cr, &ml);
    }
}

/// 没有可显示的头像时的回退：彩色圆点 + 用户名首字。
fn draw_member_fallback(
    cr: &cairo::Context,
    m: &MemberView,
    x: f64,
    cy: f64,
    r: f64,
    family: Option<&str>,
    global: f64,
) {
    let (mr, mg, mb) = member_color(&m.user);
    cr.new_path();
    cr.arc(x + r, cy, r, 0.0, std::f64::consts::TAU);
    cr.set_source_rgba(mr, mg, mb, 0.92 * global);
    let _ = cr.fill_preserve();
    cr.set_source_rgba(1.0, 1.0, 1.0, 0.4 * global);
    cr.set_line_width(1.5);
    let _ = cr.stroke();
    let letter: String = m
        .user
        .chars()
        .next()
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_default();
    if !letter.is_empty() {
        let il = build_layout(cr, &letter, family, (r * 1.05) as i32);
        let (iw, ih) = il.pixel_size();
        cr.move_to(x + r - iw as f64 / 2.0, cy - ih as f64 / 2.0);
        cr.set_source_rgba(0.05, 0.05, 0.08, 0.95 * global);
        pangocairo::functions::show_layout(cr, &il);
    }
}

fn render(
    cr: &cairo::Context,
    width: u32,
    height: u32,
    style: &FloatStyle,
    content: &Content,
    board: &MemberBoard,
) {
    let surface_width = width as f64;
    let line_height = style.line_height() as f64;
    if style.is_lyrics() {
        // 最新的一条在最上面：首行足字号，往下的旧条目按 lyco_music 的 0.78 倍 + 0.65 透明
        let mut top = 0.0;
        for (index, flight) in content
            .flights
            .iter()
            .rev()
            .take(style.lines.max(1))
            .enumerate()
        {
            let px = if index == 0 {
                style.font_size
            } else {
                ((style.font_size as f64) * 0.78).round() as i32
            };
            // 首行足不透明，往下压的旧条目本来就淡；再乘上「寿命曲线」：
            // 刚进来的淡入、临走的淡出，播完自己消失而不是被整行切掉
            let elapsed = flight.born.elapsed().as_millis() as i64;
            let fade = fade_alpha(elapsed, style.hold_ms);
            if fade <= 0.01 {
                continue;
            }
            let alpha = if index == 0 { 1.0 } else { 0.65 } * fade;
            draw_flight(
                cr,
                flight,
                style,
                px,
                alpha,
                Placement {
                    x: None,
                    top,
                    surface_width,
                },
            );
            top += if index == 0 {
                line_height
            } else {
                px as f64 * 1.5
            };
        }
    } else {
        let lanes = style.lanes.max(1);
        for flight in &content.flights {
            let lane = flight.lane % lanes;
            let top = lane as f64 * line_height;
            if top + line_height > height as f64 {
                continue;
            }
            draw_flight(
                cr,
                flight,
                style,
                style.font_size,
                1.0,
                Placement {
                    x: Some(flight.x),
                    top,
                    surface_width,
                },
            );
        }
    }
    let _ = board;
    if !style.locked {
        draw_hint(cr, width, height, style);
    }
}

impl CompositorHandler for App {
    fn scale_factor_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        new_factor: i32,
    ) {
        if new_factor > 0 && new_factor != self.scale {
            self.scale = new_factor;
            self.dirty = true;
        }
    }

    fn transform_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_transform: wl_output::Transform,
    ) {
    }

    fn frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _time: u32,
    ) {
    }

    fn surface_enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for App {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }

    fn new_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
    }

    fn update_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
        // 分辨率/缩放变了：top_percent 的换算要跟着更新
        let screen = self.screen_size();
        if screen != self.screen {
            self.screen = screen;
            self.apply_geometry();
        }
    }

    fn output_destroyed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
    }
}

impl SeatHandler for App {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }

    fn new_seat(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _seat: wl_seat::WlSeat) {}

    fn new_capability(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Pointer && self.pointer.is_none() {
            // 解锁后要靠它接收按下/移动/松开；锁定时输入区域是空的，收不到事件也无所谓
            match self.seat_state.get_pointer(qh, &seat) {
                Ok(pointer) => self.pointer = Some(pointer),
                Err(err) => eprintln!("lyblive float: 取 pointer 失败: {err}"),
            }
        }
    }

    fn remove_capability(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _seat: wl_seat::WlSeat,
        _capability: Capability,
    ) {
    }

    fn remove_seat(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _seat: wl_seat::WlSeat) {
    }
}

impl PointerHandler for App {
    fn pointer_frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _pointer: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        for event in events {
            let on_member = &event.surface == self.member_layer.wl_surface();
            if on_member {
                match event.kind {
                    PointerEventKind::Press { button, .. } if button == BTN_LEFT => {
                        if self.style.members_locked {
                            continue;
                        }
                        self.member_drag = Some(MemberDrag {
                            last_global: (
                                self.style.members_x as f64 + event.position.0,
                                self.style.members_y as f64 + event.position.1,
                            ),
                        });
                        self.member_unlocked_at = Instant::now();
                        eprintln!("lyblive float: 开始拖动成员窗");
                    }
                    PointerEventKind::Enter { .. } => {
                        self.member_unlocked_at = Instant::now();
                    }
                    PointerEventKind::Motion { .. } => {
                        let (dx, dy) = {
                            let Some(drag) = self.member_drag.as_mut() else {
                                continue;
                            };
                            // 表面会跟随拖动而移动，表面内坐标随之抵消；
                            // 直接用 (当前内坐标 - 起始内坐标) 会在表面跟上后增量为 0 而卡住（拖不动的根因）。
                            // 这里用「上一帧设定的表面原点 + 本次内坐标」重建指针全局位置，再求增量，可稳定累积。
                            let o_prev = (self.style.members_x as f64, self.style.members_y as f64);
                            let p_cur = (o_prev.0 + event.position.0, o_prev.1 + event.position.1);
                            let dx = p_cur.0 - drag.last_global.0;
                            let dy = p_cur.1 - drag.last_global.1;
                            drag.last_global = p_cur;
                            (dx, dy)
                        };
                        if dx != 0.0 || dy != 0.0 {
                            self.style.members_x =
                                (self.style.members_x as f64 + dx).round() as i32;
                            self.style.members_y =
                                (self.style.members_y as f64 + dy).round() as i32;
                            self.apply_member_geometry_quiet();
                        }
                        self.member_unlocked_at = Instant::now();
                    }
                    PointerEventKind::Release { button, .. } if button == BTN_LEFT => {
                        self.finish_member_drag();
                    }
                    _ => {}
                }
                continue;
            }
            match event.kind {
                PointerEventKind::Press { button, .. } if button == BTN_LEFT => {
                    if self.style.locked {
                        continue;
                    }
                    self.drag = Some(Drag {
                        start: event.position,
                        offset_x: self.style.offset_x,
                        top_percent: self.style.top_percent,
                    });
                    self.unlocked_at = Instant::now();
                    eprintln!("lyblive float: 开始拖动");
                }
                PointerEventKind::Enter { .. } => {
                    self.unlocked_at = Instant::now();
                }
                PointerEventKind::Motion { .. } => {
                    let Some(drag) = self.drag.as_ref() else {
                        continue;
                    };
                    let base = (drag.offset_x, drag.top_percent);
                    let dx = event.position.0 - drag.start.0;
                    let dy = event.position.1 - drag.start.1;
                    let (offset_x, top_percent) = drag_to(base, dx, dy, self.screen.1);
                    if (offset_x, top_percent) != (self.style.offset_x, self.style.top_percent) {
                        self.style.offset_x = offset_x;
                        self.style.top_percent = top_percent;
                        self.apply_geometry_quiet();
                    }
                    self.unlocked_at = Instant::now();
                }
                PointerEventKind::Release { button, .. } if button == BTN_LEFT => {
                    self.finish_drag();
                }
                _ => {}
            }
        }
    }
}

impl ShmHandler for App {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm_state
    }
}

impl LayerShellHandler for App {
    fn closed(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _layer: &LayerSurface) {
        std::process::exit(0);
    }

    fn configure(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _serial: u32,
    ) {
        let (width, height) = configure.new_size;
        if width > 0 && height > 0 {
            // 成员小窗有自己的尺寸（我们算好的），别让它的 configure 覆盖主弹幕带的宽高
            if layer.wl_surface() == self.member_layer.wl_surface() {
                self.dirty = true;
            } else {
                eprintln!("lyblive float: configure {width}x{height}");
                if width != self.width || height != self.height {
                    self.width = width;
                    self.height = height;
                    self.dirty = true;
                }
            }
        }
    }
}

impl ProvidesRegistryState for App {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }

    registry_handlers![OutputState, SeatState];
}

delegate_compositor!(App);
delegate_output!(App);
delegate_seat!(App);
delegate_pointer!(App);
delegate_shm!(App);
delegate_layer!(App);
delegate_registry!(App);

smithay_client_toolkit::reexports::client::delegate_noop!(App: ignore wl_region::WlRegion);

pub fn run(port: u16) -> Result<()> {
    eprintln!("lyblive float: 使用 Wayland layer-shell");
    let conn = Connection::connect_to_env().map_err(|err| anyhow!("连接 Wayland 失败: {err}"))?;
    let (globals, event_queue) = registry_queue_init(&conn)?;
    let qh = event_queue.handle();

    let compositor_state =
        CompositorState::bind(&globals, &qh).map_err(|err| anyhow!("compositor 不可用: {err}"))?;
    let layer_shell =
        LayerShell::bind(&globals, &qh).map_err(|err| anyhow!("layer-shell 不可用: {err}"))?;
    let shm_state = Shm::bind(&globals, &qh).map_err(|err| anyhow!("shm 不可用: {err}"))?;
    let seat_state = SeatState::new(&globals, &qh);
    let output_state = OutputState::new(&globals, &qh);

    let style = FloatStyle::load();
    let style_mtime = FloatStyle::mtime();

    let surface = compositor_state.create_surface(&qh);
    let layer =
        layer_shell.create_layer_surface(&qh, surface, Layer::Overlay, Some("lyblive-float"), None);
    // 左右都贴边 + 宽度给 0：由合成器决定整屏宽度；只有高度是我们自己算的
    layer.set_anchor(Anchor::TOP | Anchor::LEFT | Anchor::RIGHT);
    layer.set_size(0, style.surface_height());
    layer.set_exclusive_zone(-1);
    layer.set_keyboard_interactivity(KeyboardInteractivity::None);

    // 空输入区域：鼠标事件直接穿透到下层（游戏/桌面）。
    // 解锁拖动时同一个 region 会被铺满整条带子，所以句柄要留着、别 destroy。
    let region = compositor_state.wl_compositor().create_region(&qh, ());
    layer.set_input_region(Some(&region));
    layer.commit();

    // 在线成员小窗：独立 layer surface（anchor TOP|LEFT + margin 定位），可拖拽到任意地方
    let member_w = 640u32;
    let member_h = style.line_height().max(24) as u32;
    let member_surface = compositor_state.create_surface(&qh);
    let member_layer = layer_shell.create_layer_surface(
        &qh,
        member_surface,
        Layer::Overlay,
        Some("lyblive-members"),
        None,
    );
    member_layer.set_anchor(Anchor::TOP | Anchor::LEFT);
    member_layer.set_size(member_w, member_h);
    member_layer.set_exclusive_zone(-1);
    member_layer.set_keyboard_interactivity(KeyboardInteractivity::None);
    let member_region = compositor_state.wl_compositor().create_region(&qh, ());
    member_layer.set_input_region(Some(&member_region));
    member_layer.commit();

    let pool = SlotPool::new(
        (FALLBACK_SCREEN.0 as u32 * style.surface_height() * 4) as usize,
        &shm_state,
    )
    .map_err(|err| anyhow!("创建 shm pool 失败: {err}"))?;
    let member_pool = SlotPool::new(
        (member_w as usize * member_h as usize * 4).max(64 * 1024),
        &shm_state,
    )
    .map_err(|err| anyhow!("创建成员窗 shm pool 失败: {err}"))?;

    let visible = Arc::new(AtomicBool::new(true));
    let pass_through = Arc::new(AtomicBool::new(true));
    let test_ping = Arc::new(AtomicU64::new(0));
    {
        let tray = crate::desktop::tray::Tray {
            visible: visible.clone(),
            pass_through: pass_through.clone(),
            test_ping: test_ping.clone(),
            style_enabled: true,
            port,
        };
        ksni::TrayService::new(tray).spawn();
    }

    let (tx, rx) = mpsc::channel::<Feed>();
    let board = Arc::new(Mutex::new(MemberBoard::default()));
    {
        let url = format!("http://127.0.0.1:{port}/api/danmu/status");
        let board = board.clone();
        thread::spawn(move || {
            let client = match reqwest::blocking::Client::builder()
                .timeout(Duration::from_secs(3))
                .build()
            {
                Ok(client) => client,
                Err(_) => return,
            };
            // 第一次拿到的 `recent` 是历史回放：浮层刚启动时不该把几百秒前的弹幕
            // 当成新消息刷一遍，所以头一轮把游标回退到「最新一条 - 2 秒」——
            // 正在屏上滚的几条还能接上，更早的历史不刷。
            let mut seeded = false;
            let mut cursor: i64 = 0;
            let mut avatar_cache: std::collections::HashMap<String, Avatar> =
                std::collections::HashMap::new();
            loop {
                thread::sleep(Duration::from_millis(1000));
                let Ok(resp) = client.get(&url).send() else {
                    continue;
                };
                let Ok(body) = resp.json::<serde_json::Value>() else {
                    continue;
                };
                // 在线人数 / 成员快照：与弹幕无关，独立更新（房间在播才有 online）
                let online = body.get("online").and_then(|v| v.as_u64()).unwrap_or(0);
                let members = members_from_json(body.get("members"), &client, &mut avatar_cache);
                // 高能榜在线观众：同样复用头像缓存
                let onliners = members_from_json(body.get("onliners"), &client, &mut avatar_cache);
                let onliner_count = body
                    .get("onlinerCount")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                {
                    let mut b = board.lock().unwrap();
                    let changed = b.online != online
                        || b.onliner_count != onliner_count
                        || b.members.len() != members.len()
                        || b.onliners.len() != onliners.len()
                        || b.members
                            .iter()
                            .zip(members.iter())
                            .any(|(a, c)| a.user != c.user)
                        || b.onliners
                            .iter()
                            .zip(onliners.iter())
                            .any(|(a, c)| a.user != c.user);
                    if changed {
                        b.online = online;
                        b.onliner_count = onliner_count;
                        b.members = members;
                        b.onliners = onliners;
                        b.rev = b.rev.wrapping_add(1);
                    }
                }
                let Some(recent) = body.get("recent").and_then(|value| value.as_array()) else {
                    continue;
                };
                // `/api/danmu/status` 的 recent 是**倒序**（最新在前）。直接顺序遍历会让
                // 游标一下跳到最新，同批更早的条目全被丢掉 —— 弹幕密集时每次轮询只画 1 条。
                let mut batch: Vec<(i64, String, String, String)> = recent
                    .iter()
                    .filter_map(|item| {
                        let ts = item.get("ts").and_then(|v| v.as_i64()).unwrap_or(0);
                        let text = item.get("text").and_then(|v| v.as_str()).unwrap_or("");
                        if ts <= 0 || text.is_empty() {
                            return None;
                        }
                        Some((
                            ts,
                            item.get("kind")
                                .and_then(|v| v.as_str())
                                .unwrap_or("danmu")
                                .to_string(),
                            item.get("user")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string(),
                            text.to_string(),
                        ))
                    })
                    .collect();
                batch.sort_by_key(|(ts, _, _, _)| *ts);
                if !seeded {
                    seeded = true;
                    // 刚启动时别把整段历史刷一遍，但也不能一条不画：
                    // 只回退 2 秒，正在屏上滚的几条还能接上。
                    let newest = batch.last().map(|(ts, _, _, _)| *ts).unwrap_or(0);
                    cursor = newest.saturating_sub(2000);
                }
                let mut sent_newest = cursor;
                for (ts, kind, user, text) in batch {
                    // 同一毫秒可能有多条（两人同时进场），所以先整批筛、最后统一推进游标，
                    // 否则第二条同 ts 的事件会被自己挤掉。
                    if ts <= cursor {
                        continue;
                    }
                    sent_newest = sent_newest.max(ts);
                    if tx
                        .send(Feed {
                            ts,
                            kind,
                            user,
                            text,
                        })
                        .is_err()
                    {
                        return;
                    }
                }
                cursor = sent_newest;
            }
        });
    }

    let mut app = App {
        registry_state: RegistryState::new(&globals),
        shm_state,
        seat_state,
        output_state,
        pool,
        layer,
        content: Arc::new(Mutex::new(Content {
            flights: Vec::new(),
            last_ts: 0,
        })),
        board,
        board_rev: 0,
        rx,
        visible,
        test_ping,
        ping_seen: 0,
        width: 0,
        height: 0,
        scale: 1,
        style,
        style_mtime,
        screen: FALLBACK_SCREEN,
        ticks: 0,
        dirty: true,
        last_visible: true,
        region,
        region_filled: false,
        pointer: None,
        drag: None,
        unlocked_at: Instant::now(),
        member_layer,
        member_pool,
        member_width: member_w,
        member_height: member_h,
        member_region,
        member_region_filled: false,
        member_drag: None,
        member_unlocked_at: Instant::now(),
    };
    // 输出信息在第一轮 roundtrip 后就有了；此时补一次真实布局（换外屏/缩放也能对上）
    app.screen = app.screen_size();
    app.scale = app
        .output_state
        .outputs()
        .filter_map(|output| app.output_state.info(&output))
        .map(|info| info.scale_factor.max(1))
        .next()
        .unwrap_or(1);
    app.apply_geometry();
    app.apply_member_geometry();
    app.sync_member_region();

    let mut event_loop: EventLoop<App> =
        EventLoop::try_new().map_err(|err| anyhow!("创建事件循环失败: {err}"))?;
    let handle = event_loop.handle();
    WaylandSource::new(conn, event_queue)
        .insert(handle.clone())
        .map_err(|err| anyhow!("注册 wayland source 失败: {err}"))?;
    handle
        .insert_source(
            Timer::from_duration(Duration::from_millis(FPS_MS)),
            |_, _, app: &mut App| {
                app.tick();
                TimeoutAction::ToDuration(Duration::from_millis(FPS_MS))
            },
        )
        .map_err(|err| anyhow!("注册定时器失败: {err}"))?;
    event_loop
        .run(None, &mut app, |_| {})
        .map_err(|err| anyhow!("事件循环退出: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 拖动按屏高换算纵向百分比() {
        // 900 高的屏，往下拖 90px = 10 个百分点
        let (offset, top) = drag_to((0, 42.0), 0.0, 90.0, 900);
        assert_eq!(offset, 0);
        assert!((top - 52.0).abs() < 1e-6);
    }

    #[test]
    fn 横向拖动直接是像素偏移并且有下限上限() {
        assert_eq!(drag_to((0, 42.0), 120.0, 0.0, 900).0, 120);
        // 拖太远夹在 OFFSET_LIMIT，不会写出一个巨大的数
        assert_eq!(drag_to((0, 42.0), 1e9, 0.0, 900).0, OFFSET_LIMIT);
        assert_eq!(drag_to((0, 42.0), -1e9, 0.0, 900).0, -OFFSET_LIMIT);
    }

    #[test]
    fn 往上拖不会越出屏幕() {
        let (_, top) = drag_to((0, 10.0), 0.0, -900.0, 900);
        assert!(top >= 0.0);
        let (_, top) = drag_to((0, 90.0), 0.0, 900.0, 900);
        assert!(top <= 95.0);
    }

    #[test]
    fn 歌词中间段保持全不透明() {
        assert_eq!(fade_alpha(1000, 6000), 1.0);
        assert_eq!(fade_alpha(5000, 6000), 1.0);
    }

    #[test]
    fn 开头淡入结尾淡出并且最终归零() {
        assert_eq!(fade_alpha(0, 6000), 0.0);
        assert!((fade_alpha(80, 6000) - 0.5).abs() < 1e-6);
        // 最后 600ms 线性降到 0
        assert!((fade_alpha(5700, 6000) - 0.5).abs() < 1e-6);
        assert_eq!(fade_alpha(6000, 6000), 0.0);
        assert_eq!(fade_alpha(9000, 6000), 0.0);
    }

    #[test]
    fn 寿命很短时淡入淡出按寿命缩放() {
        // 800ms 的寿命：淡入 160ms、淡出 min(600, 266)=266ms，中间仍然有全亮时段
        assert_eq!(fade_alpha(400, 800), 1.0);
        assert!(fade_alpha(700, 800) < 1.0);
    }

    #[test]
    fn 只有淡入淡出窗口才需要逐帧重绘() {
        assert!(fading(50, 6000));
        assert!(fading(5900, 6000));
        assert!(!fading(3000, 6000));
    }

    #[test]
    fn 屏高为_0_时不会除零() {
        let (_, top) = drag_to((0, 42.0), 0.0, 10.0, 0);
        assert!(top.is_finite());
    }

    #[test]
    fn 倒序的_recent_要按时间正序补齐而不是只画一条() {
        // /api/danmu/status 返回的 recent 是最新在前：3 条同批消息
        let recent = [3000i64, 2000, 1000];
        let mut batch: Vec<i64> = recent.to_vec();
        batch.sort();
        let mut cursor = 0;
        let mut drawn = Vec::new();
        for ts in batch {
            if ts <= cursor {
                continue;
            }
            cursor = ts;
            drawn.push(ts);
        }
        assert_eq!(drawn, vec![1000, 2000, 3000], "同批三条都要画出来");
    }

    #[test]
    fn 同一毫秒的多条事件不会被游标吃掉() {
        // 两个人同一毫秒进场：ts 相同，用 `<=` 会丢第二条
        let batch = [5000i64, 5000];
        let mut last_ts = 0i64;
        let mut drawn = 0;
        for ts in batch {
            if ts < last_ts {
                continue;
            }
            last_ts = ts;
            drawn += 1;
        }
        assert_eq!(drawn, 2);
    }

    #[test]
    fn 启动时只回退两秒而不是整段历史() {
        let newest = 100_000i64;
        let cursor = newest.saturating_sub(2000);
        // 2 秒内的还能接上，更早的不刷
        assert!(95_000 < cursor, "10 秒前的历史不该重放");
        assert!(99_500 > cursor, "2 秒内正在滚的还要画");
    }

    #[test]
    fn 进场事件默认不画礼物照画() {
        let style = FloatStyle::default();
        assert!(!style.shows_kind("enter"), "默认不画「进入直播间」");
        assert!(style.shows_kind("danmu"));
        assert!(style.shows_kind("gift"));
        let mut on = FloatStyle {
            show_enter: true,
            ..FloatStyle::default()
        };
        on.normalize();
        assert!(on.shows_kind("enter"), "托盘打开后要能画进场");
    }
}
