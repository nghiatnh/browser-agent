//! Diagnostic probe for a login form on a real SPA.
//!
//! It drives the same code path the agent uses (real CDP mouse/keyboard input),
//! reads the field values back to prove whether the framework accepted them,
//! captures HTTP responses >= 400 from the auth call, and saves a screenshot.
//!
//! ```bash
//! cargo run --release --example login_probe -- https://example.com user@example.com 'secret'
//! ```
//!
//! Credentials are taken from argv on purpose (a one-off diagnostic, never
//! committed); nothing is written to the repo.

use browser_agent::browser::BrowserSession;
use browser_agent::config::{Config, LlmEndpoint};
use browser_agent::llm::BrowserAction;
use chromiumoxide::cdp::browser_protocol::network::{EventRequestWillBeSent, EventResponseReceived};
use std::collections::HashMap;
use futures::StreamExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing_subscriber::EnvFilter;

/// Hide anything that looks like a token so diagnostics can be shared safely.
fn mask_secrets(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    for token in body.split(['"', ',', ' ']) {
        if token.len() >= 28
            && token
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' || c == '=')
        {
            out.push_str("<masked>");
        } else {
            out.push_str(token);
        }
        out.push(' ');
    }
    out
}

fn mask_value(value: &str) -> String {
    if value.len() <= 8 {
        return "<short>".into();
    }
    format!("{}…({} chars)", &value[..4], value.len())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("browser_agent=info,chromiumoxide=error")),
        )
        .with_ansi(false)
        .with_writer(std::io::stderr)
        .try_init();

    let mut args = std::env::args().skip(1);
    let url = args.next().unwrap_or_else(|| "https://talk2data.bioturing.com".into());
    let email = args.next().unwrap_or_default();
    let password = args.next().unwrap_or_default();
    if email.is_empty() || password.is_empty() {
        eprintln!("usage: login_probe <url> <email> <password>");
        return Ok(());
    }

    let endpoint = LlmEndpoint {
        base_url: "http://127.0.0.1:1/v1".into(),
        api_key: "unused".into(),
        model: "unused".into(),
    };
    let cfg = Config {
        prompt: "login probe".into(),
        headless: true,
        max_steps: 1,
        screenshot_dir: PathBuf::from("/tmp/opencode/t2d_shots"),
        log_file: None,
        enable_vision: false,
        timeout: Duration::from_secs(180),
        brain: endpoint.clone(),
        eyes: endpoint,
        cdp_url: None,
        chrome_path: None,
        profile_dir: PathBuf::from(format!("{}/.cache/browser-agent/profile", std::env::var("HOME").unwrap_or_default())),
        viewport: (1280, 800),
    };

    let mut session = BrowserSession::start(&cfg, None).await?;
    let page = session.page().clone();

    // 1. network tap: everything the app calls, so auth errors are visible
    page.execute(
        chromiumoxide::cdp::browser_protocol::network::EnableParams::default(),
    )
    .await?;
    let calls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let login_reqs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    let login_reqs_tap = Arc::clone(&login_reqs);
    let calls_tap = Arc::clone(&calls);
    let tap_page = page.clone();
    let mut reqs = match tap_page.event_listener::<EventRequestWillBeSent>().await {
        Ok(stream) => stream,
        Err(_) => return Ok(()),
    };
    let mut resps = match tap_page.event_listener::<EventResponseReceived>().await {
        Ok(stream) => stream,
        Err(_) => return Ok(()),
    };
    let tap = tokio::spawn(async move {
        let mut pending: HashMap<String, (String, String)> = HashMap::new();
        loop {
            tokio::select! {
                Some(req) = reqs.next() => {
                    pending.insert(req.request_id.as_ref().to_string(), (req.request.method.clone(), req.request.url.clone()));
                }
                Some(resp) = resps.next() => {
                    let id = resp.request_id.as_ref().to_string();
                    let (method, url) = pending.remove(&id).unwrap_or_else(|| ("?".into(), resp.response.url.clone()));
                    let status = resp.response.status;
                    let is_asset = url.contains("/tstatic/") || url.contains("/fonts/") || url.ends_with(".js") || url.ends_with(".css") || url.ends_with(".ttf");
                    if url.contains("/login") || url.contains("/signin") || url.contains("/auth") {
                        login_reqs_tap.lock().unwrap().push(id.clone());
                    }
                    if !is_asset && (url.contains("talk2data") || url.contains("sonya-gateway") || status >= 400) {
                        calls_tap.lock().unwrap().push(format!("{status} {method} {}", url.split('?').next().unwrap_or(&url)));
                    }
                }
                else => break,
            }
        }
    });

    session
        .execute(&BrowserAction::Navigate { url: url.clone() })
        .await?;
    tokio::time::sleep(Duration::from_millis(3000)).await;

    // 2. dismiss any blocking promo dialog
    session.observe().await?;
    if session.snapshot().dialog_open {
        if let Some(close) = session
            .snapshot()
            .elements
            .iter()
            .find(|e| {
                let t = e.text.to_lowercase();
                t.contains("skip") || t.contains("got it") || t.contains("dismiss") || t == "close" || t == "×"
            })
            .map(|e| e.id)
        {
            let _ = session.execute(&BrowserAction::Click { element_id: close }).await;
            tokio::time::sleep(Duration::from_millis(1200)).await;
        }
    }

    // 3. open the sign-in form
    session.observe().await?;
    let signin = session
        .snapshot()
        .elements
        .iter()
        .find(|e| e.text.to_lowercase().contains("sign in"))
        .map(|e| e.id);
    if let Some(id) = signin {
        let _ = session.execute(&BrowserAction::Click { element_id: id }).await;
        tokio::time::sleep(Duration::from_millis(2000)).await;
    }

    // 4. fill the form with real CDP input
    session.observe().await?;
    let snapshot = session.snapshot().clone();
    let email_id = snapshot
        .elements
        .iter()
        .find(|e| e.kind == "email" || e.placeholder.to_lowercase().contains("mail"))
        .map(|e| e.id);
    let pass_id = snapshot
        .elements
        .iter()
        .find(|e| e.kind == "password")
        .map(|e| e.id);

    match (email_id, pass_id) {
        (Some(email_id), Some(pass_id)) => {
            session
                .execute(&BrowserAction::Type {
                    element_id: email_id,
                    text: email.clone(),
                    press_enter: false,
                })
                .await?;
            session
                .execute(&BrowserAction::Type {
                    element_id: pass_id,
                    text: password.clone(),
                    press_enter: false,
                })
                .await?;
            tokio::time::sleep(Duration::from_millis(300)).await;

            let values: String = page
                .evaluate("(()=>JSON.stringify([...document.querySelectorAll('input')].map(i=>({type:i.type,name:i.name,value:i.value}))))()")
                .await?
                .into_value()?;
            eprintln!("[probe] input values after typing: {values}");

            // 5. submit: prefer elements that live inside the open dialog
            session.observe().await?;
            eprintln!("[probe] dialog elements:");
            for e in session.snapshot().elements.iter().filter(|e| e.in_dialog) {
                eprintln!("[probe]   [{}] {}[{}] {:?} at ({:.0},{:.0})", e.id, e.tag, e.kind, e.text, e.x, e.y);
            }
            let submit = session
                .snapshot()
                .elements
                .iter()
                .filter(|e| {
                    let t = e.text.to_lowercase();
                    let actionish = t.contains("sign in") || t.contains("log in") || t.contains("continue");
                    actionish && e.tag != "input" && e.tag != "a"
                })
                .max_by_key(|e| (e.in_dialog, e.onscreen))
                .map(|e| e.id);
            if let Some(id) = submit {
                eprintln!("[probe] clicking submit [{id}]");
                let _ = session.execute(&BrowserAction::Click { element_id: id }).await;
            } else {
                eprintln!("[probe] no submit button found in DOM");
            }
            tokio::time::sleep(Duration::from_millis(6000)).await;
        }
        _ => eprintln!(
            "[probe] could not find email/password inputs; DOM:\n{}",
            snapshot.render()
        ),
    }

    // 6. outcome
    let body: String = page
        .evaluate("(()=>document.body.innerText.replace(/\\s+/g,' ').slice(0,1200))()")
        .await?
        .into_value()?;
    let current: String = page.evaluate("location.href").await?.into_value()?;
    eprintln!("[probe] url: {current}");
    eprintln!("[probe] body text: {body}");

    let shot = "/tmp/opencode/t2d_shots/login_state.jpg";
    std::fs::create_dir_all("/tmp/opencode/t2d_shots").ok();
    page.save_screenshot(
        chromiumoxide::page::ScreenshotParams::builder()
            .format(chromiumoxide::cdp::browser_protocol::page::CaptureScreenshotFormat::Jpeg)
            .quality(70)
            .build(),
        shot,
    )
    .await?;
    eprintln!("[probe] screenshot: {shot}");

    tokio::time::sleep(Duration::from_millis(800)).await;
    tap.abort();

    // bodies of any login/auth call (tokens masked)
    let login_ids = login_reqs.lock().unwrap().clone();
    eprintln!("[probe] auth calls captured: {}", login_ids.len());
    for id in login_ids {
        let post = chromiumoxide::cdp::browser_protocol::network::GetRequestPostDataParams::new(
            chromiumoxide::cdp::browser_protocol::network::RequestId::from(id.clone()),
        );
        match page.execute(post).await {
            Ok(data) => {
                let masked = mask_secrets(&data.result.post_data);
                eprintln!("[probe] login payload: {}", &masked[..masked.len().min(400)]);
            }
            Err(err) => eprintln!("[probe] getRequestPostData failed: {err:#}"),
        }
        let params = chromiumoxide::cdp::browser_protocol::network::GetResponseBodyParams::new(
            chromiumoxide::cdp::browser_protocol::network::RequestId::from(id.clone()),
        );
        match page.execute(params).await {
            Ok(resp) => {
                let body = &resp.result.body;
                let masked = mask_secrets(body);
                eprintln!("[probe] auth body: {}", &masked[..masked.len().min(600)]);
            }
            Err(err) => eprintln!("[probe] getResponseBody({id}) failed: {err:#}"),
        }
    }

    // all cookies, including HttpOnly session cookies
    match page
        .execute(chromiumoxide::cdp::browser_protocol::network::GetCookiesParams::default())
        .await
    {
        Ok(cookies) => {
            eprintln!("[probe] cookies ({}):", cookies.result.cookies.len());
            for c in cookies.result.cookies {
                eprintln!(
                    "[probe]   {} domain={} httpOnly={} value={}",
                    c.name,
                    c.domain,
                    c.http_only,
                    mask_value(&c.value)
                );
            }
        }
        Err(err) => eprintln!("[probe] getCookies failed: {err:#}"),
    }

    let auth_state: String = page
        .evaluate("(()=>{const ls={};for(let i=0;i<localStorage.length;i++){const k=localStorage.key(i);ls[k]=String(localStorage.getItem(k)).slice(0,40);}return JSON.stringify({cookie:document.cookie,localStorage:ls});})()")
        .await
        .map(|r| r.into_value::<String>().unwrap_or_default())
        .unwrap_or_default();
    eprintln!("[probe] auth state: {auth_state}");

    let all = calls.lock().unwrap().clone();
    eprintln!("[probe] captured calls ({}):", all.len());
    for line in all.iter().take(40) {
        eprintln!("[probe]   {line}");
    }
    let took = Instant::now();
    eprintln!("[probe] done in {:?}", took.elapsed());

    session.shutdown().await;
    Ok(())
}
