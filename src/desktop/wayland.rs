//! Wayland layer-shell 悬浮弹幕层：位于 KWin 全屏窗口之上，透明、默认鼠标穿透。
//!
//! GTK/X11 的 DOCK 窗口会被 KWin 的全屏层盖住（全屏游戏看不到弹幕）；layer-shell
//! 的 Overlay 层在全屏之上，是 KDE Wayland 下唯一可靠的层级。
//!
//! 观感（字号/字体/颜色/描边/模式/位置）来自 [`FloatStyle`]，绘制线程按文件 mtime
//! 热重载，托盘里点一下立刻生效。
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
    wl_output, wl_region, wl_seat, wl_shm, wl_surface,
};
use smithay_client_toolkit::reexports::client::{
    globals::registry_queue_init, Connection, QueueHandle,
};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState},
    delegate_compositor, delegate_layer, delegate_output, delegate_registry, delegate_seat,
    delegate_shm,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{Capability, SeatHandler, SeatState},
    shell::{
        wlr_layer::{
            Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure,
        },
        WaylandSurface,
    },
    shm::{slot::SlotPool, Shm, ShmHandler},
};

use crate::desktop::float_style::FloatStyle;

const FPS_MS: u64 = 16;
/// 样式文件轮询：每 30 帧（≈0.5 秒）看一次 mtime。人点完菜单到看见变化就是这个延迟。
const STYLE_POLL_TICKS: u64 = 30;
/// 队列上限：房间爆火时别让内存无限长
const MAX_FLIGHTS: usize = 64;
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

struct Content {
    flights: Vec<Flight>,
    last_ts: i64,
}

struct App {
    registry_state: RegistryState,
    shm_state: Shm,
    seat_state: SeatState,
    output_state: OutputState,
    pool: SlotPool,
    layer: LayerSurface,
    content: Arc<Mutex<Content>>,
    rx: mpsc::Receiver<(i64, String, String)>,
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
}

impl App {
    fn tick(&mut self) {
        self.ticks += 1;
        if self.ticks.is_multiple_of(STYLE_POLL_TICKS) {
            self.reload_style_if_changed();
        }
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

        let animated = !self.style.is_lyrics();
        if !animated && !self.dirty {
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
                    render(&cr, self.width, self.height, &style, &content);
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
    }

    /// 把轮询线程送来的弹幕和托盘的「测试弹幕」搬进队列；有新内容就标脏。
    fn pump_input(&mut self) {
        let content_arc = self.content.clone();
        let mut content = content_arc.lock().unwrap();
        let lanes = self.style.lanes.max(1);
        let width = self.width as f64;
        let mut changed = false;
        while let Ok((ts, user, text)) = self.rx.try_recv() {
            if ts <= content.last_ts {
                continue;
            }
            if text.is_empty() {
                // 游标消息：只用来对齐 last_ts，不画
                content.last_ts = ts;
                continue;
            }
            content.last_ts = ts;
            eprintln!("lyblive float(wayland): +1 user={user} text={text}");
            let lane = content.flights.len() % lanes;
            content.flights.push(Flight::new(user, text, width, lane));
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
        let height = self.style.surface_height();
        let screen_height = self.screen.1.max(1) as f64;
        let top = (screen_height * self.style.top_percent / 100.0).round();
        let top = top.clamp(0.0, screen_height - 1.0) as i32;
        self.layer.set_size(0, height);
        self.layer.set_margin(top, 0, 0, 0);
        self.layer.commit();
        self.height = height;
        self.dirty = true;
        eprintln!(
            "lyblive float: 布局 {}x{} @ y={top}（{}）",
            self.width,
            height,
            self.style.summary()
        );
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
            self.style = style;
            self.apply_geometry();
            if mode_changed {
                // 换模式时旧条目没有意义了：歌词模式的条目没有飞行 x，跑马灯模式的条目
                // 又该居中——留着只会让画面闪一下旧文字
                self.content.lock().unwrap().flights.clear();
            }
        }
    }
}

/// 一行最基础的版式：加粗、按字号绝对大小、可选字族。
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
        // 歌词模式：整行在屏宽里居中
        None => ((surface_width - plain_w as f64) / 2.0).max(0.0),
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

fn render(cr: &cairo::Context, width: u32, height: u32, style: &FloatStyle, content: &Content) {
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
            let alpha = if index == 0 { 1.0 } else { 0.65 };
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
        _qh: &QueueHandle<Self>,
        _seat: wl_seat::WlSeat,
        _capability: Capability,
    ) {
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
        _layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _serial: u32,
    ) {
        let (width, height) = configure.new_size;
        if width > 0 && height > 0 {
            eprintln!("lyblive float: configure {width}x{height}");
            if width != self.width || height != self.height {
                self.width = width;
                self.height = height;
                self.dirty = true;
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

    // 空输入区域：鼠标事件直接穿透到下层（游戏/桌面）
    let region = compositor_state.wl_compositor().create_region(&qh, ());
    region.add(0, 0, 0, 0);
    layer.set_input_region(Some(&region));
    layer.commit();
    region.destroy();

    let pool = SlotPool::new(
        (FALLBACK_SCREEN.0 as u32 * style.surface_height() * 4) as usize,
        &shm_state,
    )
    .map_err(|err| anyhow!("创建 shm pool 失败: {err}"))?;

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

    let (tx, rx) = mpsc::channel::<(i64, String, String)>();
    {
        let url = format!("http://127.0.0.1:{port}/api/danmu/status");
        thread::spawn(move || {
            let client = match reqwest::blocking::Client::builder()
                .timeout(Duration::from_secs(3))
                .build()
            {
                Ok(client) => client,
                Err(_) => return,
            };
            // 第一次拿到的 `recent` 是历史回放：浮层刚启动时不该把几百秒前的弹幕
            // 当成新消息刷一遍，所以头一轮只用来对齐游标。
            let mut seeded = false;
            loop {
                thread::sleep(Duration::from_millis(1000));
                let Ok(resp) = client.get(&url).send() else {
                    continue;
                };
                let Ok(body) = resp.json::<serde_json::Value>() else {
                    continue;
                };
                let Some(recent) = body.get("recent").and_then(|value| value.as_array()) else {
                    continue;
                };
                if !seeded {
                    seeded = true;
                    // 只推进游标（空 text = 游标消息），别把历史弹幕刷出来
                    let newest = recent
                        .iter()
                        .filter_map(|item| item.get("ts").and_then(|value| value.as_i64()))
                        .max()
                        .unwrap_or(0);
                    if newest > 0 && tx.send((newest, String::new(), String::new())).is_err() {
                        return;
                    }
                    continue;
                }
                for item in recent {
                    let ts = item.get("ts").and_then(|value| value.as_i64()).unwrap_or(0);
                    let text = item
                        .get("text")
                        .and_then(|value| value.as_str())
                        .unwrap_or_default()
                        .to_string();
                    let user = item
                        .get("user")
                        .and_then(|value| value.as_str())
                        .unwrap_or_default()
                        .to_string();
                    if ts <= 0 || text.is_empty() {
                        continue;
                    }
                    if tx.send((ts, user, text)).is_err() {
                        return;
                    }
                }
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
