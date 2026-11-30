//! Real engine acceptance. Run with an explicit disposable test browser:
//! NOXVIOLA_TEST_BROWSER=/path/to/chrome cargo test --test input_runtime -- --ignored
use noxviola_cloak::{
    humanize::{
        HumanConfig, HumanPlanner, HumanPlatform, InputEvent, InputPlan, MouseButton, Point, Rect,
        TimedInput,
    },
    input::{InputCancellation, InputError},
    runtime::{self, LaunchRequest},
};
use serde_json::{Value, json};
use std::{path::PathBuf, time::Duration};

fn runtime_root() -> tempfile::TempDir {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.task/test-runtime");
    std::fs::create_dir_all(&path).unwrap();
    tempfile::tempdir_in(std::fs::canonicalize(path).unwrap()).unwrap()
}
fn test_request(root: &std::path::Path) -> LaunchRequest {
    let browser = std::env::var_os("NOXVIOLA_TEST_BROWSER")
        .expect("ignored runtime test requires NOXVIOLA_TEST_BROWSER");
    let mut request = LaunchRequest::new(PathBuf::from(browser), root);
    // This isolated Linux test container has no usable OS sandbox facility.
    request.options.sandbox = false;
    request
}
fn fast_config() -> HumanConfig {
    HumanConfig {
        typing_delay: 3.0,
        typing_delay_spread: 0.0,
        typing_pause_chance: 0.0,
        key_hold: (3.0, 5.0),
        shift_down_delay: (1.0, 2.0),
        shift_up_delay: (-1.0, 0.0),
        mouse_time_base: 5.0,
        mouse_time_per_bit: 5.0,
        mouse_time_spread: 0.0,
        mouse_overshoot_chance: 0.0,
        click_aim_delay_button: (1.0, 2.0),
        click_hold_button: (3.0, 5.0),
        scroll_pre_move_delay: (1.0, 2.0),
        scroll_pause_fast: (1.0, 2.0),
        scroll_pause_slow: (2.0, 3.0),
        scroll_settle_delay: (1.0, 2.0),
        scroll_overshoot_chance: 0.0,
        mistype_delay_notice: (1.0, 2.0),
        mistype_delay_correct: (1.0, 2.0),
        ..HumanConfig::default()
    }
}

#[tokio::test]
#[ignore = "requires explicit NOXVIOLA_TEST_BROWSER, real browser input"]
async fn real_keyboard_unicode_typos_double_click_and_wheel() {
    let root = runtime_root();
    let browser = runtime::launch(test_request(root.path())).await.unwrap();
    let page = browser.context().new_page().await.unwrap();
    // Ordinary pages must receive compositor frames. Chromium waits for a
    // visual-state acknowledgement before dispatching wheel input, unlike
    // keyboard and click events, so a hidden target can pass those then stall.
    assert_eq!(
        page.evaluate("document.visibilityState").await.unwrap(),
        json!("visible"),
        "new user pages must not inherit the storage helper's background policy"
    );
    page.set_content("<textarea id='text' style='width:500px;height:120px'></textarea><button id='button' style='position:absolute;top:180px;left:80px;width:160px;height:50px'>Run</button><div style='height:4000px'></div>").await.unwrap();
    page.evaluate("window.observed={keys:0,trusted:true,clicks:[],double:0,wheel:0}; document.addEventListener('keydown',e=>{observed.keys++;observed.trusted&&=e.isTrusted}); document.querySelector('#button').addEventListener('click',e=>observed.clicks.push(e.detail)); document.querySelector('#button').addEventListener('dblclick',()=>observed.double++); document.addEventListener('wheel',e=>observed.wheel+=e.deltaY); document.querySelector('#text').focus();").await.unwrap();
    let mut planner = HumanPlanner::new(12, fast_config(), HumanPlatform::Windows).unwrap();
    let text = "aA xxX 123 !@% \"שלום\" 你好 🎮👩‍💻 e\u{301}\nnext";
    let plan = planner.type_text(text).unwrap();
    let result = page.run_input_plan(&plan).await.unwrap();
    assert_eq!(result.events_dispatched, plan.events.len());
    assert_eq!(
        page.evaluate("document.querySelector('#text').value")
            .await
            .unwrap(),
        json!(text)
    );
    assert_eq!(
        page.evaluate("observed.trusted").await.unwrap(),
        json!(true)
    );
    let typo_cfg = HumanConfig {
        mistype_chance: 1.0,
        ..fast_config()
    };
    let mut typos = HumanPlanner::new(33, typo_cfg, HumanPlatform::Windows).unwrap();
    let suffix = " AAzz0123456789";
    page.run_input_plan(&typos.type_text(suffix).unwrap())
        .await
        .unwrap();
    assert_eq!(
        page.evaluate("document.querySelector('#text').value")
            .await
            .unwrap(),
        json!(format!("{text}{suffix}"))
    );

    let target: Rect = serde_json::from_value(page.evaluate("(()=>{let r=document.querySelector('#button').getBoundingClientRect();return {x:r.x,y:r.y,width:r.width,height:r.height}})()").await.unwrap()).unwrap();
    let viewport: Rect = serde_json::from_value(
        page.evaluate("({x:0,y:0,width:innerWidth,height:innerHeight})")
            .await
            .unwrap(),
    )
    .unwrap();
    let click = planner
        .click_with_options(
            Point { x: 0.0, y: 0.0 },
            target,
            viewport,
            MouseButton::Left,
            2,
            false,
        )
        .unwrap();
    page.run_input_plan(&click).await.unwrap();
    assert_eq!(
        page.evaluate("observed.clicks").await.unwrap(),
        json!([1, 2])
    );
    assert_eq!(page.evaluate("observed.double").await.unwrap(), json!(1));

    // A second user page becomes the active tab. The first still needs the
    // automation focus/visibility policy so wheel input receives compositor
    // acknowledgements without switching tabs or extending command timeouts.
    let second = browser.context().new_page().await.unwrap();
    assert_eq!(
        page.evaluate("document.visibilityState").await.unwrap(),
        json!("visible"),
        "input on an existing page must remain live after another page opens"
    );
    page.run_input_plan(&planner.scroll_notches(0, 3).unwrap())
        .await
        .unwrap();
    // A renderer animation frame acknowledges queued wheel delivery without polling.
    page.evaluate(
        "new Promise(resolve=>requestAnimationFrame(()=>requestAnimationFrame(resolve)))",
    )
    .await
    .unwrap();
    assert_eq!(page.evaluate("observed.wheel").await.unwrap(), json!(300));
    let state = page.input_status().await;
    assert!(state.held_keys.is_empty() && state.held_buttons.is_empty());
    assert_eq!(state.last_cleanup_error, None);
    second.close().await.unwrap();
    browser.close().await.unwrap();
}

fn held_shift() -> InputPlan {
    InputPlan {
        events: vec![
            TimedInput {
                at_ms: 0,
                event: InputEvent::KeyDown {
                    key: "Shift".into(),
                    code: "ShiftLeft".into(),
                    text: None,
                    modifiers: 8,
                },
            },
            TimedInput {
                at_ms: 60_000,
                event: InputEvent::KeyUp {
                    key: "Shift".into(),
                    code: "ShiftLeft".into(),
                    modifiers: 0,
                },
            },
        ],
        duration_ms: 60_000,
    }
}
async fn wait_for_key(
    page: &noxviola_cloak::automation::Page,
    events: &mut noxviola_cloak::cdp::EventStream,
) {
    let event = events
        .wait_for(
            "Runtime.consoleAPICalled",
            Some(page.session_id()),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    assert_eq!(
        event.params.pointer("/args/0/value"),
        Some(&Value::String("shift-down".into()))
    );
}

#[tokio::test]
#[ignore = "requires explicit NOXVIOLA_TEST_BROWSER, cancellation cleanup"]
async fn explicit_cancellation_and_dropped_future_release_real_keys() {
    let root = runtime_root();
    let browser = runtime::launch(test_request(root.path())).await.unwrap();
    let page = browser.context().new_page().await.unwrap();
    page.set_content("<input autofocus id='entry'>")
        .await
        .unwrap();
    page.evaluate("window.released=0; document.addEventListener('keydown',e=>{if(e.code==='ShiftLeft')console.log('shift-down')}); document.addEventListener('keyup',e=>{if(e.code==='ShiftLeft')released++}); document.querySelector('#entry').focus()").await.unwrap();
    let cancellation = InputCancellation::new();
    let mut events = page.client().subscribe();
    let task = tokio::spawn({
        let page = page.clone();
        let token = cancellation.clone();
        async move { page.run_input_plan_cancellable(&held_shift(), &token).await }
    });
    wait_for_key(&page, &mut events).await;
    cancellation.cancel();
    assert!(matches!(
        task.await.unwrap(),
        Err(InputError::Cancelled {
            cleanup_error: None,
            ..
        })
    ));
    assert_eq!(page.evaluate("released").await.unwrap(), json!(1));
    assert!(page.input_status().await.held_keys.is_empty());

    let mut events = page.client().subscribe();
    let task = tokio::spawn({
        let page = page.clone();
        async move { page.run_input_plan(&held_shift()).await }
    });
    wait_for_key(&page, &mut events).await;
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    // Acquiring the page input lock waits for the drop cleanup actor to finish.
    let status = page.input_status().await;
    assert!(status.held_keys.is_empty());
    assert_eq!(status.last_cleanup_error, None);
    assert_eq!(page.evaluate("released").await.unwrap(), json!(2));
    let mut p = HumanPlanner::new(4, fast_config(), HumanPlatform::Windows).unwrap();
    page.run_input_plan(&p.type_text("lowercase").unwrap())
        .await
        .unwrap();
    assert_eq!(
        page.evaluate("document.querySelector('#entry').value")
            .await
            .unwrap(),
        json!("lowercase")
    );
    browser.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires explicit NOXVIOLA_TEST_BROWSER, per-page input ownership"]
async fn concurrent_plans_serialize_and_pre_cancelled_plan_emits_nothing() {
    let root = runtime_root();
    let browser = runtime::launch(test_request(root.path())).await.unwrap();
    let page = browser.context().new_page().await.unwrap();
    page.set_content("<input id='entry'>").await.unwrap();
    page.evaluate("document.querySelector('#entry').focus()")
        .await
        .unwrap();
    let mut p = HumanPlanner::new(7, fast_config(), HumanPlatform::Windows).unwrap();
    let a = p.type_text("aaaaa").unwrap();
    let b = p.type_text("bbbbb").unwrap();
    let (ra, rb) = tokio::join!(page.run_input_plan(&a), page.run_input_plan(&b));
    ra.unwrap();
    rb.unwrap();
    let text = page
        .evaluate("document.querySelector('#entry').value")
        .await
        .unwrap();
    assert!([json!("aaaaabbbbb"), json!("bbbbbaaaaa")].contains(&text));
    let cancellation = InputCancellation::new();
    cancellation.cancel();
    assert!(matches!(
        page.run_input_plan_cancellable(&a, &cancellation).await,
        Err(InputError::Cancelled {
            events_dispatched: 0,
            ..
        })
    ));
    assert_eq!(
        page.evaluate("document.querySelector('#entry').value")
            .await
            .unwrap(),
        text
    );
    browser.close().await.unwrap();
}
