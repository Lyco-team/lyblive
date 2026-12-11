use std::collections::{BTreeMap, VecDeque};
use std::io::Read;
use std::net::TcpStream;
use std::sync::{Arc, RwLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::util::now_ms;

use anyhow::{anyhow, Result};
use base64::Engine as _;
use brotli::Decompressor as BrotliDecompressor;
use flate2::read::ZlibDecoder;
use serde_json::{json, Value};
use tungstenite::client::IntoClientRequest;
use tungstenite::http::header::HeaderValue;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{connect, Message, WebSocket};

use crate::state::AppState;
use crate::util::{i64_val, now_secs, obj, str_val};

#[derive(Clone, Debug)]
pub struct DanmuItem {
    pub ts: u64,
    pub kind: String,
    pub user: String,
    /// 头像 URL（B 站 CDN）；老格式消息可能为空
    pub face: String,
    pub text: String,
    /// 礼物原名（仅 gift 消息）
    pub gift_name: String,
    /// 礼物数量（仅 gift 消息，至少 1）
    pub gift_num: i64,
    /// 礼物图标 URL（仅 gift 消息）
    pub gift_icon: String,
}

/// 房间里出现过的人（弹幕/礼物/进场都算），用于「在线成员」头像墙。
/// 以用户名为键去重，ts 记录最后一次出现时间；face 可能为空。
#[derive(Clone, Debug)]
pub struct Member {
    pub user: String,
    pub face: String,
    pub ts: u64,
    pub kind: String,
}

/// 成员表上限：房间再火也就留最近这批，避免内存随开播时长线性膨胀。
const MAX_MEMBERS: usize = 500;

/// 高能榜（在线观众）条目：与「历史成员」分开存，避免把进过房间的人误当在线。
/// 3 个字段：用户名、头像、排名（浮层只用这三项；贡献分 score 类型在数字/字符串
/// 之间漂移且没有展示需求，刻意不收）。
#[derive(Clone, Debug, serde::Serialize)]
pub struct Onliner {
    pub user: String,
    pub face: String,
    pub rank: i64,
}

/// 高能榜上限：B 站通常只推前 N 名，留 200 足够兜住变体。
const MAX_ONLINERS: usize = 200;

/// 解析后的原始消息；非礼物类消息的 gift_* 字段为空。
#[derive(Default)]
struct Parsed {
    kind: String,
    user: String,
    text: String,
    face: String,
    gift_name: String,
    gift_num: i64,
    gift_icon: String,
}

#[derive(Default)]
struct PbInteract {
    uname: String,
    msg_type: i64,
    face: String,
}

fn read_varint(buf: &[u8], i: &mut usize) -> Option<u64> {
    let mut r = 0u64;
    let mut shift = 0u32;
    loop {
        let b = *buf.get(*i)?;
        *i += 1;
        r |= u64::from(b & 0x7f) << shift;
        if b & 0x80 == 0 {
            return Some(r);
        }
        shift += 7;
        if shift >= 64 {
            return None;
        }
    }
}

/// 按 `(父级路径, 字段名)` 的顺序取第一个非空字符串；父级为 `""` 表示顶层。
fn gift_first_str(d: &Value, paths: &[(&str, &str)]) -> String {
    for (parent, key) in paths {
        let target = if parent.is_empty() { d } else { obj(d, parent) };
        let value = str_val(target, key);
        if !value.is_empty() {
            return value;
        }
    }
    String::new()
}

/// 同上，取数字。
fn gift_first_num(d: &Value, paths: &[(&str, &str)]) -> i64 {
    for (parent, key) in paths {
        let target = if parent.is_empty() { d } else { obj(d, parent) };
        let value = i64_val(target, key);
        if value > 0 {
            return value;
        }
    }
    0
}

fn walk_pb(buf: &[u8], mut f: impl FnMut(u64, u64, &[u8])) {
    let mut i = 0usize;
    while i < buf.len() {
        let Some(key) = read_varint(buf, &mut i) else {
            return;
        };
        match key & 7 {
            0 => {
                let Some(v) = read_varint(buf, &mut i) else {
                    return;
                };
                f(key >> 3, v, &[]);
            }
            2 => {
                let Some(len) = read_varint(buf, &mut i) else {
                    return;
                };
                let Some(end) = i.checked_add(len as usize) else {
                    return;
                };
                if end > buf.len() {
                    return;
                }
                f(key >> 3, 0, &buf[i..end]);
                i = end;
            }
            1 => i += 8,
            5 => i += 4,
            _ => return,
        }
    }
}

// INTERACT_WORD_V2 只给 `data.pb`（base64 protobuf），用户名/类型/头像都在里面。
fn decode_interact_pb(b64: &str) -> Option<PbInteract> {
    let buf = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
    let mut out = PbInteract::default();
    let mut base: Option<Vec<u8>> = None;
    walk_pb(&buf, |field, v, bytes| match field {
        2 => out.uname = String::from_utf8_lossy(bytes).into_owned(),
        5 => out.msg_type = v as i64,
        22 => walk_pb(bytes, |f2, _, b2| {
            if f2 == 2 {
                base = Some(b2.to_vec());
            }
        }),
        _ => {}
    });
    if let Some(b) = base {
        walk_pb(&b, |field, _, bytes| match field {
            1 => {
                if out.uname.is_empty() {
                    out.uname = String::from_utf8_lossy(bytes).into_owned();
                }
            }
            2 => out.face = String::from_utf8_lossy(bytes).into_owned(),
            _ => {}
        });
    }
    Some(out)
}

/// `SEND_GIFT_V2` 的 pb 字段（按线上真实帧核对过，2026-12）：
/// 1 送礼人 uid、2 送礼人昵称、3 头像、10 礼物对象
/// （10.1 礼物 id、10.2 礼物名、10.8 金/银瓜子、10.13 数量、10.18 动作文案、
/// 10.35.1/2/5 图标 png/webp/gif）。
fn decode_gift_pb(b64: &str) -> Option<PbGift> {
    if b64.is_empty() {
        return None;
    }
    let buf = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
    let mut out = PbGift::default();
    walk_pb(&buf, |field, _v, bytes| match field {
        2 => out.uname = String::from_utf8_lossy(bytes).into_owned(),
        3 => out.face = String::from_utf8_lossy(bytes).into_owned(),
        10 => walk_pb(bytes, |f2, v2, b2| match f2 {
            2 => out.gift_name = String::from_utf8_lossy(b2).into_owned(),
            8 => out.coin = String::from_utf8_lossy(b2).into_owned(),
            13 => out.gift_num = v2 as i64,
            35 => walk_pb(b2, |f3, _v3, b3| {
                // png 优先，其次 webp、gif
                let url = String::from_utf8_lossy(b3).into_owned();
                if !url.is_empty() {
                    let better = match f3 {
                        1 => out.gift_icon.is_empty() || out.icon_rank > 1,
                        2 => out.gift_icon.is_empty() && out.icon_rank != 1,
                        5 => out.gift_icon.is_empty() && out.icon_rank == 0,
                        _ => false,
                    };
                    if better {
                        out.gift_icon = url;
                        out.icon_rank = match f3 {
                            1 => 1,
                            2 => 2,
                            5 => 3,
                            _ => 9,
                        };
                    }
                }
            }),
            _ => {}
        }),
        _ => {}
    });
    Some(out)
}

#[derive(Default, Clone, Debug)]
struct PbGift {
    uname: String,
    face: String,
    gift_name: String,
    gift_num: i64,
    gift_icon: String,
    coin: String,
    icon_rank: u8,
}

#[derive(Clone, Debug)]
pub struct Stats {
    pub danmu: u64,
    pub gift: u64,
    pub enter: u64,
    pub popularity: u64,
    pub words: BTreeMap<String, u64>,
    pub recent: VecDeque<DanmuItem>,
    /// 房间内出现过的成员（用户名 -> 最近一次出现）
    pub members: BTreeMap<String, Member>,
    /// 高能榜在线观众（按排名升序，独立于历史成员）
    pub onliners: Vec<Onliner>,
    /// 高能榜总人数（ONLINE_RANK_COUNT）
    pub onliner_count: u64,
}

impl Default for Stats {
    fn default() -> Self {
        Self {
            danmu: 0,
            gift: 0,
            enter: 0,
            popularity: 0,
            words: BTreeMap::new(),
            recent: VecDeque::with_capacity(300),
            members: BTreeMap::new(),
            onliners: Vec::new(),
            onliner_count: 0,
        }
    }
}

/// 把高能榜按排名升序导出成 JSON 数组。
fn onliners_json(list: &[Onliner]) -> Vec<Value> {
    list.iter()
        .take(MAX_ONLINERS)
        .map(|o| {
            json!({
                "user": o.user, "face": o.face, "rank": o.rank,
            })
        })
        .collect()
}

/// 把成员表按「最后出现时间倒序」导出成 JSON 数组，最多 limit 条。
fn members_json(members: &BTreeMap<String, Member>, limit: usize) -> Vec<Value> {
    let mut list: Vec<&Member> = members.values().collect();
    list.sort_by(|a, b| b.ts.cmp(&a.ts).then_with(|| a.user.cmp(&b.user)));
    list.truncate(limit);
    list.into_iter()
        .map(|m| {
            json!({
                "user": m.user, "face": m.face, "ts": m.ts, "kind": m.kind,
            })
        })
        .collect()
}

struct Runtime {
    running: bool,
    /// 正在监控的房间
    room_id: i64,
    /// 账号自己的直播间；用来在界面上区分「在看别人」
    own_room: i64,
    started_at: i64,
    stop: bool,
    generation: u64,
    worker: Option<JoinHandle<()>>,
    stats: Stats,
    subscribers: Vec<tokio::sync::mpsc::UnboundedSender<Value>>,
}

#[derive(Clone)]
pub struct DanmuHub {
    state: AppState,
    inner: Arc<RwLock<Runtime>>,
}

impl DanmuHub {
    pub fn new(state: AppState) -> Self {
        Self {
            state,
            inner: Arc::new(RwLock::new(Runtime {
                running: false,
                room_id: 0,
                own_room: 0,
                started_at: 0,
                stop: false,
                generation: 0,
                worker: None,
                stats: Stats::default(),
                subscribers: Vec::new(),
            })),
        }
    }

    pub fn status(&self) -> Value {
        let r = self.inner.read().unwrap();
        let recent: Vec<Value> = r
            .stats
            .recent
            .iter()
            .rev()
            .take(50)
            .map(|x| {
                json!({
                    "ts": x.ts, "kind": x.kind, "user": x.user, "face": x.face, "text": x.text,
                    "giftName": x.gift_name, "giftNum": x.gift_num, "giftIcon": x.gift_icon,
                })
            })
            .collect();
        let mut top: Vec<(String, u64)> =
            r.stats.words.iter().map(|(k, v)| (k.clone(), *v)).collect();
        top.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        top.truncate(10);
        let keywords: Vec<Value> = top
            .into_iter()
            .map(|(word, count)| json!({"word": word, "count": count}))
            .collect();
        let members = members_json(&r.stats.members, 60);
        json!({
            "ok": true,
            "running": r.running,
            "roomId": r.room_id,
            "ownRoom": r.own_room,
            "foreignRoom": r.own_room > 0 && r.room_id > 0 && r.room_id != r.own_room,
            "startedAt": if r.started_at > 0 { Value::from(r.started_at) } else { Value::Null },
            // 在线人数：心跳包里的人气值（和网页「人气」同一来源）
            "online": r.stats.popularity,
            // 房间里出现过的人（去重），最新出现的排前面
            // 高能榜在线观众：与历史成员分开导出，前端/浮层按需选用
            "onliners": onliners_json(&r.stats.onliners),
            "onlinerCount": r.stats.onliner_count,
            "memberCount": r.stats.members.len(),
            "members": members,
            "stats": {
                "danmu": r.stats.danmu, "gift": r.stats.gift,
                "enter": r.stats.enter, "popularity": r.stats.popularity,
                "topKeywords": keywords,
            },
            "recent": recent,
        })
    }

    /// 在线人数 + 房间成员（含头像 URL），供前端头像墙 / 悬浮层读取。
    pub fn members(&self) -> Value {
        let r = self.inner.read().unwrap();
        let list = members_json(&r.stats.members, 200);
        json!({
            "ok": true,
            "running": r.running,
            "roomId": r.room_id,
            "online": r.stats.popularity,
            "onliners": onliners_json(&r.stats.onliners),
            "onlinerCount": r.stats.onliner_count,
            "count": r.stats.members.len(),
            "members": list,
        })
    }

    pub fn subscribe(&self) -> tokio::sync::mpsc::UnboundedReceiver<Value> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut r = self.inner.write().unwrap();
        r.subscribers.retain(|s| !s.is_closed());
        r.subscribers.push(tx);
        rx
    }

    pub fn start(&self, explicit_room: Option<i64>) -> Result<i64> {
        if let Some(id) = explicit_room {
            if id <= 0 {
                anyhow::bail!("room_id 必须大于 0");
            }
        }
        let room_id = self.state.room_id(explicit_room)?;
        let session = self.state.require_login()?;
        let wbi = self.state.wbi_keys()?;
        let api = self.state.api();
        let (token, url, _port) = api.danmu_info(&session.cookie, room_id, &wbi)?;
        let buvid = api.buvid3().unwrap_or_default();
        let hub = self.clone();
        let mut r = self.inner.write().unwrap();
        self.request_stop_locked(&mut r);
        r.generation = r.generation.wrapping_add(1);
        let generation = r.generation;
        r.stop = false;
        r.running = true;
        r.room_id = room_id;
        r.own_room = self.state.room_id(None).unwrap_or(0);
        r.started_at = now_secs();
        r.stats = Stats::default();
        let worker = thread::Builder::new()
            .name("lyblive-danmu".into())
            .spawn(move || {
                hub.run_ws(room_id, session.uid, &token, &url, &buvid, generation);
            })
            .map_err(|e| anyhow!("启动弹幕线程失败: {e}"))?;
        r.worker = Some(worker);
        Ok(room_id)
    }

    pub fn stop(&self) {
        let mut r = self.inner.write().unwrap();
        self.request_stop_locked(&mut r);
        r.running = false;
        self.broadcast_locked(&r, json!({"running": false, "kind": "system", "text": "弹幕连接已停止", "ts": now_ms(), "user": ""}));
    }

    pub fn send(&self, msg: &str) -> Result<()> {
        let text = msg.trim();
        if text.is_empty() {
            anyhow::bail!("弹幕内容不能为空");
        }
        if text.chars().count() > 20 {
            anyhow::bail!("弹幕最多 20 个字符");
        }
        let room_id = {
            let r = self.inner.read().unwrap();
            if r.running && r.room_id > 0 {
                r.room_id
            } else {
                0
            }
        };
        let room_id = if room_id > 0 {
            room_id
        } else {
            self.state.room_id(None)?
        };
        let (cookie, _csrf) = self.state.require_csrf()?;
        let wbi = self.state.wbi_keys()?;
        self.state.api().send_danmu(&cookie, room_id, text, &wbi)?;
        Ok(())
    }

    /// Use the room and login that the owner saw in the confirmation, not the current monitored room.
    pub fn send_after_approval(
        &self,
        original: &crate::state::LoginSession,
        room: i64,
        text: &str,
    ) -> Result<()> {
        let wbi = self.state.wbi_keys()?;
        if self.state.room_id(None)? != room {
            anyhow::bail!("登录房间已变更，未发送弹幕");
        }
        let current = self.state.require_login()?;
        if current.uid != original.uid
            || current.cookie != original.cookie
            || current.csrf != original.csrf
            || current.room_id != room
            || original.csrf.trim().is_empty()
        {
            anyhow::bail!("登录状态已变更或不完整，未发送弹幕");
        }
        self.state
            .api()
            .send_danmu(&original.cookie, room, text, &wbi)
    }

    fn request_stop_locked(&self, r: &mut Runtime) {
        r.stop = true;
        r.running = false;
    }

    fn broadcast_locked(&self, r: &Runtime, payload: Value) {
        r.subscribers.iter().for_each(|tx| {
            let _ = tx.send(payload.clone());
        });
    }

    pub fn push(&self, item: DanmuItem) {
        let mut r = self.inner.write().unwrap();
        match item.kind.as_str() {
            "danmu" => r.stats.danmu += 1,
            "gift" => r.stats.gift += 1,
            "enter" => r.stats.enter += 1,
            _ => {}
        }
        if item.kind == "danmu" {
            for word in item.text.split_whitespace() {
                let w: String = word
                    .chars()
                    .filter(|c| !c.is_whitespace())
                    .take(16)
                    .collect();
                if w.chars().count() >= 2 {
                    *r.stats.words.entry(w).or_insert(0) += 1;
                }
            }
        }
        // 记一笔「房间里出现过的人」：弹幕/礼物/进场都算，同一用户按最新时间覆盖
        if !item.user.trim().is_empty() && matches!(item.kind.as_str(), "danmu" | "gift" | "enter")
        {
            r.stats.members.insert(
                item.user.clone(),
                Member {
                    user: item.user.clone(),
                    face: item.face.clone(),
                    ts: item.ts,
                    kind: item.kind.clone(),
                },
            );
            if r.stats.members.len() > MAX_MEMBERS {
                if let Some(oldest) = r
                    .stats
                    .members
                    .iter()
                    .min_by_key(|(_, m)| m.ts)
                    .map(|(k, _)| k.clone())
                {
                    r.stats.members.remove(&oldest);
                }
            }
        }
        r.stats.recent.push_back(item.clone());
        while r.stats.recent.len() > 300 {
            r.stats.recent.pop_front();
        }
        let payload = json!({
            "ts": item.ts, "kind": item.kind, "user": item.user, "face": item.face, "text": item.text,
            "giftName": item.gift_name, "giftNum": item.gift_num, "giftIcon": item.gift_icon,
            "running": r.running, "popularity": r.stats.popularity,
        });
        self.broadcast_locked(&r, payload);
    }

    pub fn set_popularity(&self, value: u64) {
        let mut r = self.inner.write().unwrap();
        r.stats.popularity = value;
    }

    fn generation_active(&self, generation: u64) -> bool {
        let r = self.inner.read().unwrap();
        !r.stop && r.generation == generation
    }

    fn run_ws(&self, room_id: i64, uid: i64, token: &str, url: &str, buvid: &str, generation: u64) {
        let mut attempt: u32 = 0;
        while self.generation_active(generation) {
            attempt += 1;
            match self.connect_once(room_id, uid, token, url, buvid, generation) {
                Ok(_) => {}
                Err(e) => tracing::warn!("弹幕连接断开: {e}"),
            }
            if !self.generation_active(generation) {
                break;
            }
            let wait = 5u64
                .saturating_mul(1u64 << attempt.saturating_sub(1).min(6))
                .min(60);
            for _ in 0..wait {
                if !self.generation_active(generation) {
                    return;
                }
                thread::sleep(Duration::from_secs(1));
            }
        }
        tracing::info!("弹幕监听线程已结束，room={room_id}");
    }

    fn connect_once(
        &self,
        room_id: i64,
        uid: i64,
        token: &str,
        url: &str,
        buvid: &str,
        generation: u64,
    ) -> Result<()> {
        // 必须让 tungstenite 生成完整握手（Sec-WebSocket-Key / Upgrade / Connection）；
        // 手写 http::Request 会缺这些头，B 站直接拒绝升级（"Missing ... Sec-WebSocket-Key"）。
        let mut req = url
            .into_client_request()
            .map_err(|e| anyhow!("WebSocket 请求构造失败: {e}"))?;
        {
            let headers = req.headers_mut();
            headers.insert(
                "User-Agent",
                HeaderValue::from_static(
                    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/120 Safari/537.36",
                ),
            );
            headers.insert(
                "Origin",
                HeaderValue::from_static("https://live.bilibili.com"),
            );
            headers.insert(
                "Cookie",
                HeaderValue::from_str(&format!("buvid3={buvid}; DedeUserID={uid}"))
                    .map_err(|e| anyhow!("Cookie 头非法: {e}"))?,
            );
        }
        let (mut ws, _resp) = connect(req).map_err(|e| anyhow!("WebSocket 握手失败: {e}"))?;
        set_read_timeout(&mut ws, Duration::from_secs(31))?;
        let auth = json!({"uid": uid, "roomid": room_id, "protover": 3, "platform": "web", "type": 2, "key": token});
        ws.send(Message::Binary(
            packet(7, auth.to_string().as_bytes()).into(),
        ))
        .map_err(|e| anyhow!("发送认证包失败: {e}"))?;
        ws.send(Message::Binary(packet(2, b"[object Object]").into()))
            .map_err(|e| anyhow!("发送心跳包失败: {e}"))?;
        let mut last_heartbeat = std::time::Instant::now();
        loop {
            if !self.generation_active(generation) {
                break;
            }
            match ws.read() {
                Ok(Message::Binary(data)) => {
                    for item in self.decode_frames(&data, 0)? {
                        if let Some(v) = item {
                            self.push(DanmuItem {
                                ts: now_ms(),
                                kind: v.kind,
                                user: v.user,
                                face: v.face,
                                text: v.text,
                                gift_name: v.gift_name,
                                gift_num: v.gift_num,
                                gift_icon: v.gift_icon,
                            });
                        } else { /* popularity or ack handled inside decode */
                        }
                    }
                }
                Ok(Message::Text(text)) => tracing::debug!("弹幕文本帧: {}", text),
                Ok(Message::Ping(v)) => {
                    let _ = ws.send(Message::Pong(v));
                }
                Ok(Message::Pong(_)) | Ok(Message::Frame(_)) => {}
                Ok(Message::Close(_)) => break,
                Err(tungstenite::Error::Io(ref e))
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(e) => return Err(anyhow!("WebSocket 读取失败: {e}")),
            }
            if last_heartbeat.elapsed() >= Duration::from_secs(30) {
                ws.send(Message::Binary(packet(2, b"[object Object]").into()))
                    .map_err(|e| anyhow!("发送心跳包失败: {e}"))?;
                last_heartbeat = std::time::Instant::now();
            }
        }
        let _ = ws.close(None);
        Ok(())
    }

    fn decode_frames(&self, bytes: &[u8], depth: u8) -> Result<Vec<Option<Parsed>>> {
        if depth > 4 {
            return Ok(vec![]);
        }
        let mut out: Vec<Option<Parsed>> = Vec::new();
        let mut offset = 0usize;
        while offset + 16 <= bytes.len() {
            let len = u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap()) as usize;
            let header = u16::from_be_bytes(bytes[offset + 4..offset + 6].try_into().unwrap());
            let proto = u16::from_be_bytes(bytes[offset + 6..offset + 8].try_into().unwrap());
            let op = u32::from_be_bytes(bytes[offset + 8..offset + 12].try_into().unwrap());
            if len < 16 || header != 16 || offset + len > bytes.len() {
                break;
            }
            let body = &bytes[offset + 16..offset + len];
            offset += len;
            match proto {
                2 => {
                    let mut buf = Vec::new();
                    ZlibDecoder::new(body)
                        .read_to_end(&mut buf)
                        .map_err(|e| anyhow!("zlib 解压失败: {e}"))?;
                    out.extend(self.decode_frames(&buf, depth + 1)?);
                }
                3 => {
                    let mut buf = Vec::new();
                    BrotliDecompressor::new(body, 4096)
                        .read_to_end(&mut buf)
                        .map_err(|e| anyhow!("brotli 解压失败: {e}"))?;
                    out.extend(self.decode_frames(&buf, depth + 1)?);
                }
                _ => {
                    if op == 3 && body.len() >= 4 {
                        self.set_popularity(
                            u32::from_be_bytes(body[..4].try_into().unwrap()) as u64
                        );
                    } else if op == 5 {
                        if let Ok(v) = serde_json::from_slice::<Value>(body) {
                            out.push(self.parse_command(&v));
                        }
                    }
                }
            }
        }
        Ok(out)
    }

    /// 更新高能榜在线观众：ONLINE_RANK_V2 给名单，ONLINE_RANK_COUNT 给总数。
    /// 两者独立到达，所以各自只更新自己的字段，不互相覆盖。
    fn update_online_rank(&self, cmd: &str, v: &Value) {
        let data = obj(v, "data");
        if cmd.starts_with("ONLINE_RANK_COUNT") {
            let count = i64_val(data, "count").max(0) as u64;
            self.inner.write().unwrap().stats.onliner_count = count;
            return;
        }
        if !cmd.starts_with("ONLINE_RANK_V2") {
            return;
        }
        let Some(list) = data.get("list").and_then(Value::as_array) else {
            return;
        };
        let mut next: Vec<Onliner> = list
            .iter()
            .filter_map(|item| {
                let user = str_val(item, "uname");
                if user.is_empty() {
                    return None;
                }
                Some(Onliner {
                    user,
                    face: str_val(item, "face"),
                    rank: i64_val(item, "rank"),
                })
            })
            .collect();
        next.truncate(MAX_ONLINERS);
        next.sort_by_key(|o| o.rank);
        let mut r = self.inner.write().unwrap();
        r.stats.onliners = next;
        if r.stats.onliner_count == 0 {
            r.stats.onliner_count = r.stats.onliners.len() as u64;
        }
    }

    fn parse_command(&self, v: &Value) -> Option<Parsed> {
        let cmd = str_val(v, "cmd");
        // 高能榜：不进 recent/统计，单独更新 onliners（在 decode 循环里处理）
        if cmd.starts_with("ONLINE_RANK") {
            self.update_online_rank(&cmd, v);
            return None;
        }
        // B 站命令存在多种变体：DANMU_MSG:4:0:2:2:2:0、INTERACT_WORD_V2、
        // COMBO_SEND:... —— 必须用前缀匹配，精确比较会把观众消息整批丢掉。
        if cmd.starts_with("DANMU_MSG") {
            let info = obj(v, "info");
            let arr = info.as_array()?;
            if tracing::enabled!(tracing::Level::DEBUG) {
                let raw = serde_json::to_string(&info).unwrap_or_default();
                tracing::debug!(raw = %raw.chars().take(1500).collect::<String>(), "DANMU_MSG raw");
            }
            let text = arr.get(1)?.as_str().unwrap_or_default().to_string();
            let user_info = arr.get(2)?.as_array()?;
            let mut user = user_info.get(1)?.as_str().unwrap_or_default().to_string();
            let mut face = String::new();
            // 用户资料在 info[0] 里的一段对象中（不同版本位置会变，逐项扫描最稳）。
            if let Some(first) = arr.first().and_then(|v| v.as_array()) {
                for entry in first {
                    let Some(user_obj) = entry.get("user") else {
                        continue;
                    };
                    let base = user_obj.get("base").unwrap_or(user_obj);
                    if user.is_empty() {
                        user = str_val(base, "name");
                    }
                    let candidate = str_val(base, "face");
                    if !candidate.is_empty() {
                        face = candidate;
                        break;
                    }
                }
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(
                        len = first.len(),
                        face_found = !face.is_empty(),
                        "DANMU_MSG info0 scan"
                    );
                }
            }
            return Some(Parsed {
                kind: "danmu".into(),
                user,
                text,
                face,
                ..Parsed::default()
            });
        }

        if cmd.starts_with("SEND_GIFT") {
            // 抓原始帧：B 站隔三差五改礼物的字段名/层级，出问题时要靠它定位。
            // 打开方式：systemctl --user set-environment LYBLIVE_RAW_GIFT=1
            if std::env::var_os("LYBLIVE_RAW_GIFT").is_some() {
                eprintln!(
                    "lyblive gift raw: {}",
                    v.to_string().chars().take(4000).collect::<String>()
                );
            }
            let d = obj(v, "data");
            // SEND_GIFT_V2 只给 `data.pb`（base64 protobuf），名字/数量/送礼人全在里面。
            let pb = decode_gift_pb(&str_val(d, "pb"));
            // 不同版本把礼物名塞在顶层 / giftInfo / gift_info / gift 里，逐层回退。
            let mut gift_name = gift_first_str(
                d,
                &[
                    ("", "giftName"),
                    ("", "gift_name"),
                    ("giftInfo", "giftName"),
                    ("giftInfo", "gift_name"),
                    ("giftInfo", "name"),
                    ("gift_info", "gift_name"),
                    ("gift_info", "giftName"),
                    ("gift_info", "name"),
                    ("gift", "name"),
                    ("gift", "giftName"),
                ],
            );
            let mut num = gift_first_num(
                d,
                &[
                    ("", "num"),
                    ("", "gift_num"),
                    ("", "batch_combo_num"),
                    ("", "combo_num"),
                    ("giftInfo", "num"),
                    ("gift_info", "num"),
                ],
            );
            if num <= 0 {
                num = pb.as_ref().map(|p| p.gift_num).unwrap_or(0);
            }
            if num <= 0 {
                num = 1;
            }
            if gift_name.is_empty() {
                gift_name = pb.as_ref().map(|p| p.gift_name.clone()).unwrap_or_default();
            }
            // 图标同样多路回退；名单见 README 的「礼物图标」说明。
            let mut gift_icon = gift_first_str(
                d,
                &[
                    ("giftInfo", "img_basic"),
                    ("giftInfo", "webp"),
                    ("giftInfo", "gif"),
                    ("gift_info", "img_basic"),
                    ("gift_info", "webp"),
                    ("gift_info", "gif"),
                    ("", "img_basic"),
                    ("", "giftIcon"),
                ],
            );
            if gift_icon.is_empty() {
                gift_icon = pb.as_ref().map(|p| p.gift_icon.clone()).unwrap_or_default();
            }
            let mut user = gift_first_str(
                d,
                &[
                    ("", "uname"),
                    ("uinfo", "uname"),
                    ("user_info", "uname"),
                    ("user", "uname"),
                    ("gift", "uname"),
                ],
            );
            if user.is_empty() {
                user = pb.as_ref().map(|p| p.uname.clone()).unwrap_or_default();
            }
            let mut face = gift_first_str(
                d,
                &[
                    ("", "face"),
                    ("uinfo", "face"),
                    ("user_info", "face"),
                    ("user", "face"),
                ],
            );
            if face.is_empty() {
                face = pb.as_ref().map(|p| p.face.clone()).unwrap_or_default();
            }
            let text = if gift_name.is_empty() {
                format!("礼物 ×{num}")
            } else if num > 1 {
                format!("{gift_name} ×{num}")
            } else {
                gift_name.clone()
            };
            return Some(Parsed {
                kind: "gift".into(),
                user,
                text,
                face,
                gift_name,
                gift_num: num,
                gift_icon,
            });
        }

        if cmd.starts_with("INTERACT_WORD")
            || cmd.starts_with("ENTRY_EFFECT")
            || cmd.starts_with("COMBO_SEND")
        {
            let d = obj(v, "data");
            if tracing::enabled!(tracing::Level::DEBUG) {
                tracing::debug!(
                    cmd = %cmd,
                    raw = %v.to_string().chars().take(1200).collect::<String>(),
                    "interact raw"
                );
            }
            let mut user = str_val(d, "uname");
            let mut face = str_val(d, "face");
            let mut msg_type = i64_val(d, "msg_type");
            let pb = str_val(d, "pb");
            if !pb.is_empty() {
                if let Some(info) = decode_interact_pb(&pb) {
                    if user.is_empty() {
                        user = info.uname;
                    }
                    if msg_type == 0 {
                        msg_type = info.msg_type;
                    }
                    if face.is_empty() {
                        face = info.face;
                    }
                }
            }
            if user.is_empty() {
                user = str_val(obj(d, "uinfo"), "uname");
            }
            if face.is_empty() {
                face = str_val(obj(d, "uinfo"), "face");
            }
            let text = if cmd.starts_with("INTERACT_WORD") {
                match msg_type {
                    1 => "进入直播间",
                    2 => "关注了直播间",
                    3 => "分享了直播间",
                    4 => "特别关注",
                    _ => "互动",
                }
                .to_string()
            } else if cmd.starts_with("ENTRY_EFFECT") {
                str_val(d, "copy_writing")
                    .replace("<%", "")
                    .replace("%>", "")
            } else {
                format!("连击 x{}", i64_val(d, "combo_num"))
            };
            return Some(Parsed {
                kind: "enter".into(),
                user,
                text,
                face,
                ..Parsed::default()
            });
        }

        tracing::debug!(cmd = %cmd, "未处理的弹幕命令");
        None
    }
}

fn set_read_timeout(
    ws: &mut WebSocket<MaybeTlsStream<TcpStream>>,
    timeout: Duration,
) -> Result<()> {
    match ws.get_mut() {
        MaybeTlsStream::Plain(s) => s.set_read_timeout(Some(timeout))?,
        MaybeTlsStream::Rustls(s) => s.get_mut().set_read_timeout(Some(timeout))?,
        _ => {}
    }
    Ok(())
}

fn packet(op: u32, body: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(16 + body.len());
    v.extend_from_slice(&((16 + body.len()) as u32).to_be_bytes());
    v.extend_from_slice(&16u16.to_be_bytes());
    v.extend_from_slice(&1u16.to_be_bytes());
    v.extend_from_slice(&op.to_be_bytes());
    v.extend_from_slice(&1u32.to_be_bytes());
    v.extend_from_slice(body);
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bili::{BiliApi, RawResponse, Transport};
    use crate::settings::{DiskConfig, SharedConfig};
    use std::io::Write;
    use std::sync::Mutex;

    struct Fake(Mutex<Vec<String>>);
    impl Transport for Fake {
        fn call(
            &self,
            _m: &str,
            url: &str,
            _q: &[(String, String)],
            _f: Option<&[(String, String)]>,
            _c: Option<&str>,
        ) -> Result<RawResponse> {
            self.0.lock().unwrap().push(url.to_string());
            Ok(RawResponse {
                body: json!({"code": 0, "data": {}}),
                set_cookies: vec![],
            })
        }
    }
    fn state() -> AppState {
        let dir = std::env::temp_dir().join(format!("lyblive-danmu-test-{}", std::process::id()));
        AppState::new(
            BiliApi::with_transport(Arc::new(Fake(Mutex::new(vec![])))),
            SharedConfig {
                dir: dir.clone(),
                file: dir.join("config.json"),
                inner: Arc::new(RwLock::new(DiskConfig::default())),
            },
        )
    }

    #[test]
    fn packet_header_and_stats_are_bounded() {
        let p = packet(7, b"abc");
        assert_eq!(p.len(), 19);
        assert_eq!(u32::from_be_bytes(p[0..4].try_into().unwrap()), 19);
        assert_eq!(u32::from_be_bytes(p[8..12].try_into().unwrap()), 7);
        let hub = DanmuHub::new(state());
        for i in 0..305 {
            hub.push(DanmuItem {
                ts: 1000 + i,

                kind: "danmu".into(),
                user: "u".into(),
                face: String::new(),
                text: format!("关键词{i} 测试"),
                gift_name: String::new(),
                gift_num: 0,
                gift_icon: String::new(),
            });
        }
        let s = hub.status();
        assert_eq!(s["stats"]["danmu"], 305);
        assert_eq!(s["recent"].as_array().unwrap().len(), 50);
    }

    #[test]
    fn parses_face_url_from_user_base() {
        let hub = DanmuHub::new(state());
        let dm = json!({
            "cmd": "DANMU_MSG:4:0:2:2:2:0",
            "info": [
                [null, null, null, null, null, null, null, null,
                 null, null, null, null, null, null, null,
                 {"user": {"base": {"name": "小明", "face": "https://i2.hdslb.com/bfs/face/x.jpg"}}}],
                "带脸",
                [123, "小明", 0]
            ]
        });
        let got = hub.parse_command(&dm).unwrap();
        assert_eq!(got.user, "小明");
        assert_eq!(got.face, "https://i2.hdslb.com/bfs/face/x.jpg");
    }

    #[test]
    fn decodes_interact_word_v2_pb() {
        let hub = DanmuHub::new(state());
        let v = json!({
            "cmd": "INTERACT_WORD_V2",
            "data": {
                "dmscore": 3,
                "pb": "CK+WgLftsqYGEgd6aHl1dWthIgEBKAEwtOj83AY4noj31wZA7qyY+p40YgB4sticre+oy/QYmgEAsgFmCK+WgLftsqYGElUKB3poeXV1a2ESSmh0dHBzOi8vaTEuaGRzbGIuY29tL2Jmcy9mYWNlL2Y5YjcyMjVkYmM2NTYzMTM5NTA4YmIxYmZjOGY2YjAzYmM0Y2IzNjQuanBnIgIIBzIAugEAwgEA"
            }
        });
        let got = hub.parse_command(&v).unwrap();
        assert_eq!(got.kind, "enter");
        assert_eq!(got.user, "zhyuuka");
        assert_eq!(got.text, "进入直播间");
        assert!(got.face.starts_with("https://i1.hdslb.com/bfs/face/"));
    }

    #[test]
    fn interact_word_legacy_fields_still_work() {
        let hub = DanmuHub::new(state());
        let v = json!({
            "cmd": "INTERACT_WORD",
            "data": {"uname": "小明", "msg_type": 2, "uinfo": {"face": "https://x/f.jpg"}}
        });
        let got = hub.parse_command(&v).unwrap();
        assert_eq!(got.user, "小明");
        assert_eq!(got.text, "关注了直播间");
        assert_eq!(got.face, "https://x/f.jpg");
    }

    #[test]
    fn status_carries_face_for_avatar_rendering() {
        let hub = DanmuHub::new(state());
        hub.push(DanmuItem {
            ts: 1,
            kind: "danmu".into(),
            user: "u".into(),
            face: "https://x/f.jpg".into(),
            text: "hi".into(),
            gift_name: String::new(),
            gift_num: 0,
            gift_icon: String::new(),
        });
        let s = hub.status();
        assert_eq!(s["recent"][0]["face"], "https://x/f.jpg");
    }

    #[test]
    fn parses_danmu_and_gift_commands() {
        let hub = DanmuHub::new(state());
        let dm = json!({"cmd": "DANMU_MSG", "info": ["", "你好 世界", [123, "小明", 0]]});
        let got = hub.parse_command(&dm).unwrap();
        assert_eq!(got.kind, "danmu");
        assert_eq!(got.user, "小明");
        assert_eq!(got.text, "你好 世界");

        let gift = json!({
            "cmd": "SEND_GIFT",
            "data": {
                "giftName": "辣条", "uname": "小红", "num": 3,
                "face": "https://i0.hdslb.com/bfs/face/g.jpg",
                "giftInfo": {"img_basic": "https://i0.hdslb.com/bfs/gift/latiao.png"}
            }
        });
        let got = hub.parse_command(&gift).unwrap();
        assert_eq!(got.kind, "gift");
        assert_eq!(got.user, "小红");
        assert_eq!(got.gift_name, "辣条");
        assert_eq!(got.gift_num, 3);
        assert_eq!(got.gift_icon, "https://i0.hdslb.com/bfs/gift/latiao.png");
        assert_eq!(got.text, "辣条 ×3");
        assert_eq!(got.face, "https://i0.hdslb.com/bfs/face/g.jpg");

        let combo = json!({
            "cmd": "SEND_GIFT",
            "data": {"giftName": "辣条", "num": 0, "batch_combo_num": 5, "uname": "u"}
        });
        assert_eq!(hub.parse_command(&combo).unwrap().gift_num, 5);
    }

    #[test]
    fn decodes_send_gift_v2_protobuf() {
        // 线上真实帧（房间 22603245，2026-12-03）截下来的 data.pb 原样调试：
        // 礼物「粉丝团灯牌」×10，送礼人「他的痛苦俯仰皆是」，图标优先取 png。
        let pb = "CPmnidAHEhjku5bnmoTnl5voi6bkv6/ku7DnmobmmK8aS2h0dHBzOi8vaTAuaGRzbGIuY29tL2Jmcy9mYWNlL2Q1OWFlYTIwZjE2NjM2OWJjMzBhODFmNTVmZWRmZTY5NjY5YTlkY2Uud2VicEImCJ7Ty8ACKBsyCeWYieW/g+ezljjMqhhAwIGDBkjAgYMGUMCBgwZSugUIvPMBEg/nsonkuJ3lm6Lnga/niYwYASABKGQwZDhkQgRnb2xkShM0ODQ1OTYzNjY5MzUzNDEyMDk2UIuZxtgGWAFiP2JhdGNoOmdpZnQ6Y29tYm9faWQ6MjA0Njk3MjkyMToxMjY1NjgwNTYxOjMxMTY0OjE3OTYzMTIyMDMuNTYyN2gKcGR4BYUBAACAP4gBAZIBBuaKleWWgsABnrnpOuoBFAoM5rC46ZuP5aGU6I+yELGBw9sEigL0AQixgcPbBBLrAQoM5rC46ZuP5aGU6I+yEkpodHRwczovL2kxLmhkc2xiLmNvbS9iZnMvZmFjZS82N2IxMDI3MmM1NDUxNzY2YjYwOTdkMWJlOGFmMGEyZDkzZTVhMTIyLmpwZzJaCgzmsLjpm4/loZToj7ISSmh0dHBzOi8vaTEuaGRzbGIuY29tL2Jmcy9mYWNlLzY3YjEwMjcyYzU0NTE3NjZiNjA5N2QxYmU4YWYwYTJkOTNlNWExMjIuanBnOjMIARIvYmlsaWJpbGkg55+l5ZCN5ri45oiPVVDkuLvjgIHnm7Tmkq3pq5jog73kuLvmkq2SAgcIjODXAhABmgLlAQpKaHR0cHM6Ly9zMS5oZHNsYi5jb20vYmZzL2xpdmUvZTA1MWRmZDQ1NTc2NzhmOGVkY2FjNDk5M2VkMDBhMDkzNWNiZDljYy5wbmcSS2h0dHBzOi8vaTAuaGRzbGIuY29tL2Jmcy9saXZlLzMyYjc5OTEyMGUxNjE0ZmE2Mjc1YjZkMTVkYTdhNTJiMjFkZDAxOWQud2VicCpKaHR0cHM6Ly9pMC5oZHNsYi5jb20vYmZzL2xpdmUvODE2ZjhiN2FhMjEzMjg4OGZjZTkyOGNkZmIxN2I5Y2YyMWNjMDgyMy5naWaqAhQIARIHCPW38AIQAhIHCIzg1wIQAVgBagIICHrmAQj5p4nQBxLdAQoY5LuW55qE55eb6Ium5L+v5Luw55qG5pivEktodHRwczovL2kwLmhkc2xiLmNvbS9iZnMvZmFjZS9kNTlhZWEyMGYxNjYzNjliYzMwYTgxZjU1ZmVkZmU2OTY2OWE5ZGNlLndlYnAyZwoY5LuW55qE55eb6Ium5L+v5Luw55qG5pivEktodHRwczovL2kwLmhkc2xiLmNvbS9iZnMvZmFjZS9kNTlhZWEyMGYxNjYzNjliYzMwYTgxZjU1ZmVkZmU2OTY2OWE5ZGNlLndlYnA6CyD///////////8B";
        let frame =
            json!({"cmd": "SEND_GIFT_V2", "danmu": {"area": 1}, "data": {"dmscore": 42, "pb": pb}});
        let hub = DanmuHub::new(state());
        let got = hub.parse_command(&frame).unwrap();
        assert_eq!(got.kind, "gift");
        assert_eq!(got.gift_name, "粉丝团灯牌");
        assert_eq!(got.gift_num, 10);
        assert_eq!(got.user, "他的痛苦俯仰皆是");
        assert_eq!(got.text, "粉丝团灯牌 ×10");
        assert!(
            got.face.starts_with("https://i0.hdslb.com/bfs/face/"),
            "face={}",
            got.face
        );
        assert!(got.gift_icon.ends_with(".png"), "icon={}", got.gift_icon);
        assert!(
            got.gift_icon.starts_with("https://"),
            "icon={}",
            got.gift_icon
        );
    }

    #[test]
    fn gift_falls_back_across_gift_info_and_user_info() {
        let hub = DanmuHub::new(state());
        // 新版把名字塞进 giftInfo、用户塞进 uinfo 的情况
        let nested = json!({
            "cmd": "SEND_GIFT",
            "data": {
                "giftInfo": {"gift_name": "小心心", "num": 2, "webp": "https://i0.hdslb.com/bfs/gift/x.gif"},
                "uinfo": {"uname": "小蓝", "face": "https://i0.hdslb.com/bfs/face/b.jpg"}
            }
        });
        let got = hub.parse_command(&nested).unwrap();
        assert_eq!(got.gift_name, "小心心");
        assert_eq!(got.gift_num, 2);
        assert_eq!(got.user, "小蓝");
        assert_eq!(got.face, "https://i0.hdslb.com/bfs/face/b.jpg");
        assert_eq!(got.gift_icon, "https://i0.hdslb.com/bfs/gift/x.gif");
        assert_eq!(got.text, "小心心 ×2");

        // 字段全缺时用兜底文案，但绝不 panic、数量至少是 1
        let bare = json!({"cmd": "SEND_GIFT", "data": {}});
        let got = hub.parse_command(&bare).unwrap();
        assert_eq!(got.gift_name, "");
        assert_eq!(got.gift_num, 1);
        assert_eq!(got.text, "礼物 ×1");
    }

    #[test]
    fn decodes_brotli_compressed_frames() {
        let hub = DanmuHub::new(state());
        let inner = packet(5, br#"{"cmd":"DANMU_MSG","info":["","hello",[1,"u",0]]}"#);
        let mut compressed = Vec::new();
        {
            let mut w = brotli::CompressorWriter::new(&mut compressed, 4096, 5, 22);
            w.write_all(&inner).unwrap();
        }
        let outer = packet(5, &compressed);
        assert_eq!(outer.len(), compressed.len() + 16);
        let mut framed = outer[0..6].to_vec();
        framed.extend_from_slice(&3u16.to_be_bytes());
        framed.extend_from_slice(&outer[8..]);
        let got = hub.decode_frames(&framed, 0).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].as_ref().unwrap().text, "hello");
    }

    #[test]
    fn parses_online_rank_v2_and_count() {
        let hub = DanmuHub::new(state());
        let rank = json!({
            "cmd": "ONLINE_RANK_V2",
            "data": {"list": [
                {"uname": "榜二", "face": "http://x/2.jpg", "rank": 2},
                {"uname": "榜一", "face": "http://i1.hdslb.com/1.jpg", "rank": 1},
                {"uname": "", "face": "", "rank": 3}
            ], "rank_type": "gold-rank"}
        });
        hub.update_online_rank("ONLINE_RANK_V2", &rank);
        let s = hub.status();
        let list = s["onliners"].as_array().unwrap();
        assert_eq!(list.len(), 2, "空用户名的条目要被过滤");
        assert_eq!(list[0]["user"], "榜一", "按 rank 升序");
        assert_eq!(list[0]["rank"], 1);
        assert_eq!(s["onlinerCount"], 2, "名单到齐后总数兜底为名单长度");

        let count = json!({"cmd": "ONLINE_RANK_COUNT", "data": {"count": 137}});
        hub.update_online_rank("ONLINE_RANK_COUNT", &count);
        assert_eq!(hub.status()["onlinerCount"], 137);
        assert_eq!(hub.status()["onliners"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn onliners_are_separate_from_history_members() {
        let hub = DanmuHub::new(state());
        hub.push(DanmuItem {
            ts: 1,
            kind: "enter".into(),
            user: "进过房间的人".into(),
            face: String::new(),
            text: "进入直播间".into(),
            gift_name: String::new(),
            gift_num: 0,
            gift_icon: String::new(),
        });
        hub.update_online_rank(
            "ONLINE_RANK_V2",
            &json!({
                "cmd": "ONLINE_RANK_V2",
                "data": {"list": [{"uname": "在线的人", "rank": 1}]}
            }),
        );
        let s = hub.status();
        assert_eq!(s["memberCount"], 1, "历史成员表不受高能榜影响");
        assert_eq!(s["onliners"].as_array().unwrap()[0]["user"], "在线的人");
        assert_eq!(s["onliners"].as_array().unwrap().len(), 1);
    }

    /// 端到端协议测试：从 wss 二进制帧（op=5 JSON）解出 ONLINE_RANK_V2，
    /// 确认真实的「wss → decode_frames → onliners → API」链路通，而不只是 mock。
    #[test]
    fn decodes_online_rank_from_wss_frame() {
        let hub = DanmuHub::new(state());
        let payload = r#"{"cmd":"ONLINE_RANK_V2","data":{"list":[{"uname":"真·在线榜一","face":"","rank":1}],"rank_type":"gold-rank"}}"#;
        let frame = packet(5, payload.as_bytes());
        let items = hub.decode_frames(&frame, 0).unwrap();
        // 高能榜帧不进 recent，返回空列表，但状态里已记下榜单
        assert!(items.iter().all(|x| x.is_none()));
        let s = hub.status();
        assert_eq!(s["onliners"].as_array().unwrap()[0]["user"], "真·在线榜一");
        assert_eq!(s["onlinerCount"], 1, "名单到齐后总数兜底");
    }
}
