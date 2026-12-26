//! Launch only known, colocated binaries. Login material travels over a private
//! pipe and never through a URL argument, log or disk staging file.
use anyhow::{Context,Result,bail,ensure};
use serde_json::{Value,json};
use std::{pin::Pin, process::{Command, Stdio}, sync::atomic::{Ordering, compiler_fence}, task::Poll, time::Duration};
use url::Url;

const MAX_LOGIN_STDOUT_BYTES: usize = 128 * 1024;
const MAX_CREDENTIAL_BYTES: usize = 32 * 1024;
const LOGIN_TIMEOUT: Duration = Duration::from_secs(1200);
const LOGIN_EXIT_WAIT: Duration = Duration::from_secs(5);

struct ZeroizeBytes(Vec<u8>);
impl Drop for ZeroizeBytes {
    fn drop(&mut self) {
        // SAFETY: each element is a uniquely borrowed, initialized byte.
        for b in &mut self.0 { unsafe { std::ptr::write_volatile(b, 0) }; }
        compiler_fence(Ordering::SeqCst);
    }
}

pub(crate) fn sibling(name:&str)->Result<Command>{
    ensure!(matches!(name,"mpt-core"|"mpt-web"|"mpt-updater"|"mpt-capture"),"未知的辅助组件");
    let path=std::env::current_exe()?.with_file_name(format!("{name}{}",std::env::consts::EXE_SUFFIX));
    ensure!(path.is_file(),"缺少组件 {name}，请修复安装");
    let mut cmd=Command::new(path);
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)] {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    Ok(cmd)
}

fn expected_credential_kind(provider: &str) -> Option<&'static str> {
    match provider { "quark" => Some("cookie"), "baidu" => Some("refreshToken"), _ => None }
}
fn prepare_login_args<'a>(args: &'a Value, started: &'a Value) -> Result<(&'a str, &'a str, [&'a str; 2])> {
    let provider = args["providerId"].as_str().context("缺少网盘名称")?;
    ensure!(expected_credential_kind(provider).is_some() && started["providerId"].as_str() == Some(provider), "不支持此网盘");
    ensure!(started["state"].as_str() == Some("waiting"), "无法使用隔离登录窗口");
    let op = started["operationId"].as_str().filter(|s| !s.trim().is_empty()).context("缺少授权会话")?;
    Ok((provider, op, ["--cloud-login", provider]))
}
fn parse_login_envelope(provider: &str, op: &str, status_ok: bool, stdout: &[u8]) -> Result<Option<Value>> {
    ensure!(status_ok && stdout.len() <= MAX_LOGIN_STDOUT_BYTES, "登录窗口未返回有效的授权信息");
    let kind = expected_credential_kind(provider).context("不支持此网盘")?;
    let text = std::str::from_utf8(stdout).map_err(|_| anyhow::anyhow!("登录结果格式无效"))?.trim();
    if text.is_empty() || text == "null" { return Ok(None); }
    let result: Value = serde_json::from_str(text).map_err(|_| anyhow::anyhow!("登录结果格式无效"))?;
    let obj = result.as_object().context("登录结果格式无效")?;
    let cred = obj.get("Credential").and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty() && s.len() <= MAX_CREDENTIAL_BYTES && !s.chars().any(char::is_control))
        .context("授权未完成")?;
    ensure!(obj.get("ProviderId").and_then(Value::as_str) == Some(provider)
        && obj.get("CredentialKind").and_then(Value::as_str) == Some(kind), "授权未完成");
    Ok(Some(json!({"operationId": op, "credentialKind": kind, "credential": cred})))
}
async fn read_login_line<R: tokio::io::AsyncRead + Unpin>(reader: &mut R) -> Result<ZeroizeBytes> {
    let (mut buf, mut chunk) = (ZeroizeBytes(Vec::with_capacity(256)), [0u8; 4096]);
    loop {
        let rem = (MAX_LOGIN_STDOUT_BYTES + 1).saturating_sub(buf.0.len());
        ensure!(rem > 0, "登录窗口未返回有效的授权信息");
        let read_limit = rem.min(chunk.len());
        let n = std::future::poll_fn(|cx| {
            let mut rb = tokio::io::ReadBuf::new(&mut chunk[..read_limit]);
            match tokio::io::AsyncRead::poll_read(Pin::new(&mut *reader), cx, &mut rb) {
                Poll::Ready(Ok(())) => Poll::Ready(Ok(rb.filled().len())),
                Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
                Poll::Pending => Poll::Pending,
            }
        }).await.context("无法读取登录结果")?;
        if n == 0 { break; }
        let end = chunk[..n].iter().position(|&b| b == b'\n');
        buf.0.extend_from_slice(&chunk[..end.unwrap_or(n)]);
        chunk[..n].fill(0);
        if end.is_some() { break; }
    }
    ensure!(buf.0.len() <= MAX_LOGIN_STDOUT_BYTES, "登录窗口未返回有效的授权信息");
    Ok(buf)
}
pub async fn login(args: &Value, started: &Value) -> Result<Option<Value>> {
    let (provider, op, argv) = prepare_login_args(args, started)?;
    let mut cmd = tokio::process::Command::from(sibling("mpt-web")?);
    let mut child = cmd.args(argv).stdout(Stdio::piped()).kill_on_drop(true).spawn().context("无法启动登录窗口")?;
    let mut stdout = child.stdout.take().context("无法读取登录结果")?;
    let line = tokio::time::timeout(LOGIN_TIMEOUT, read_login_line(&mut stdout)).await.context("登录窗口已超时，请重试")??;
    drop(stdout);
    let status = tokio::time::timeout(LOGIN_EXIT_WAIT, child.wait()).await.context("登录窗口未正常退出")?.context("无法读取登录结果")?;
    parse_login_envelope(provider, op, status.success(), &line.0)
}
fn is_valid_custom_tool(tool: &str) -> bool {
    let Some(suffix) = tool.strip_prefix("custom.") else { return false; };
    !suffix.is_empty() && tool.len() <= 80 && !tool.ends_with('.') && !tool.contains("..")
        && tool.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}
fn validate_web_url(url: &Url) -> Result<()> {
    ensure!(matches!(url.scheme(), "http" | "https") && url.host_str().is_some()
        && url.username().is_empty() && url.password().is_none(), "网页地址仅支持不含凭据的 http/https 链接");
    Ok(())
}
fn build_web_args(tool: &str, url: &Url, args: &Value, parent_pid: u32) -> Result<Vec<String>> {
    ensure!(tool == "smartbird-thermostat" || is_valid_custom_tool(tool), "此工具没有网页入口");
    validate_web_url(url)?;
    ensure!(parent_pid > 0, "无效的父进程编号");
    let origin = url.origin().ascii_serialization();
    let mut argv = vec!["--tool".into(), tool.into(), "--source".into(), url.as_str().into(),
        "--parent-pid".into(), parent_pid.to_string(), "--allowed-origin".into(), origin,
        "--idle-suspend-secs".into(), "60".into()];
    if tool.starts_with("custom.") { argv.push("--quick-panel".into()); }
    if args["pinned"].as_bool() == Some(true) { argv.push("--pinned".into()); }
    Ok(argv)
}
pub async fn run(tool: &str, command: &str, args: &Value) -> Result<Value> {
    match command {
        "web.open" => {
            let url = mpt_catalog::web_url(args["url"].as_str().context("没有可用的网页地址")?)?;
            validate_web_url(&url)?;
            let use_embedded = (tool == "smartbird-thermostat" || is_valid_custom_tool(tool))
                && args["external"].as_bool() != Some(true);
            if use_embedded {
                let argv = build_web_args(tool, &url, args, std::process::id())?;
                let mut cmd = tokio::process::Command::from(sibling("mpt-web")?);
                // Keep stdin open so mpt-web does not exit on EOF; dropping it closes cleanly.
                let mut child = cmd.args(argv).stdin(Stdio::piped()).spawn()?;
                let stdin = child.stdin.take();
                tokio::spawn(async move { let _stdin = stdin; let _ = child.wait().await; });
            } else {
                open_external(url.as_str())?;
            }
            Ok(json!({"opened": true}))
        }
        "ota.check"|"ota.apply"=>crate::update::run(command,args).await,
        _=>bail!("未知的外部操作"),
    }
}

fn open_external(url:&str)->Result<()>{
    #[cfg(windows)] {
        use windows_sys::Win32::UI::{Shell::ShellExecuteW,WindowsAndMessaging::SW_SHOWNORMAL};
        let address:Vec<_>=url.encode_utf16().chain([0]).collect();
        // SAFETY: url is an HTTP(S) URL, the NUL-terminated UTF-16 slice lives through the call.
        let r=unsafe{ShellExecuteW(std::ptr::null_mut(),windows_sys::w!("open"),address.as_ptr(),
            std::ptr::null(),std::ptr::null(),SW_SHOWNORMAL)};
        ensure!(r as isize>32,"未能打开默认浏览器");
    }
    #[cfg(target_os="macos")] {
        let status=Command::new("/usr/bin/open").stdin(Stdio::null()).stdout(Stdio::null())
            .stderr(Stdio::null()).arg("--").arg(url).status()?;
        ensure!(status.success(),"未能打开默认浏览器");
    }
    #[cfg(not(any(windows,target_os="macos")))] {let _=url;bail!("此平台没有桌面浏览器支持");}
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::task::{Context as TaskContext, Waker};
    struct SliceReader<'a>(&'a [u8]);
    impl tokio::io::AsyncRead for SliceReader<'_> {
        fn poll_read(mut self: Pin<&mut Self>, _: &mut TaskContext<'_>, buf: &mut tokio::io::ReadBuf<'_>) -> Poll<std::io::Result<()>> {
            let take = self.0.len().min(buf.remaining());
            buf.put_slice(&self.0[..take]);
            self.0 = &self.0[take..];
            Poll::Ready(Ok(()))
        }
    }
    fn poll_once<F: std::future::Future>(fut: F) -> F::Output {
        let mut cx = TaskContext::from_waker(Waker::noop());
        match std::pin::pin!(fut).poll(&mut cx) { Poll::Ready(v) => v, Poll::Pending => panic!("pending") }
    }
    #[test]
    fn login_argv_and_envelope_contracts() {
        let args = json!({"providerId":"quark"});
        let started = json!({"providerId":"quark","state":"waiting","operationId":"op1"});
        let (p, op, argv) = prepare_login_args(&args, &started).unwrap();
        assert_eq!((p, op, argv), ("quark", "op1", ["--cloud-login", "quark"]));
        assert!(prepare_login_args(&json!({"providerId":"baidu"}), &json!({"providerId":"quark","state":"waiting","operationId":"op1"})).is_err());
        assert!(prepare_login_args(&json!({"providerId":"other"}), &json!({"providerId":"other","state":"waiting","operationId":"op1"})).is_err());
        assert!(prepare_login_args(&json!({"providerId":"quark"}), &json!({"providerId":"quark","state":"blocked","operationId":"op1"})).is_err());
        assert!(prepare_login_args(&json!({"providerId":"quark"}), &json!({"providerId":"quark","state":"waiting","operationId":" "})).is_err());
        assert_eq!(parse_login_envelope("quark", "op1", true, br#"{"ProviderId":"quark","CredentialKind":"cookie","Credential":"__puus=tok"}"#).unwrap(),
            Some(json!({"operationId":"op1","credentialKind":"cookie","credential":"__puus=tok"})));
        assert_eq!(parse_login_envelope("baidu", "op2", true, b"{\"ProviderId\":\"baidu\",\"CredentialKind\":\"refreshToken\",\"Credential\":\"rt\"}\r\n").unwrap(),
            Some(json!({"operationId":"op2","credentialKind":"refreshToken","credential":"rt"})));
        assert_eq!(parse_login_envelope("quark", "op1", true, b" null \r\n").unwrap(), None);
        assert_eq!(parse_login_envelope("quark", "op1", true, b"").unwrap(), None);
        let secret = "test-secret-marker";
        for bad in [
            format!(r#"{{"ProviderId":"quark","CredentialKind":"refreshToken","Credential":"{secret}"}}"#),
            format!(r#"{{"ProviderId":"baidu","CredentialKind":"cookie","Credential":"{secret}"}}"#),
            format!(r#"{{"ProviderId":"quark","CredentialKind":"cookie","Credential":"{secret}\n"}}"#),
            format!(r#"{{"ProviderId":"quark","CredentialKind":"cookie","Credential":"   "}}"#),
            format!(r#"{{"ProviderId":"quark","CredentialKind":"cookie","Credential":"{}"}}"#, "x".repeat(MAX_CREDENTIAL_BYTES + 1)),
            format!("not-json {secret}"),
        ] {
            let err = parse_login_envelope("quark", "op1", true, bad.as_bytes()).unwrap_err().to_string();
            assert!(!err.contains(secret), "secret leaked: {err}");
        }
        assert!(parse_login_envelope("quark", "op1", false, b"null").is_err());
        assert!(parse_login_envelope("quark", "op1", true, &vec![b'x'; MAX_LOGIN_STDOUT_BYTES + 1]).is_err());
        assert!(parse_login_envelope("quark", "op1", true, &[0xff, 0xfe]).is_err());
    }
    #[test]
    fn login_line_reader_stops_at_newline_and_bounds_size() {
        assert_eq!(&poll_once(read_login_line(&mut SliceReader(b"null\ntrailing"))).unwrap().0, b"null");
        assert_eq!(&poll_once(read_login_line(&mut SliceReader(b"{\"k\":1}"))).unwrap().0, b"{\"k\":1}");
        assert!(poll_once(read_login_line(&mut SliceReader(&vec![b'a'; MAX_LOGIN_STDOUT_BYTES + 1]))).is_err());
    }
    #[test]
    fn login_line_rejects_oversized_response() {
        struct PendingChunkReader<'a> {
            data: &'a [u8],
            step: usize,
            yield_next: bool,
            read_bytes: usize,
        }
        impl tokio::io::AsyncRead for PendingChunkReader<'_> {
            fn poll_read(
                mut self: Pin<&mut Self>,
                cx: &mut TaskContext<'_>,
                buf: &mut tokio::io::ReadBuf<'_>,
            ) -> Poll<std::io::Result<()>> {
                if self.yield_next {
                    self.yield_next = false;
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
                self.yield_next = true;
                let take = self.data.len().min(self.step).min(buf.remaining());
                buf.put_slice(&self.data[..take]);
                self.data = &self.data[take..];
                self.read_bytes += take;
                Poll::Ready(Ok(()))
            }
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("build runtime");
        rt.block_on(async {
            let exact = vec![b'a'; MAX_LOGIN_STDOUT_BYTES];
            assert_eq!(read_login_line(&mut SliceReader(&exact)).await.unwrap().0, exact);

            let mut exact_with_nl = exact.clone();
            exact_with_nl.extend_from_slice(b"\ntrailing");
            let mut reader = SliceReader(&exact_with_nl);
            assert_eq!(read_login_line(&mut reader).await.unwrap().0, exact);
            assert_eq!(reader.0, b"trailing");

            let over_eof = vec![b'a'; MAX_LOGIN_STDOUT_BYTES + 1];
            assert!(read_login_line(&mut SliceReader(&over_eof)).await.is_err());

            let mut over_nl = over_eof.clone();
            over_nl.extend_from_slice(b"\ntrailing");
            let mut reader = SliceReader(&over_nl);
            assert!(read_login_line(&mut reader).await.is_err());
            assert_eq!(reader.0, b"\ntrailing");

            let mut max_crlf = exact.clone();
            max_crlf.extend_from_slice(b"\r\n");
            let mut reader = SliceReader(&max_crlf);
            assert!(read_login_line(&mut reader).await.is_err());
            assert_eq!(reader.0, b"\n");

            let mut ok_crlf = vec![b'a'; MAX_LOGIN_STDOUT_BYTES - 1];
            ok_crlf.extend_from_slice(b"\r\n");
            let line = read_login_line(&mut SliceReader(&ok_crlf)).await.unwrap();
            assert_eq!(line.0.len(), MAX_LOGIN_STDOUT_BYTES);
            assert_eq!(line.0.last().copied(), Some(b'\r'));

            let mut pending_reader = PendingChunkReader {
                data: &over_nl,
                step: 4096,
                yield_next: true,
                read_bytes: 0,
            };
            let err = read_login_line(&mut pending_reader)
                .await
                .err()
                .expect("oversized line must fail");
            assert!(err.to_string().contains("登录窗口未返回有效的授权信息"));
            assert_eq!(pending_reader.read_bytes, MAX_LOGIN_STDOUT_BYTES + 1);
        });
    }
    #[test]
    fn web_args_validate_smartbird_and_custom_panels() {
        let sb = Url::parse("http://127.0.0.1:19002/ui?range=24h").unwrap();
        assert_eq!(build_web_args("smartbird-thermostat", &sb, &json!({"pinned":true}), 4242).unwrap(),
            ["--tool","smartbird-thermostat","--source","http://127.0.0.1:19002/ui?range=24h","--parent-pid","4242","--allowed-origin","http://127.0.0.1:19002","--idle-suspend-secs","60","--pinned"]);
        // Custom SmartBird servicePort and hostnames are allowed for valid http(s) URLs.
        for ok_sb_url in ["http://127.0.0.1:18988/", "http://localhost:29002/ui", "https://smartbird.example.test/"] {
            let parsed = Url::parse(ok_sb_url).unwrap();
            let argv = build_web_args("smartbird-thermostat", &parsed, &json!({}), 99).unwrap();
            assert_eq!(argv[3], parsed.as_str());
            assert_eq!(argv[7], parsed.origin().ascii_serialization());
        }
        let custom = Url::parse("https://panel.example.test:8443/app").unwrap();
        assert_eq!(build_web_args("custom.my-panel", &custom, &json!({}), 99).unwrap(),
            ["--tool","custom.my-panel","--source","https://panel.example.test:8443/app","--parent-pid","99","--allowed-origin","https://panel.example.test:8443","--idle-suspend-secs","60","--quick-panel"]);
        let long = format!("custom.{}", "a".repeat(80));
        for bad_tool in ["xbrd", "custom.", "custom.a..b", "custom.bad.", "other", long.as_str()] {
            assert!(build_web_args(bad_tool, &custom, &json!({}), 99).is_err(), "{bad_tool}");
        }
        for bad_url in ["file:///tmp/index.html", "ftp://example.test/", "https://user:pw@example.test/"] {
            assert!(build_web_args("custom.ok", &Url::parse(bad_url).unwrap(), &json!({}), 99).is_err(), "{bad_url}");
            assert!(validate_web_url(&Url::parse(bad_url).unwrap()).is_err(), "{bad_url}");
        }
        assert!(build_web_args("custom.ok", &custom, &json!({}), 0).is_err());
    }
}
