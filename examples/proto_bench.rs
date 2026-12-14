//! Throw-away protocol benchmark: how much does each CDP primitive cost
//! through our layer? Run against the same page as the Playwright script in
//! /tmp/opencode/bench and compare.

use browser_agent::browser::BrowserSession;
use browser_agent::config::{Config, LlmEndpoint};
use browser_agent::llm::BrowserAction;
use chromiumoxide::cdp::browser_protocol::input::{
    DispatchKeyEventParams, DispatchKeyEventType, DispatchMouseEventParams, DispatchMouseEventType,
    InsertTextParams, MouseButton,
};
use std::path::PathBuf;
use std::time::{Duration, Instant};

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn pct(mut v: Vec<f64>) -> (f64, f64) {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    (v[v.len() / 2], v[v.len() * 9 / 10])
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let endpoint = LlmEndpoint {
        base_url: "http://127.0.0.1:1/v1".into(),
        api_key: "unused".into(),
        model: "unused".into(),
    };
    let cfg = Config {
        prompt: "bench".into(),
        headless: true,
        max_steps: 1,
        screenshot_dir: PathBuf::from("/tmp/opencode/bench/shots"),
        log_file: None,
        enable_vision: false,
        timeout: Duration::from_secs(120),
        brain: endpoint.clone(),
        eyes: endpoint,
        cdp_url: None,
        chrome_path: Some(PathBuf::from("/usr/bin/google-chrome")),
        profile_dir: PathBuf::from("/tmp/opencode/bench/profile_rs"),
        viewport: (1280, 800),
    };

    // ---- startup -------------------------------------------------------
    let t0 = Instant::now();
    let mut session = BrowserSession::start(&cfg, None).await?;
    let t_launch = t0.elapsed();
    let t1 = Instant::now();
    session.observe().await?;
    let t_observe = t1.elapsed();
    session
        .execute(&BrowserAction::Navigate {
            url: "file:///tmp/opencode/bench/page.html".into(),
        })
        .await?;
    let t2 = Instant::now();
    session.observe().await?;
    let t_observe_warm = t2.elapsed();
    println!(
        "startup  launch={:.0}ms  first_observe={:.1}ms  warm_observe(som.js)={:.1}ms",
        ms(t_launch),
        ms(t_observe),
        ms(t_observe_warm)
    );

    let page = session.page().clone();

    // ---- evaluate ------------------------------------------------------
    let mut samples = Vec::new();
    for _ in 0..200 {
        let t = Instant::now();
        page.evaluate("1+1").await?;
        samples.push(ms(t.elapsed()));
    }
    let (med, p90) = pct(samples);
    println!("evaluate       n=200  median={med:.2}ms  p90={p90:.2}ms");

    // ---- element box -> click coordinates ------------------------------
    let mut samples = Vec::new();
    for _ in 0..200 {
        let t = Instant::now();
        page.evaluate(
            "(()=>{const el=document.getElementById('btn');el.scrollIntoView({block:'center'});const r=el.getBoundingClientRect();return JSON.stringify({x:r.left+r.width/2,y:r.top+r.height/2});})()",
        )
        .await?;
        samples.push(ms(t.elapsed()));
    }
    let (med_box, p90_box) = pct(samples);
    println!("element box    n=200  median={med_box:.2}ms  p90={p90_box:.2}ms");

    // ---- raw mouse click (move, press, release: exactly 3 CDP calls) ----
    let mut samples = Vec::new();
    for _ in 0..200 {
        let t = Instant::now();
        for step in 0..3 {
            let mut b = DispatchMouseEventParams::builder().x(100.0).y(100.0);
            match step {
                0 => b = b.r#type(DispatchMouseEventType::MouseMoved),
                1 => {
                    b = b
                        .r#type(DispatchMouseEventType::MousePressed)
                        .button(MouseButton::Left)
                        .buttons(1i64)
                        .click_count(1i64)
                }
                _ => {
                    b = b
                        .r#type(DispatchMouseEventType::MouseReleased)
                        .button(MouseButton::Left)
                        .buttons(0i64)
                        .click_count(1i64)
                }
            }
            page.execute(b.build().unwrap()).await?;
        }
        samples.push(ms(t.elapsed()));
    }
    let (med_click, p90_click) = pct(samples);
    println!("mouse click    n=200  median={med_click:.2}ms  p90={p90_click:.2}ms  (3 mouse events)");

    // per-event breakdown: which of the three dispatches is the slow one?
    let mut moved = Vec::new();
    let mut pressed = Vec::new();
    let mut released = Vec::new();
    for _ in 0..100 {
        for step in 0..3 {
            let t = Instant::now();
            let mut b = DispatchMouseEventParams::builder().x(100.0).y(100.0);
            match step {
                0 => b = b.r#type(DispatchMouseEventType::MouseMoved),
                1 => {
                    b = b
                        .r#type(DispatchMouseEventType::MousePressed)
                        .button(MouseButton::Left)
                        .buttons(1i64)
                        .click_count(1i64)
                }
                _ => {
                    b = b
                        .r#type(DispatchMouseEventType::MouseReleased)
                        .button(MouseButton::Left)
                        .buttons(0i64)
                        .click_count(1i64)
                }
            }
            page.execute(b.build().unwrap()).await?;
            let elapsed = ms(t.elapsed());
            match step {
                0 => moved.push(elapsed),
                1 => pressed.push(elapsed),
                _ => released.push(elapsed),
            }
        }
    }
    println!(
        "  moved={:.2}ms pressed={:.2}ms released={:.2}ms",
        pct(moved).0,
        pct(pressed).0,
        pct(released).0
    );

    // ---- full action through the agent layer (incl. 400ms settle) -------
    session.observe().await?;
    let btn = session
        .snapshot()
        .elements
        .iter()
        .find(|e| e.text == "Click me")
        .map(|e| e.id)
        .unwrap();
    let mut samples = Vec::new();
    for _ in 0..10 {
        let t = Instant::now();
        session
            .execute(&BrowserAction::Click { element_id: btn })
            .await?;
        samples.push(ms(t.elapsed()));
    }
    let (med_action, _) = pct(samples);
    println!("execute(Click) n=10   median={med_action:.1}ms  (settle+url check included)");

    // ---- type ----------------------------------------------------------
    let mut samples = Vec::new();
    for i in 0..100 {
        let t = Instant::now();
        page.execute(InsertTextParams::new(format!("v{i}"))).await?;
        samples.push(ms(t.elapsed()));
    }
    let (med_type, p90_type) = pct(samples);
    println!("insertText     n=100  median={med_type:.2}ms  p90={p90_type:.2}ms");

    // ---- key -----------------------------------------------------------
    let mut samples = Vec::new();
    for _ in 0..100 {
        let t = Instant::now();
        page.execute(
            DispatchKeyEventParams::builder()
                .r#type(DispatchKeyEventType::RawKeyDown)
                .key("Enter")
                .code("Enter")
                .windows_virtual_key_code(13)
                .build()
                .unwrap(),
        )
        .await?;
        samples.push(ms(t.elapsed()));
    }
    let (med_key, _) = pct(samples);
    println!("keydown        n=100  median={med_key:.2}ms");

    session.shutdown().await;
    Ok(())
}
