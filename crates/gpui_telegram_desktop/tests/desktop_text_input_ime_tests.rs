//! Comprehensive regression tests for desktop text inputs, blinking carets,
//! IME candidate positioning, Settings search focus/preedit, Composer selection/undo,
//! and cross-surface focus exclusivity.

use std::sync::Arc;

use gpui::{
    bounds, point, px, size, App, AppContext, Application, Bounds, Entity, EntityInputHandler,
    WindowBounds, WindowOptions,
};
use gpui_telegram_client::{ClientConfig, TelegramClient};
use gpui_telegram_desktop::components::ui::{
    active_shell_ime_preedit_for, clamp_ime_bounds_to_viewport, compute_caret_blink_phase,
    notify_caret_activity, record_ime_caret_anchor, set_active_shell_ime_preedit,
    CARET_BLINK_HALF_PERIOD_MS, ImeAnchorKey,
};
use gpui_telegram_desktop::theme::TelegramAssetSource;
use gpui_telegram_desktop::views::settings::settings_type::SettingsSectionType;
use gpui_telegram_desktop::views::shell::{ActiveWorkspacePanel, AppShell};
use tempfile::TempDir;

const CHILD_ENV: &str = "GPUI_TEXT_INPUT_IME_CHILD";
const CHILD_TARGET_ENV: &str = "GPUI_TEXT_INPUT_IME_TARGET";

const HEADLESS_SUCCESS: &str = "TEXT_INPUT_IME_BODY_COMPLETED";

fn finish_headless_ime(status: i32, from_exit_handler: bool) -> ! {
    use std::io::Write as _;
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    #[cfg(target_os = "macos")]
    if from_exit_handler {
        unsafe extern "C" {
            fn _exit(status: i32) -> !;
        }
        // Do not start the exit-handler chain again from within atexit.
        unsafe { _exit(status) }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = from_exit_handler;
    std::process::exit(status)
}

fn dispatch_headless_target(target: &str, from_exit_handler: bool) -> ! {
    let target_owned = target.to_string();
    let outer = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        Application::headless()
            .with_assets(TelegramAssetSource)
            .run(move |cx: &mut App| {
                let inner = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    match target_owned.as_str() {
                        "test_settings_nav_search_ime_preedit_and_blur" => {
                            body_settings_nav_search_ime_preedit_and_blur(cx);
                        }
                        "test_composer_mid_text_ime_selection_replace_and_undo" => {
                            body_composer_mid_text_ime_selection_replace_and_undo(cx);
                        }
                        "test_stage_and_composer_focus_exclusivity" => {
                            body_stage_and_composer_focus_exclusivity(cx);
                        }
                        "test_auth_wizard_ime_cancel_does_not_commit" => {
                            body_auth_wizard_ime_cancel_does_not_commit(cx);
                        }
                        "test_macos_window_ime_bounds_never_float_to_top" => {
                            body_macos_window_ime_bounds_never_float_to_top(cx);
                        }
                        other => panic!("unknown headless test target: {other}"),
                    }
                }));
                match inner {
                    Ok(()) => {
                        eprintln!("{HEADLESS_SUCCESS}:{target_owned}");
                        finish_headless_ime(0, from_exit_handler);
                    }
                    Err(payload) => {
                        let msg = payload
                            .downcast_ref::<&str>()
                            .copied()
                            .or_else(|| payload.downcast_ref::<String>().map(|s| s.as_str()))
                            .unwrap_or("panic");
                        eprintln!("[text_input_ime headless panic] {target_owned}: {msg}");
                        finish_headless_ime(101, from_exit_handler);
                    }
                }
            });
    }));
    if let Err(payload) = outer {
        let msg = payload
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| payload.downcast_ref::<String>().map(|s| s.as_str()))
            .unwrap_or("panic");
        eprintln!("[text_input_ime outer panic] {target}: {msg}");
        finish_headless_ime(101, from_exit_handler);
    }
    finish_headless_ime(102, from_exit_handler);
}

#[cfg(target_os = "macos")]
#[used]
#[unsafe(link_section = "__DATA,__mod_init_func")]
static MACOS_TEXT_INPUT_HEADLESS_ENTRY: extern "C" fn() = macos_text_input_headless_entry;

#[cfg(target_os = "macos")]
extern "C" fn macos_text_input_after_constructors() {
    match std::env::var(CHILD_TARGET_ENV) {
        Ok(target) => dispatch_headless_target(&target, true),
        Err(err) => {
            eprintln!("missing text input headless target: {err}");
            finish_headless_ime(102, true);
        }
    }
}

#[cfg(target_os = "macos")]
extern "C" fn macos_text_input_headless_entry() {
    if std::env::var(CHILD_ENV).as_deref() == Ok("1") {
        // GPUI also registers Mach-O initializers, including its NSWindow class.
        // The child libtest matches no tests; its main-thread exit runs the real body.
        unsafe extern "C" {
            fn atexit(callback: extern "C" fn()) -> i32;
        }
        if unsafe { atexit(macos_text_input_after_constructors) } != 0 {
            eprintln!("could not register text input headless exit handler");
            finish_headless_ime(102, true);
        }
    }
}

fn run_in_headless_subprocess(test_fn_name: &str) {
    #[cfg(not(target_os = "macos"))]
    if std::env::var(CHILD_ENV).as_deref() == Ok("1") {
        dispatch_headless_target(test_fn_name, false);
    }
    let cfg_dir = TempDir::new().expect("headless config tempdir");
    let exe = std::env::current_exe().expect("current_exe");
    let mut cmd = std::process::Command::new(exe);
    cmd.env(CHILD_ENV, "1")
        .env(CHILD_TARGET_ENV, test_fn_name)
        .env("GPUI_TELEGRAM_CONFIG_DIR", cfg_dir.path())
        .env("GPUI_OFFLINE_TEST", "1")
        .arg("--exact");
    #[cfg(target_os = "macos")]
    cmd.arg("__text_input_ime_headless_child_noop__");
    #[cfg(not(target_os = "macos"))]
    cmd.arg(test_fn_name);
    let output = cmd
        .arg("--nocapture")
        .output()
        .expect("spawn headless gpui child");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let marker = format!("{HEADLESS_SUCCESS}:{test_fn_name}");
    assert!(
        output.status.success() && stderr.lines().any(|line| line == marker),
        "headless gpui child failed for {test_fn_name} (status {:?}):\nstdout:\n{}\nstderr:\n{stderr}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
    );
}

fn new_test_shell(authenticated: bool, cx: &mut App) -> Entity<AppShell> {
    let mut cfg = ClientConfig::default();
    cfg.server_url = "http://127.0.0.1:9".to_string();
    let client = Arc::new(TelegramClient::new(cfg));
    let _rt = client.runtime().enter();
    cx.new(|cx| {
        let mut s = AppShell::new_with_client(client.clone(), cx);
        s.is_authenticated = authenticated;
        s
    })
}

#[test]
fn test_caret_blink_timing_and_viewport_clamping_regression() {
    // 1. Half-period blink rhythm (530ms ON, 530ms OFF)
    assert_eq!(CARET_BLINK_HALF_PERIOD_MS, 530);
    assert_eq!(compute_caret_blink_phase(5000, 5000), (true, 530));
    assert_eq!(compute_caret_blink_phase(5529, 5000), (true, 16));
    assert_eq!(compute_caret_blink_phase(5530, 5000), (false, 530));
    assert_eq!(compute_caret_blink_phase(6059, 5000), (false, 16));
    assert_eq!(compute_caret_blink_phase(6060, 5000), (true, 530));

    // Activity reset is safe to invoke across threads/tests
    notify_caret_activity();

    // 2. Regression for the size_0() canvas bug: element_bounds=(0,0,0,0) -> caret_y=-36px
    // which previously caused macOS to float the IME candidate popup above the window titlebar.
    let viewport = size(px(1440.0), px(900.0));
    let broken_zero_canvas_rect = Bounds::new(point(px(-140.0), px(-36.0)), size(px(0.0), px(0.0)));
    let clamped = clamp_ime_bounds_to_viewport(broken_zero_canvas_rect, viewport);
    assert!(f32::from(clamped.origin.x) >= 8.0);
    assert!(f32::from(clamped.origin.y) >= 8.0);
    assert!(f32::from(clamped.size.width) >= 2.0);
    assert!(f32::from(clamped.size.height) >= 16.0);

    // 3. Valid bottom-anchored composer IME rect is preserved pixel-for-pixel.
    let exact_composer = Bounds::new(point(px(486.0), px(846.0)), size(px(54.0), px(20.0)));
    let kept = clamp_ime_bounds_to_viewport(exact_composer, viewport);
    assert_eq!(kept, exact_composer);

    // 4. Active shell IME preedit mirror isolates per anchor key.
    set_active_shell_ime_preedit(ImeAnchorKey::SettingsNavSearch, Some("shezhi"));
    assert_eq!(
        active_shell_ime_preedit_for(ImeAnchorKey::SettingsNavSearch).as_deref(),
        Some("shezhi")
    );
    assert_eq!(active_shell_ime_preedit_for(ImeAnchorKey::SidebarSearch), None);
    set_active_shell_ime_preedit(ImeAnchorKey::SettingsNavSearch, None);
    assert_eq!(active_shell_ime_preedit_for(ImeAnchorKey::SettingsNavSearch), None);
}

#[test]
fn test_settings_nav_search_ime_preedit_and_blur() {
    run_in_headless_subprocess("test_settings_nav_search_ime_preedit_and_blur");
}

fn body_settings_nav_search_ime_preedit_and_blur(cx: &mut App) {
    let shell = new_test_shell(true, cx);
    shell.update(cx, |s, cx| {
        s.active_panel = ActiveWorkspacePanel::Settings;
        s.settings_router.update(cx, |sr, scx| {
            sr.is_open = true;
            sr.nav_search_focused = true;
            scx.notify();
        });

        // Typing Pinyin into Settings left-nav search mirrors preedit to SettingsRouter AND global mirror
        s.update_ime_marked_text("shezhi", cx);
        assert_eq!(
            s.settings_router.read(cx).nav_search_ime_preedit.as_deref(),
            Some("shezhi")
        );
        assert_eq!(
            active_shell_ime_preedit_for(ImeAnchorKey::SettingsNavSearch).as_deref(),
            Some("shezhi")
        );
        let (committed, pre) = s.active_text_and_preedit(cx);
        assert_eq!(committed, "");
        assert_eq!(pre.as_deref(), Some("shezhi"));

        // Committing CJK text appends to nav_search_query and clears both preedit mirrors
        s.insert_committed_text("设置", cx);
        assert_eq!(s.settings_router.read(cx).nav_search_query, "设置");
        assert_eq!(s.settings_router.read(cx).nav_search_ime_preedit, None);
        assert_eq!(
            active_shell_ime_preedit_for(ImeAnchorKey::SettingsNavSearch),
            None
        );

        // Selecting a nav tab blurs nav_search_focused and clears any pending preedit
        s.update_ime_marked_text("yuyan", cx);
        assert_eq!(
            s.settings_router.read(cx).nav_search_ime_preedit.as_deref(),
            Some("yuyan")
        );
        s.settings_router.update(cx, |sr, scx| {
            sr.select_nav_tab(SettingsSectionType::Chat, scx);
        });
        assert!(!s.settings_router.read(cx).nav_search_focused);
        assert_eq!(s.settings_router.read(cx).nav_search_ime_preedit, None);

        // Progressive Escape clears query + preedit first, then closes settings
        s.settings_router.update(cx, |sr, _| {
            sr.nav_search_focused = true;
            sr.nav_search_query = "theme".to_string();
            sr.nav_search_ime_preedit = Some("zhuti".to_string());
            assert!(sr.handle_escape_key());
            assert!(sr.is_open);
            assert!(sr.nav_search_query.is_empty());
            assert!(sr.nav_search_ime_preedit.is_none());
            assert!(!sr.handle_escape_key());
            assert!(!sr.is_open);
            assert!(!sr.nav_search_focused);
        });
    });
}

#[test]
fn test_composer_mid_text_ime_selection_replace_and_undo() {
    run_in_headless_subprocess("test_composer_mid_text_ime_selection_replace_and_undo");
}

fn body_composer_mid_text_ime_selection_replace_and_undo(cx: &mut App) {
    let shell = new_test_shell(true, cx);
    shell.update(cx, |s, cx| {
        s.active_panel = ActiveWorkspacePanel::Chats;
        s.composer.update(cx, |c, ccx| {
            c.is_input_focused = true;
            c.set_text("你好世界");
            // Place caret between "你好" (6 bytes) and "世界"
            c.ime_machine.cursor_index = "你好".len();
            c.editor.selection_anchor = None;
            ccx.notify();
        });

        // 1. Mid-text IME composition inserts preedit at cursor_index
        s.update_ime_marked_text("ni'hao", cx);
        assert!(s.has_active_ime_preedit(cx));
        assert_eq!(s.composer.read(cx).ime_machine.preedit_text(), Some("ni'hao"));

        // Commit replaces marked text cleanly at cursor_index
        s.insert_committed_text("法布施", cx);
        assert_eq!(s.composer.read(cx).text(), "你好法布施世界");
        assert!(!s.has_active_ime_preedit(cx));

        // 2. Active text selection is replaced on commit and restorable via undo()
        s.composer.update(cx, |c, _| {
            c.set_text("你好世界");
            let mid = "你好".len();
            c.editor.selection_anchor = Some(mid);
            c.ime_machine.cursor_index = "你好世界".len();
        });
        s.insert_committed_text("法布施", cx);
        assert_eq!(s.composer.read(cx).text(), "你好法布施");
        s.composer.update(cx, |c, _| {
            assert!(
                c.editor.undo(&mut c.ime_machine),
                "undo must restore replaced selection"
            );
        });
        assert_eq!(s.composer.read(cx).text(), "你好世界");

        // 3. Starting IME preedit while text is selected deletes the selection first
        s.composer.update(cx, |c, _| {
            let mid = "你好".len();
            c.editor.selection_anchor = Some(mid);
            c.ime_machine.cursor_index = "你好世界".len();
        });
        s.update_ime_marked_text("fa", cx);
        assert_eq!(s.composer.read(cx).text(), "你好");
        assert_eq!(s.composer.read(cx).ime_machine.preedit_text(), Some("fa"));
        assert!(s.composer.read(cx).editor.selection_anchor.is_none());
    });
}

#[test]
fn test_stage_and_composer_focus_exclusivity() {
    run_in_headless_subprocess("test_stage_and_composer_focus_exclusivity");
}

fn body_stage_and_composer_focus_exclusivity(cx: &mut App) {
    let shell = new_test_shell(true, cx);

    // Focus composer first
    shell.update(cx, |s, cx| {
        s.active_panel = ActiveWorkspacePanel::Chats;
        s.composer.update(cx, |c, ccx| {
            c.is_input_focused = true;
            ccx.notify();
        });
    });
    assert!(shell.read(cx).composer.read(cx).is_input_focused);

    // Focusing model picker search must blur composer (no dual blinking carets!)
    shell.update(cx, |s, cx| {
        s.stage.update(cx, |st, stcx| {
            st.model_picker_open = true;
            st.model_picker.search_focused = true;
            stcx.notify();
        });
    });
    assert!(
        !shell.read(cx).composer.read(cx).is_input_focused,
        "Focusing model picker search must blur chat composer"
    );

    // Re-focusing composer must blur model picker search
    shell.update(cx, |s, cx| {
        s.composer.update(cx, |c, ccx| {
            c.is_input_focused = true;
            ccx.notify();
        });
    });
    assert!(
        !shell.read(cx).stage.read(cx).model_picker.search_focused,
        "Focusing composer must blur model picker search"
    );

    // Focusing side-chats search must blur composer
    shell.update(cx, |s, cx| {
        s.stage.update(cx, |st, stcx| {
            st.side_chats_popover_open = true;
            st.side_chats_search_focused = true;
            stcx.notify();
        });
    });
    assert!(
        !shell.read(cx).composer.read(cx).is_input_focused,
        "Focusing side-chats search must blur chat composer"
    );

    // Re-focusing composer must blur side-chats search
    shell.update(cx, |s, cx| {
        s.composer.update(cx, |c, ccx| {
            c.is_input_focused = true;
            ccx.notify();
        });
    });
    assert!(
        !shell.read(cx).stage.read(cx).side_chats_search_focused,
        "Focusing composer must blur side-chats search"
    );
}

#[test]
fn test_auth_wizard_ime_cancel_does_not_commit() {
    run_in_headless_subprocess("test_auth_wizard_ime_cancel_does_not_commit");
}

fn body_auth_wizard_ime_cancel_does_not_commit(cx: &mut App) {
    let shell = new_test_shell(false, cx);
    shell.update(cx, |s, cx| {
        s.auth_wizard.update(cx, |w, _| {
            w.phone_number.clear();
            w.username_input.clear();
            w.ime.handle_replace_and_mark("nihao");
            assert_eq!(w.ime.ime_preedit.as_deref(), Some("nihao"));
            // Simulating macOS cancelling composition via replace_and_mark("")
            // must clear preedit without committing "nihao".
            w.ime.clear_preedit();
            assert_eq!(w.ime.ime_preedit, None);
            assert!(w.phone_number.is_empty());
            assert!(w.username_input.is_empty());
        });
    });
}

#[test]
fn test_macos_window_ime_bounds_never_float_to_top() {
    run_in_headless_subprocess("test_macos_window_ime_bounds_never_float_to_top");
}

fn body_macos_window_ime_bounds_never_float_to_top(cx: &mut App) {
    if !cfg!(target_os = "macos") {
        return;
    }
    let mut cfg = ClientConfig::default();
    cfg.server_url = "http://127.0.0.1:9".to_string();
    let client = Arc::new(TelegramClient::new(cfg));
    let _rt = client.runtime().enter();

    let win = cx
        .open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds(
                    point(px(0.0), px(0.0)),
                    size(px(1280.0), px(800.0)),
                ))),
                show: false,
                ..Default::default()
            },
            |_window, cx| {
                cx.new(|cx| {
                    let mut s = AppShell::new_with_client(client.clone(), cx);
                    s.is_authenticated = true;
                    s
                })
            },
        )
        .expect("open offscreen AppShell window on macOS");

    cx.update_window(win.into(), |root, window, cx| {
        let shell = root.downcast::<AppShell>().expect("AppShell root");
        let _ = window.draw(cx);

        shell.update(cx, |s, cx| {
            s.active_panel = ActiveWorkspacePanel::Chats;
            s.composer.update(cx, |c, ccx| {
                c.is_input_focused = true;
                c.set_text("你好");
                c.ime_machine.cursor_index = "你好".len();
                ccx.notify();
            });
            s.update_ime_marked_text("ni'hao", cx);

            // Even with a degenerate zero-sized element_bounds, fallback must stay in the
            // bottom composer region — NEVER negative/top-edge!
            let zero_bounds = Bounds::new(point(px(0.0), px(0.0)), size(px(0.0), px(0.0)));
            let rect_fallback = s
                .bounds_for_range(0..6, zero_bounds, window, cx)
                .expect("composer IME bounds");
            assert!(
                f32::from(rect_fallback.origin.y) > 400.0,
                "Composer IME bounds must stay near bottom, got y={:?}",
                rect_fallback.origin.y
            );

            // Once painted, exact preedit_bounds takes precedence pixel-for-pixel
            let exact_caret = Bounds::new(point(px(520.0), px(744.0)), size(px(2.0), px(20.0)));
            let exact_preedit =
                Bounds::new(point(px(470.0), px(744.0)), size(px(50.0), px(20.0)));
            record_ime_caret_anchor(
                window,
                ImeAnchorKey::Composer,
                exact_caret,
                Some(exact_preedit),
            );
            let rect_exact = s
                .bounds_for_range(0..6, zero_bounds, window, cx)
                .expect("exact preedit bounds");
            assert_eq!(rect_exact, exact_preedit);
        });
    })
    .expect("update offscreen macOS window");
}
