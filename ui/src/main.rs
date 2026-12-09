#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod appearance;
mod client;
mod engine;
mod window;

use diskseek::{config, data, ipc, json};

use gpui_kit::*;

/// 界面入口；带 --index-worker 时转为后台索引进程。
fn main() {
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() == Some("--index-worker") {
        if let Err(error) = engine::run_worker(args.next().as_deref()) {
            eprintln!("{}", error.to_json());
            std::process::exit(error.exit_code());
        }
        return;
    }
    #[cfg(debug_assertions)]
    let fixture = match std::env::args().nth(1).as_deref() {
        Some("--visual-fixture-light") => Some(WindowAppearance::Light),
        Some("--visual-fixture-dark") => Some(WindowAppearance::Dark),
        _ => None,
    };
    #[cfg(not(debug_assertions))]
    let fixture: Option<WindowAppearance> = None;
    let client = if fixture.is_some() {
        Err(client::Failure::new("VISUAL_FIXTURE", ""))
    } else {
        client::Client::from_args()
    };
    application().with_assets(assets::Assets).run(move |cx| {
        init(cx);
        component::set_locale("zh-CN");
        appearance::sync(None, cx);
        window::bind_keys(cx);
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        let bounds = Bounds::centered(None, size(px(1060.), px(640.)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(700.), px(380.))),
            titlebar: Some(TitlebarOptions {
                title: Some("diskseek".into()),
                ..component::TitleBar::title_bar_options()
            }),
            ..component::TitleBar::window_options()
        };
        match open_window(options, cx, |window, cx| {
            appearance::sync(Some(window), cx);
            window
                .observe_window_appearance(move |window, cx| {
                    if let Some(mode) = fixture {
                        appearance::apply(mode, cx);
                    } else {
                        appearance::sync(Some(window), cx);
                    }
                })
                .detach();
            let view = cx.new(|cx| window::SearchWindow::new(client, window, cx));
            #[cfg(debug_assertions)]
            if let Some(mode) = fixture {
                window.set_window_title("diskseek visual review");
                appearance::apply(mode, cx);
                view.update(cx, |this, cx| this.set_visual_fixture(window, cx));
            }
            view
        }) {
            Ok(_) => cx.activate(true),
            Err(e) => eprintln!("无法打开 diskseek 窗口：{e}"),
        }
    });
}
