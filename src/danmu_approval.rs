use anyhow::{bail, Result};

pub fn validate_message(raw: &str) -> Result<&str> {
    let text = raw.trim();
    if text.is_empty()
        || text.chars().count() > 20
        || raw.chars().any(|c| {
            c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
    {
        bail!("弹幕须为 1 至 20 个字符，不能包含换行或控制字符");
    }
    Ok(text)
}

/// The approval is never an MCP parameter and is scoped to this invocation.
pub fn approve_then_send(
    room: i64,
    message: &str,
    confirm: impl FnOnce(i64, &str) -> Result<bool>,
    send: impl FnOnce(i64, &str) -> Result<()>,
) -> Result<()> {
    if room <= 0 {
        bail!("需要明确指定自己的直播间");
    }
    let text = validate_message(message)?;
    if !confirm(room, text)? {
        bail!("未批准：已取消或超时，未发送弹幕");
    }
    send(room, text)
}

#[cfg(target_os = "linux")]
pub fn ask_owner(room: i64, text: &str) -> Result<bool> {
    use std::process::{Command, Stdio};
    use std::sync::Mutex;
    static ACTIVE: Mutex<()> = Mutex::new(());
    let _lock = ACTIVE
        .try_lock()
        .map_err(|_| anyhow::anyhow!("已有一条弹幕等待审批"))?;
    if std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none() {
        bail!("未连接本机桌面，无法取得本人确认，未发送弹幕");
    }

    let prompt = format!(
        "AI 请求发送一条 B 站弹幕\n\n直播间：{room}\n弹幕：{text}\n\n仅批准本次发送，45 秒后失效。"
    );
    let status = Command::new("/usr/bin/zenity")
        .args([
            "--question",
            "--title=LYBLive 弹幕审批",
            "--no-markup",
            "--default-cancel",
            "--timeout=45",
            "--ok-label=发送这条",
            "--cancel-label=拒绝",
        ])
        .arg(format!("--text={prompt}"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|_| anyhow::anyhow!("无法打开本机确认框，未发送弹幕（需要 Zenity）"))?;
    Ok(status.success())
}

#[cfg(not(target_os = "linux"))]
pub fn ask_owner(_room: i64, _text: &str) -> Result<bool> {
    bail!("当前系统不支持本机确认框，未发送弹幕")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn approval_allows_only_the_exact_room_and_text_once() {
        let sent = std::cell::Cell::new(0);
        approve_then_send(
            42,
            " hello ",
            |room, text| {
                assert_eq!((room, text), (42, "hello"));
                Ok(true)
            },
            |room, text| {
                assert_eq!((room, text), (42, "hello"));
                sent.set(sent.get() + 1);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(sent.get(), 1);
    }
    #[test]
    fn rejection_error_and_invalid_text_never_send() {
        assert!(approve_then_send(42, "hello", |_, _| Ok(false), |_, _| panic!("sent")).is_err());
        assert!(approve_then_send(
            42,
            "hello",
            |_, _| bail!("desktop unavailable"),
            |_, _| panic!("sent")
        )
        .is_err());
        assert!(approve_then_send(
            42,
            "hello\nroom",
            |_, _| panic!("prompted"),
            |_, _| panic!("sent")
        )
        .is_err());
        assert!(
            approve_then_send(0, "hello", |_, _| panic!("prompted"), |_, _| panic!("sent"))
                .is_err()
        );
    }
}
